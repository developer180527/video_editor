//! The engine on its own thread.
//!
//! [`Engine::spawn`] moves the engine onto a thread and returns an
//! [`EngineClient`]. The client sends requests (never blocking on the work)
//! and reads the latest [`Published`] state, which the engine thread replaces
//! after every request. Imports, saves and probing run there, so the UI never
//! waits on a disk or a decoder.
//!
//! The playhead is computed on the caller's side from the published
//! transport and the audio device's shared frame counter, so it moves smoothly
//! without a round trip per frame.

use std::sync::{mpsc, Arc, Mutex};

use ve_model::{MediaRef, Snapshot};
use ve_playback::{Clocks, State, Transport};
use ve_ports::Capabilities;
use ve_render::{FramePlan, Quality};
use ve_time::Time;

use crate::{Command, Engine, Event, PluginRegistry};

/// Unsaved changes are autosaved once the editor has been left alone this
/// long, and at the latest [`AUTOSAVE_EVERY`] after the last time. Soon,
/// because the end may come unannounced: iPadOS does not even say when the
/// user turns to another window.
const AUTOSAVE_QUIET: std::time::Duration = std::time::Duration::from_secs(3);
const AUTOSAVE_EVERY: std::time::Duration = std::time::Duration::from_secs(60);

/// Called by the engine thread after it publishes, so a sleeping UI wakes.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// Everything a frontend reads, as of the engine's last step.
#[derive(Clone)]
pub struct Published {
    pub snapshot: Snapshot,
    pub undo_label: Option<String>,
    pub redo_label: Option<String>,
    pub dirty: bool,
    pub file: Option<MediaRef>,
    pub transport: Transport,
    pub audio_clock: Option<Arc<ve_ports::AudioClock>>,
    pub plugins: Arc<PluginRegistry>,
    /// The looks (LUTs) there are to choose from.
    pub luts: Arc<Vec<String>>,
    pub capabilities: Capabilities,
    /// Work in progress, for a status line ("Importing clip.mov").
    pub busy: Option<String>,
    /// Audio levels, once the audio device is open.
    pub meters: Option<Arc<ve_media::Meters>>,
    /// Which monitor `transport` plays; the other waits in `parked`.
    pub viewer: crate::Viewer,
    pub parked: Transport,
    pub source: Option<crate::SourceView>,
    /// Counts the client's own transport changes (play, seek, switching
    /// monitors). Until the engine has adopted the latest, a publish keeps
    /// the client's transport: otherwise an edit's publish, made before the
    /// engine saw a seek, would put the playhead back for a moment.
    pub transport_rev: u64,
}

enum Request {
    Execute(Command),
    ExecuteMerging(Command, u64),
    Undo,
    Redo,
    Import(Vec<String>),
    ClipLut(ve_model::ClipId, Option<String>),
    ExportCaptions(ve_model::TrackId, MediaRef, crate::CaptionFormat),
    ExportTimeline(MediaRef, crate::TimelineFormat),
    /// Import a file and lay it on `track` at `at` (a finished voice-over).
    ImportPlaced { picked: String, track: ve_model::TrackId, at: Time },
    NewProject(String),
    SaveAs(MediaRef),
    Open(MediaRef),
    /// The transport exactly as the client set it (play, stop, seek), so
    /// both sides share one anchor and the playhead never jumps.
    Transport(Transport, u64),
    Looping(bool),
    AttachProxy(ve_model::AssetId, String),
    Tracked(Arc<crate::Tracking>),
    Analyzed(Arc<crate::Analysis>),
    Relink(ve_model::AssetId, String),
    PreviewTrack(ve_model::TrackId, Option<(f32, f32)>),
    SetSource(ve_model::AssetId),
    Recover(crate::Recoverable),
    Discard(crate::Recoverable),
    /// Autosave now, and say when done.
    Autosave(mpsc::Sender<()>),
    /// The app is ending: keep unsaved work, let go, and say when done.
    Quit(mpsc::Sender<()>),
    /// The monitors exactly as the client switched them.
    Viewer(crate::Viewer, Transport, Transport, u64),
}

