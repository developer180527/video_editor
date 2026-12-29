//! Masks that follow what they cover: a mask's position — and turn, and
//! size — keyframed on every frame, from the playhead to an end of its clip.
//!
//! [`Tracking`] runs on a thread of its own, with decoders of its own; the
//! engine then makes one edit of what it found, on the project as it is by
//! then. Stopped or lost part-way, what it found so far is kept.
//!
//! A clip of a file is read straight from the file, before any effect. What
//! an adjustment layer covers, or a nested sequence shows, is rendered.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use ve_media::{Luma, LumaReader, Tracker, VideoPool};
use ve_model::*;
use ve_plugin_host::{intrinsic, Registry};
use ve_ports::Platform;
use ve_render::{Compositor, Quality};
use ve_time::Time;

use crate::{Command, JobContext};

/// What of a mask follows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TrackMethod {
    Position,
    PositionRotation,
    /// Position, rotation and size.
    #[default]
    All,
}

impl TrackMethod {
    pub const ALL: [TrackMethod; 3] = [TrackMethod::Position, TrackMethod::PositionRotation, TrackMethod::All];

    pub fn label(self) -> &'static str {
        match self {
            TrackMethod::Position => "Position",
            TrackMethod::PositionRotation => "Position & Rotation",
            TrackMethod::All => "Position, Scale & Rotation",
        }
    }
}

/// Which mask, from where, which way.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackRequest {
    pub clip: ClipId,
    pub effect: EffectId,
    pub mask: MaskId,
    /// Sequence time: where the mask is now over what it is to follow.
    pub from: Time,
    pub backwards: bool,
    pub method: TrackMethod,
}

/// How a tracking ended.
#[derive(Clone, Debug, PartialEq)]
pub enum TrackEnd {
    /// It reached the end of the clip (or its start).
    Done,
    Stopped,
    /// It lost what it followed after this moment (sequence time).
    Lost,
    Failed(String),
}

/// What tracking found: where the mask is at each moment (clip time).
struct Found {
    places: Vec<(Time, MaskPlace)>,
    end: TrackEnd,
}

/// A tracking under way.
pub struct Tracking {
    pub request: TrackRequest,
    /// The clip as it was then: it must not have been slipped or retimed by
    /// the time it is done.
    clip: Arc<Clip>,
    going: Going,
    found: Mutex<Option<Found>>,
}

/// How far some work on a thread of its own is, and the way to end it.
pub(crate) struct Going {
    total: u64,
    done: AtomicU64,
    stop: AtomicBool,
    over: (Mutex<bool>, Condvar),
}

impl Going {
    pub fn new(total: usize) -> Going {
        Going { total: total as u64, done: AtomicU64::new(0), stop: AtomicBool::new(false), over: Default::default() }
    }

    pub fn progress(&self) -> f32 {
        self.done.load(Ordering::Relaxed) as f32 / self.total.max(1) as f32
    }

    pub fn step(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub fn is_over(&self) {
        *self.over.0.lock().unwrap() = true;
        self.over.1.notify_all();
    }

    pub fn wait_over(&self, until: std::time::Instant) -> bool {
        let g = self.over.0.lock().unwrap();
        let left = until.saturating_duration_since(std::time::Instant::now());
        !self.over.1.wait_timeout_while(g, left, |over| !*over).unwrap().1.timed_out()
    }
}

/// How long to wait for one picture.
const FRAME_TIMEOUT: Duration = Duration::from_secs(20);

impl Tracking {
    pub fn progress(&self) -> f32 {
        self.going.progress()
    }

    /// End it here; what it found is kept.
    pub fn stop(&self) {
        self.going.stop();
    }

    /// Wait until its thread has let go of decoders and GPU. False if it had
    /// not by `until`.
    pub(crate) fn wait_over(&self, until: std::time::Instant) -> bool {
        self.going.wait_over(until)
    }

