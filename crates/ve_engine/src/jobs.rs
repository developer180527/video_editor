//! The job system: long work the editor does in the background — exports
//! and proxies — in one queue, shown in the Jobs panel.
//!
//! - **One at a time, at full speed.** Jobs run in the order queued. (Two
//!   exports side by side share the decoders and encoders an export is
//!   limited by — `ve bench --jobs` measures it — and finish both later.)
//! - **Race to idle.** The runner thread starts when a job can run and ends
//!   when none can; nothing waits on a timer. A paused job sleeps between
//!   frames until resumed or cancelled.
//! - **Pausing yields.** A job paused part-way gives up its turn: the next
//!   one runs. Resumed, it waits for its turn again and carries on from
//!   where it stopped.
//! - **Playback first.** While the editor plays, the running job is held
//!   (between frames), so a background export never makes playback stutter;
//!   it carries on when playback stops. The engine says when it plays.
//! - **In the background** (iPadOS), where the OS allows no GPU work, the
//!   running export parks at a frame and goes on when the app is back —
//!   unless the OS lets it run on ([`ve_ports::LongTask`], asked for while
//!   there is work).
//! - Each job renders the project — and the plugins — as they were when it
//!   was queued, as an export queue does: later edits change later exports.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ve_model::{AssetId, MediaRef, Snapshot};
use ve_plugin_host::Registry;
use ve_ports::{LongTask, Platform};

use crate::export::{ExportCaptions, ExportColor, ExportPreset, ExportState};

pub type JobId = u64;

#[derive(Clone, Debug, PartialEq)]
pub enum JobState {
    /// Waiting for its turn (a resumed job too, part-way through).
    Queued,
    Running,
    /// Paused by the user (a queued job can be paused too: it is skipped).
    Paused,
    /// Waiting while the editor plays back.
    Held,
    Done,
    Failed(String),
    Cancelled,
}

impl JobState {
    pub fn finished(&self) -> bool {
        matches!(self, JobState::Done | JobState::Failed(_) | JobState::Cancelled)
    }

    pub fn label(&self) -> &str {
        match self {
            JobState::Queued => "Queued",
            JobState::Running => "Running",
            JobState::Paused => "Paused",
            JobState::Held => "Waiting for playback to stop",
            JobState::Done => "Done",
            JobState::Failed(_) => "Failed",
            JobState::Cancelled => "Cancelled",
        }
    }
}

/// What a job does, with what it was queued with.
#[derive(Clone)]
pub enum JobKind {
    /// The active sequence of `project` (as queued) to `out`.
    Export { project: Snapshot, plugins: Arc<Registry>, preset: ExportPreset, color: ExportColor, out: MediaRef, captions: ExportCaptions },
    /// A proxy of `asset`, `height` pixels tall.
    Proxy { project: Snapshot, plugins: Arc<Registry>, asset: AssetId, height: u32 },
}

/// Writes the files that go with an export; returns their names.
type WriteFiles = Box<dyn FnOnce() -> Result<Vec<String>, String> + Send>;

/// One job, as the Jobs panel shows it.
#[derive(Clone, Debug)]
pub struct JobInfo {
    pub id: JobId,
    /// "Export", "Proxy".
    pub kind: &'static str,
    /// What it makes: the file's name, or the clip's.
    pub title: String,
    pub detail: String,
    pub state: JobState,
    /// 0–1 while running or paused part-way; 1 when done.
    pub progress: f32,
    pub queued_at: Instant,
    /// How long it has run (paused stretches not counted).
    pub ran: Option<Duration>,
}

struct Entry {
    info: JobInfo,
    job: JobKind,
    paused: bool,
    /// Since when it has been running, this stretch.
    since: Option<Instant>,
    /// Run time before this stretch (it was paused part-way).
    ran: Duration,
    /// Its export, once started; kept while paused part-way.
    export: Option<Arc<ExportState>>,
}

impl Entry {
    fn ran(&self) -> Option<Duration> {
        let now = self.since.map(|t| t.elapsed());
        (now.is_some() || self.ran > Duration::ZERO).then(|| self.ran + now.unwrap_or_default())
    }