pub struct EngineClient {
    platform: ve_ports::Platform,
    video: Arc<ve_media::VideoPool>,
    stills: Arc<ve_media::Stills>,
    tx: mpsc::Sender<Request>,
    shared: Arc<Mutex<Published>>,
    events: mpsc::Receiver<Event>,
    watch: Mutex<Watchdog>,
    recording: Mutex<Option<crate::record::Recording>>,
    jobs: crate::Jobs,
    tracking: Arc<Mutex<Tracks>>,
    /// Clips being analyzed for their Stabilizers, one at a time: whoever
    /// holds the lock beside them.
    analyses: Arc<Mutex<Vec<Arc<crate::Analysis>>>>,
    analyzing: Arc<Mutex<()>>,
    /// Unsaved work from earlier sessions, until recovered or discarded.
    recoverable: Mutex<Vec<crate::Recoverable>>,
}

/// The mask being tracked, and how the last one ended.
#[derive(Default)]
struct Tracks {
    now: Option<Arc<crate::Tracking>>,
    ended: Option<TrackResult>,
}

/// A mask's tracking, over: whose, how, and the last moment (sequence time)
/// it was followed to.
pub type TrackResult = (crate::TrackRequest, crate::TrackEnd, Option<Time>);

/// How long leaving or ending the app may wait for the engine and the
/// running export. iPadOS allows about five seconds.
const LEAVE: std::time::Duration = std::time::Duration::from_secs(3);

/// A voice-over in progress, as the UI shows it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RecordingStatus {
    pub track: ve_model::TrackId,
    pub start: Time,
    pub elapsed: Time,
    /// Loudest input since the last look (linear).
    pub peak: f32,
}

/// Watches the playback clock while playing. The playhead follows the sound
/// the device has played, and waits when that stops (so picture never runs
/// ahead of sound) — but if the mixer starves or the device is interrupted
/// (iOS does this), the wait would be forever: playback looks frozen.
#[derive(Default)]
struct Watchdog {
    /// The audio frame count last seen, and since when it has not moved.
    still: Option<(u64, std::time::Instant)>,
    /// When it last restarted playback.
    healed: Option<std::time::Instant>,
}

/// How long a playing clock may stand still before playback is restarted
/// at the playhead, and how often that may happen.
const STALL: std::time::Duration = std::time::Duration::from_millis(400);
const HEAL_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

fn publish(e: &Engine, busy: Option<String>) -> Published {
    Published {
        snapshot: e.snapshot(),
        undo_label: e.undo_label().map(String::from),
        redo_label: e.redo_label().map(String::from),
        dirty: e.is_dirty(),
        file: e.file().cloned(),
        transport: e.transport().clone(),
        audio_clock: e.audio_clock(),
        plugins: e.plugins().clone(),
        luts: e.luts().clone(),
        capabilities: e.capabilities(),
        busy,
        meters: e.meters(),
        viewer: e.viewer(),
        parked: e.parked().clone(),
        source: e.source().cloned(),
        transport_rev: 0,
    }
}

