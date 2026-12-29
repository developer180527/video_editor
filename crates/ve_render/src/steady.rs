//! Stabilizing: from how the camera moved ([`CameraPath`]), how each frame
//! is to be moved for it to have moved smoothly, or not at all.
//!
//! The correction goes into the layer's Motion, so the picture is resampled
//! once, as it would be anyway. It is worked out for the whole path, not for
//! the clip: the halves of a cut clip, or one trimmed, match to the pixel.

use std::sync::{Arc, Mutex};

use ve_model::{CameraPath, Moved, Project, Value};
use ve_time::Time;

use crate::{Motion, ResolvedEffect};

/// The effect (`ve_plugin_host::intrinsic::STABILIZE`).
const STABILIZE: &str = "ve.stabilize";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    /// Keep still, rather than move smoothly.
    pub still: bool,
    /// Percent.
    pub smoothness: f64,
    pub turns: bool,
    pub scales: bool,
    /// Zoom in to hide the moving edges, at most this much; `None`: let
    /// them show.
    pub zoom: Option<f64>,
}

/// What stabilizing does to every frame of a path.
pub struct Steady {
    path: Arc<CameraPath>,
    fixes: Vec<Moved>,
    /// How much larger the picture is shown, to hide its edges.
    pub zoom: f64,
}

/// A frame's correction.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fix {
    pub moved: Moved,
    /// The picture is to stay within its old frame.
    pub framed: bool,
}

/// Seconds the path is smoothed over (a standard deviation), at 100%.
const WIDEST: f64 = 1.2;

impl Steady {
    pub fn new(path: Arc<CameraPath>, s: &Settings) -> Steady {
        let n = path.poses.len();
        let c = path.size.map(|v| v as f64 / 2.0);
        // Only what is to be steadied.
        let poses: Vec<[f64; 4]> = path.poses.iter().map(|p| [p[0] as f64, p[1] as f64, if s.turns { p[2] as f64 } else { 0.0 }, if s.scales { p[3] as f64 } else { 0.0 }]).collect();
        let wanted: Vec<[f64; 4]> = if s.still {
            let mean = [0, 1, 2, 3].map(|k| poses.iter().map(|p| p[k]).sum::<f64>() / n.max(1) as f64);
            vec![mean; n]
        } else {
            smooth(&poses, s.smoothness.clamp(0.0, 100.0) / 100.0 * WIDEST * path.rate.as_f64())
        };
        let pose = |p: &[f64; 4]| Moved::about(c, p[2], p[3].exp(), [p[0], p[1]]);
        // From where it is to where it is wanted, in parts that can be
        // weakened.
        let parts: Vec<[f64; 4]> = poses
            .iter()
            .zip(&wanted)
            .map(|(p, w)| {
                let m = pose(w).after(&pose(p).back());
                let to = m.point(c);
                [to[0] - c[0], to[1] - c[1], w[2] - p[2], w[3] - p[3]]
            })
            .collect();
        let part = |p: &[f64; 4], k: f64| Moved::about(c, p[2] * k, (p[3] * k).exp(), [p[0] * k, p[1] * k]);
        let size = path.size.map(|v| v as f64);
        let Some(most) = s.zoom.map(|z| z.max(1.0)) else {
            return Steady { fixes: parts.iter().map(|p| part(p, 1.0)).collect(), path, zoom: 1.0 };
        };
        // Where hiding the edges would take more zoom than allowed, steady
        // less: easing in and out of it over a second.
        let allowed: Vec<f64> = parts
            .iter()
            .map(|p| {
                if needed(&part(p, 1.0), size) <= most {
                    return 1.0;
                }
                let (mut lo, mut hi) = (0.0, 1.0);
                for _ in 0..14 {
                    let k = (lo + hi) / 2.0;
                    if needed(&part(p, k), size) <= most { lo = k } else { hi = k }
                }
                lo
            })
            .collect();
        let strength = if allowed.iter().all(|k| *k == 1.0) { allowed } else { eased(&allowed, path.rate.as_f64().ceil() as usize) };
        let fixes: Vec<Moved> = parts.iter().zip(&strength).map(|(p, k)| part(p, *k)).collect();
        let zoom = fixes.iter().map(|f| needed(f, size)).fold(1.0, f64::max).min(most);
        let larger = Moved::about(c, 0.0, zoom, [0.0; 2]);
        Steady { fixes: fixes.iter().map(|f| larger.after(f)).collect(), path, zoom }
    }

