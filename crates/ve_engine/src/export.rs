//! Export: render every frame of the active sequence, mix its audio, encode.
//!
//! Runs on its own thread with its own compositor on the shared GPU device,
//! and its own decoders: sharing the preview's would make the two fight over
//! where each source is positioned. Frames are waited for (exact, never
//! "nearest") and a frame that cannot be made fails the export rather than
//! leaving a hole; audio is mixed offline, sample-accurately, frame by frame,
//! so picture and sound cannot drift.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ve_media::{Mixer, VideoPool};
use ve_model::{MediaRef, Project, Snapshot, Track, TrackKind};
use ve_plugin_host::Registry;
use ve_ports::{AudioBlock, ColorTags, EncoderSettings, FrameData, OutputColor, PixelFormat, Platform, Storage, VideoFrame};
use ve_render::{Compositor, Quality};
use ve_time::{Time, TimeRange};

/// What an export is encoded as. Video is Rec.709 at the sequence's size
/// and rate; audio is AAC, 48 kHz stereo.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportPreset {
    /// H.264, about 20 Mb/s at 1080p: plays everywhere.
    H264Mp4,
    /// H.264, about 50 Mb/s at 1080p: for uploading to sites that encode
    /// again (each generation loses less).
    H264Mp4High,
    /// HEVC, 10-bit where the encoder can, about 12 Mb/s at 1080p.
    HevcMp4,
    /// HEVC, about 30 Mb/s at 1080p.
    HevcMp4High,
    /// ProRes 422 Proxy: offline edits, reviews.
    ProResProxy,
    /// ProRes 422 LT.
    ProResLt,
    /// ProRes 422.
    ProRes422,
    /// ProRes 422 HQ: the master.
    ProResMov,
    /// ProRes 4444: full-resolution colour (4:4:4) for grading and effects
    /// work elsewhere.
    ProRes4444,
    /// A proxy: small H.264 for smooth previews (not offered as an export).
    Proxy,
}

