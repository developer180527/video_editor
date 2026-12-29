//! Analyzing a clip for its Stabilizer: how its camera moved, over the media
//! it plays and a second to either side, measured on a thread of its own and
//! put into the project as one edit. What becomes of it is worked out as
//! frames are drawn (`ve_render::steady`), so nothing is analyzed again for a
//! change of settings, a trim, a cut or a new speed.

use std::sync::{Arc, Mutex};

use ve_media::Camera;
use ve_model::*;
use ve_plugin_host::Registry;
use ve_ports::Platform;
use ve_time::{Rate, Time, TimeRange};

use crate::track::{Going, Pictures};
use crate::{Command, JobContext};

/// An analysis under way, or waiting for the one before it.
pub struct Analysis {
    pub clip: ClipId,
    pub effect: EffectId,
    source: ClipSource,
    going: Going,
    found: Mutex<Option<Result<CameraPath, String>>>,
}

/// Pictures are looked at no longer than this.
const PICTURE: f64 = 960.0;

/// The frames `clip` plays, and their rate and the picture's size: (first,
/// how many). `None` when it has no footage.
fn frames(project: &Project, clip: &Clip) -> Option<(i64, usize, Rate, [u32; 2])> {
    let (rate, size, end) = match &clip.source {
        ClipSource::Asset { asset, .. } => {
            let i = project.assets.get(asset)?.info.as_ref()?;
            let v = i.video.as_ref()?;
            (v.rate, v.display_size(), i.duration)
        }
        ClipSource::Sequence { sequence, .. } => {
            let s = project.sequences.get(sequence)?;
            (s.format.rate, (s.format.width, s.format.height), s.duration())
        }
        _ => return None,
    };
    let plays = clip.media_extent();
    let second = Time::from_seconds(1);
    let span = TimeRange::from_bounds((plays.start - second).max(Time::ZERO), (plays.end() + second).min(end.max(plays.start + Time(1))));
    let first = span.start.to_frame(rate);
    let last = (span.end() - Time(1)).to_frame(rate).max(first);
    Some((first, (last - first + 1) as usize, rate, [size.0, size.1]))
}

/// Whether `path` has every frame `clip` plays.
pub fn is_analyzed(clip: &Clip, path: &CameraPath) -> bool {
    let plays = clip.media_extent();
    path.frame(plays.start).is_some() && path.frame(plays.end() - Time(1)).is_some()
}

impl Analysis {
    pub fn progress(&self) -> f32 {
        self.going.progress()
    }

    /// End it; nothing is kept.
    pub fn stop(&self) {
        self.going.stop();
    }

    pub(crate) fn wait_over(&self, until: std::time::Instant) -> bool {
        self.going.wait_over(until)
    }

    /// Start, once `turn` is free; `done` is called when it is over.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        project: Snapshot,
        plugins: Arc<Registry>,
        platform: Platform,
        gpu: Option<JobContext>,
        turn: Arc<Mutex<()>>,
        clip: ClipId,
        effect: EffectId,
        done: impl FnOnce(Arc<Analysis>) + Send + 'static,
    ) -> Result<Arc<Analysis>, String> {
        let (_, _, c) = project.find_clip(clip).ok_or("the clip is gone")?;
        let (first, count, rate, size) = frames(&project, c).ok_or("There is no footage in this clip to stabilize.")?;
        if count < 3 {
            return Err("The clip is too short to stabilize.".into());
        }
        let me = Arc::new(Analysis { clip, effect, source: c.source.clone(), going: Going::new(count - 1), found: Mutex::new(None) });
        let (a, project) = (me.clone(), project.clone());
        std::thread::Builder::new()
            .name("ve-stabilize".into())
            .spawn(move || {
                let turn = turn.lock().unwrap_or_else(|p| p.into_inner());
                let awake = platform.system.keep_awake("Analyzing");
                // (A panic — a codec's, a GPU error — must end it too.)
                let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let (seq, ti, c) = project.find_clip(clip).expect("found above");
                    let mut pictures = Pictures::open(&project, seq, ti, c, plugins, &platform, gpu, PICTURE, 0.0)?;
                    a.follow(&mut pictures, first, count, rate, size)
                }))
                    .unwrap_or_else(|_| Err("analyzing failed unexpectedly".into()));
                drop((awake, turn));
                *a.found.lock().unwrap() = Some(found);
                a.going.is_over();
                done(a);
            })
            .map_err(|e| e.to_string())?;
        Ok(me)
    }

    fn follow(&self, pictures: &mut Pictures, first: i64, count: usize, rate: Rate, size: [u32; 2]) -> Result<CameraPath, String> {
        let c = size.map(|v| v as f64 / 2.0);
        let mut camera: Option<Camera> = None;
        let mut poses = Vec::with_capacity(count);
        let mut turned = 0.0;
        for i in 0..count {
            if self.going.stopped() {
                return Err(String::new());
            }
            // The middle of the frame: files round their times.
            let (a, b) = (rate.frame_to_time(first + i as i64), rate.frame_to_time(first + i as i64 + 1));
            let (frame, unit) = pictures.at_source(a + Time((b - a).ticks() / 2), false)?;
            let m = match &mut camera {
                None => {
                    camera = Some(Camera::new(frame, unit));
                    Moved::NOT
                }
                Some(c) => c.next(frame),
            };
            let to = m.point(c);
            // On from the last, not back round past 180°.
            turned = m.rotation() + ((turned - m.rotation()) / 360.0).round() * 360.0;
            poses.push([(to[0] - c[0]) as f32, (to[1] - c[1]) as f32, turned as f32, m.scale().ln() as f32]);
            if i > 0 {
                self.going.step();
            }
        }
        if camera.is_some_and(|c| c.blind * 2 > count) {
            return Err("There is too little detail in this clip to tell how the camera moved.".into());
        }
        Ok(CameraPath { size, rate, first, poses })
    }

    /// The edit that gives the effect what was found. `None`: there is none
    /// to make (it was stopped, or the effect is gone).
    pub(crate) fn edit(&self, project: &Project) -> Result<Option<Command>, String> {
        let path = match self.found.lock().unwrap().take() {
            Some(Ok(p)) => p,
            Some(Err(why)) if !why.is_empty() => return Err(why),
            _ => return Ok(None),
        };
        let has = project.find_clip(self.clip).is_some_and(|(_, _, c)| c.source == self.source && c.effects.iter().any(|e| e.id == self.effect));
        if !has {
            return Ok(None);
        }
        let key = path.key();
        let commands = vec![
            Command::SetPath { key: key.clone(), path: Some(Arc::new(path)) },
            Command::SetEffectParam { clip: self.clip, effect: self.effect, param: "path".into(), value: Some(Param::Constant(Value::Text(key))) },
        ];
        Ok(Some(Command::Batch { label: "Stabilize".into(), commands }))
    }
}
