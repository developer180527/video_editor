//! How a picture, or the camera that took it, moved.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use ve_time::{Rate, Time};

/// How something moved: turned and scaled about the origin, then shifted.
/// (x, y) goes to (ax − by + tx, bx + ay + ty).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Moved {
    pub a: f64,
    pub b: f64,
    pub tx: f64,
    pub ty: f64,
}

impl Moved {
    pub const NOT: Moved = Moved { a: 1.0, b: 0.0, tx: 0.0, ty: 0.0 };

    pub fn by(d: [f64; 2]) -> Moved {
        Moved { tx: d[0], ty: d[1], ..Moved::NOT }
    }

    /// Turned `degrees` clockwise and scaled about `c`, then shifted by `d`.
    pub fn about(c: [f64; 2], degrees: f64, scale: f64, d: [f64; 2]) -> Moved {
        let (s, k) = degrees.to_radians().sin_cos();
        let (a, b) = (scale * k, scale * s);
        Moved { a, b, tx: c[0] + d[0] - (a * c[0] - b * c[1]), ty: c[1] + d[1] - (b * c[0] + a * c[1]) }
    }

    pub fn point(&self, p: [f64; 2]) -> [f64; 2] {
        [self.a * p[0] - self.b * p[1] + self.tx, self.b * p[0] + self.a * p[1] + self.ty]
    }

    pub fn scale(&self) -> f64 {
        self.a.hypot(self.b)
    }

    /// Degrees, clockwise as seen.
    pub fn rotation(&self) -> f64 {
        self.b.atan2(self.a).to_degrees()
    }

    /// This after `first`.
    pub fn after(&self, first: &Moved) -> Moved {
        let t = self.point([first.tx, first.ty]);
        Moved { a: self.a * first.a - self.b * first.b, b: self.b * first.a + self.a * first.b, tx: t[0], ty: t[1] }
    }

    pub fn back(&self) -> Moved {
        let n = (self.a * self.a + self.b * self.b).max(1e-12);
        let (a, b) = (self.a / n, -self.b / n);
        Moved { a, b, tx: -(a * self.tx - b * self.ty), ty: -(b * self.tx + a * self.ty) }
    }
}

/// How the whole picture moved over a stretch of a clip's media, frame by
/// frame: what stabilizing goes by. Measured once, kept in the project.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CameraPath {
    /// The picture's size, upright.
    pub size: [u32; 2],
    pub rate: Rate,
    /// The first frame's number in the media, at `rate`.
    pub first: i64,
    /// Each frame's pose, against the first's: how far the picture's middle
    /// has gone (x, y), degrees turned, and the logarithm of its growth.
    #[serde(serialize_with = "to_text", deserialize_with = "from_text")]
    pub poses: Vec<[f32; 4]>,
}

impl CameraPath {
    /// Which of its frames shows at media time `t`, if it has it.
    pub fn frame(&self, t: Time) -> Option<usize> {
        usize::try_from(t.to_frame(self.rate) - self.first).ok().filter(|i| *i < self.poses.len())
    }

    /// Whether it can be used at all.
    pub fn is_whole(&self) -> bool {
        !self.poses.is_empty() && self.size.iter().all(|s| *s > 0) && self.rate.as_f64() > 0.0 && self.poses.iter().flatten().all(|v| v.is_finite())
    }

    /// What it is: equal paths have equal keys.
    pub fn key(&self) -> String {
        let head = format!("{:?} {:?} {}", self.size, self.rate, self.first);
        crate::text::key(head.bytes().chain(self.poses.iter().flatten().flat_map(|v| v.to_le_bytes())))
    }
}

fn to_text<S: Serializer>(v: &[[f32; 4]], s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&crate::text::encode(&v.iter().flatten().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>()))
}

fn from_text<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<[f32; 4]>, D::Error> {
    let bytes = crate::text::decode(&String::deserialize(d)?).ok_or_else(|| serde::de::Error::custom("a damaged camera path"))?;
    let v: Vec<f32> = bytes.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect();
    Ok(v.as_chunks::<4>().0.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_combine_and_undo() {
        let m = Moved::about([100.0, 50.0], 30.0, 1.5, [7.0, -3.0]);
        let n = Moved::about([10.0, 5.0], -80.0, 0.5, [1.0, 2.0]);
        let p = [12.0, 34.0];
        let near = |a: [f64; 2], b: [f64; 2]| assert!((a[0] - b[0]).hypot(a[1] - b[1]) < 1e-9, "{a:?} {b:?}");
        near(m.point([100.0, 50.0]), [107.0, 47.0]);
        near(m.after(&n).point(p), m.point(n.point(p)));
        near(m.back().point(m.point(p)), p);
        assert!((m.rotation() - 30.0).abs() < 1e-9 && (m.scale() - 1.5).abs() < 1e-9);
    }

    #[test]
    fn paths_come_back_exactly() {
        let p = CameraPath { size: [1920, 1080], rate: Rate::FPS_24, first: 48, poses: (0..5).map(|i| [i as f32 / 7.0, -3.3, 0.1, i as f32]).collect() };
        let back: CameraPath = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!((back.key(), &back), (p.key(), &p));
        assert_eq!([p.frame(Time::from_seconds(2)), p.frame(Time::from_seconds(1)), p.frame(Time::from_seconds(3))], [Some(0), None, None]);
    }
}