    /// The correction of the frame at `t` of the media. Before what was
    /// measured, and after, it stays as it was at that end.
    fn at(&self, t: Time) -> Moved {
        let i = (t.to_frame(self.path.rate) - self.path.first).clamp(0, self.fixes.len() as i64 - 1);
        self.fixes[i as usize]
    }
}

/// `p` over time, averaged by a bell curve `sigma` frames wide. The ends go
/// on as they were going, so a pan is not held back there.
fn smooth(p: &[[f64; 4]], sigma: f64) -> Vec<[f64; 4]> {
    let n = p.len() as i64;
    let reach = (sigma * 3.0).ceil() as i64;
    if reach < 1 || n < 2 {
        return p.to_vec();
    }
    let weights: Vec<f64> = (0..=reach).map(|d| (-0.5 * (d as f64 / sigma).powi(2)).exp()).collect();
    let total = weights[0] + 2.0 * weights[1..].iter().sum::<f64>();
    // Turned about the end point, as often as the path is short.
    let at = |i: i64, k: usize| {
        let (mut i, mut sign, mut add) = (i, 1.0, 0.0);
        loop {
            if i < 0 {
                add += sign * 2.0 * p[0][k];
                (i, sign) = (-i, -sign);
            } else if i >= n {
                add += sign * 2.0 * p[n as usize - 1][k];
                (i, sign) = (2 * (n - 1) - i, -sign);
            } else {
                return add + sign * p[i as usize][k];
            }
        }
    };
    (0..n)
        .map(|i| [0, 1, 2, 3].map(|k| (weights[0] * at(i, k) + (1..=reach).map(|d| weights[d as usize] * (at(i - d, k) + at(i + d, k))).sum::<f64>()) / total))
        .collect()
}

/// `v` made to change slowly, within `r` frames, and nowhere more than it is.
fn eased(v: &[f64], r: usize) -> Vec<f64> {
    let about = |v: &[f64], i: usize| (i.saturating_sub(r), (i + r + 1).min(v.len()));
    let least: Vec<f64> = (0..v.len()).map(|i| { let (a, b) = about(v, i); v[a..b].iter().copied().fold(1.0, f64::min) }).collect();
    (0..v.len()).map(|i| { let (a, b) = about(v, i); least[a..b].iter().sum::<f64>() / (b - a) as f64 }).collect()
}

/// How much larger a picture `size` big, moved by `m`, must be shown for it
/// to cover its old frame.
fn needed(m: &Moved, size: [f64; 2]) -> f64 {
    let back = m.back();
    let c = size.map(|v| v / 2.0);
    let from = back.point(c);
    // Going from the middle to each corner of the frame, how far it is
    // before the picture ends.
    let mut far = f64::INFINITY;
    for corner in [[0.0, 0.0], [size[0], 0.0], [0.0, size[1]], size] {
        let to = back.point(corner);
        for k in 0..2 {
            let step = to[k] - from[k];
            let room = if step > 0.0 { size[k] - from[k] } else { -from[k] };
            if step.abs() > 1e-9 {
                far = far.min(room / step);
            } else if !(0.0..=size[k]).contains(&from[k]) {
                far = 0.0;
            }
        }
    }
    if far <= 0.0 { f64::INFINITY } else { (1.0 / far).max(1.0) }
}

impl Settings {
    fn of(e: &ResolvedEffect) -> Settings {
        let choice = |n: &str, d: u32| e.params.iter().find(|(k, _)| k == n).map_or(d, |(_, v)| if let Value::Choice(c) = v { *c } else { d });
        let number = |n: &str, d: f64| e.params.iter().find(|(k, _)| k == n).map_or(d, |(_, v)| if let Value::Float(f) = v { *f } else { d });
        let method = choice("method", 2);
        Settings {
            still: choice("result", 0) == 1,
            smoothness: number("smoothness", 50.0),
            turns: method >= 1,
            scales: method >= 2,
            zoom: (choice("framing", 0) == 0).then(|| number("max_zoom", 150.0) / 100.0),
        }
    }
}