impl ExportPreset {
    /// The presets offered for export, in the order shown.
    pub const ALL: [ExportPreset; 9] = [
        ExportPreset::H264Mp4,
        ExportPreset::H264Mp4High,
        ExportPreset::HevcMp4,
        ExportPreset::HevcMp4High,
        ExportPreset::ProResProxy,
        ExportPreset::ProResLt,
        ExportPreset::ProRes422,
        ExportPreset::ProResMov,
        ExportPreset::ProRes4444,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ExportPreset::H264Mp4 => "H.264 (MP4)",
            ExportPreset::H264Mp4High => "H.264, high bitrate (MP4)",
            ExportPreset::HevcMp4 => "HEVC (MP4)",
            ExportPreset::HevcMp4High => "HEVC, high bitrate (MP4)",
            ExportPreset::ProResProxy => "Apple ProRes 422 Proxy (MOV)",
            ExportPreset::ProResLt => "Apple ProRes 422 LT (MOV)",
            ExportPreset::ProRes422 => "Apple ProRes 422 (MOV)",
            ExportPreset::ProResMov => "Apple ProRes 422 HQ (MOV)",
            ExportPreset::ProRes4444 => "Apple ProRes 4444 (MOV)",
            ExportPreset::Proxy => "Proxy (H.264)",
        }
    }

    pub fn extension(self) -> &'static str {
        match self.codec() {
            "prores" => "mov",
            _ => "mp4",
        }
    }

    fn codec(self) -> &'static str {
        match self {
            ExportPreset::H264Mp4 | ExportPreset::H264Mp4High | ExportPreset::Proxy => "h264",
            ExportPreset::HevcMp4 | ExportPreset::HevcMp4High => "hevc",
            ExportPreset::ProResProxy | ExportPreset::ProResLt | ExportPreset::ProRes422 | ExportPreset::ProResMov | ExportPreset::ProRes4444 => {
                "prores"
            }
        }
    }

    /// The codec profile (ProRes' flavour); `None` for the codec's default.
    fn profile(self) -> Option<&'static str> {
        match self {
            ExportPreset::ProResProxy => Some("proxy"),
            ExportPreset::ProResLt => Some("lt"),
            ExportPreset::ProRes422 => Some("standard"),
            ExportPreset::ProResMov => Some("hq"),
            ExportPreset::ProRes4444 => Some("4444"),
            _ => None,
        }
    }

    /// The video bitrate for a `width`×`height` picture at `fps`, for the
    /// codecs that take one (ProRes sets its own by profile).
    pub fn video_bitrate(self, width: u32, height: u32, fps: f64) -> Option<u64> {
        let pixels = width as f64 * height as f64;
        let per_pixel = match self {
            ExportPreset::H264Mp4 => 10.0,
            ExportPreset::H264Mp4High => 24.0,
            ExportPreset::HevcMp4 => 6.0,
            ExportPreset::HevcMp4High => 15.0,
            // Proxies: about 0.12 bits a pixel — light to decode, fine to cut with.
            ExportPreset::Proxy => return Some((pixels * fps * 0.12) as u64),
            _ => return None,
        };
        Some((pixels * per_pixel) as u64)
    }

    /// Whether it can hold HDR: ten bits or more.
    pub fn holds_hdr(self) -> bool {
        matches!(self.codec(), "hevc" | "prores")
    }

    /// One line for the export dialog: what this preset makes of a
    /// `width`×`height` sequence at `fps`.
    pub fn summary(self, width: u32, height: u32, fps: f64) -> String {
        if let Some(b) = self.video_bitrate(width, height, fps) {
            let depth = if self.codec() == "hevc" { "10-bit where this machine's encoder can, else 8-bit" } else { "8-bit" };
            return format!("About {:.0} Mb/s, {depth} 4:2:0.", b as f64 / 1e6);
        }
        match self {
            ExportPreset::ProRes4444 => "10-bit 4:4:4, intra-frame: large files.".into(),
            _ => "10-bit 4:2:2, intra-frame: large files, light to edit.".into(),
        }
    }
}

/// The colour an export is made in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExportColor(pub OutputColor);

impl ExportColor {
    pub const ALL: [ExportColor; 3] = [ExportColor(OutputColor::Rec709), ExportColor(OutputColor::Hlg), ExportColor(OutputColor::Pq)];

    pub fn label(self) -> &'static str {
        match self.0 {
            OutputColor::Rec709 => "Standard (Rec.709)",
            OutputColor::Hlg => "HDR (HLG)",
            OutputColor::Pq => "HDR10 (PQ)",
        }
    }

    /// Who it is for.
    pub fn about(self) -> &'static str {
        match self.0 {
            OutputColor::Rec709 => "For every screen. Highlights of HDR footage are rolled off to white, as the monitor shows them.",
            OutputColor::Hlg => "For phones, YouTube and broadcast. Also fair on screens without HDR. Highlights go up to 1000 cd/m².",
            OutputColor::Pq => "For HDR televisions, streaming and mastering. Highlights are kept at their exact brightness.",
        }
    }
}

/// What an export does with the sequence's captions (the tracks that are
/// switched on). Captions inside a nested sequence are part of its picture
/// and always drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExportCaptions {
    /// Drawn into the picture, as the monitor shows them.
    #[default]
    Burn,
    /// A file beside the video for each track, which players and sites load
    /// with it; the picture is left clean.
    File(crate::CaptionFormat),
    /// Left out.
    None,
}

impl ExportCaptions {
    pub const ALL: [ExportCaptions; 4] =
        [ExportCaptions::Burn, ExportCaptions::File(crate::CaptionFormat::Srt), ExportCaptions::File(crate::CaptionFormat::Vtt), ExportCaptions::None];