impl Engine {
    /// Run the engine on its own thread. `waker` is called whenever there is
    /// something new to show.
    pub fn spawn(mut self, waker: Waker) -> EngineClient {
        let (tx, rx) = mpsc::channel::<Request>();
        let (etx, events) = mpsc::channel::<Event>();
        let shared = Arc::new(Mutex::new(publish(&self, None)));
        let recoverable = Mutex::new(if self.recovery { self.recoverable() } else { Vec::new() });
        let video = self.video().clone();
        let platform = self.platform().clone();
        video.set_waker(waker.clone());
        let stills = self.stills().clone();
        stills.set_waker(waker.clone());
        let out = shared.clone();
        // Jobs wake the UI when they change, and hold while the editor plays:
        // told here, by the transport, not by whoever draws it.
        let jobs = crate::Jobs::default();
        jobs.set_waker(waker.clone());
        let hold = jobs.clone();
        let tracking = Arc::new(Mutex::new(Tracks::default()));
        let tracks = tracking.clone();
        let analyses = Arc::new(Mutex::new(Vec::<Arc<crate::Analysis>>::new()));
        let analyzed = analyses.clone();
        std::thread::Builder::new()
            .name("ve-engine".into())
            .spawn(move || {
                // The client's transport changes the engine has adopted.
                let mut adopted = 0u64;
                let flush = |e: &mut Engine, busy: Option<String>, adopted: u64| {
                    let mut next = publish(e, busy);
                    let mut shared = out.lock().unwrap();
                    next.transport_rev = shared.transport_rev;
                    if shared.transport_rev > adopted {
                        // The client has moved on since: keep its transport.
                        next.transport = shared.transport.clone();
                        next.parked = shared.parked.clone();
                        next.viewer = shared.viewer;
                    }
                    *shared = next;
                    let playing = matches!(shared.transport.state(), State::Playing { .. });
                    drop(shared);
                    hold.set_playing(playing);
                    for ev in e.drain_events() {
                        let _ = etx.send(ev);
                    }
                    waker();
                };
                // Open the audio device now, not on the first Play: opening
                // takes a moment, and the clock should not change basis mid-play.
                self.prepare_audio();
                flush(&mut self, None, adopted);
                // Ends when the client is dropped. With nothing to autosave
                // it sleeps until asked (race to idle — no timer).
                let mut last_autosave = std::time::Instant::now();
                // A project so large that saving it is work waits longer.
                let mut quiet = AUTOSAVE_QUIET;
                loop {
                    let req = if self.recovery && self.needs_autosave() {
                        match rx.recv_timeout(quiet.min(AUTOSAVE_EVERY.saturating_sub(last_autosave.elapsed()))) {
                            Ok(r) => Some(r),
                            Err(mpsc::RecvTimeoutError::Timeout) => None,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        match rx.recv() {
                            Ok(r) => Some(r),
                            Err(_) => break,
                        }
                    };
                    if req.is_none() || last_autosave.elapsed() >= AUTOSAVE_EVERY {
                        last_autosave = std::time::Instant::now();
                        self.keep_unsaved();
                        quiet = AUTOSAVE_QUIET.max(last_autosave.elapsed() * 50);
                    }
                    let Some(req) = req else {
                        for ev in self.drain_events() {
                            let _ = etx.send(ev);
                        }
                        continue;
                    };
                    match req {
                        Request::Execute(c) => {
                            if let Err(err) = self.execute(c) {
                                let _ = etx.send(Event::Error(err.to_string()));
                            }
                        }
                        Request::ExecuteMerging(c, key) => {
                            if let Err(err) = self.execute_merging(c, key) {
                                let _ = etx.send(Event::Error(err.to_string()));
                            }
                        }
                        Request::Undo => {
                            self.undo();
                        }
                        Request::Redo => {
                            self.redo();
                        }
                        Request::Import(paths) => {
                            for p in paths {
                                let name = std::path::Path::new(&p).file_name().map(|n| n.to_string_lossy().into_owned());
                                flush(&mut self, Some(format!("Importing {}", name.unwrap_or_else(|| p.clone()))), adopted);
                                if let Err(err) = self.import_any(&p) {
                                    let _ = etx.send(Event::Error(format!("{p}: {err}")));
                                }
                            }
                        }
                        Request::ClipLut(clip, name) => {
                            if let Err(err) = self.set_clip_lut(clip, name.as_deref()) {
                                let _ = etx.send(Event::Error(err.to_string()));
                            }
                        }
                        Request::ExportCaptions(track, to, format) => {
                            if let Err(err) = self.export_captions(track, &to, format) {
                                let _ = etx.send(Event::Error(format!("Could not export the captions: {err}")));
                            }
                        }
                        Request::ExportTimeline(to, format) => {
                            if let Err(err) = self.export_timeline(&to, format) {
                                let _ = etx.send(Event::Error(format!("Could not export the timeline: {err}")));
                            }
                        }
                        Request::ImportPlaced { picked, track, at } => {
                            flush(&mut self, Some("Adding the voice-over".into()), adopted);
                            if let Err(err) = self.import_placed(&picked, track, at) {
                                let _ = etx.send(Event::Error(format!("{picked}: {err}")));
                            }
                        }
                        Request::NewProject(n) => self.new_project(&n),
                        Request::SaveAs(r) => {
                            if let Err(err) = self.save_as(r) {
                                let _ = etx.send(Event::Error(format!("Save failed: {err}")));
                            }
                        }
                        Request::Open(r) => {
                            if let Err(err) = self.open(r) {
                                let _ = etx.send(Event::Error(format!("Open failed: {err}")));
                            }
                        }
                        Request::Recover(r) => {
                            let name = r.name.clone();
                            if let Err(err) = self.recover(r) {
                                let _ = etx.send(Event::Error(format!("Could not restore {name}: {err}")));
                            }
                        }
                        Request::Discard(r) => {
                            if let Err(err) = self.discard(r) {
                                let _ = etx.send(Event::Error(err.to_string()));
                            }
                        }
                        Request::Autosave(done) => {
                            self.keep_unsaved();
                            last_autosave = std::time::Instant::now();
                            let _ = done.send(());
                        }
                        Request::Quit(done) => {
                            self.keep_unsaved();
                            self.end_session();
                            let _ = done.send(());
                            break;
                        }
                        Request::Transport(t, rev) => {
                            adopted = adopted.max(rev);
                            self.adopt_transport(t)
                        }
                        Request::Looping(on) => self.set_looping(on),
                        Request::PreviewTrack(track, mix) => self.preview_track(track, mix),
                        Request::SetSource(asset) => {
                            if let Err(err) = self.set_source(asset) {
                                let _ = etx.send(Event::Error(err.to_string()));
                            }
                        }
                        Request::Viewer(v, active, parked, rev) => {
                            adopted = adopted.max(rev);
                            self.adopt_viewer(v, active, parked)
                        }
                        Request::AttachProxy(asset, path) => {
                            if let Err(err) = self.attach_proxy(asset, &path) {
                                let _ = etx.send(Event::Error(format!("{path}: {err}")));
                            }
                        }
                        Request::Analyzed(a) => {
                            let r = a.edit(&self.snapshot()).and_then(|edit| edit.map_or(Ok(()), |e| self.execute(e).map_err(|e| e.to_string())));
                            if let Err(why) = r {
                                let _ = etx.send(Event::Error(why));
                            }
                            analyzed.lock().unwrap().retain(|x| !Arc::ptr_eq(x, &a));
                        }
                        Request::Tracked(t) => {
                            let (mut end, last) = t.end();
                            match t.edit(&self.snapshot()) {
                                Ok(Some(edit)) => {
                                    if let Err(err) = self.execute(edit) {
                                        end = crate::TrackEnd::Failed(err.to_string());
                                    }
                                }
                                Ok(None) => {}
                                Err(why) => end = crate::TrackEnd::Failed(why),
                            }
                            flush(&mut self, None, adopted);
                            let mut g = tracks.lock().unwrap();
                            g.now = None;
                            g.ended = Some((t.request.clone(), end, last));
                        }
                        Request::Relink(asset, path) => {
                            if let Err(err) = self.relink(asset, &path) {
                                let _ = etx.send(Event::Error(format!("{path}: {err}")));
                            }
                        }
                    }
                    flush(&mut self, None, adopted);
                }
            })
            .expect("engine thread");
        EngineClient { platform, video, stills, tx, shared, events, watch: Mutex::new(Watchdog::default()), recording: Mutex::new(None), jobs, tracking, analyses, analyzing: Default::default(), recoverable }
    }
}

impl EngineClient {
    /// The latest published state (cheap: a handful of `Arc`s).
    pub fn published(&self) -> Published {
        self.shared.lock().unwrap().clone()
    }