    /// Stop the clock (paused, or over).
    fn stop_clock(&mut self) {
        if let Some(t) = self.since.take() {
            self.ran += t.elapsed();
        }
        self.info.ran = self.ran();
    }
}

/// What the runner needs that the queue does not hold per job.
#[derive(Clone)]
pub struct JobContext {
    pub platform: Platform,
    pub gpu: (wgpu::Device, wgpu::Queue),
    pub importer: Option<Arc<dyn ve_render::TextureImporter>>,
    /// A finished proxy, to attach to its asset: (asset, file path).
    pub attach: Arc<dyn Fn(AssetId, String) + Send + Sync>,
}

#[derive(Default)]
struct Inner {
    entries: Vec<Entry>,
    next: JobId,
    /// A runner thread is alive.
    running: bool,
    /// The job the runner is on (waiting for it to end or be paused).
    current: Option<JobId>,
    ctx: Option<JobContext>,
    /// Bumped on every change, so a UI can tell when to look again.
    version: u64,
}

/// The queue. Cheap to clone; shared by the client and the panel.
#[derive(Clone, Default)]
pub struct Jobs {
    inner: Arc<(Mutex<Inner>, Condvar)>,
    playing: Arc<AtomicBool>,
    away: Arc<Away>,
    waker: Arc<Mutex<Option<crate::Waker>>>,
}

/// The app in the background, and the OS's leave to work there.
#[derive(Default)]
struct Away {
    /// The app is off screen.
    on: AtomicBool,
    /// The OS lets the work run on regardless.
    allowed: AtomicBool,
    task: Mutex<Option<Box<dyn LongTask>>>,
    /// The first job the task covers: its progress counts from there.
    first: std::sync::atomic::AtomicU64,
}

impl Away {
    fn suspends(&self) -> bool {
        self.on.load(Ordering::SeqCst) && !self.allowed.load(Ordering::SeqCst)
    }
}

/// How long the running export may take to leave the GPU when the OS takes
/// back its leave to use it in the background.
const LEAVE_GPU: Duration = Duration::from_secs(3);

impl Jobs {
    /// The app left the screen (or is back) on a platform that suspends it.
    pub fn set_away(&self, on: bool) {
        self.away.on.store(on, Ordering::SeqCst);
        self.apply_away();
        // Back in front with work to do: ask again, if the leave ran out.
        let ctx = {
            let g = self.inner.0.lock().unwrap();
            if g.running && !on { g.ctx.clone() } else { None }
        };
        if let Some(ctx) = ctx {
            self.ask_to_run_on(&ctx);
        }
    }

    /// Suspend the exports under way, or let them go on.
    fn apply_away(&self) {
        let g = self.inner.0.lock().unwrap();
        // (Under the lock: an export starting now sees the same.)
        let on = self.away.suspends();
        for x in g.entries.iter().filter_map(|e| e.export.as_ref()) {
            x.set_suspended(on);
        }
    }

    /// Wait until no suspended export is on the GPU any more. False if one
    /// still was by `until`.
    pub fn wait_parked(&self, until: Instant) -> bool {
        let running: Vec<_> = self.inner.0.lock().unwrap().entries.iter().filter_map(|e| e.export.clone()).collect();
        running.iter().all(|x| x.wait_parked(until))
    }

    /// Whether leaving the app now would stop the running job until it is
    /// back, on a platform that suspends apps.
    pub fn stops_in_background(&self) -> bool {
        !self.away.allowed.load(Ordering::SeqCst)
    }

