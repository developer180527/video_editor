//! Masks: shapes that keep an effect to part of the picture.
//!
//! What a mask *is* — its shape, how it joins the others — is here. Where it
//! lies and how soft it is are numbers among its effect's own parameters,
//! under names of their own ([`Mask::param`]), so they are keyframed,
//! graphed, trimmed and undone exactly as those are.
//!
//! All in the picture's own pixels, upright and before Motion: a mask stays
//! on what it covers when the clip is moved or scaled.

use serde::{Deserialize, Serialize};

use crate::{MaskId, Value};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Mask {
    pub id: MaskId,
    pub name: String,
    pub enabled: bool,
    /// Everything but the shape.
    pub inverted: bool,
    pub mode: MaskMode,
    pub shape: MaskShape,
}

/// How a mask joins those before it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MaskMode {
    #[default]
    Add,
    Subtract,
    Intersect,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum MaskShape {
    Ellipse,
    Rectangle,
    /// Points in fractions of the mask's box (-0.5 to 0.5), joined up and
    /// closed: by straight lines, or by a curve through them all.
    Path { points: Vec<[f32; 2]>, smooth: bool },
}

/// Where a mask lies at some moment.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MaskPlace {
    pub center: [f64; 2],
    /// Its box, before it is turned.
    pub size: [f64; 2],
    /// Degrees, clockwise.
    pub rotation: f64,
    /// How wide its edge is, half of it inside the shape.
    pub feather: f64,
    /// How far its edge is moved out (or, below zero, in).
    pub expansion: f64,
    /// Percent.
    pub opacity: f64,
}

/// The most corners an outline has.
pub const MASK_POINTS: usize = 128;

impl Mask {
    pub fn new(name: impl Into<String>, shape: MaskShape) -> Mask {
        Mask { id: MaskId::new(), name: name.into(), enabled: true, inverted: false, mode: MaskMode::Add, shape }
    }

    /// What its parameter `name` ("center", "feather" …) is called among
    /// its effect's.
    pub fn param(&self, name: &str) -> String {
        format!("mask/{}/{name}", self.id)
    }

    /// Whether `param` of an effect is this mask's.
    pub fn owns(&self, param: &str) -> bool {
        param.strip_prefix("mask/").and_then(|p| p.split_once('/')).is_some_and(|(id, _)| id == self.id.to_string())
    }

    /// Where it lies, from its effect's parameters as `get` gives them.
    pub fn place(&self, get: impl Fn(&str) -> Option<Value>) -> MaskPlace {
        let float = |n: &str, d: f64| match get(&self.param(n)) {
            Some(Value::Float(v)) => v,
            _ => d,
        };
        let pair = |n: &str| match get(&self.param(n)) {
            Some(Value::Vec2(v)) => v,
            _ => [0.0; 2],
        };
        MaskPlace {
            center: pair("center"),
            size: pair("size"),
            rotation: float("rotation", 0.0),
            feather: float("feather", 0.0),
            expansion: float("expansion", 0.0),
            opacity: float("opacity", 100.0),
        }
    }

    /// Its corners at `at`, in picture pixels: at most [`MASK_POINTS`].
    pub fn outline(&self, at: &MaskPlace) -> Vec<[f32; 2]> {
        let unit: Vec<[f32; 2]> = match &self.shape {
            MaskShape::Rectangle => vec![[-0.5, -0.5], [0.5, -0.5], [0.5, 0.5], [-0.5, 0.5]],
            MaskShape::Ellipse => {
                // Enough that no side stands off the curve by a visible amount.
                let r = at.size[0].abs().max(at.size[1].abs()) / 2.0;
                let n = ((r.sqrt() * 4.5) as usize).clamp(24, MASK_POINTS);
                (0..n).map(|i| (i as f32 / n as f32 * std::f32::consts::TAU).sin_cos()).map(|(s, c)| [c * 0.5, s * 0.5]).collect()
            }
            MaskShape::Path { points, smooth } if *smooth && points.len() > 2 && points.len() * 2 <= MASK_POINTS => through(points),
            MaskShape::Path { points, .. } => points.iter().take(MASK_POINTS).copied().collect(),
        };
        let (s, c) = at.rotation.to_radians().sin_cos();
        unit.into_iter()
            .map(|[x, y]| {
                let (x, y) = (x as f64 * at.size[0], y as f64 * at.size[1]);
                [(at.center[0] + x * c - y * s) as f32, (at.center[1] + x * s + y * c) as f32]
            })
            .collect()
    }