/// What the Stabilizer among `effects`, if there is one and it has been
/// analyzed, does to the frame at `t` of the media.
pub(crate) fn fix(effects: &[ResolvedEffect], project: &Project, t: Time) -> Option<Fix> {
    let (e, key) = effects.iter().filter(|e| e.plugin.id == STABILIZE).find_map(|e| {
        e.params.iter().find_map(|(k, v)| if let ("path", Value::Text(t)) = (k.as_str(), v) { Some((e, t)) } else { None })
    })?;
    let path = project.paths.get(key)?;
    let s = Settings::of(e);
    Some(Fix { moved: made(path, &s).at(t), framed: s.zoom.is_some() })
}

/// The zoom stabilizing takes, for the interface to say.
pub fn zoom(effects: &[ResolvedEffect], project: &Project) -> Option<f64> {
    let e = effects.iter().find(|e| e.plugin.id == STABILIZE)?;
    let key = e.params.iter().find_map(|(k, v)| if let ("path", Value::Text(t)) = (k.as_str(), v) { Some(t) } else { None })?;
    Some(made(project.paths.get(key)?, &Settings::of(e)).zoom)
}

/// Worked out once for each path and settings in use.
fn made(path: &Arc<CameraPath>, s: &Settings) -> Arc<Steady> {
    static MADE: Mutex<Vec<(Settings, Arc<Steady>)>> = Mutex::new(Vec::new());
    let find = |made: &[(Settings, Arc<Steady>)]| made.iter().find(|(k, v)| k == s && Arc::ptr_eq(&v.path, path)).map(|(_, v)| v.clone());
    if let Some(v) = find(&MADE.lock().unwrap_or_else(|p| p.into_inner())) {
        return v;
    }
    let v = Arc::new(Steady::new(path.clone(), s));
    let mut made = MADE.lock().unwrap_or_else(|p| p.into_inner());
    if made.len() >= 32 {
        made.remove(0);
    }
    made.push((*s, v.clone()));
    v
}