    /// Ask the OS to let the queue run on in the background. The answer
    /// comes later, on any thread.
    fn ask_to_run_on(&self, ctx: &JobContext) {
        let mut task = self.away.task.lock().unwrap();
        if task.is_some() || self.away.on.load(Ordering::SeqCst) {
            return;
        }
        let me = self.clone();
        let next = self.list().into_iter().find(|j| !j.state.finished());
        self.away.first.store(next.as_ref().map_or(0, |j| j.id), Ordering::Relaxed);
        let detail = next.map(|j| j.title).unwrap_or_default();
        *task = ctx.platform.system.begin_long_task(
            "Exporting",
            &detail,
            Arc::new(move |allowed| {
                me.away.allowed.store(allowed, Ordering::SeqCst);
                me.apply_away();
                if !allowed {
                    me.wait_parked(Instant::now() + LEAVE_GPU);
                    // (Not here, inside its own callback.)
                    let me = me.clone();
                    std::thread::spawn(move || me.away.task.lock().unwrap().take());
                }
                me.changed(&mut me.inner.0.lock().unwrap());
            }),
        );
    }

    /// Tell the OS how far the queue is.
    fn report_progress(&self) {
        // Never waits: a frame's progress is not worth it.
        let Ok(task) = self.away.task.try_lock() else { return };
        let Some(task) = task.as_ref() else { return };
        let Ok(g) = self.inner.0.try_lock() else { return };
        let (mut done, mut all) = (0.0, 0.0f32);
        let first = self.away.first.load(Ordering::Relaxed);
        for e in g.entries.iter().filter(|e| e.info.id >= first && matches!(e.info.state, JobState::Queued | JobState::Running | JobState::Held | JobState::Done)) {
            all += 1.0;
            done += if e.info.state == JobState::Done { 1.0 } else { e.export.as_ref().map_or(0.0, |x| x.progress()) };
        }
        task.progress(done / all.max(1.0));
    }

    /// Called on every change (a job added, started, paused, finished…),
    /// so a UI that sleeps when idle wakes to show it.
    pub fn set_waker(&self, w: crate::Waker) {
        *self.waker.lock().unwrap() = Some(w);
    }

    /// Give the runner what it needs (the GPU, …). Jobs queued before this
    /// wait for it.
    pub fn set_context(&self, ctx: JobContext) {
        let mut g = self.inner.0.lock().unwrap();
        g.ctx = Some(ctx);
        self.kick(g);
    }

    pub(crate) fn context(&self) -> Option<JobContext> {
        self.inner.0.lock().unwrap().ctx.clone()
    }

    pub fn has_context(&self) -> bool {
        self.inner.0.lock().unwrap().ctx.is_some()
    }

    /// Queue a job; it starts when the ones before it are done.
    pub fn add(&self, title: String, detail: String, job: JobKind) -> JobId {
        let mut g = self.inner.0.lock().unwrap();
        g.next += 1;
        let id = g.next;
        let kind = match job {
            JobKind::Export { .. } => "Export",
            JobKind::Proxy { .. } => "Proxy",
        };
        g.entries.push(Entry {
            info: JobInfo { id, kind, title, detail, state: JobState::Queued, progress: 0.0, queued_at: Instant::now(), ran: None },
            job,
            paused: false,
            since: None,
            ran: Duration::ZERO,
            export: None,
        });
        self.kick(g);
        id
    }

    /// Every job, oldest first, with live progress.
    pub fn list(&self) -> Vec<JobInfo> {
        let g = self.inner.0.lock().unwrap();
        g.entries
            .iter()
            .map(|e| {
                let mut i = e.info.clone();
                if let (Some(x), false) = (&e.export, i.state.finished()) {
                    i.progress = x.progress();
                }
                if !i.state.finished() {
                    i.ran = e.ran();
                }
                i
            })
            .collect()
    }

    /// Changes whenever a job is added, starts, ends or changes state.
    pub fn version(&self) -> u64 {
        self.inner.0.lock().unwrap().version
    }

    /// Whether anything is queued, running, paused or held.
    pub fn active(&self) -> bool {
        self.inner.0.lock().unwrap().entries.iter().any(|e| !e.info.state.finished())
    }

    /// Whether a job is making progress now (worth redrawing its bar for).
    pub fn running(&self) -> bool {
        self.inner.0.lock().unwrap().entries.iter().any(|e| e.info.state == JobState::Running)
    }