    /// A path mask's points (fractions of its box) and where it lies, for
    /// corners at `points`, in picture pixels.
    pub fn fit(points: &[[f64; 2]]) -> (Vec<[f32; 2]>, [f64; 2], [f64; 2]) {
        let side = |k: usize| {
            let (lo, hi) = points.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), p| (lo.min(p[k]), hi.max(p[k])));
            ((lo + hi) / 2.0, (hi - lo).max(1.0))
        };
        let ((cx, w), (cy, h)) = (side(0), side(1));
        (points.iter().map(|p| [((p[0] - cx) / w) as f32, ((p[1] - cy) / h) as f32]).collect(), [cx, cy], [w, h])
    }
}

/// A closed curve through `p` (centripetal enough for hand-placed points:
/// Catmull-Rom), as corners.
fn through(p: &[[f32; 2]]) -> Vec<[f32; 2]> {
    let n = p.len();
    let steps = (MASK_POINTS / n).min(12);
    let mut out = Vec::with_capacity(n * steps);
    for i in 0..n {
        let [a, b, c, d] = [p[(i + n - 1) % n], p[i], p[(i + 1) % n], p[(i + 2) % n]];
        for s in 0..steps {
            let t = s as f32 / steps as f32;
            out.push([0, 1].map(|k| 0.5 * (2.0 * b[k] + (c[k] - a[k]) * t + (2.0 * a[k] - 5.0 * b[k] + 4.0 * c[k] - d[k]) * t * t + (3.0 * b[k] - a[k] - 3.0 * c[k] + d[k]) * t * t * t)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(size: [f64; 2], rotation: f64) -> MaskPlace {
        MaskPlace { center: [100.0, 50.0], size, rotation, feather: 0.0, expansion: 0.0, opacity: 100.0 }
    }

    #[test]
    fn outlines_lie_where_they_are_put() {
        let r = Mask::new("r", MaskShape::Rectangle).outline(&at([40.0, 20.0], 90.0));
        let xs: Vec<f32> = r.iter().map(|p| p[0].round()).collect();
        assert!(xs.contains(&90.0) && xs.contains(&110.0), "turned on its side: {r:?}");
        let e = Mask::new("e", MaskShape::Ellipse).outline(&at([4000.0, 2000.0], 0.0));
        assert!(e.len() == MASK_POINTS && e.iter().all(|p| (((p[0] - 100.0) / 2000.0).powi(2) + ((p[1] - 50.0) / 1000.0).powi(2) - 1.0).abs() < 1e-3));
    }

    #[test]
    fn a_drawn_path_comes_back_where_it_was_drawn() {
        let drawn = [[10.0, 10.0], [110.0, 20.0], [60.0, 90.0]];
        let (points, center, size) = Mask::fit(&drawn);
        let place = MaskPlace { center, size, ..at([0.0; 2], 0.0) };
        let straight = Mask::new("p", MaskShape::Path { points: points.clone(), smooth: false }).outline(&place);
        for (a, b) in straight.iter().zip(&drawn) {
            assert!((a[0] as f64 - b[0]).abs() < 1e-3 && (a[1] as f64 - b[1]).abs() < 1e-3);
        }
        // A curve goes through the same points.
        let curve = Mask::new("p", MaskShape::Path { points, smooth: true }).outline(&place);
        assert!(curve.len() > 20 && drawn.iter().all(|d| curve.iter().any(|c| (c[0] as f64 - d[0]).hypot(c[1] as f64 - d[1]) < 1e-2)));
    }

    #[test]
    fn parameters_are_told_apart() {
        let (a, b) = (Mask::new("a", MaskShape::Ellipse), Mask::new("b", MaskShape::Ellipse));
        assert!(a.owns(&a.param("feather")) && !b.owns(&a.param("feather")) && !a.owns("feather"));
    }
}