/// `m` for a picture first moved by `first`.
pub(crate) fn onto(m: &Motion, first: &Moved) -> Motion {
    let anchor = first.back().point(m.anchor.map(|v| v as f64)).map(|v| v as f32);
    Motion { anchor, scale: m.scale * first.scale() as f32, rotation: m.rotation + first.rotation() as f32, ..*m }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ve_time::Rate;

    const SMOOTH: Settings = Settings { still: false, smoothness: 50.0, turns: true, scales: true, zoom: Some(1.5) };

    /// A slow pan and zoom by a shaking hand.
    fn shaky(n: usize, shake: f64) -> Arc<CameraPath> {
        let poses = (0..n)
            .map(|i| {
                let t = i as f64 / 25.0;
                let w = |f: f64, p: f64| (t * f * std::f64::consts::TAU + p).sin() * shake;
                [(80.0 * t + 12.0 * w(3.1, 0.0)) as f32, (9.0 * w(4.3, 1.0)) as f32, (0.4 * w(2.7, 2.0)) as f32, (0.05 * t + 0.004 * w(3.7, 0.5)) as f32]
            })
            .collect();
        Arc::new(CameraPath { size: [1920, 1080], rate: Rate::new(25, 1), first: 0, poses })
    }

    /// Where the thing first seen at `p` is shown in each frame.
    fn seen(path: &CameraPath, s: &Steady, p: [f64; 2]) -> Vec<[f64; 2]> {
        let c = path.size.map(|v| v as f64 / 2.0);
        path.poses
            .iter()
            .zip(&s.fixes)
            .map(|(q, f)| f.after(&Moved::about(c, q[2] as f64, (q[3] as f64).exp(), [q[0] as f64, q[1] as f64])).point(p))
            .collect()
    }

    /// The largest change of speed from frame to frame.
    fn jerk(p: &[[f64; 2]]) -> f64 {
        p.windows(3).map(|w| (w[2][0] - 2.0 * w[1][0] + w[0][0]).hypot(w[2][1] - 2.0 * w[1][1] + w[0][1])).fold(0.0, f64::max)
    }

    #[test]
    fn a_shaky_pan_becomes_a_smooth_one() {
        let path = shaky(150, 1.0);
        let raw = Steady::new(path.clone(), &Settings { smoothness: 0.0, ..SMOOTH });
        assert!(raw.fixes.iter().all(|f| f.point([5.0, 9.0]).iter().zip([5.0, 9.0]).all(|(a, b)| (a - b).abs() < 1e-3)) && raw.zoom < 1.0001);
        let s = Steady::new(path.clone(), &SMOOTH);
        for p in [[960.0, 540.0], [100.0, 1000.0]] {
            let (before, after) = (jerk(&seen(&path, &raw, p)), jerk(&seen(&path, &s, p)));
            assert!(after < before / 20.0, "{before} → {after}");
        }
        // The pan itself stays: over the shot it goes as far, ends included.
        let x = seen(&path, &s, [960.0, 540.0]);
        assert!((x[149][0] - x[0][0] - 80.0 * 149.0 / 25.0 * s.zoom).abs() < 30.0, "{:?} {:?}", x[0], x[149]);
        assert!((1.01..1.08).contains(&s.zoom), "{}", s.zoom);
    }

    /// Zoomed, the picture's edges are never in the frame; not zoomed, they
    /// may be, and nothing is larger.
    #[test]
    fn edges_are_hidden() {
        for (path, set) in [(shaky(150, 1.0), SMOOTH), (shaky(60, 3.0), Settings { still: true, zoom: Some(1.2), ..SMOOTH }), (shaky(90, 6.0), Settings { zoom: Some(1.05), ..SMOOTH })] {
            let s = Steady::new(path, &set);
            assert!(s.zoom <= set.zoom.unwrap() + 1e-9);
            for (i, f) in s.fixes.iter().enumerate() {
                for c in [[0.0, 0.0], [1920.0, 0.0], [0.0, 1080.0], [1920.0, 1080.0]] {
                    let p = f.back().point(c);
                    assert!((-0.5..=1920.5).contains(&p[0]) && (-0.5..=1080.5).contains(&p[1]), "frame {i}: {p:?}");
                }
            }
        }
        assert_eq!(Steady::new(shaky(50, 1.0), &Settings { zoom: None, ..SMOOTH }).zoom, 1.0);
    }

    /// A hand trying to hold still, held still.
    #[test]
    fn no_motion_is_none() {
        let mut p = (*shaky(100, 1.0)).clone();
        for (i, q) in p.poses.iter_mut().enumerate() {
            q[0] -= 80.0 * i as f32 / 25.0;
            q[3] -= 0.05 * i as f32 / 25.0;
        }
        let p = Arc::new(p);
        let s = Steady::new(p.clone(), &Settings { still: true, ..SMOOTH });
        let x = seen(&p, &s, [300.0, 900.0]);
        assert!(x.iter().all(|q| (q[0] - x[0][0]).hypot(q[1] - x[0][1]) < 0.01));
    }

    #[test]
    fn corrections_go_into_motion() {
        let m = Motion { position: [500.0, 300.0], scale: 40.0, rotation: 25.0, anchor: [900.0, 500.0], crop: [0.0; 4] };
        let f = Moved::about([960.0, 540.0], 3.0, 1.1, [20.0, -10.0]);
        let put = |m: &Motion, p: [f64; 2]| Moved::about([0.0; 2], m.rotation as f64, m.scale as f64 / 100.0, [0.0; 2]).point([p[0] - m.anchor[0] as f64, p[1] - m.anchor[1] as f64]).map(|v| v + 0.0);
        let both = onto(&m, &f);
        for p in [[0.0, 0.0], [1920.0, 300.0]] {
            let (a, b) = (put(&both, p), put(&m, f.point(p)));
            assert!((a[0] - b[0]).hypot(a[1] - b[1]) < 0.01, "{a:?} {b:?}");
        }
        assert_eq!(both.position, m.position);
    }
}