    pub fn pause(&self, id: JobId, on: bool) {
        let mut g = self.inner.0.lock().unwrap();
        let held = self.playing.load(Ordering::Relaxed);
        let current = g.current == Some(id);
        let Some(e) = g.entries.iter_mut().find(|e| e.info.id == id && !e.info.state.finished()) else { return };
        if e.paused == on {
            return;
        }
        e.paused = on;
        if on {
            // Gated at once; the runner sees it paused and moves on.
            if let Some(x) = &e.export {
                x.set_paused(true);
            }
            e.stop_clock();
            e.info.state = JobState::Paused;
        } else if !current {
            // Resumed: back in line. The runner lifts the gate on its turn.
            e.info.state = JobState::Queued;
        } else {
            // Paused and resumed before the runner noticed: it never yielded.
            if let Some(x) = &e.export {
                x.set_paused(false);
            }
            e.since = Some(Instant::now());
            e.info.state = if held { JobState::Held } else { JobState::Running };
        }
        self.kick(g);
    }

    pub fn cancel(&self, id: JobId) {
        let mut g = self.inner.0.lock().unwrap();
        let Some(e) = g.entries.iter_mut().find(|e| e.info.id == id && !e.info.state.finished()) else { return };
        match &e.export {
            // Its thread stops between frames, removes the partial file and
            // records the outcome.
            Some(x) => x.cancel(),
            // Not started (or still being prepared): over now. The runner
            // checks before it starts the export.
            None => {
                e.stop_clock();
                e.info.state = JobState::Cancelled;
            }
        }
        self.changed(&mut g);
    }

    /// Queue a finished (failed, cancelled or done) job again.
    pub fn retry(&self, id: JobId) {
        let mut g = self.inner.0.lock().unwrap();
        let Some(e) = g.entries.iter_mut().find(|e| e.info.id == id && e.info.state.finished()) else { return };
        e.info.state = JobState::Queued;
        e.info.progress = 0.0;
        e.info.ran = None;
        e.paused = false;
        e.since = None;
        e.ran = Duration::ZERO;
        e.export = None;
        self.kick(g);
    }

    /// Drop a finished job from the list.
    pub fn remove(&self, id: JobId) {
        let mut g = self.inner.0.lock().unwrap();
        g.entries.retain(|e| e.info.id != id || !e.info.state.finished());
        self.changed(&mut g);
    }

    pub fn clear_finished(&self) {
        let mut g = self.inner.0.lock().unwrap();
        g.entries.retain(|e| !e.info.state.finished());
        self.changed(&mut g);
    }

    /// The editor started or stopped playing: hold the running job meanwhile.
    /// The engine client calls this whenever its transport changes.
    pub fn set_playing(&self, on: bool) {
        if self.playing.swap(on, Ordering::Relaxed) == on {
            return;
        }
        let mut g = self.inner.0.lock().unwrap();
        for e in g.entries.iter_mut().filter(|e| !e.info.state.finished()) {
            if let Some(x) = &e.export {
                x.set_held(on);
            }
            match (&e.info.state, on) {
                (JobState::Running, true) => e.info.state = JobState::Held,
                (JobState::Held, false) => e.info.state = JobState::Running,
                _ => {}
            }
        }
        self.changed(&mut g);
    }

    /// Wait (blocking, no timer) until no job can go on without the user:
    /// each is finished or paused. For tools and tests.
    pub fn wait_idle(&self) {
        let (m, cv) = &*self.inner;
        let g = m.lock().unwrap();
        let _g = cv.wait_while(g, |g| g.entries.iter().any(|e| !e.info.state.finished() && !e.paused)).unwrap();
    }

    /// Something changed: tell whoever waits or shows it.
    fn changed(&self, g: &mut Inner) {
        g.version += 1;
        self.inner.1.notify_all();
        if let Some(w) = self.waker.lock().unwrap().as_ref() {
            w();
        }
    }

    /// After a change: start the runner if there is a job it can run and it
    /// is not running.
    fn kick(&self, mut g: std::sync::MutexGuard<Inner>) {
        self.changed(&mut g);
        let ready = g.ctx.is_some() && g.entries.iter().any(|e| e.info.state == JobState::Queued && !e.paused);
        if g.running || !ready {
            return;
        }
        g.running = true;
        drop(g);
        let me = self.clone();
        std::thread::Builder::new().name("ve-jobs".into()).spawn(move || me.run()).expect("jobs thread");
    }