    pub fn snapshot(&self) -> Snapshot {
        self.shared.lock().unwrap().snapshot.clone()
    }

    pub fn plugins(&self) -> Arc<PluginRegistry> {
        self.shared.lock().unwrap().plugins.clone()
    }

    pub fn capabilities(&self) -> Capabilities {
        self.shared.lock().unwrap().capabilities.clone()
    }

    fn send(&self, r: Request) {
        let _ = self.tx.send(r);
    }

    pub fn execute(&self, c: Command) {
        self.send(Request::Execute(c));
    }

    /// `c` as part of the gesture `key` (a slider drag): one undo step for
    /// the whole gesture. Use a new key for each gesture.
    pub fn execute_merging(&self, c: Command, key: u64) {
        self.send(Request::ExecuteMerging(c, key));
    }

    pub fn undo(&self) {
        self.send(Request::Undo);
    }

    pub fn redo(&self) {
        self.send(Request::Redo);
    }

    /// Start recording a voice-over onto `track` from `at`: the microphone
    /// opens and the sequence plays from there, so it can be spoken to.
    pub fn start_recording(&self, track: ve_model::TrackId, at: Time) -> Result<(), String> {
        let mut slot = self.recording.lock().unwrap();
        if slot.is_some() {
            return Ok(());
        }
        *slot = Some(crate::record::Recording::start(&self.platform, track, at)?);
        drop(slot);
        self.seek(at);
        self.play(1.0);
        Ok(())
    }