    pub fn label(self) -> &'static str {
        match self {
            ExportCaptions::Burn => "Burn into the video",
            ExportCaptions::File(crate::CaptionFormat::Srt) => "Separate SRT file",
            ExportCaptions::File(crate::CaptionFormat::Vtt) => "Separate WebVTT file",
            ExportCaptions::None => "Leave out",
        }
    }

    /// The project as this export draws it.
    pub(crate) fn picture_of(self, project: Snapshot) -> Snapshot {
        let Some(seq) = project.active().filter(|_| self != ExportCaptions::Burn) else { return project };
        let mut seq = (**seq).clone();
        for t in seq.tracks.iter_mut().filter(|t| t.kind == TrackKind::Caption) {
            Arc::make_mut(t).enabled = false;
        }
        let mut p = (*project).clone();
        p.sequences.insert(seq.id, Arc::new(seq));
        Arc::new(p)
    }

    /// Write the caption files that go with a video exported to `out`:
    /// "film.srt" — or "film.en.srt", when the track's language is known, and
    /// "film.C2.srt" when several tracks would be called the same. Files that
    /// hold something else are never replaced. Returns what they are called.
    pub(crate) fn write_files(self, project: &Project, storage: &dyn Storage, out: &MediaRef) -> Result<Vec<String>, String> {
        let (ExportCaptions::File(format), Some(seq)) = (self, project.active()) else { return Ok(Vec::new()) };
        let rate = seq.format.rate;
        let marked = seq.marks.range(seq.duration());
        // The video starts on a frame; so do its captions' times.
        let range = TimeRange::from_bounds(rate.frame_to_time(marked.start.to_frame(rate)), marked.end());
        let tracks: Vec<_> = seq.tracks.iter().filter(|t| t.kind == TrackKind::Caption && t.enabled && !t.clips.is_empty()).collect();
        let language = |t: &Track| t.captions.as_ref().map(|c| c.language.trim().replace(['/', '\\', ':'], "-")).unwrap_or_default();
        let mut names = Vec::new();
        for t in &tracks {
            let lang = language(t);
            let alone = tracks.iter().filter(|o| language(o) == lang).count() == 1;
            let tag = match (lang.is_empty(), alone) {
                (true, true) => String::new(),
                (true, false) => format!("{}.", t.name),
                (false, true) => format!("{lang}."),
                (false, false) => format!("{}.{lang}.", t.name),
            };
            let style = t.captions.as_ref().map(|c| c.style.place).unwrap_or_default();
            let text = crate::captions::write(&crate::captions::within(crate::captions::cues(t), range), format, style);
            let mut n = 1;
            let to = loop {
                let ext = if n == 1 { format!("{tag}{}", format.extension()) } else { format!("{n}.{tag}{}", format.extension()) };
                let to = storage.beside(out, &ext).ok_or("caption files cannot be written there")?;
                if storage.resolve(&to).is_err() || holds(storage, &to, &text) {
                    break to;
                }
                n += 1;
            };
            storage.write_atomic(&to, text.as_bytes()).map_err(|e| e.to_string())?;
            names.push(storage.display_name(&to));
        }
        Ok(names)
    }
}

/// Whether `file` already is exactly `text`.
fn holds(storage: &dyn Storage, file: &MediaRef, text: &str) -> bool {
    use std::io::Read;
    let mut old = Vec::new();
    let Ok(r) = storage.open_read(file) else { return false };
    r.take(text.len() as u64 + 1).read_to_end(&mut old).is_ok() && old == text.as_bytes()
}