    /// The runner: the next job in line, until there are none; then it ends.
    fn run(&self) {
        let (m, cv) = &*self.inner;
        loop {
            let mut g = m.lock().unwrap();
            let next = g.entries.iter().position(|e| e.info.state == JobState::Queued && !e.paused);
            let (Some(i), Some(ctx)) = (next, g.ctx.clone()) else {
                // Race to idle: no work, no thread.
                g.running = false;
                self.changed(&mut g);
                drop(g);
                self.away.allowed.store(false, Ordering::SeqCst);
                self.away.task.lock().unwrap().take();
                return;
            };
            drop(g);
            self.ask_to_run_on(&ctx);
            g = m.lock().unwrap();
            // (Cancelled or paused while asking: look again.)
            if g.entries.get(i).is_none_or(|e| e.info.state != JobState::Queued || e.paused) {
                continue;
            }
            let held = self.playing.load(Ordering::Relaxed);
            g.current = next.map(|i| g.entries[i].info.id);
            let e = &mut g.entries[i];
            let id = e.info.id;
            e.since = Some(Instant::now());
            e.info.state = if held { JobState::Held } else { JobState::Running };
            match e.export.clone() {
                // Its turn again after a pause: lift the gate.
                Some(x) => {
                    x.set_held(held);
                    x.set_paused(false);
                    self.changed(&mut g);
                }
                None => {
                    let job = e.job.clone();
                    self.changed(&mut g);
                    drop(g);
                    if let Err(err) = self.start(id, job, &ctx) {
                        self.finish(id, Err(err), None);
                    }
                    g = m.lock().unwrap();
                }
            }
            // Until it is over or paused (then the next one runs).
            let mut g = cv.wait_while(g, |g| g.entries.iter().find(|e| e.info.id == id).is_some_and(|e| !e.info.state.finished() && !e.paused)).unwrap();
            g.current = None;
        }
    }

    /// Start job `id`'s export; its outcome is recorded when it ends.
    fn start(&self, id: JobId, job: JobKind, ctx: &JobContext) -> Result<(), String> {
        // Caption files are written once there is a video for them to go with.
        let mut files: Option<WriteFiles> = None;
        let (project, plugins, preset, color, out, proxy) = match job {
            JobKind::Export { project, plugins, preset, color, out, captions } => {
                if let ExportCaptions::File(_) = captions {
                    let (p, storage, out) = (project.clone(), ctx.platform.storage.clone(), out.clone());
                    files = Some(Box::new(move || captions.write_files(&p, &*storage, &out)));
                }
                (captions.picture_of(project), plugins, preset, color, out, None)
            }
            JobKind::Proxy { project, plugins, asset, height } => {
                let (p, out, path) = crate::proxy::prepare(&project, &plugins, &ctx.platform, asset, height)?;
                (Arc::new(p), plugins, ExportPreset::Proxy, ExportColor::default(), out, Some((asset, path)))
            }
        };
        let x = ExportState::new(&project, &ctx.platform, &out);
        {
            let mut g = self.inner.0.lock().unwrap();
            let Some(e) = g.entries.iter_mut().find(|e| e.info.id == id) else { return Ok(()) };
            // Cancelled while being prepared: nothing is made.
            if e.info.state.finished() {
                return Ok(());
            }
            // Paused while being prepared, or the editor is playing: it starts
            // gated. From here on pause, hold and cancel reach it directly.
            x.set_paused(e.paused);
            x.set_held(self.playing.load(Ordering::Relaxed));
            x.set_suspended(self.away.suspends());
            let me = self.clone();
            x.on_progress(move || me.report_progress());
            e.export = Some(x.clone());
        }
        let (me, attach) = (self.clone(), ctx.attach.clone());
        let done = {
            let x = x.clone();
            move || {
                let mut r = x.result().unwrap_or(Err("the export ended without a result".into()));
                let mut detail = None;
                if let (Ok(()), Some((asset, path))) = (&r, proxy) {
                    attach(asset, path.clone());
                    detail = Some(path);
                }
                if let (Ok(()), Some(write)) = (&r, files) {
                    match write() {
                        Ok(names) if names.is_empty() => {}
                        Ok(names) => detail = Some(format!("with {}", names.join(", "))),
                        Err(e) => r = Err(format!("the video is there, but not its captions: {e}")),
                    }
                }
                me.finish(id, r, detail);
            }
        };
        crate::export::launch(x, project, ctx.platform.clone(), plugins, ctx.gpu.clone(), preset, color, out, ctx.importer.clone(), Box::new(done));
        Ok(())
    }