    /// Stop recording: playback stops, the take is finished, imported and
    /// laid on its track where it began (one undo step).
    pub fn stop_recording(&self) -> Result<(), String> {
        let Some(rec) = self.recording.lock().unwrap().take() else { return Ok(()) };
        self.stop();
        let (track, at) = (rec.track, rec.start);
        if let Some(path) = rec.finish()? {
            self.send(Request::ImportPlaced { picked: path.to_string_lossy().into_owned(), track, at });
        }
        Ok(())
    }

    pub fn is_recording(&self) -> bool {
        self.recording.lock().unwrap().is_some()
    }

    /// The track a voice-over is being recorded onto.
    pub fn recording_track(&self) -> Option<ve_model::TrackId> {
        self.recording.lock().unwrap().as_ref().map(|r| r.track)
    }

    /// The take in progress. Reading it resets its peak meter.
    pub fn recording(&self) -> Option<RecordingStatus> {
        self.recording.lock().unwrap().as_ref().map(|r| RecordingStatus { track: r.track, start: r.start, elapsed: r.elapsed(), peak: r.take_peak() })
    }

    /// Import files: media into the bin, caption files onto caption tracks
    /// of the active sequence.
    pub fn import(&self, paths: Vec<String>) {
        self.send(Request::Import(paths));
    }

    /// Give `clip` the look called `name`, or take off the one it has.
    pub fn set_clip_lut(&self, clip: ve_model::ClipId, name: Option<String>) {
        self.send(Request::ClipLut(clip, name));
    }

    /// Write `track`'s captions to `to`.
    pub fn export_captions(&self, track: ve_model::TrackId, to: MediaRef, format: crate::CaptionFormat) {
        self.send(Request::ExportCaptions(track, to, format));
    }

    /// Write the active sequence to `to` for another editor. An
    /// [`Event::Report`] says what did not carry over.
    pub fn export_timeline(&self, to: MediaRef, format: crate::TimelineFormat) {
        self.send(Request::ExportTimeline(to, format));
    }

    pub fn new_project(&self, name: &str) {
        self.send(Request::NewProject(name.into()));
    }

    /// Attach the file at `path` as `asset`'s proxy (probed on the engine
    /// thread).
    pub fn attach_proxy(&self, asset: ve_model::AssetId, path: String) {
        self.send(Request::AttachProxy(asset, path));
    }

    /// Hear `track` at this fader (dB) and pan while it is dragged, without
    /// an edit (no restart, no undo step); `None` ends the preview. Commit
    /// the final values with `SetTrackState`.
    pub fn preview_track(&self, track: ve_model::TrackId, mix: Option<(f32, f32)>) {
        self.send(Request::PreviewTrack(track, mix));
    }

    /// Relink `asset` to the file at `path`.
    pub fn relink(&self, asset: ve_model::AssetId, path: String) {
        self.send(Request::Relink(asset, path));
    }

    pub fn save_as(&self, to: MediaRef) {
        self.send(Request::SaveAs(to));
    }

    pub fn open(&self, from: MediaRef) {
        self.send(Request::Open(from));
    }

    /// Unsaved work from earlier sessions: (name, belongs to a saved file,
    /// when it was autosaved), newest first. Its index names it below.
    pub fn recoverable(&self) -> Vec<(String, bool, Option<std::time::SystemTime>)> {
        self.recoverable.lock().unwrap().iter().map(|r| (r.name.clone(), r.file.is_some(), r.saved)).collect()
    }

    /// Open the `i`-th recoverable project, unsaved changes and all.
    pub fn recover(&self, i: usize) {
        let mut g = self.recoverable.lock().unwrap();
        if i < g.len() {
            self.send(Request::Recover(g.remove(i)));
        }
    }

    /// Delete the `i`-th recoverable project for good.
    pub fn discard_recoverable(&self, i: usize) {
        let mut g = self.recoverable.lock().unwrap();
        if i < g.len() {
            self.send(Request::Discard(g.remove(i)));
        }
    }

    /// Decide later: they are offered again at the next start.
    pub fn keep_recoverable(&self) {
        self.recoverable.lock().unwrap().clear();
    }

    /// Autosave now, on the engine's thread, if there is anything to.
    pub fn keep_unsaved(&self) {
        self.send(Request::Autosave(mpsc::channel().0));
    }