/// A running export, shared with whoever shows its progress.
pub struct ExportState {
    pub name: String,
    /// The first sequence frame exported (the in point's).
    pub first: i64,
    pub total: u64,
    done: AtomicU64,
    cancel: AtomicBool,
    /// Paused by the user, or held while the editor plays (the job system):
    /// the export waits between frames, using nothing.
    paused: AtomicBool,
    held: AtomicBool,
    /// The app is in the background, where the OS allows it no GPU: the
    /// export leaves the GPU and the encoder, and is then `parked`.
    suspended: AtomicBool,
    parked: AtomicBool,
    /// Called as frames are done.
    on_progress: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>,
    gate: Mutex<()>,
    wake: std::sync::Condvar,
    result: Mutex<Option<Result<(), String>>>,
}

impl ExportState {
    pub fn progress(&self) -> f32 {
        self.done.load(Ordering::Relaxed) as f32 / self.total.max(1) as f32
    }

    pub fn cancel(&self) {
        self.signal(&self.cancel, true);
    }

    pub fn set_paused(&self, on: bool) {
        self.signal(&self.paused, on);
    }

    /// Hold the export while the editor plays back (resumes when it stops).
    pub fn set_held(&self, on: bool) {
        self.signal(&self.held, on);
    }

    /// The app went to the background (or came back). See [`Self::wait_parked`].
    pub fn set_suspended(&self, on: bool) {
        self.signal(&self.suspended, on);
    }

    /// Wait until a suspended export has left the GPU and the encoder (or
    /// has ended). False if it had not by `until`.
    pub fn wait_parked(&self, until: std::time::Instant) -> bool {
        let g = self.gate.lock().unwrap();
        let left = until.saturating_duration_since(std::time::Instant::now());
        let busy = |_: &mut ()| self.suspended.load(Ordering::Relaxed) && !self.parked.load(Ordering::Relaxed) && self.result().is_none();
        !self.wake.wait_timeout_while(g, left, busy).unwrap().1.timed_out()
    }

    pub(crate) fn on_progress(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.on_progress.set(Box::new(f));
    }

    /// Set a flag the export thread waits on. Under the gate's lock: set
    /// between the waiter's check and its sleep, the wake would be lost and
    /// a resumed export would sleep on for good.
    fn signal(&self, flag: &AtomicBool, on: bool) {
        let _g = self.gate.lock().unwrap();
        flag.store(on, Ordering::Relaxed);
        self.wake.notify_all();
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed) || self.held.load(Ordering::Relaxed)
    }

    /// Between frames: sleep (no timer) while paused, held or suspended.
    /// Before it sleeps suspended, `park` lets go of what the OS takes away.
    /// Returns whether it parked.
    fn gate(&self, mut park: impl FnMut() -> Result<(), String>) -> Result<bool, String> {
        let mut parked = false;
        let mut g = self.gate.lock().unwrap();
        loop {
            let suspended = self.suspended.load(Ordering::Relaxed);
            if self.cancel.load(Ordering::Relaxed) || !(suspended || self.is_paused()) {
                self.parked.store(false, Ordering::Relaxed);
                return Ok(parked);
            }
            if suspended && !self.parked.load(Ordering::Relaxed) {
                drop(g);
                park()?;
                parked = true;
                g = self.gate.lock().unwrap();
                self.parked.store(true, Ordering::Relaxed);
                self.wake.notify_all();
                continue; // it may have come back meanwhile
            }
            g = self.wake.wait(g).unwrap();
        }
    }

    /// Whether the next [`Self::gate`] would sleep.
    fn must_wait(&self) -> bool {
        (self.is_paused() || self.suspended.load(Ordering::Relaxed)) && !self.cancel.load(Ordering::Relaxed)
    }

    /// Block until the export has finished (or failed, or was cancelled).
    pub fn wait(&self) -> Result<(), String> {
        let mut g = self.gate.lock().unwrap();
        loop {
            if let Some(r) = self.result() {
                return r;
            }
            g = self.wake.wait(g).unwrap();
        }
    }

    /// `Some` once finished (or failed, or cancelled).
    pub fn result(&self) -> Option<Result<(), String>> {
        self.result.lock().unwrap().clone()
    }
}

const SAMPLE_RATE: u32 = 48_000;