    /// Record how job `id` ended. `detail` replaces its detail.
    fn finish(&self, id: JobId, r: Result<(), String>, detail: Option<String>) {
        let mut g = self.inner.0.lock().unwrap();
        if let Some(e) = g.entries.iter_mut().find(|e| e.info.id == id) {
            e.stop_clock();
            match r {
                Ok(()) => {
                    e.info.state = JobState::Done;
                    e.info.progress = 1.0;
                    if let Some(d) = detail {
                        e.info.detail = d;
                    }
                }
                Err(err) if err == "cancelled" => e.info.state = JobState::Cancelled,
                Err(err) => e.info.state = JobState::Failed(err),
            }
            // Its frames, decoders and encoder are gone with its thread.
            e.export = None;
        }
        self.changed(&mut g);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn states_say_whether_they_are_over() {
        assert!(JobState::Done.finished() && JobState::Cancelled.finished() && JobState::Failed("x".into()).finished());
        assert!(!JobState::Queued.finished() && !JobState::Held.finished() && !JobState::Paused.finished());
    }

    #[test]
    fn without_a_context_jobs_wait_and_no_thread_starts() {
        let jobs = Jobs::default();
        let p: Snapshot = Arc::new(ve_model::Project::new("t"));
        let id = jobs.add("a.mp4".into(), String::new(), JobKind::Export { project: p, plugins: Arc::new(Registry::default()), preset: ExportPreset::H264Mp4, color: Default::default(), out: MediaRef("file:/x".into()), captions: ExportCaptions::Burn });
        assert!(!jobs.inner.0.lock().unwrap().running, "nothing runs without the GPU");
        assert_eq!(jobs.list()[0].state, JobState::Queued);
        jobs.pause(id, true);
        assert_eq!(jobs.list()[0].state, JobState::Paused);
        jobs.cancel(id);
        assert_eq!(jobs.list()[0].state, JobState::Cancelled, "a job that never started cancels at once");
        jobs.clear_finished();
        assert!(jobs.list().is_empty());
    }

    #[test]
    fn every_change_wakes_the_ui_and_waiting_jobs_ignore_playback() {
        let jobs = Jobs::default();
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let w = wakes.clone();
        jobs.set_waker(Arc::new(move || {
            w.fetch_add(1, Ordering::SeqCst);
        }));
        let p: Snapshot = Arc::new(ve_model::Project::new("t"));
        let id = jobs.add("a.mp4".into(), String::new(), JobKind::Export { project: p, plugins: Arc::new(Registry::default()), preset: ExportPreset::H264Mp4, color: Default::default(), out: MediaRef("file:/x".into()), captions: ExportCaptions::Burn });
        assert!(wakes.load(Ordering::SeqCst) >= 1, "queued: the UI is told");
        let before = wakes.load(Ordering::SeqCst);
        jobs.set_playing(true);
        assert_eq!(jobs.list()[0].state, JobState::Queued, "only a started job is held");
        jobs.pause(id, true);
        assert!(!jobs.running(), "nothing to redraw for");
        // Only paused jobs left: nothing more can happen without the user.
        jobs.wait_idle();
        jobs.pause(id, false);
        assert_eq!(jobs.list()[0].state, JobState::Queued, "resumed: back in line");
        assert!(wakes.load(Ordering::SeqCst) >= before + 3);
    }
}