    /// The app is leaving the screen on a platform that suspends it: when
    /// this returns, unsaved work is on disk and the running export has
    /// stopped at a frame, with nothing of it on the GPU or in an encoder
    /// (unless the OS lets it run on).
    pub fn backgrounded(&self) {
        // Time to finish, should the wait below not be enough.
        let extra = self.platform.system.begin_background_task("Saving");
        let until = std::time::Instant::now() + LEAVE;
        // Playback stops with the app; it must not hold back an export.
        if self.jobs.active() && self.is_playing() {
            self.stop();
        }
        let (tx, saved) = mpsc::channel();
        self.send(Request::Autosave(tx));
        self.jobs.set_away(true);
        // A tracking ends here, with what it has.
        let tracking = self.tracking();
        if let Some(t) = &tracking {
            t.stop();
        }
        let analyses = self.analyses.lock().unwrap().clone();
        analyses.iter().for_each(|a| a.stop());
        let parked = self.jobs.wait_parked(until) && tracking.is_none_or(|t| t.wait_over(until)) && analyses.iter().all(|a| a.wait_over(until));
        let saved_now = saved.recv_timeout(until.saturating_duration_since(std::time::Instant::now())).is_ok();
        if let (Some(extra), false) = (extra, parked && saved_now) {
            let jobs = self.jobs.clone();
            std::thread::spawn(move || {
                let until = std::time::Instant::now() + 5 * LEAVE;
                if !saved_now {
                    let _ = saved.recv_timeout(5 * LEAVE);
                }
                jobs.wait_parked(until);
                drop(extra);
            });
        }
    }

    /// The app is on screen again: the export goes on where it stopped.
    pub fn foregrounded(&self) {
        self.jobs.set_away(false);
    }

    /// The app is ending: when this returns, unsaved work is on disk.
    pub fn shut_down(&self) {
        if let Some(t) = self.tracking() {
            t.stop();
        }
        self.analyses.lock().unwrap().iter().for_each(|a| a.stop());
        let (tx, done) = mpsc::channel();
        self.send(Request::Quit(tx));
        let _ = done.recv_timeout(LEAVE);
    }

    fn clocks(&self, p: &Published) -> Clocks {
        Clocks { audio: p.audio_clock.as_ref().map(|c| c.read()), monotonic: ve_ports::clock_now() }
    }

    /// Transport changes apply to the local copy at once, so the playhead
    /// responds this frame; the engine then adopts exactly that state.
    fn transport(&self, f: impl FnOnce(&mut Transport, Clocks)) {
        let t = {
            let mut p = self.shared.lock().unwrap();
            let now = self.clocks(&p);
            f(&mut p.transport, now);
            p.transport_rev += 1;
            (p.transport.clone(), p.transport_rev)
        };
        self.jobs.set_playing(matches!(t.0.state(), State::Playing { .. }));
        self.send(Request::Transport(t.0, t.1));
    }

    pub fn play(&self, rate: f64) {
        self.transport(|t, now| t.play(rate, now));
    }

    pub fn stop(&self) {
        self.transport(|t, now| t.stop(now));
    }

    pub fn seek(&self, t: Time) {
        self.transport(|tr, now| tr.seek(t, now));
    }

    pub fn set_looping(&self, on: bool) {
        self.transport(|t, _| t.looping = on);
        self.send(Request::Looping(on));
    }

    /// Which monitor the transport plays.
    pub fn viewer(&self) -> crate::Viewer {
        self.shared.lock().unwrap().viewer
    }

    pub fn source(&self) -> Option<crate::SourceView> {
        self.shared.lock().unwrap().source.clone()
    }

    /// Open `asset` in the Source monitor (it becomes the active monitor).
    pub fn set_source(&self, asset: ve_model::AssetId) {
        self.send(Request::SetSource(asset));
    }

    /// Make `v` the monitor the transport plays: the other stops where it
    /// is and waits. Switched here at once, so playheads never jump.
    pub fn set_viewer(&self, v: crate::Viewer) {
        let msg = {
            let mut p = self.shared.lock().unwrap();
            if p.viewer == v || (v == crate::Viewer::Source && p.source.is_none()) {
                return;
            }
            let now = self.clocks(&p);
            p.transport.stop(now);
            let p = &mut *p;
            std::mem::swap(&mut p.transport, &mut p.parked);
            p.viewer = v;
            p.transport_rev += 1;
            Request::Viewer(v, p.transport.clone(), p.parked.clone(), p.transport_rev)
        };
        self.jobs.set_playing(false);
        self.send(msg);
    }