/// Decoder sessions per source. Measured (`ve bench --jobs`, M4 Pro, UHD
/// H.264 through VideoToolbox): one session 128 fps, three 335 fps.
const DECODE_LANES: usize = 3;

/// How long to wait for one decoded frame before giving up.
const FRAME_TIMEOUT: Duration = Duration::from_secs(20);

impl ExportState {
    /// The export of `project`'s active sequence to `out`, not started yet:
    /// whoever starts it can pause, hold or cancel it first.
    pub(crate) fn new(project: &Snapshot, platform: &Platform, out: &MediaRef) -> Arc<ExportState> {
        let seq = project.active();
        let rate = seq.map(|s| s.format.rate).unwrap_or(ve_time::Rate::FPS_24);
        // The in/out range when set, else the whole sequence: every frame that
        // touches it.
        let range = seq.map(|s| s.marks.range(s.duration())).unwrap_or_default();
        let first = range.start.to_frame(rate);
        let total = if range.duration > Time::ZERO { ((range.end() - Time(1)).to_frame(rate) - first + 1) as u64 } else { 0 };
        Arc::new(ExportState {
            name: platform.storage.display_name(out),
            first,
            total,
            done: AtomicU64::new(0),
            cancel: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            held: AtomicBool::new(false),
            suspended: AtomicBool::new(false),
            parked: AtomicBool::new(false),
            on_progress: Default::default(),
            gate: Mutex::new(()),
            wake: std::sync::Condvar::new(),
            result: Mutex::new(None),
        })
    }
}

/// Start exporting `project`'s active sequence to `out`.
pub fn start(
    project: Snapshot,
    platform: Platform,
    registry: Arc<Registry>,
    gpu: (wgpu::Device, wgpu::Queue),
    preset: ExportPreset,
    out: MediaRef,
    importer: Option<Arc<dyn ve_render::TextureImporter>>,
) -> Arc<ExportState> {
    let state = ExportState::new(&project, &platform, &out);
    launch(state.clone(), project, platform, registry, gpu, preset, ExportColor::default(), out, importer, Box::new(|| {}));
    state
}

/// Run `state`'s export on its own thread; `done` is called once its
/// result is set.
#[allow(clippy::too_many_arguments)]
pub(crate) fn launch(
    st: Arc<ExportState>,
    project: Snapshot,
    platform: Platform,
    registry: Arc<Registry>,
    gpu: (wgpu::Device, wgpu::Queue),
    preset: ExportPreset,
    color: ExportColor,
    out: MediaRef,
    importer: Option<Arc<dyn ve_render::TextureImporter>>,
    done: Box<dyn FnOnce() + Send>,
) {
    std::thread::Builder::new()
        .name("ve-export".into())
        .spawn(move || {
            let memory = platform.capabilities().memory_budget as usize;
            let gpu_frames = importer.is_some();
            let decoders = || {
                let pool = VideoPool::new(platform.storage.clone(), platform.media.clone(), memory / 8);
                // Several decoder sessions per source, a span each: a hardware
                // decoder is limited by the time each frame takes, not by the
                // hardware. The spans they decode ahead need memory to run side
                // by side; export is the one thing running, so half the budget.
                pool.set_lanes(DECODE_LANES, memory / 2);
                pool.set_gpu_frames(gpu_frames);
                pool
            };
            // A panic in here (a GPU validation error, a codec bug) must still
            // end the export, or whoever shows its progress waits forever.
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&project, &platform, &registry, &decoders, &gpu, preset, color, &out, &st, importer)))
                .unwrap_or_else(|p| {
                    let why = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()));
                    Err(format!("export failed unexpectedly: {}", why.unwrap_or_default()))
                });
            if r.is_err() || st.cancel.load(Ordering::Relaxed) {
                // Leave no half-written file behind.
                if let Ok(res) = platform.storage.resolve_new(&out) {
                    if let Some(p) = res.path {
                        let _ = std::fs::remove_file(p);
                    }
                }
            }
            let r = if st.cancel.load(Ordering::Relaxed) { Err("cancelled".into()) } else { r };
            *st.result.lock().unwrap() = Some(r);
            {
                let _g = st.gate.lock().unwrap();
                st.wake.notify_all();
            }
            done();
        })
        .expect("export thread");
}