    /// Start following; `done` is called when it is over.
    pub(crate) fn start(
        project: Snapshot,
        plugins: Arc<Registry>,
        platform: Platform,
        gpu: Option<JobContext>,
        request: TrackRequest,
        done: impl FnOnce(Arc<Tracking>) + Send + 'static,
    ) -> Result<Arc<Tracking>, String> {
        let (seq, _, clip) = project.find_clip(request.clip).ok_or("the clip is gone")?;
        let (rate, range) = (seq.format.rate, clip.timeline_range());
        if !range.contains(request.from) {
            return Err("Put the playhead over the clip first.".into());
        }
        let effect = clip.effects.iter().find(|e| e.id == request.effect).ok_or("the effect is gone")?;
        let mask = effect.masks.iter().find(|m| m.id == request.mask).ok_or("the mask is gone")?.clone();
        // The moments of the frames the clip shows, from here to its end.
        let first = request.from.to_frame(rate);
        let mut times = vec![request.from];
        let mut i = first;
        loop {
            i += if request.backwards { -1 } else { 1 };
            let t = rate.frame_to_time(i);
            if !range.contains(t) {
                break;
            }
            times.push(t);
        }
        if request.backwards && times.last() != Some(&range.start) {
            times.push(range.start);
        }
        if times.len() < 2 {
            return Err(format!("The clip {} here.", if request.backwards { "starts" } else { "ends" }));
        }
        let from = mask.place(|k| effect.params.get(k).map(|p| p.value_at(request.from - range.start)));
        if matches!(&clip.source, ClipSource::Generator { plugin } if plugin.id != intrinsic::ADJUSTMENT) || matches!(clip.source, ClipSource::Caption { .. }) {
            return Err("There is no footage in this clip to follow.".into());
        }
        let me = Arc::new(Tracking {
            clip: clip.clone(),
            going: Going::new(times.len() - 1),
            found: Mutex::new(None),
            request,
        });
        let (t, project) = (me.clone(), project.clone());
        let start = range.start;
        let awake = platform.system.keep_awake("Tracking");
        std::thread::Builder::new()
            .name("ve-track".into())
            .spawn(move || {
                let mut places = Vec::with_capacity(times.len());
                // (A panic — a codec's, a GPU error — must end it too.)
                let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let (seq, ti, clip) = project.find_clip(t.request.clip).expect("found above");
                    match Pictures::open(&project, seq, ti, clip, plugins, &platform, gpu, PICTURE, from.size[0].max(from.size[1])) {
                        Ok(mut p) => t.follow(&mut p, &mask, from, &times, start, &mut places),
                        Err(e) => TrackEnd::Failed(e),
                    }
                }))
                    .unwrap_or_else(|_| TrackEnd::Failed("tracking failed unexpectedly".into()));
                drop(awake);
                *t.found.lock().unwrap() = Some(Found { places, end });
                t.going.is_over();
                done(t);
            })
            .map_err(|e| e.to_string())?;
        Ok(me)
    }

    fn follow(&self, pictures: &mut Pictures, mask: &Mask, from: MaskPlace, times: &[Time], start: Time, places: &mut Vec<(Time, MaskPlace)>) -> TrackEnd {
        let r = &self.request;
        let mut read = |t: Time| pictures.at(t, r.backwards);
        let (first, unit) = match read(times[0]) {
            Ok(f) => f,
            Err(e) => return TrackEnd::Failed(e),
        };
        let Some(mut tracker) = Tracker::new(first, &mask.outline(&from), unit) else {
            return TrackEnd::Failed("There is too little detail inside the mask to follow. Try a larger one, or one around an edge or a pattern.".into());
        };
        places.push((times[0] - start, from));
        let mut rotation = from.rotation;
        for t in &times[1..] {
            if self.going.stopped() {
                return TrackEnd::Stopped;
            }
            let frame = match read(*t) {
                Ok(f) => f.0,
                Err(e) => return TrackEnd::Failed(e),
            };
            let Some(m) = tracker.next(frame) else { return TrackEnd::Lost };
            let mut at = from;
            at.center = m.point(from.center);
            if r.method != TrackMethod::Position {
                // On from the last frame's, not back round past 180°.
                let turned = from.rotation + m.rotation();
                rotation = turned + ((rotation - turned) / 360.0).round() * 360.0;
                at.rotation = rotation;
            }
            if r.method == TrackMethod::All {
                at.size = from.size.map(|v| v * m.scale());
            }
            places.push((*t - start, at));
            self.going.step();
        }
        TrackEnd::Done
    }

    /// How it ended, and the last moment it knows of (sequence time).
    pub(crate) fn end(&self) -> (TrackEnd, Option<Time>) {
        let g = self.found.lock().unwrap();
        let Some(f) = g.as_ref() else { return (TrackEnd::Stopped, None) };
        (f.end.clone(), f.places.last().map(|p| self.clip.timeline_start + p.0))
    }

    /// The edit that puts what was found into `project`; `None` when that is
    /// nothing. Keyframes outside the stretch tracked stay.
    pub(crate) fn edit(&self, project: &Project) -> Result<Option<Command>, String> {
        let g = self.found.lock().unwrap();
        let Some(f) = g.as_ref().filter(|f| f.places.len() > 1) else { return Ok(None) };
        let r = &self.request;
        let gone = "The clip was changed while its mask was tracked. Track it again.";
        let (_, _, clip) = project.find_clip(r.clip).ok_or(gone)?;
        if clip.source != self.clip.source || clip.source_range.start != self.clip.source_range.start || clip.retime != self.clip.retime {
            return Err(gone.into());
        }
        let e = clip.effects.iter().find(|e| e.id == r.effect).ok_or(gone)?;
        let mask = e.masks.iter().find(|m| m.id == r.mask).ok_or(gone)?;
        let mut places: Vec<_> = f.places.iter().collect();
        if r.backwards {
            places.reverse();
        }
        type Get = fn(&MaskPlace) -> Value;
        let round = |v: Value| {
            let r = |v: f64| (v * 100.0).round() / 100.0;
            match v {
                Value::Vec2(v) => Value::Vec2(v.map(r)),
                Value::Float(v) => Value::Float(r(v)),
                v => v,
            }
        };
        let mut what: Vec<(&str, Get)> = vec![("center", |p| Value::Vec2(p.center))];
        if r.method != TrackMethod::Position {
            what.push(("rotation", |p| Value::Float(p.rotation)));
        }
        if r.method == TrackMethod::All {
            what.push(("size", |p| Value::Vec2(p.size)));
        }
        let (lo, hi) = (places[0].0, places[places.len() - 1].0);
        let commands = what
            .into_iter()
            .map(|(name, get)| {
                let param = mask.param(name);
                let mut keys: Vec<Keyframe> = match e.params.get(&param) {
                    Some(Param::Animated(k)) => k.iter().filter(|k| k.time < lo || k.time > hi).cloned().collect(),
                    _ => Vec::new(),
                };
                let at = keys.partition_point(|k| k.time < lo);
                keys.splice(at..at, places.iter().map(|(t, p)| Keyframe { time: *t, value: round(get(p)), interp: Interp::Linear }));
                Command::SetEffectParam { clip: r.clip, effect: r.effect, param, value: Some(Param::Animated(keys)) }
            })
            .collect();
        Ok(Some(Command::Batch { label: "Track Mask".into(), commands }))
    }
}