    /// `v`'s playhead, whether or not it is the active monitor.
    pub fn playhead_of(&self, v: crate::Viewer) -> Time {
        let p = self.shared.lock().unwrap();
        let now = self.clocks(&p);
        if p.viewer == v { p.transport.position_at(now) } else { p.parked.position_at(now) }
    }

    pub fn is_playing(&self) -> bool {
        matches!(self.shared.lock().unwrap().transport.state(), State::Playing { .. })
    }

    pub fn playhead(&self) -> Time {
        let (t, stalled) = {
            let p = self.shared.lock().unwrap();
            let now = self.clocks(&p);
            let at_speed = matches!(p.transport.state(), State::Playing { rate } if (rate - 1.0).abs() < 1e-9);
            let t = p.transport.position_at(now);
            // At the end there is nothing more to hear: standing still is right.
            let watching = at_speed && t < p.transport.end;
            (t, watching.then_some(now.audio).flatten().map(|(frames, _)| frames))
        };
        self.watch_clock(stalled);
        t
    }

    /// While playing at speed with `frames` on the clock: restart playback at
    /// the playhead when the clock has stood still too long.
    fn watch_clock(&self, frames: Option<u64>) {
        let mut w = self.watch.lock().unwrap();
        let Some(frames) = frames else {
            w.still = None;
            return;
        };
        let now = std::time::Instant::now();
        match w.still {
            Some((f, since)) if f == frames => {
                let due = w.healed.is_none_or(|h| now - h >= HEAL_EVERY);
                if now - since >= STALL && due {
                    w.healed = Some(now);
                    w.still = None;
                    drop(w);
                    eprintln!("playback clock stalled for {} ms: restarting at the playhead", (now - since).as_millis());
                    // Re-anchors the clock and restarts the mixer from here.
                    self.play(1.0);
                }
            }
            _ => w.still = Some((frames, now)),
        }
    }

    /// What the active sequence shows at the playhead.
    pub fn frame_plan(&self, quality: Quality) -> Option<FramePlan> {
        let snap = self.snapshot();
        let t = self.playhead();
        snap.active().map(|s| ve_render::evaluate(s, t, quality))
    }

    /// The Program monitor's frame at its playhead, resolved for the
    /// compositor with whatever the decoders have ready. Never blocks.
    pub fn frame(&self, quality: Quality) -> Option<crate::Frame> {
        self.frame_of(crate::Viewer::Program, quality)
    }

    /// Monitor `v`'s frame at its playhead. Never blocks.
    pub fn frame_of(&self, v: crate::Viewer, quality: Quality) -> Option<crate::Frame> {
        let p = self.published();
        let now = self.clocks(&p);
        let transport = if p.viewer == v { &p.transport } else { &p.parked };
        let t = transport.position_at(now);
        // The Source monitor's asset plays as a sequence of its own.
        let project = match v {
            crate::Viewer::Program => p.snapshot.clone(),
            crate::Viewer::Source => p.source.as_ref()?.project(&p.snapshot),
        };
        let plan = project.active().map(|s| ve_render::evaluate(s, t, quality))?;
        // Playing forwards: have the next cut's pictures ready in time.
        if let State::Playing { rate } = transport.state() {
            if rate > 0.0 {
                crate::frame::prefetch(&project, t, Time::from_seconds_f64(2.0 * rate), quality.use_proxies, &self.video);
            }
        }
        Some(crate::frame::resolve(&project, plan, &p.plugins, &self.video, None))
    }

    pub fn video(&self) -> &Arc<ve_media::VideoPool> {
        &self.video
    }

    pub fn stills(&self) -> &Arc<ve_media::Stills> {
        &self.stills
    }

    /// Export the active sequence as it is now to `out`, on its own thread,
    /// rendering on `gpu`, importing hardware-decoded frames with `importer`
    /// when there is one.
    pub fn export(
        &self,
        gpu: (wgpu::Device, wgpu::Queue),
        preset: crate::ExportPreset,
        out: MediaRef,
        importer: Option<Arc<dyn ve_render::TextureImporter>>,
    ) -> Arc<crate::ExportState> {
        let p = self.published();
        crate::export::start(p.snapshot, self.platform.clone(), p.plugins, gpu, preset, out, importer)
    }

    /// The job queue (exports, proxies).
    pub fn jobs(&self) -> &crate::Jobs {
        &self.jobs
    }

