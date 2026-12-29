//! The engine API: the only way in or out of the editor's core.
//!
//! A frontend — the desktop UI, the iPad UI, the CLI, a test, a script, an
//! add-on — does three things:
//!
//! 1. **Sends commands** ([`Engine::execute`]); the engine validates, applies,
//!    records undo, and publishes a new snapshot.
//! 2. **Reads snapshots** ([`Engine::snapshot`]): an immutable, shared view of
//!    the document, safe to hold while drawing.
//! 3. **Drains events** ([`Engine::drain_events`]) to learn what changed.
//!
//! Frontends never hold `&mut Project`, so no frontend can corrupt a project.
//! Today the engine runs on the caller's thread; moving it behind a channel
//! (or a socket) changes nothing for callers.

pub mod captions;
mod client;
mod clips;
pub mod export;
pub mod frame;
mod project_file;
mod jobs;
mod lut;
mod proxy;
mod record;
mod recovery;
mod exchange;
mod stabilize;
mod track;
mod viewer;

pub use client::{EngineClient, Published, RecordingStatus, TrackResult, Waker};
pub use clips::{clips_for_asset, default_value, make_clip, make_generator_clip, make_sequence_clip};
pub use ve_command::edit;
pub use ve_command::captions as caption_edit;
pub use ve_plugin_host::intrinsic;
pub use ve_plugin_host::clap::ClapHost;
pub use ve_ports::{AudioPlugins, AudioProcessor};

pub use project_file::{ProjectFileError, FILE_FORMAT};
pub use ve_command::{Command, CommandError, Edge, MarksOwner, TrackState};
pub use ve_model::Snapshot;
/// Fonts and text layout: what titles are drawn with.
pub use ve_text as text;
pub use ve_plugin_host::Registry as PluginRegistry;
/// How plugins describe themselves, for frontends that build UI from it.
pub use ve_plugin_host::{EffectInfo, EffectKind, Implementation, ParamInfo, ParamKind};
pub use ve_render::{FramePlan, Quality, TextureImporter};
pub use frame::Frame;
pub use viewer::{SourceView, Viewer};
pub use captions::CaptionFormat;
pub use export::{ExportCaptions, ExportColor, ExportPreset, ExportState};
pub use jobs::{JobContext, JobId, JobInfo, JobKind, JobState, Jobs};
pub use proxy::proxy_size;
pub use recovery::Recoverable;
pub use exchange::Report;
/// The timeline formats of other editors.
pub use ve_exchange::Format as TimelineFormat;
pub use stabilize::{is_analyzed, Analysis};
pub use track::{TrackEnd, TrackMethod, TrackRequest, Tracking};
pub use ve_media::{Levels, Loudness, Meters, Stills, Thumb, PEAKS_PER_SECOND};