#[allow(clippy::too_many_arguments)]
fn run(
    project: &Snapshot,
    platform: &Platform,
    registry: &Registry,
    decoders: &dyn Fn() -> Arc<VideoPool>,
    (device, queue): &(wgpu::Device, wgpu::Queue),
    preset: ExportPreset,
    color: ExportColor,
    out: &MediaRef,
    state: &ExportState,
    importer: Option<Arc<dyn ve_render::TextureImporter>>,
) -> Result<(), String> {
    let seq = project.active().cloned().ok_or("no sequence to export")?;
    if state.total == 0 {
        return Err("the sequence is empty".into());
    }
    // A machine left alone to export must not fall asleep over it; one
    // whose export is paused may.
    let keep_awake = || platform.system.keep_awake("Exporting video");
    let mut awake = keep_awake();
    let mut pool = Some(decoders());
    let f = &seq.format;
    if color.0.is_hdr() && !preset.holds_hdr() {
        return Err(format!("{} cannot hold HDR: choose HEVC or ProRes.", preset.label()));
    }
    let settings = EncoderSettings {
        color: color.0,
        video_codec: preset.codec().into(),
        audio_codec: "aac".into(),
        container: preset.extension().into(),
        width: f.width,
        height: f.height,
        rate: f.rate,
        sample_rate: SAMPLE_RATE,
        channels: 2,
        video_bitrate: preset.video_bitrate(f.width, f.height, f.rate.as_f64()),
        profile: preset.profile().map(Into::into),
        prefer_hardware: true,
    };
    let target = platform.storage.resolve_new(out).map_err(|e| e.to_string())?;
    let mut enc = match platform.media.open_encoder(&target, &settings) {
        Ok(enc) => enc,
        // A proxy only has to play here: where no H.264 encoder exists (an
        // LGPL build has no x264; no GPU encoder), MPEG-4 Part 2 does.
        Err(ve_ports::MediaError::Unsupported(_)) if preset == ExportPreset::Proxy => {
            let mpeg4 = EncoderSettings { video_codec: "mpeg4".into(), prefer_hardware: false, ..settings.clone() };
            platform.media.open_encoder(&target, &mpeg4).map_err(|e| e.to_string())?
        }
        Err(e) => return Err(e.to_string()),
    };
    let mut comp = Compositor::new(device);
    comp.set_importer(importer);
    // 16 bits per channel out of the compositor: 10-bit codecs get 10 real
    // bits, 8-bit ones are rounded from the full picture, not the monitor's.
    comp.set_deep_output(true);
    comp.set_output_color(color.0);
    let mut mixer = Mixer::new(platform.storage.clone(), platform.media.clone(), SAMPLE_RATE);
    if let Some(p) = registry.audio_plugins() {
        mixer.set_plugins(p);
    }
    let samples_at = |t: Time| (t.ticks() as i128 * SAMPLE_RATE as i128 / ve_time::TICKS_PER_SECOND as i128) as usize;
    let mut audio = Vec::new();
    let frame_duration = f.rate.frame_duration();
    let encode = |enc: &mut dyn ve_ports::Encoder, rb: ve_render::Readback, at: Time| -> Result<(), String> {
        let bpp = rb.bytes_per_pixel() as usize;
        let (w, h, px) = rb.finish(device).ok_or("could not read the rendered frame")?;
        enc.push_video(VideoFrame {
            pts: at,
            duration: frame_duration,
            width: w,
            height: h,
            format: if bpp == 8 { PixelFormat::Rgba16 } else { PixelFormat::Rgba8 },
            color: ColorTags::default(),
            data: FrameData::Cpu { planes: vec![px], strides: vec![w as usize * bpp] },
        })
        .map_err(|e| e.to_string())
    };
    let mut pending: Option<(ve_render::Readback, Time)> = None;
    for i in 0..state.total {
        if state.must_wait() {
            drop(awake.take());
            let parked = state.gate(|| {
                // Out of the GPU, the decoders and the encoder, with every
                // frame so far written: the OS takes all three away.
                pool = None;
                if let Some((prev, at)) = pending.take() {
                    encode(&mut *enc, prev, at)?;
                }
                enc.suspend().map_err(|e| e.to_string())
            })?;
            if parked {
                pool = Some(decoders());
            }
            awake = keep_awake();
        }
        let pool = pool.as_ref().expect("decoders");
        if state.cancel.load(Ordering::Relaxed) {
            return Err("cancelled".into());
        }
        let t = f.rate.frame_to_time(state.first + i as i64);
        let plan = ve_render::evaluate(&seq, t, Quality::FULL);
        crate::frame::prefetch(project, t, Time::from_seconds(1), false, pool);
        let frame = crate::frame::resolve(project, plan, registry, pool, Some(FRAME_TIMEOUT));
        if let Some(why) = frame.missing.first() {
            let tc = ve_time::Timecode::from_time(t, f.rate, f.rate.is_drop_frame_rate());
            return Err(format!("frame {tc}: {why}"));
        }
        comp.render(device, queue, &frame.plan, &frame.layers, frame.seq_size, frame.space);
        // Pipelined: this frame's pixels come back while the next renders,
        // and the previous frame is encoded meanwhile.
        let rb = comp.start_readback(device, queue).ok_or("could not read the rendered frame")?;
        if let Some((prev, at)) = pending.replace((rb, t)) {
            encode(&mut *enc, prev, at)?;
        }
        // This frame's share of the audio, counted in whole samples from zero.
        let next = f.rate.frame_to_time(state.first + i as i64 + 1);
        let n = samples_at(next) - samples_at(t);
        audio.resize(n * 2, 0.0);
        mixer.render(project, &seq, t, &mut audio);
        enc.push_audio(AudioBlock { pts: t, sample_rate: SAMPLE_RATE, channels: 2, samples: audio.clone() }).map_err(|e| e.to_string())?;
        state.done.store(i + 1, Ordering::Relaxed);
        if let Some(f) = state.on_progress.get() {
            f();
        }
    }
    if let Some((last, at)) = pending.take() {
        encode(&mut *enc, last, at)?;
    }
    let r = enc.finish().map_err(|e| e.to_string());
    drop(awake);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every offered preset names a container its codec fits, and the dialog
    /// can describe it; ProRes takes no bitrate (its profile sets one).
    #[test]
    fn presets_are_consistent() {
        for p in ExportPreset::ALL {
            assert_eq!(p.extension(), if p.codec() == "prores" { "mov" } else { "mp4" }, "{p:?}");
            assert_eq!(p.video_bitrate(1920, 1080, 25.0).is_none(), p.codec() == "prores", "{p:?}");
            assert_eq!(p.profile().is_some(), p.codec() == "prores", "{p:?}");
            assert!(!p.summary(1920, 1080, 25.0).is_empty());
        }
        assert!(!ExportPreset::ALL.contains(&ExportPreset::Proxy), "proxies are not offered as an export");
        let labels: std::collections::HashSet<_> = ExportPreset::ALL.iter().map(|p| p.label()).collect();
        assert_eq!(labels.len(), ExportPreset::ALL.len(), "every preset has its own name");
        assert_eq!(ExportPreset::H264Mp4.summary(1920, 1080, 25.0), "About 21 Mb/s, 8-bit 4:2:0.");
    }
}