/// The pictures a mask lies on, by sequence time, and what one of their
/// pixels is in the picture's own.
pub(crate) enum Pictures {
    File { reader: Box<LumaReader>, clip: Arc<Clip>, unit: [f64; 2] },
    Rendered(Box<Rendered>),
}

pub(crate) struct Rendered {
    /// Its active sequence is what is rendered.
    project: Project,
    plugins: Arc<Registry>,
    pool: Arc<VideoPool>,
    gpu: (wgpu::Device, wgpu::Queue),
    comp: Compositor,
    /// The nested clip, whose own time is shown; else sequence time is.
    nested: Option<Arc<Clip>>,
    quality: Quality,
    size: (u32, u32),
}

/// Pictures are looked at no longer than this, and the mask no longer than
/// that: finer shows nothing more, only slower.
const PICTURE: f64 = 1920.0;
const MASK: f64 = 320.0;

impl Pictures {
    #[allow(clippy::too_many_arguments)]
    /// `longest`: pictures are looked at no longer than this; `mask`: how
    /// long what is followed in them is.
    pub fn open(project: &Project, seq: &Sequence, track: usize, clip: &Arc<Clip>, plugins: Arc<Registry>, platform: &Platform, gpu: Option<JobContext>, longest: f64, mask: f64) -> Result<Pictures, String> {
        let shrink = |long: f64, mask: f64| {
            let mut s = 1;
            while (long / s as f64 > longest || mask / s as f64 > MASK) && s < 32 {
                s *= 2;
            }
            s
        };
        let (project, nested, size) = match &clip.source {
            ClipSource::Asset { asset, .. } => {
                let a = project.assets.get(asset).ok_or("its media is gone")?;
                let v = a.info.as_ref().and_then(|i| i.video.as_ref()).ok_or("the clip has no picture")?;
                let media = platform.storage.resolve(&a.media).map_err(|e| format!("{}: {e}", a.name))?;
                let decoder = platform.media.open_video(&media).map_err(|e| format!("{}: {e}", a.name))?;
                let (w, h) = v.display_size();
                // Stored pixels are upright ones but for a turn, and for
                // their aspect.
                let (sw, sh) = if v.turned() { (v.height, v.width) } else { (v.width, v.height) };
                let per = [w as f64 / sw.max(1) as f64, h as f64 / sh.max(1) as f64];
                let s = shrink(sw.max(sh) as f64, mask / per[0].max(per[1]));
                let reader = LumaReader::new(decoder, media, (v.width, v.height), v.rate.frame_duration(), s, v.rotation);
                return Ok(Pictures::File { reader: Box::new(reader), clip: clip.clone(), unit: per.map(|p| p * s as f64) });
            }
            ClipSource::Sequence { sequence, angle } => {
                let mut nest = (**project.sequences.get(sequence).ok_or("the nested sequence is gone")?).clone();
                if let Some(a) = angle {
                    let chosen = nest.tracks.iter().filter(|t| t.kind == TrackKind::Video).nth(*a as usize).map(|t| t.id);
                    nest.tracks.retain(|t| Some(t.id) == chosen);
                }
                let size = (nest.format.width, nest.format.height);
                (showing(project, nest), Some(clip.clone()), size)
            }
            ClipSource::Generator { plugin } if plugin.id == intrinsic::ADJUSTMENT => {
                let mut under = seq.clone();
                under.tracks = seq.tracks.iter().take(track).filter(|t| t.kind == TrackKind::Video).cloned().collect();
                (showing(project, under), None, (seq.format.width, seq.format.height))
            }
            _ => return Err("There is no footage in this clip to follow.".into()),
        };
        let gpu = gpu.ok_or("the graphics processor is not ready yet")?;
        let s = shrink(size.0.max(size.1) as f64, mask);
        let pool = VideoPool::new(platform.storage.clone(), platform.media.clone(), platform.capabilities().memory_budget as usize / 8);
        pool.set_gpu_frames(gpu.importer.is_some());
        let mut comp = Compositor::new(&gpu.gpu.0);
        comp.set_importer(gpu.importer);
        let quality = Quality { scale: 1.0 / s as f32, use_proxies: false };
        Ok(Pictures::Rendered(Box::new(Rendered { project, plugins, pool, gpu: gpu.gpu, comp, nested, quality, size })))
    }