use std::sync::Arc;
use thiserror::Error;
use ve_command::History;
use ve_model::*;
pub use ve_playback::{Clocks, State, Transport};
use ve_plugin_host::native;
use ve_ports::{AudioConfig, AudioStream, Capabilities, MediaError, Platform, StorageError};
use ve_time::Time;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("{0}")]
    Timeline(String),
    #[error(transparent)]
    Command(#[from] CommandError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Media(#[from] MediaError),
    #[error(transparent)]
    File(#[from] ProjectFileError),
    #[error("{0}: {1}")]
    Lut(String, lut::LutError),
    #[error(transparent)]
    Captions(#[from] captions::CaptionError),
}

/// What changed, for frontends to react to.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// A new snapshot is available.
    ProjectChanged,
    /// Play, stop, or a seek.
    TransportChanged,
    PluginsChanged,
    /// Something failed that the user should hear about.
    Error(String),
    /// Something done that is worth a word.
    Note(String),
    /// A timeline came in or went out: what to know about it.
    Report(Report),
}

pub struct Engine {
    platform: Platform,
    project: Snapshot,
    history: History,
    plugins: Arc<PluginRegistry>,
    /// Plays the active monitor ([`Viewer`]).
    transport: Transport,
    viewer: Viewer,
    /// The other monitor's position, stopped, until it is active again.
    parked: Transport,
    /// The asset in the Source monitor.
    source: Option<SourceView>,
    audio: Option<Box<dyn AudioStream>>,
    playback: Option<ve_media::Playback>,
    video: Arc<ve_media::VideoPool>,
    stills: Arc<ve_media::Stills>,
    file: Option<MediaRef>,
    /// Identifies this editing session's autosave file.
    session: SequenceId,
    /// The snapshot last autosaved, to skip unchanged ones.
    autosaved: Option<Snapshot>,
    /// This session's autosave file, once there is one.
    autosave_file: Option<MediaRef>,
    /// Marks that file as a running editor's (see [`recovery`]).
    session_lock: Option<recovery::SessionLock>,
    /// Whether unsaved work is kept for the next start (the app; not tools).
    recovery: bool,
    /// The colour tables the user has added, by name.
    luts: Arc<Vec<String>>,
    events: Vec<Event>,
}

/// Where fonts the user added are kept, in the app's data.
const FONTS: &str = "Fonts";
/// And colour tables.
const LUTS: &str = "LUTs";
/// No font file is this long (the largest, all of Chinese in nine weights,
/// are under 200 MB).
const MAX_FONT: u64 = 256 << 20;

/// The sample rate the engine mixes at.
pub const MIX_RATE: u32 = 48_000;

impl Engine {
    pub fn new(platform: Platform) -> Self {
        let budget = (platform.capabilities().memory_budget / 8) as usize;
        let video = ve_media::VideoPool::new(platform.storage.clone(), platform.media.clone(), budget);
        let stills = ve_media::Stills::new(platform.storage.clone(), platform.media.clone());
        // On a memory warning, decoded frames and thumbnails are dropped:
        // both are made again as they are needed. (Weak: the engine may go.)
        {
            let (v, s) = (Arc::downgrade(&video), Arc::downgrade(&stills));
            ve_ports::on_memory_warning(move || {
                if let Some(v) = v.upgrade() {
                    v.purge();
                }
                if let Some(s) = s.upgrade() {
                    s.purge();
                }
            });
        }
        let mut e = Engine {
            platform,
            project: Arc::new(Project::new("Untitled")),
            history: History::default(),
            plugins: Arc::new(PluginRegistry::default()),
            transport: Transport::new(MIX_RATE),
            viewer: Viewer::Program,
            parked: Transport::new(MIX_RATE),
            source: None,
            audio: None,
            playback: None,
            video,
            stills,
            file: None,
            session: SequenceId::new(),
            autosaved: None,
            autosave_file: None,
            session_lock: None,
            recovery: false,
            luts: Default::default(),
            events: Vec::new(),
        };
        e.load_plugins();
        e.load_added_fonts();
        e.list_luts();
        e
    }

    pub fn capabilities(&self) -> Capabilities {
        self.platform.capabilities()
    }

    pub fn plugins(&self) -> &Arc<PluginRegistry> {
        &self.plugins
    }

    /// Native plugins: everything linked into the app, plus — where the
    /// platform allows loading code — every `ve` plugin found on disk.
    fn load_plugins(&mut self) {
        let mut registry = PluginRegistry::default();
        ve_plugin_host::intrinsic::all().into_iter().for_each(|e| registry.add(e));
        let libs = self.platform.libraries.clone();
        let mut found: Vec<(Arc<dyn ve_ports::NativeLibrary>, Option<String>)> =
            libs.linked().into_iter().map(|l| (Arc::from(l), None)).collect();
        for (lib, name) in &mut found {
            *name = Some(lib.name().to_string());
        }
        if self.capabilities().dynamic_libraries {
            for path in libs.discover("ve") {
                match libs.load(&path) {
                    Ok(l) => found.push((Arc::from(l), None)),
                    Err(e) => self.events.push(Event::Error(format!("{path}: {e}"))),
                }
            }
        }
        for (lib, static_name) in found {
            match native::load(lib, static_name.as_deref()) {
                Ok(effects) => effects.into_iter().for_each(|e| registry.add(e)),
                Err(e) => self.events.push(Event::Error(e.to_string())),
            }
        }
        // CLAP audio effects, where plugin files may be loaded. Kept loaded
        // for the app's life; the mixers make instances through the registry.
        if self.capabilities().dynamic_libraries {
            let clap = ve_plugin_host::clap::ClapHost::scan(&*libs);
            for (path, why) in &clap.problems {
                eprintln!("CLAP {path}: {why}");
            }
            clap.effects().iter().cloned().for_each(|e| registry.add(e));
            registry.set_audio_plugins(Arc::new(clap));
        }
        self.plugins = Arc::new(registry);
        self.events.push(Event::PluginsChanged);
    }

    // ---- the document ----------------------------------------------------

    pub fn snapshot(&self) -> Snapshot {
        self.project.clone()
    }

    /// A fresh project with one 1080p24 sequence: V1, V2, A1, A2.
    pub fn new_project(&mut self, name: &str) {
        let mut p = Project::new(name);
        let seq = Sequence {
            id: SequenceId::new(),
            name: "Sequence 01".into(),
            format: SequenceFormat::default(),
            tracks: [
                Track::new(TrackKind::Video, "V1"),
                Track::new(TrackKind::Video, "V2"),
                Track::new(TrackKind::Audio, "A1"),
                Track::new(TrackKind::Audio, "A2"),
            ]
            .into_iter()
            .map(Arc::new)
            .collect(),
            marks: Default::default(),
        };
        p.active_sequence = Some(seq.id);
        p.sequences.insert(seq.id, Arc::new(seq));
        self.replace_project(p, None);
    }

    fn replace_project(&mut self, p: Project, file: Option<MediaRef>) {
        // Unsaved work in the project being closed is kept, to be offered
        // at the next start.
        self.keep_unsaved();
        self.end_session();
        self.project = Arc::new(p);
        self.history = History::default();
        self.history.mark_saved();
        self.file = file;
        self.session = SequenceId::new();
        self.autosaved = Some(self.project.clone());
        self.transport = Transport::new(MIX_RATE);
        self.parked = Transport::new(MIX_RATE);
        self.viewer = Viewer::Program;
        self.source = None;
        self.events.push(Event::ProjectChanged);
    }

    // ---- the monitors -----------------------------------------------------

    pub fn viewer(&self) -> Viewer {
        self.viewer
    }

    pub fn source(&self) -> Option<&SourceView> {
        self.source.as_ref()
    }

    /// The other monitor's transport (stopped).
    pub fn parked(&self) -> &Transport {
        &self.parked
    }

    /// How long `v`'s material is: where its playback stops.
    fn end_of(&self, v: Viewer) -> Time {
        match v {
            Viewer::Program => self.project.active().map(|s| s.duration()).unwrap_or(Time::MAX),
            Viewer::Source => self.source.as_ref().map(|s| s.duration()).unwrap_or(Time::ZERO),
        }
    }

    fn sync_ends(&mut self) {
        let other = match self.viewer {
            Viewer::Program => Viewer::Source,
            Viewer::Source => Viewer::Program,
        };
        self.transport.end = self.end_of(self.viewer);
        self.parked.end = self.end_of(other);
    }

    /// Put `asset` in the Source monitor and make it the active monitor, at
    /// its in point (its start without one).
    pub fn set_source(&mut self, asset: AssetId) -> Result<(), EngineError> {
        let Some(view) = SourceView::new(&self.plugins, &self.project, asset) else {
            return Err(EngineError::Media(MediaError::Unsupported("this media has not been probed".into())));
        };
        let start = self.project.assets.get(&asset).and_then(|a| a.marks.in_point).unwrap_or(Time::ZERO);
        self.source = Some(view);
        let now = self.clocks();
        if self.viewer == Viewer::Program {
            self.transport.stop(now);
            std::mem::swap(&mut self.transport, &mut self.parked);
            self.viewer = Viewer::Source;
        }
        // Its length first: a seek is clamped to it.
        self.sync_ends();
        self.transport.stop(now);
        self.transport.seek(start, now);
        self.restart_audio();
        self.events.push(Event::TransportChanged);
        Ok(())
    }

    /// Take the client's monitors exactly as it set them (it switches
    /// locally, so its playheads never jump).
    pub fn adopt_viewer(&mut self, viewer: Viewer, active: Transport, parked: Transport) {
        if viewer == Viewer::Source && self.source.is_none() {
            return;
        }
        self.viewer = viewer;
        self.transport = active;
        self.parked = parked;
        self.sync_ends();
        self.restart_audio();
        self.events.push(Event::TransportChanged);
    }

    pub fn execute(&mut self, cmd: Command) -> Result<(), CommandError> {
        let next = self.history.execute(&self.project, cmd)?;
        self.publish(next);
        Ok(())
    }

    /// Apply `cmd` as part of the gesture `key`: one undo step for a whole
    /// slider drag (see `History::execute_merging`).
    pub fn execute_merging(&mut self, cmd: Command, key: u64) -> Result<(), CommandError> {
        let next = self.history.execute_merging(&self.project, cmd, key)?;
        self.publish(next);
        Ok(())
    }

    pub fn undo(&mut self) -> bool {
        self.step(true)
    }

    pub fn redo(&mut self) -> bool {
        self.step(false)
    }

    fn step(&mut self, undo: bool) -> bool {
        let r = if undo { self.history.undo(&self.project) } else { self.history.redo(&self.project) };
        match r {
            Some(Ok(p)) => {
                self.publish(p);
                true
            }
            Some(Err(e)) => {
                self.events.push(Event::Error(e.to_string()));
                false
            }
            None => false,
        }
    }

    pub fn undo_label(&self) -> Option<&str> {
        self.history.undo_label()
    }

    pub fn redo_label(&self) -> Option<&str> {
        self.history.redo_label()
    }

    pub fn is_dirty(&self) -> bool {
        self.history.is_dirty()
    }

    fn publish(&mut self, p: Project) {
        let audio_changed = !same_audio(&self.project, &p);
        self.project = Arc::new(p);
        // The Source monitor follows its asset: gone, it empties; changed
        // (relinked, re-probed), it is rebuilt.
        if let Some(s) = &self.source {
            let asset = s.asset;
            self.source = SourceView::new(&self.plugins, &self.project, asset);
            if self.source.is_none() && self.viewer == Viewer::Source {
                let now = self.clocks();
                self.transport.stop(now);
                std::mem::swap(&mut self.transport, &mut self.parked);
                self.viewer = Viewer::Program;
            }
        }
        self.sync_ends();
        // Edits are heard at once while playing; ones that change no sound
        // (grading a picture) leave the audio alone.
        if self.is_playing() && audio_changed {
            self.restart_audio();
        }
        self.events.push(Event::ProjectChanged);
    }

    /// Import a file the user picked: make a lasting reference, probe it, add
    /// it to the bin. Returns the new asset.
    pub fn import(&mut self, picked: &str) -> Result<AssetId, EngineError> {
        let storage = &self.platform.storage;
        let media = storage.make_ref(picked)?;
        let info = self.platform.media.probe(&storage.resolve(&media)?)?;
        let asset = Asset { id: AssetId::new(), name: storage.display_name(&media), media, info: Some(info), variants: Vec::new(), marks: Default::default() };
        let id = asset.id;
        self.execute(Command::AddAsset { asset: Arc::new(asset) })?;
        Ok(id)
    }

    /// Import a caption file the user picked: its captions, on a new caption
    /// track of the active sequence. Returns the track.
    pub fn import_captions(&mut self, picked: &str) -> Result<TrackId, EngineError> {
        use std::io::Read;
        use ve_command::captions as edits;
        let storage = &self.platform.storage;
        let file = storage.make_ref(picked)?;
        let name = storage.display_name(&file);
        let mut bytes = Vec::new();
        storage.open_read(&file)?.take(captions::MAX_BYTES + 1).read_to_end(&mut bytes).map_err(StorageError::from)?;
        if bytes.len() as u64 > captions::MAX_BYTES {
            return Err(captions::CaptionError::TooLarge.into());
        }
        let text = captions::decode(&bytes);
        // By what is in it: a WebVTT file says so, whatever it is called.
        let vtt = text.trim_start().starts_with("WEBVTT");
        let format = if vtt { CaptionFormat::Vtt } else { CaptionFormat::Srt };
        let (cues, changed) = edits::tidy(captions::parse(&text, format)?);
        let seq = self.project.active().cloned().ok_or(CommandError::NotFound("sequence"))?;
        let settings = CaptionSettings { language: captions::language_of(&name), ..Default::default() };
        let (track, add) = edits::add_track(&self.project, seq.id, settings, &cues)?;
        self.execute(Command::Batch { label: "Import Captions".into(), commands: vec![add] })?;
        let n = |n: usize| format!("{n} caption{}", if n == 1 { "" } else { "s" });
        let mut note = format!("{} imported from {name}.", n(cues.len()));
        if changed > 0 {
            note.push_str(&format!(" {} overlapped another and {} joined or shortened.", n(changed), if changed == 1 { "was" } else { "were" }));
        }
        self.events.push(Event::Note(note));
        // Say so now, not when an export comes back with boxes for letters.
        let missing = ve_text::missing(&cues.iter().map(|c| c.text.as_str()).collect::<Vec<_>>().join(" "));
        if !missing.is_empty() {
            let some: String = missing.iter().map(|c| c.to_string()).collect::<Vec<_>>().join(" ");
            self.events.push(Event::Error(format!("No font on this device has {some} in it: such captions show as boxes in the picture. Exported as a caption file they are fine.")));
        }
        Ok(track)
    }

    /// Add a font file the user picked to the fonts titles can use, now and
    /// from now on (a copy is kept in the app's data).
    pub fn add_font(&mut self, picked: &str) -> Result<Vec<String>, EngineError> {
        use std::io::Read;
        let storage = &self.platform.storage;
        let file = storage.make_ref(picked)?;
        let name = storage.display_name(&file);
        let mut bytes = Vec::new();
        storage.open_read(&file)?.take(MAX_FONT).read_to_end(&mut bytes).map_err(StorageError::from)?;
        let families = ve_text::add_font(bytes.clone()).ok_or_else(|| MediaError::Unsupported(format!("{name} is not a font this app can read")))?;
        let keep = storage.location(ve_ports::Location::AppData, &format!("{FONTS}/{name}"))?;
        storage.write_atomic(&keep, &bytes)?;
        self.events.push(Event::Note(format!("Font added: {}.", families.join(", "))));
        Ok(families)
    }

    /// The fonts added before, back again.
    fn load_added_fonts(&mut self) {
        use std::io::Read;
        let storage = self.platform.storage.clone();
        for f in storage.list(ve_ports::Location::AppData, FONTS).unwrap_or_default() {
            let mut bytes = Vec::new();
            if storage.open_read(&f.file).is_ok_and(|r| r.take(MAX_FONT).read_to_end(&mut bytes).is_ok()) {
                let _ = ve_text::add_font(bytes);
            }
        }
    }

    /// Keep a `.cube` file the user picked among the looks there are to
    /// choose from, here and in every project. Returns its name.
    pub fn add_lut(&mut self, picked: &str) -> Result<String, EngineError> {
        let file = self.platform.storage.make_ref(picked)?;
        let lut = self.read_lut(&file)?;
        let bytes = {
            use std::io::Read;
            let mut b = Vec::new();
            self.platform.storage.open_read(&file)?.take(lut::MAX_BYTES).read_to_end(&mut b).map_err(StorageError::from)?;
            b
        };
        let keep = self.platform.storage.location(ve_ports::Location::AppData, &format!("{LUTS}/{}.cube", lut.name))?;
        self.platform.storage.write_atomic(&keep, &bytes)?;
        self.list_luts();
        self.events.push(Event::Note(format!("LUT added: {}. Choose it under Lumetri Color.", lut.name)));
        Ok(lut.name)
    }

    fn read_lut(&self, file: &MediaRef) -> Result<Lut, EngineError> {
        use std::io::Read;
        let storage = &self.platform.storage;
        let full = storage.display_name(file);
        let name = full.rsplit_once('.').map_or(full.as_str(), |(n, _)| n);
        let mut bytes = Vec::new();
        storage.open_read(file)?.take(lut::MAX_BYTES + 1).read_to_end(&mut bytes).map_err(StorageError::from)?;
        if bytes.len() as u64 > lut::MAX_BYTES {
            return Err(EngineError::Lut(full, lut::LutError::File));
        }
        lut::parse(&String::from_utf8_lossy(&bytes), name).map_err(|e| EngineError::Lut(full.clone(), e))
    }

    /// Look again at which looks there are.
    fn list_luts(&mut self) {
        let storage = &self.platform.storage;
        let files = storage.list(ve_ports::Location::AppData, LUTS).unwrap_or_default();
        let mut names: Vec<String> = files.iter().filter_map(|f| storage.display_name(&f.file).strip_suffix(".cube").map(String::from)).collect();
        names.sort_by_key(|n| n.to_lowercase());
        self.luts = Arc::new(names);
    }

    /// The looks there are to choose from, by name.
    pub fn luts(&self) -> &Arc<Vec<String>> {
        &self.luts
    }

    /// Give `clip` the look called `name` (in place of one it has), or take
    /// it off. The table goes into the project.
    pub fn set_clip_lut(&mut self, clip: ClipId, name: Option<&str>) -> Result<(), EngineError> {
        let (_, _, c) = self.project.find_clip(clip).ok_or(CommandError::NotFound("clip"))?;
        let has = c.effects.iter().find(|e| e.plugin.id == intrinsic::LUT).map(|e| e.id);
        let index = c.effects.len();
        let Some(name) = name else {
            if let Some(effect) = has {
                self.execute(Command::RemoveEffect { clip, effect })?;
            }
            return Ok(());
        };
        let file = self.platform.storage.location(ve_ports::Location::AppData, &format!("{LUTS}/{name}.cube"))?;
        let lut = self.read_lut(&file)?;
        let key = lut.key();
        let mut commands = Vec::new();
        if !self.project.luts.contains_key(&key) {
            commands.push(Command::SetLut { key: key.clone(), lut: Some(Arc::new(lut)) });
        }
        let value = Param::Constant(Value::Text(key));
        commands.push(match has {
            Some(effect) => Command::SetEffectParam { clip, effect, param: "lut".into(), value: Some(value) },
            None => {
                let params = [("lut".to_string(), value), ("intensity".to_string(), Param::Constant(Value::Float(100.0)))].into_iter().collect();
                Command::AddEffect { clip, index, effect: Arc::new(Effect { id: EffectId::new(), plugin: intrinsic::plugin_ref(intrinsic::LUT), enabled: true, params, masks: Default::default() }) }
            }
        });
        self.execute(Command::Batch { label: format!("LUT {name}"), commands })?;
        Ok(())
    }

    /// Bring in the edit in `picked`, made by another editor: its sequences
    /// beside those there are, its media in the bin — found where it says,
    /// beside it, or in the bin already; else offline, to be linked.
    pub fn import_timeline(&mut self, picked: &str, format: TimelineFormat) -> Result<(), EngineError> {
        use std::io::Read;
        let storage = &self.platform.storage;
        let file = storage.make_ref(picked)?;
        let name = storage.display_name(&file);
        let mut bytes = Vec::new();
        storage.open_read(&file)?.take(exchange::MAX_BYTES + 1).read_to_end(&mut bytes).map_err(StorageError::from)?;
        if bytes.len() as u64 > exchange::MAX_BYTES {
            return Err(EngineError::Timeline(format!("{name} is too large to be a timeline.")));
        }
        // An EDL counts in frames of the edit it is for.
        let rate = self.project.active().map_or(ve_time::Rate::FPS_24, |s| s.format.rate);
        let (cut, mut notes) = ve_exchange::read(&captions::decode(&bytes), format, rate).map_err(|e| EngineError::Timeline(format!("{name}: {e}")))?;
        if format == TimelineFormat::Edl {
            notes.add(format!("An EDL does not say its frame rate: it was read at this sequence's, {:.2}.", rate.as_f64()));
        }
        let folder = storage.resolve(&file)?.path.and_then(|p| p.parent().map(|p| p.to_path_buf()));
        let (cmd, report) = exchange::bring_in(&cut, &mut notes, &self.project, &self.platform, &self.plugins, folder.as_deref());
        self.execute(cmd)?;
        self.events.push(Event::Report(report));
        Ok(())
    }

    /// Write the active sequence to `to` for another editor.
    pub fn export_timeline(&mut self, to: &MediaRef, format: TimelineFormat) -> Result<(), EngineError> {
        let (cut, mut notes) = exchange::cut_of(&self.project, &self.platform).ok_or(CommandError::NotFound("sequence"))?;
        let (text, more) = ve_exchange::write(&cut, format);
        more.0.into_iter().for_each(|n| notes.add(n));
        self.platform.storage.write_atomic(to, text.as_bytes())?;
        let name = self.platform.storage.display_name(to);
        self.events.push(Event::Report(exchange::exported(format, &name, notes)));
        Ok(())
    }

    /// Import a file by what it is: captions, a font, a colour table, or
    /// media for the bin.
    pub fn import_any(&mut self, picked: &str) -> Result<(), EngineError> {
        let ext = picked.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
        if ["ttf", "otf", "ttc", "otc"].contains(&ext.as_str()) {
            return self.add_font(picked).map(drop);
        }
        if ext == "cube" {
            return self.add_lut(picked).map(drop);
        }
        if let Some(format) = TimelineFormat::of_file(picked) {
            return self.import_timeline(picked, format);
        }
        match CaptionFormat::of_file(picked) {
            Some(_) => self.import_captions(picked).map(drop),
            None => self.import(picked).map(drop),
        }
    }

    /// Write the captions of `track` (in the active sequence) to `to`, timed
    /// from the sequence's start.
    pub fn export_captions(&mut self, track: TrackId, to: &MediaRef, format: CaptionFormat) -> Result<(), EngineError> {
        let seq = self.project.active().ok_or(CommandError::NotFound("sequence"))?;
        let (_, t) = seq.track(track).ok_or(CommandError::NotFound("track"))?;
        let cues = captions::cues(t);
        let place = t.captions.as_ref().map(|c| c.style.place).unwrap_or_default();
        self.platform.storage.write_atomic(to, captions::write(&cues, format, place).as_bytes())?;
        self.events.push(Event::Note(format!("Captions exported to {}.", self.platform.storage.display_name(to))));
        Ok(())
    }

    /// Import `picked` and lay its sound on `track` at `at` in the active
    /// sequence, overwriting what is there (a finished voice-over).
    pub fn import_placed(&mut self, picked: &str, track: TrackId, at: Time) -> Result<AssetId, EngineError> {
        let id = self.import(picked)?;
        let asset = self.project.assets.get(&id).cloned().ok_or(CommandError::NotFound("asset"))?;
        let seq = self.project.active().cloned().ok_or(CommandError::NotFound("sequence"))?;
        let duration = asset.info.as_ref().map_or(Time::ZERO, |i| i.duration);
        if duration > Time::ZERO {
            let (adds, items) = clips_for_asset(&self.plugins, &seq, &asset, duration, None, Some(track));
            let edit = edit::overwrite(&self.project, seq.id, at, &items)?;
            let cmd = if adds.is_empty() { edit } else { Command::Batch { label: edit.label(), commands: adds.into_iter().chain([edit]).collect() } };
            self.execute(cmd)?;
        }
        Ok(id)
    }

    /// Point `asset` at `picked` instead (a moved or replaced file), probed.
    pub fn relink(&mut self, asset: AssetId, picked: &str) -> Result<(), EngineError> {
        let storage = &self.platform.storage;
        let media = storage.make_ref(picked)?;
        let found = storage.resolve(&media)?;
        let info = self.platform.media.probe(&found)?;
        let mut commands = vec![Command::SetAssetMedia { asset, media, info: Some(info) }];
        // Others that are missing, and are beside it: moved together.
        if let Some(dir) = found.path.as_ref().and_then(|p| p.parent()) {
            for a in self.project.assets.values().filter(|a| a.id != asset && storage.resolve(&a.media).is_err()) {
                let there = storage.make_ref(&dir.join(storage.display_name(&a.media)).to_string_lossy());
                let known = there.ok().and_then(|r| Some((self.platform.media.probe(&storage.resolve(&r).ok()?).ok()?, r)));
                if let Some((info, media)) = known {
                    commands.push(Command::SetAssetMedia { asset: a.id, media, info: Some(info) });
                }
            }
        }
        let more = commands.len() - 1;
        self.execute(Command::Batch { label: "Relink Media".into(), commands })?;
        if more > 0 {
            self.events.push(Event::Note(format!("{more} more missing file{} in the same folder {} linked too.", if more == 1 { "" } else { "s" }, if more == 1 { "was" } else { "were" })));
        }
        Ok(())
    }

    /// Attach `picked` as `asset`'s proxy (replacing any): probed, then
    /// played instead of the original wherever previews use proxies.
    pub fn attach_proxy(&mut self, asset: AssetId, picked: &str) -> Result<(), EngineError> {
        let storage = &self.platform.storage;
        let media = storage.make_ref(picked)?;
        let info = self.platform.media.probe(&storage.resolve(&media)?)?;
        let v = info.video.ok_or_else(|| MediaError::Unsupported("a proxy needs a picture".into()))?;
        let a = self.project.assets.get(&asset).ok_or(CommandError::NotFound("asset"))?;
        let mut variants: Vec<MediaVariant> = a.variants.iter().filter(|v| v.kind != VariantKind::Proxy).cloned().collect();
        variants.push(MediaVariant { kind: VariantKind::Proxy, media, width: v.width, height: v.height });
        self.execute(Command::SetAssetVariants { asset, variants })?;
        Ok(())
    }

    // ---- files -------------------------------------------------------------

    pub fn file(&self) -> Option<&MediaRef> {
        self.file.as_ref()
    }

    /// Save to `to`. The file is replaced atomically: a crash or a full
    /// disk mid-save leaves the previous version intact.
    pub fn save_as(&mut self, to: MediaRef) -> Result<(), EngineError> {
        let mut bytes = Vec::new();
        project_file::write(&self.project, &mut bytes)?;
        self.platform.storage.write_atomic(&to, &bytes)?;
        self.history.mark_saved();
        // Saved for real: this session's autosave is no longer needed.
        if let Some(a) = self.autosave_file.take() {
            let _ = recovery::remove(&*self.platform.storage, &a);
        }
        self.autosaved = Some(self.project.clone());
        self.file = Some(to);
        Ok(())
    }

    /// Where this session autosaves: `Autosave/<name>.<session>.veproj` in
    /// the app's data folder. A file left there is unsaved work from a
    /// session that ended without saving; [`Engine::recoverable`] finds it.
    pub fn autosave_ref(&self) -> Result<MediaRef, StorageError> {
        if let Some(a) = &self.autosave_file {
            return Ok(a.clone());
        }
        let storage = &self.platform.storage;
        let name = match &self.file {
            Some(f) => storage.display_name(f).trim_end_matches(".veproj").to_string(),
            None => self.project.name.clone(),
        };
        let name: String = name.chars().map(|c| if c.is_alphanumeric() || " -_".contains(c) { c } else { '_' }).collect();
        storage.location(ve_ports::Location::AppData, &format!("Autosave/{name}.{}.veproj", self.session))
    }

    /// Whether there are changes since the last save or autosave.
    pub fn needs_autosave(&self) -> bool {
        self.is_dirty() && !self.autosaved.as_ref().is_some_and(|a| Arc::ptr_eq(a, &self.project))
    }

    /// Write the autosave if there are changes since the last save or
    /// autosave. Returns whether it wrote.
    pub fn autosave(&mut self) -> Result<bool, EngineError> {
        if !self.needs_autosave() {
            return Ok(false);
        }
        let mut bytes = Vec::new();
        project_file::write(&self.project, &mut bytes)?;
        let storage = &*self.platform.storage;
        let to = self.autosave_ref()?;
        if self.autosave_file.is_none() {
            // Claimed and described before it exists: found later, it is
            // whole, and never offered by another editor meanwhile.
            if self.session_lock.is_none() {
                self.session_lock = recovery::lock(storage, self.session);
            }
            recovery::describe(storage, &to, &self.project.name, self.file.as_ref())?;
        }
        storage.write_atomic(&to, &bytes)?;
        self.autosave_file = Some(to);
        self.autosaved = Some(self.project.clone());
        Ok(true)
    }

    /// Keep unsaved work for the next start: autosave as time goes by, when
    /// the app goes to the background and when it ends. For the app; tools
    /// leave nothing behind.
    pub fn enable_recovery(&mut self) {
        self.recovery = true;
    }

    /// Autosave now, if recovery is on and there is anything to.
    fn keep_unsaved(&mut self) {
        if self.recovery {
            if let Err(e) = self.autosave() {
                self.events.push(Event::Error(format!("Autosave failed: {e}")));
            }
        }
    }

    /// Let go of this session's autosave (what is unsaved stays on disk).
    fn end_session(&mut self) {
        self.autosave_file = None;
        recovery::unlock(&*self.platform.storage, self.session, self.session_lock.take());
    }

    /// Unsaved work from sessions that ended without saving, newest first.
    pub fn recoverable(&self) -> Vec<Recoverable> {
        recovery::find(&*self.platform.storage)
    }

    /// Open recovered work: unsaved changes to the file it belongs to. It
    /// carries on as the session it was, so its autosave stays until saved.
    pub fn recover(&mut self, r: Recoverable) -> Result<(), EngineError> {
        let p = project_file::read(&mut self.platform.storage.open_read(&r.autosave)?)?;
        self.replace_project(p, r.file);
        self.history.mark_unsaved();
        self.session = r.session;
        self.session_lock = Some(r.lock);
        self.autosave_file = Some(r.autosave);
        Ok(())
    }

    /// Delete recovered work for good.
    pub fn discard(&mut self, r: Recoverable) -> Result<(), EngineError> {
        recovery::remove(&*self.platform.storage, &r.autosave)?;
        recovery::unlock(&*self.platform.storage, r.session, Some(r.lock));
        Ok(())
    }

    pub fn open(&mut self, from: MediaRef) -> Result<(), EngineError> {
        let mut r = self.platform.storage.open_read(&from)?;
        let p = project_file::read(&mut r)?;
        self.replace_project(p, Some(from));
        Ok(())
    }

    // ---- playback --------------------------------------------------------

    fn clocks(&self) -> Clocks {
        Clocks { audio: self.audio_clock().map(|c| c.read()), monotonic: ve_ports::clock_now() }
    }

    /// Open the audio device now (the threaded client does this at start).
    pub fn prepare_audio(&mut self) {
        self.ensure_audio();
    }

    /// Take a transport state set by a client (see `EngineClient`).
    pub fn adopt_transport(&mut self, mut t: Transport) {
        self.ensure_audio();
        t.end = self.transport.end;
        self.transport = t;
        self.restart_audio();
        self.events.push(Event::TransportChanged);
    }

    /// Open the audio device at its own format, with the mixer feeding it.
    fn ensure_audio(&mut self) {
        if self.audio.is_some() {
            return;
        }
        let cfg = self.platform.audio.preferred().unwrap_or(AudioConfig { sample_rate: MIX_RATE, channels: 2, buffer_frames: 512 });
        let mut mixer = ve_media::Mixer::new(self.platform.storage.clone(), self.platform.media.clone(), cfg.sample_rate);
        if let Some(p) = self.plugins.audio_plugins() {
            mixer.set_plugins(p);
        }
        let (playback, callback) = ve_media::Playback::new(mixer, cfg.channels);
        match self.platform.audio.open(cfg, callback) {
            Ok(s) => {
                // Opened now (so playback starts promptly) but paused: it
                // runs only while something plays (`restart_audio`).
                self.transport.set_sample_rate(s.config().sample_rate);
                self.parked.set_sample_rate(s.config().sample_rate);
                self.audio = Some(s);
                self.playback = Some(playback);
            }
            Err(e) => self.events.push(Event::Error(format!("Audio output: {e}"))),
        }
    }

    /// (Re)start the mixer at the playhead, when playing forwards at speed.
    fn restart_audio(&mut self) {
        let Some(pb) = &self.playback else { return };
        // What the active monitor plays.
        let target = match (self.viewer, &self.source) {
            (Viewer::Source, Some(s)) => Some((s.project(&self.project), s.sequence.id)),
            (Viewer::Source, None) => None,
            (Viewer::Program, _) => self.project.active_sequence.map(|id| (self.project.clone(), id)),
        };
        match (self.transport.state(), target) {
            (State::Playing { rate }, Some((project, seq))) if (rate - 1.0).abs() < 1e-9 => {
                pb.play(project, seq, self.playhead());
                if let Some(a) = &mut self.audio {
                    let _ = a.play();
                }
            }
            _ => {
                pb.stop();
                // Race to idle: a stopped transport lets the sound card sleep
                // too (it otherwise asks for silence ~100 times a second).
                if let Some(a) = &mut self.audio {
                    let _ = a.pause();
                }
            }
        }
    }

    pub fn play(&mut self, rate: f64) {
        self.ensure_audio();
        let now = self.clocks();
        self.transport.play(rate, now);
        self.restart_audio();
        self.events.push(Event::TransportChanged);
    }

    pub fn stop(&mut self) {
        let now = self.clocks();
        self.transport.stop(now);
        self.restart_audio();
        self.events.push(Event::TransportChanged);
    }

    pub fn seek(&mut self, t: Time) {
        let now = self.clocks();
        self.transport.seek(t, now);
        self.restart_audio();
        self.events.push(Event::TransportChanged);
    }

    /// Hear `track` at this fader and pan until `None` (see
    /// [`EngineClient::preview_track`]).
    pub fn preview_track(&mut self, track: ve_model::TrackId, mix: Option<(f32, f32)>) {
        if let Some(p) = &self.playback {
            p.preview_track(track, mix);
        }
    }

    /// Level meters of what is playing, once audio is open.
    pub fn meters(&self) -> Option<Arc<ve_media::Meters>> {
        self.playback.as_ref().map(|p| p.meters.clone())
    }

    /// Thumbnails and waveform peaks, made in the background.
    pub fn stills(&self) -> &Arc<ve_media::Stills> {
        &self.stills
    }

    /// Background video decode, shared with frontends and export.
    pub fn video(&self) -> &Arc<ve_media::VideoPool> {
        &self.video
    }

    pub fn is_playing(&self) -> bool {
        matches!(self.transport.state(), State::Playing { .. })
    }

    pub fn set_looping(&mut self, on: bool) {
        self.transport.looping = on;
    }

    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    /// The playhead's clock once audio is open: mixed frames the device has
    /// been given (not the silence while the mixer catches up).
    pub fn audio_clock(&self) -> Option<Arc<ve_ports::AudioClock>> {
        self.audio.as_ref().and(self.playback.as_ref()).map(|p| p.clock())
    }

    pub fn platform(&self) -> &Platform {
        &self.platform
    }

    pub fn playhead(&self) -> Time {
        self.transport.position_at(self.clocks())
    }

    /// What the active sequence shows at the playhead.
    pub fn frame_plan(&self, quality: Quality) -> Option<FramePlan> {
        self.project.active().map(|s| ve_render::evaluate(s, self.playhead(), quality))
    }

    // ---- events ----------------------------------------------------------

    pub fn drain_events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }
}

/// Whether `a` and `b` sound the same: the same media, and every audio track
/// of every sequence unchanged (edits share what they don't touch, so a
/// pointer comparison says so).
fn same_audio(a: &Project, b: &Project) -> bool {
    a.assets.ptr_eq(&b.assets)
        && a.active_sequence == b.active_sequence
        && a.sequences.len() == b.sequences.len()
        && a.sequences.iter().all(|(id, sa)| {
            b.sequences.get(id).is_some_and(|sb| {
                Arc::ptr_eq(sa, sb)
                    || (sa.tracks.len() == sb.tracks.len()
                        && sa.tracks.iter().zip(sb.tracks.iter()).all(|(ta, tb)| (ta.kind != TrackKind::Audio && ta.kind == tb.kind) || Arc::ptr_eq(ta, tb)))
            })
        })
}