    /// Let queued jobs run: the GPU they render on, and how hardware
    /// frames are imported. Jobs queued earlier start now.
    pub fn enable_jobs(&self, gpu: (wgpu::Device, wgpu::Queue), importer: Option<Arc<dyn ve_render::TextureImporter>>) {
        let tx = Mutex::new(self.tx.clone());
        let attach = move |asset, path| {
            let _ = tx.lock().unwrap().send(Request::AttachProxy(asset, path));
        };
        self.jobs.set_context(crate::JobContext { platform: self.platform.clone(), gpu, importer, attach: Arc::new(attach) });
    }

    /// Queue an export of the active sequence as it is now, its captions in
    /// the picture as the monitor shows them.
    pub fn queue_export(&self, preset: crate::ExportPreset, out: MediaRef) -> crate::JobId {
        self.queue_export_with(preset, Default::default(), out, crate::ExportCaptions::Burn)
    }

    /// [`Self::queue_export`], with a choice of its colour, and of what
    /// becomes of the captions.
    pub fn queue_export_with(&self, preset: crate::ExportPreset, color: crate::ExportColor, out: MediaRef, captions: crate::ExportCaptions) -> crate::JobId {
        let p = self.published();
        let name = self.platform.storage.display_name(&out);
        let seq = p.snapshot.active().map(|s| s.name.clone()).unwrap_or_default();
        let mut detail = format!("{seq} · {}", preset.label());
        if color != Default::default() {
            detail.push_str(&format!(" · {}", color.label()));
        }
        self.jobs.add(name, detail, crate::JobKind::Export { project: p.snapshot, plugins: p.plugins, preset, color, out, captions })
    }

    /// Queue a proxy of each of `assets` (those with a picture), `height` tall.
    pub fn queue_proxies(&self, assets: Vec<ve_model::AssetId>, height: u32) -> Vec<crate::JobId> {
        let p = self.published();
        let (snap, plugins) = (p.snapshot, p.plugins);
        assets
            .into_iter()
            .filter_map(|id| {
                let a = snap.assets.get(&id)?;
                a.info.as_ref()?.video.as_ref()?;
                Some(self.jobs.add(a.name.clone(), format!("{height}p proxy"), crate::JobKind::Proxy { project: snap.clone(), plugins: plugins.clone(), asset: id, height }))
            })
            .collect()
    }

    /// Have a mask follow what it covers, in the background; what it finds
    /// becomes one edit when it is over. One at a time. `Err`: it cannot, and
    /// why.
    pub fn track_mask(&self, request: crate::TrackRequest) -> Result<(), String> {
        let mut g = self.tracking.lock().unwrap();
        if g.now.is_some() {
            return Err("Another mask is being tracked.".into());
        }
        let p = self.published();
        let tx = self.tx.clone();
        let done = move |t| {
            let _ = tx.send(Request::Tracked(t));
        };
        g.ended = None;
        g.now = Some(crate::Tracking::start(p.snapshot, p.plugins, self.platform.clone(), self.jobs.context(), request, done)?);
        Ok(())
    }

    /// Measure how `clip`'s camera moved, for its Stabilizer `effect`, in
    /// the background (after those asked for before it). `Err`: it cannot be,
    /// and why.
    pub fn analyze(&self, clip: ve_model::ClipId, effect: ve_model::EffectId) -> Result<(), String> {
        let mut g = self.analyses.lock().unwrap();
        if g.iter().any(|a| a.effect == effect) {
            return Ok(());
        }
        let p = self.published();
        let tx = self.tx.clone();
        let done = move |a| {
            let _ = tx.send(Request::Analyzed(a));
        };
        g.push(crate::Analysis::start(p.snapshot, p.plugins, self.platform.clone(), self.jobs.context(), self.analyzing.clone(), clip, effect, done)?);
        Ok(())
    }

    /// The clips being analyzed, and those waiting for it.
    pub fn analyses(&self) -> Vec<Arc<crate::Analysis>> {
        self.analyses.lock().unwrap().clone()
    }

    /// The mask being tracked.
    pub fn tracking(&self) -> Option<Arc<crate::Tracking>> {
        self.tracking.lock().unwrap().now.clone()
    }

    /// How the last tracking ended, once.
    pub fn tracked(&self) -> Option<TrackResult> {
        self.tracking.lock().unwrap().ended.take()
    }

    pub fn drain_events(&self) -> Vec<Event> {
        self.events.try_iter().collect()
    }
}

impl Drop for EngineClient {
    fn drop(&mut self) {
        self.shut_down();
    }
}