    fn at(&mut self, t: Time, back: bool) -> Result<(Luma, [f64; 2]), String> {
        match self {
            Pictures::File { reader, clip, unit } => {
                // (A clip run backwards is read the other way.)
                let (a, b) = (clip.source_time(t), clip.source_time(t + Time(ve_time::TICKS_PER_SECOND / 20)));
                Ok((reader.at(a, back != (b < a))?, *unit))
            }
            Pictures::Rendered(r) => {
                let t = r.nested.as_ref().map_or(t, |c| c.source_time(t));
                self.at_source(t, back)
            }
        }
    }

    /// The picture at `t` of the clip's own media.
    pub fn at_source(&mut self, t: Time, back: bool) -> Result<(Luma, [f64; 2]), String> {
        match self {
            Pictures::File { reader, unit, .. } => Ok((reader.at(t, back)?, *unit)),
            Pictures::Rendered(r) => {
                let seq = r.project.active().ok_or("nothing to show")?;
                let plan = ve_render::evaluate(seq, t, r.quality);
                let f = crate::frame::resolve(&r.project, plan, &r.plugins, &r.pool, Some(FRAME_TIMEOUT));
                if let Some(why) = f.missing.into_iter().next() {
                    return Err(why);
                }
                let (device, queue) = &r.gpu;
                r.comp.render(device, queue, &f.plan, &f.layers, f.seq_size, f.space);
                let (w, h, px) = r.comp.read_output(device, queue).ok_or("could not read the rendered frame")?;
                let unit = [r.size.0 as f64 / w as f64, r.size.1 as f64 / h as f64];
                Ok((Luma::of_rgba(w as usize, h as usize, &px), unit))
            }
        }
    }
}

/// `project` with `seq` as what it shows.
fn showing(project: &Project, seq: Sequence) -> Project {
    let mut p = project.clone();
    p.active_sequence = Some(seq.id);
    p.sequences.insert(seq.id, Arc::new(seq));
    p
}
