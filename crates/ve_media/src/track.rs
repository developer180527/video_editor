//! Following something through a shot: how the part of the picture inside a
//! shape moves, turns and grows from frame to frame.
//!
//! Each frame, in three steps:
//! 1. The whole shape, as it looked a frame ago, is searched for around
//!    where it was heading. Coarse, but finds large jumps.
//! 2. Many small details inside it are found again to a fraction of a pixel
//!    (Lucas-Kanade), against the *anchor*: an earlier frame, kept for as
//!    long as its details can be found, so that errors do not add up.
//! 3. The one move, turn and growth most of them agree on is taken (RANSAC,
//!    then least squares): details that are covered, or are background seen
//!    past the shape's edge, are outvoted.
//!
//! When too few agree, or what is found there does not look like the anchor,
//! it is lost, and says so rather than guess.
//!
//! Only brightness is looked at. Positions are in the picture's own pixels.

use std::collections::VecDeque;

use ve_model::Moved;
use ve_ports::{PixelFormat, Resolved, VideoDecoder, VideoFrame};
use ve_time::Time;

/// A picture's brightness.
#[derive(Clone)]
pub struct Luma {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

impl Luma {
    /// `f`'s brightness, `shrink` times smaller, turned upright (`turn`: the
    /// degrees it is to be turned to stand up).
    pub fn of(f: &VideoFrame, shrink: usize, turn: u16) -> Option<Luma> {
        let cpu = f.data.cpu()?;
        let (plane, stride) = (&*cpu.planes[0], cpu.strides[0]);
        let (w, h) = (f.width as usize, f.height as usize);
        // The byte of a pixel that says most, and how to read it.
        let small = match f.format {
            PixelFormat::Nv12 | PixelFormat::Yuv420p => shrunk(w, h, shrink, |y| &plane[y * stride..], |r, x| r[x] as u32),
            PixelFormat::P010 => shrunk(w, h, shrink, |y| &plane[y * stride..], |r, x| r[x * 2 + 1] as u32),
            PixelFormat::Yuv422p10 => shrunk(w, h, shrink, |y| &plane[y * stride..], |r, x| (u16::from_le_bytes([r[x * 2], r[x * 2 + 1]]) >> 2) as u32),
            PixelFormat::Rgba8 => shrunk(w, h, shrink, |y| &plane[y * stride..], |r, x| grey(r[x * 4], r[x * 4 + 1], r[x * 4 + 2])),
            PixelFormat::Rgba16 => shrunk(w, h, shrink, |y| &plane[y * stride..], |r, x| grey(r[x * 8 + 1], r[x * 8 + 3], r[x * 8 + 5])),
            PixelFormat::Rgba16f => return None,
        };
        Some(small.turned(turn))
    }

    /// Of an 8-bit RGBA picture.
    pub fn of_rgba(w: usize, h: usize, px: &[u8]) -> Luma {
        shrunk(w, h, 1, |y| &px[y * w * 4..], |r, x| grey(r[x * 4], r[x * 4 + 1], r[x * 4 + 2]))
    }

    fn turned(self, turn: u16) -> Luma {
        let (w, h) = (self.w, self.h);
        let made = |nw: usize, nh: usize, from: &dyn Fn(usize, usize) -> usize| Luma { w: nw, h: nh, px: (0..nw * nh).map(|i| self.px[from(i % nw, i / nw)]).collect() };
        match turn % 360 {
            90 => made(h, w, &|x, y| (h - 1 - x) * w + y),
            180 => made(w, h, &|x, y| (h - 1 - y) * w + (w - 1 - x)),
            270 => made(h, w, &|x, y| x * w + (w - 1 - y)),
            _ => self,
        }
    }

    fn halved(&self) -> Luma {
        shrunk(self.w, self.h, 2, |y| &self.px[y * self.w..], |r, x| r[x] as u32)
    }

    /// Between pixels; beyond the edge, the edge.
    #[inline]
    fn at(&self, x: f32, y: f32) -> f32 {
        let x = x.clamp(0.0, (self.w - 1) as f32);
        let y = y.clamp(0.0, (self.h - 1) as f32);
        let (x0, y0) = (x as usize, y as usize);
        let (fx, fy) = (x - x0 as f32, y - y0 as f32);
        let (x1, y1) = ((x0 + 1).min(self.w - 1), (y0 + 1).min(self.h - 1));
        let p = |x: usize, y: usize| self.px[y * self.w + x] as f32;
        let (a, b) = (p(x0, y0) * (1.0 - fx) + p(x1, y0) * fx, p(x0, y1) * (1.0 - fx) + p(x1, y1) * fx);
        a * (1.0 - fy) + b * fy
    }

    fn has(&self, x: f32, y: f32) -> bool {
        x >= 0.0 && y >= 0.0 && x <= (self.w - 1) as f32 && y <= (self.h - 1) as f32
    }
}

fn grey(r: u8, g: u8, b: u8) -> u32 {
    (r as u32 * 54 + g as u32 * 183 + b as u32 * 19) >> 8
}

/// Each `s`×`s` block's average.
fn shrunk<'a>(w: usize, h: usize, s: usize, row: impl Fn(usize) -> &'a [u8], get: impl Fn(&[u8], usize) -> u32) -> Luma {
    let (nw, nh) = ((w / s).max(1), (h / s).max(1));
    let (bw, bh) = (s.min(w), s.min(h));
    let mut px = Vec::with_capacity(nw * nh);
    let mut sums = vec![0u32; nw];
    for y in 0..nh {
        sums.fill(0);
        for i in 0..bh {
            let r = row(y * s + i);
            for (x, sum) in sums.iter_mut().enumerate() {
                for j in 0..bw {
                    *sum += get(r, x * s + j);
                }
            }
        }
        let n = (bw * bh) as u32;
        px.extend(sums.iter().map(|v| ((v + n / 2) / n) as u8));
    }
    Luma { w: nw, h: nh, px }
}

/// A frame at one size and ever smaller, and where the shape is in it.
struct Seen {
    levels: Vec<Luma>,
    /// From the first frame to this.
    moved: Moved,
}

impl Seen {
    fn new(l: Luma) -> Seen {
        let mut levels = vec![l];
        while levels.len() < LEVELS && levels.last().is_some_and(|l| l.w.min(l.h) >= 32) {
            levels.push(levels[levels.len() - 1].halved());
        }
        Seen { levels, moved: Moved::NOT }
    }
}

const LEVELS: usize = 6;
/// A detail is this many pixels each way about its middle.
const R: usize = 7;
const SIDE: usize = 2 * R + 1;
/// As many details as are followed.
const DETAILS: usize = 80;
/// The fewest that say how something turns and grows.
const FEWEST: usize = 6;
/// The share of the anchor's details that must agree; and of a new anchor's,
/// taken when too few of the old one's do.
const AGREE: f64 = 0.2;
const AGREE_NEW: f64 = 0.5;
/// How like the anchor (1: the same) what was found must look.
const ALIKE: f32 = 0.6;
/// Along its longer side, the size the whole shape is searched for at.
const SEARCHED: f64 = 24.0;

/// Follows the inside of a shape. Give it each frame in turn, all the same
/// size.
pub struct Tracker {
    /// Picture pixels per brightness pixel, each way.
    unit: [f64; 2],
    /// The shape's corners in the first frame.
    shape: Vec<[f64; 2]>,
    size: f64,
    anchor: Seen,
    details: Vec<[f32; 2]>,
    /// The frame before, when that is not the anchor.
    last: Option<Seen>,
    speed: [f64; 2],
    /// How many details are followed, and how far one may be from the rest
    /// for each pixel of the shape's size: things are not flat.
    most: usize,
    give: f64,
}

impl Tracker {
    /// `first` shows `shape` (its corners, in picture pixels). `unit`:
    /// picture pixels per pixel of `first`, across and down. `None` when
    /// there is nothing in the shape to hold on to: it is plain, or off the
    /// picture.
    pub fn new(first: Luma, shape: &[[f32; 2]], unit: [f64; 2]) -> Option<Tracker> {
        let shape: Vec<[f64; 2]> = shape.iter().map(|p| p.map(|v| v as f64)).collect();
        let (lo, hi) = bounds(&shape)?;
        let size = (hi[0] - lo[0]).max(hi[1] - lo[1]);
        let mut t = Tracker { unit, shape, size, anchor: Seen::new(first), details: Vec::new(), last: None, speed: [0.0; 2], most: DETAILS, give: 0.01 };
        t.details = t.details_of(&t.anchor);
        (t.details.len() >= FEWEST).then_some(t)
    }

    /// How the shape has moved from the first frame to this, the next one.
    /// `None`: lost.
    pub fn next(&mut self, frame: Luma) -> Option<Moved> {
        let mut now = Seen::new(frame);
        let last = self.last.as_ref().unwrap_or(&self.anchor);
        let guess = Moved::by(self.search(last, &now, self.speed)).after(&last.moved);
        let onward = Moved::by(self.speed).after(&last.moved);
        let mut found = self.agreed(&self.anchor, &self.details, &now, guess, AGREE);
        // (Partly covered, the whole shape misleads: that it just goes on as
        // it was going may be the better guess.)
        if found.is_none_or(|f| f.1 < 0.6) {
            let other = self.agreed(&self.anchor, &self.details, &now, onward, AGREE);
            if other.map_or(0.0, |f| f.1) > found.map_or(0.0, |f| f.1) {
                found = other;
            }
        }
        // Too different from the anchor by now: go by the frame before.
        // (What is there must still look like the anchor, or it has only
        // been covered by something else.)
        if found.is_none() {
            let last = self.last.take()?;
            let details = self.details_of(&last);
            found = self.agreed(&last, &details, &now, guess, AGREE_NEW);
            now.moved = found?.0;
            if self.alike(&self.anchor, &now) < ALIKE {
                return None;
            }
            self.anchor = last;
            self.details = details;
        }
        let (moved, share) = found?;
        now.moved = moved;
        let was = self.last.as_ref().unwrap_or(&self.anchor).moved;
        let (from, to) = (was.point(self.middle()), moved.point(self.middle()));
        self.speed = [to[0] - from[0], to[1] - from[1]];
        // A fresh anchor before this one is of no more use, taken while all
        // is well: grown or shrunk too far to compare, or half its details
        // gone though the whole still looks the same.
        let grown = moved.scale() / self.anchor.moved.scale();
        if !(0.75..1.33).contains(&grown) || (share < 0.5 && self.alike(&self.anchor, &now) > 0.8) {
            let details = self.details_of(&now);
            if details.len() >= FEWEST {
                self.anchor = now;
                self.details = details;
                self.last = None;
                return Some(moved);
            }
        }
        self.last = Some(now);
        Some(moved)
    }

    fn middle(&self) -> [f64; 2] {
        let (lo, hi) = bounds(&self.shape).expect("a shape");
        [(lo[0] + hi[0]) / 2.0, (lo[1] + hi[1]) / 2.0]
    }

    /// A picture position, in the pixels of `level`; and back.
    fn to_px(&self, p: [f64; 2], level: usize) -> [f32; 2] {
        let k = (1usize << level) as f64;
        [0, 1].map(|i| (p[i] / (self.unit[i] * k) - 0.5) as f32)
    }

    fn to_picture(&self, p: [f32; 2], level: usize) -> [f64; 2] {
        let k = (1usize << level) as f64;
        [0, 1].map(|i| (p[i] as f64 + 0.5) * self.unit[i] * k)
    }

    /// The shape in `s`, in the pixels of `level`.
    fn outline(&self, s: &Seen, level: usize) -> Vec<[f64; 2]> {
        self.shape.iter().map(|p| self.to_px(s.moved.point(*p), level).map(|v| v as f64)).collect()
    }

    /// The level at which the shape is about [`SEARCHED`] pixels long.
    fn coarse(&self, s: &Seen) -> usize {
        let long = self.size * s.moved.scale() / self.unit[0].min(self.unit[1]);
        ((long / SEARCHED).log2().ceil().max(0.0) as usize).min(s.levels.len() - 1)
    }

    /// The best places in `s`'s shape to know it again by: corners, spread
    /// out. In its finest pixels.
    fn details_of(&self, s: &Seen) -> Vec<[f32; 2]> {
        let img = &s.levels[0];
        let outline = self.outline(s, 0);
        let Some((lo, hi)) = bounds(&outline) else { return Vec::new() };
        let edge = R as f64 + 1.0;
        let x0 = lo[0].max(edge) as usize;
        let y0 = lo[1].max(edge) as usize;
        let x1 = (hi[0].min(img.w as f64 - 1.0 - edge)).max(0.0) as usize;
        let y1 = (hi[1].min(img.h as f64 - 1.0 - edge)).max(0.0) as usize;
        if x1 <= x0 + 2 || y1 <= y0 + 2 {
            return Vec::new();
        }
        // How much the picture changes about each pixel, whichever way one
        // goes: the smaller eigenvalue of the gradients over 7×7.
        const B: usize = 3;
        let (w, h) = (x1 - x0 + 1 + 2 * B, y1 - y0 + 1 + 2 * B);
        let mut sums = vec![[0f64; 3]; (w + 1) * (h + 1)];
        for y in 0..h {
            let mut row = [0f64; 3];
            for x in 0..w {
                let i = (y0 + y - B) * img.w + (x0 + x - B);
                let gx = (img.px[i + 1] as f64 - img.px[i - 1] as f64) / 2.0;
                let gy = (img.px[i + img.w] as f64 - img.px[i - img.w] as f64) / 2.0;
                for (r, v) in row.iter_mut().zip([gx * gx, gy * gy, gx * gy]) {
                    *r += v;
                }
                let above = sums[y * (w + 1) + x + 1];
                sums[(y + 1) * (w + 1) + x + 1] = [0, 1, 2].map(|k| above[k] + row[k]);
            }
        }
        let (cw, ch) = (x1 - x0 + 1, y1 - y0 + 1);
        let side = 2 * B + 1;
        let score: Vec<f32> = (0..cw * ch)
            .map(|i| {
                let (x, y) = (i % cw, i / cw);
                let at = |x: usize, y: usize| sums[y * (w + 1) + x];
                let (a, b, c, d) = (at(x, y), at(x + side, y), at(x, y + side), at(x + side, y + side));
                let [xx, yy, xy] = [0, 1, 2].map(|k| (d[k] - b[k] - c[k] + a[k]) / (side * side) as f64);
                ((xx + yy) / 2.0 - (((xx - yy) / 2.0).powi(2) + xy * xy).sqrt()) as f32
            })
            .collect();
        let best = score.iter().copied().fold(0.0, f32::max);
        // (Below 2, it is noise.)
        let floor = (best * 0.01).max(2.0);
        let mut picks: Vec<(f32, usize)> = Vec::new();
        for y in 1..ch - 1 {
            for x in 1..cw - 1 {
                let i = y * cw + x;
                let v = score[i];
                if v >= floor && [i - 1, i - cw, i - cw - 1, i - cw + 1].iter().all(|j| score[*j] < v) && [i + 1, i + cw, i + cw - 1, i + cw + 1].iter().all(|j| score[*j] <= v) {
                    picks.push((v, i));
                }
            }
        }
        picks.sort_by(|a, b| b.0.total_cmp(&a.0));
        let apart = ((cw * ch) as f32 / self.most as f32).sqrt().max(3.0) * 0.7;
        let mut out: Vec<[f32; 2]> = Vec::new();
        for (_, i) in picks {
            let p = [(x0 + i % cw) as f32, (y0 + i / cw) as f32];
            if out.iter().all(|q| (q[0] - p[0]).hypot(q[1] - p[1]) >= apart) && inside(&outline, p[0] as f64, p[1] as f64) {
                out.push(p);
                if out.len() == self.most {
                    break;
                }
            }
        }
        out
    }

    /// How far the shape in `from` has gone in `to`, looking about where
    /// it is `heading`: in picture pixels.
    fn search(&self, from: &Seen, to: &Seen, heading: [f64; 2]) -> [f64; 2] {
        let level = self.coarse(from);
        let (a, b) = (&from.levels[level], &to.levels[level]);
        let outline = self.outline(from, level);
        let Some((lo, hi)) = bounds(&outline) else { return heading };
        let mut cut: Vec<(i32, i32, f32)> = Vec::new();
        for y in lo[1].max(0.0).ceil() as i32..=hi[1].min(a.h as f64 - 1.0) as i32 {
            for x in lo[0].max(0.0).ceil() as i32..=hi[0].min(a.w as f64 - 1.0) as i32 {
                if inside(&outline, x as f64, y as f64) {
                    cut.push((x, y, a.px[y as usize * a.w + x as usize] as f32));
                }
            }
        }
        let k = (1usize << level) as f64;
        let ahead = [0, 1].map(|i| (heading[i] / (self.unit[i] * k)).round() as i32);
        let reach = ((hi[0] - lo[0]).max(hi[1] - lo[1]) * 0.75).ceil().clamp(6.0, 20.0) as i32;
        let score = |dx: i32, dy: i32| {
            likeness(cut.iter().filter_map(|&(x, y, v)| {
                let (x, y) = (x + ahead[0] + dx, y + ahead[1] + dy);
                (x >= 0 && y >= 0 && x < b.w as i32 && y < b.h as i32).then(|| (v, b.px[y as usize * b.w + x as usize] as f32))
            }), cut.len() / 2)
        };
        let mut best = (f32::MIN, 0, 0);
        for dy in -reach..=reach {
            for dx in -reach..=reach {
                // Of two that look the same, the nearer.
                let far = (dx * dx + dy * dy) as f32 / (reach * reach) as f32;
                let s = score(dx, dy) - 0.1 * far;
                if s > best.0 {
                    best = (s, dx, dy);
                }
            }
        }
        if best.0 < 0.2 {
            return heading;
        }
        [(ahead[0] + best.1) as f64 * self.unit[0] * k, (ahead[1] + best.2) as f64 * self.unit[1] * k]
    }

    /// How like each other the shape's insides are in `a` and `b`, each
    /// where it says: 1 is the same but for brightness and contrast.
    fn alike(&self, a: &Seen, b: &Seen) -> f32 {
        let level = self.coarse(a).saturating_sub(1);
        let outline = self.outline(a, level);
        let Some((lo, hi)) = bounds(&outline) else { return 0.0 };
        let go = b.moved.after(&a.moved.back());
        let (ia, ib) = (&a.levels[level], &b.levels[level.min(b.levels.len() - 1)]);
        let mut all = Vec::new();
        for y in lo[1].max(0.0).ceil() as i32..=hi[1].min(ia.h as f64 - 1.0) as i32 {
            for x in lo[0].max(0.0).ceil() as i32..=hi[0].min(ia.w as f64 - 1.0) as i32 {
                if inside(&outline, x as f64, y as f64) {
                    let q = self.to_px(go.point(self.to_picture([x as f32, y as f32], level)), level);
                    if ib.has(q[0], q[1]) {
                        all.push((ia.px[y as usize * ia.w + x as usize] as f32, ib.at(q[0], q[1])));
                    }
                }
            }
        }
        likeness(all.into_iter(), 8)
    }

    /// Find `details` of `from` in `to`, starting from where `guess` (the
    /// first frame to `to`) puts them; what most agree on, from the first
    /// frame to `to`, and how large a share they are.
    fn agreed(&self, from: &Seen, details: &[[f32; 2]], to: &Seen, guess: Moved, least: f64) -> Option<(Moved, f64)> {
        let go = guess.after(&from.moved.back());
        let top = self.coarse(from).min(3).min(to.levels.len() - 1);
        let pairs: Vec<([f64; 2], [f64; 2])> = details
            .iter()
            .filter_map(|p| {
                let at = self.to_picture(*p, 0);
                let q = self.follow(from, to, *p, self.to_px(go.point(at), 0), &go, top)?;
                Some((at, self.to_picture(q, 0)))
            })
            .collect();
        let need = ((details.len() as f64 * least).ceil() as usize).max(FEWEST);
        let unit = self.unit[0].max(self.unit[1]);
        let slack = 1.5 * unit + self.give * self.size * from.moved.scale();
        let m = agree(&pairs, slack, need)?;
        let share = pairs.iter().filter(|p| miss(&m, p) <= slack).count() as f64 / details.len() as f64;
        Some((m.after(&from.moved), share))
    }

    /// The detail at `p` of `from`, in `to`: near `q`, where `go` (picture
    /// to picture) puts it.
    fn follow(&self, from: &Seen, to: &Seen, p: [f32; 2], q: [f32; 2], go: &Moved, top: usize) -> Option<[f32; 2]> {
        // A step in `from`'s pixels is this one in `to`'s.
        let ratio = (self.unit[1] / self.unit[0]) as f32;
        let (a, b) = (go.a as f32, go.b as f32);
        let step = [[a, -b * ratio], [b / ratio, a]];
        let mut q = q;
        let mut like = 0.0;
        for level in (0..=top).rev() {
            let k = (1usize << level) as f32;
            let (ia, ib) = (&from.levels[level], &to.levels[level]);
            let pl = p.map(|v| (v + 0.5) / k - 0.5);
            let mut ql = q.map(|v| (v + 0.5) / k - 0.5);
            // The detail and its slopes, about their means.
            const N: usize = SIDE + 2;
            let mut wide = [0f32; N * N];
            for (i, v) in wide.iter_mut().enumerate() {
                *v = ia.at(pl[0] + (i % N) as f32 - (R + 1) as f32, pl[1] + (i / N) as f32 - (R + 1) as f32);
            }
            let mut t = [[0f32; 3]; SIDE * SIDE];
            for (i, v) in t.iter_mut().enumerate() {
                let c = (i / SIDE + 1) * N + i % SIDE + 1;
                *v = [wide[c], (wide[c + 1] - wide[c - 1]) / 2.0, (wide[c + N] - wide[c - N]) / 2.0];
            }
            let n = (SIDE * SIDE) as f32;
            let mean = [0, 1, 2].map(|k| t.iter().map(|v| v[k]).sum::<f32>() / n);
            t.iter_mut().for_each(|v| (0..3).for_each(|k| v[k] -= mean[k]));
            let dot = |i: usize, j: usize| t.iter().map(|v| v[i] * v[j]).sum::<f32>();
            let (vv, xx, yy, xy) = (dot(0, 0), dot(1, 1), dot(2, 2), dot(1, 2));
            let det = xx * yy - xy * xy;
            if vv < n || det < 1e-3 * (xx + yy) * (xx + yy) {
                if level == 0 {
                    return None;
                }
                continue;
            }
            for _ in 0..10 {
                if !ib.has(ql[0], ql[1]) {
                    return None;
                }
                let mut s = [0f32; SIDE * SIDE];
                for (i, v) in s.iter_mut().enumerate() {
                    let (dx, dy) = ((i % SIDE) as f32 - R as f32, (i / SIDE) as f32 - R as f32);
                    *v = ib.at(ql[0] + step[0][0] * dx + step[0][1] * dy, ql[1] + step[1][0] * dx + step[1][1] * dy);
                }
                let m = s.iter().sum::<f32>() / n;
                let ss = s.iter().map(|v| (v - m) * (v - m)).sum::<f32>();
                if ss < n * 0.25 {
                    return None;
                }
                // (As bright and as strong as the detail was, first.)
                let gain = (vv / ss).sqrt();
                let (mut ex, mut ey, mut both) = (0.0, 0.0, 0.0);
                for (v, s) in t.iter().zip(&s) {
                    let s = (s - m) * gain;
                    ex += v[1] * (s - v[0]);
                    ey += v[2] * (s - v[0]);
                    both += v[0] * s;
                }
                like = both / vv;
                let (dx, dy) = ((yy * ex - xy * ey) / det, (xx * ey - xy * ex) / det);
                ql[0] -= step[0][0] * dx + step[0][1] * dy;
                ql[1] -= step[1][0] * dx + step[1][1] * dy;
                if dx.hypot(dy) < 0.01 {
                    break;
                }
            }
            q = ql.map(|v| (v + 0.5) * k - 0.5);
        }
        (like >= 0.7 && to.levels[0].has(q[0], q[1])).then_some(q)
    }
}

/// Follows the camera: how the whole picture moves, whatever moves in it.
/// Give it each frame in turn, all the same size.
pub struct Camera {
    t: Tracker,
    /// Frames whose motion could not be told: a cut, a blur, a blank wall.
    pub blind: usize,
}

impl Camera {
    /// `unit`: picture pixels per pixel of `first`, across and down.
    pub fn new(first: Luma, unit: [f64; 2]) -> Camera {
        let (w, h) = (first.w as f64 * unit[0], first.h as f64 * unit[1]);
        let shape = vec![[0.0, 0.0], [w, 0.0], [w, h], [0.0, h]];
        let mut t = Tracker { unit, shape, size: w.max(h), anchor: Seen::new(first), details: Vec::new(), last: None, speed: [0.0; 2], most: 160, give: 0.001 };
        t.details = t.details_of(&t.anchor);
        Camera { t, blind: 0 }
    }

    /// How the picture has moved from the first frame to this, the next.
    /// Where that cannot be told it is taken not to have moved.
    pub fn next(&mut self, frame: Luma) -> Moved {
        let t = &mut self.t;
        let mut now = Seen::new(frame);
        let last = t.last.as_ref().unwrap_or(&t.anchor);
        let was = last.moved;
        let shifted = Moved::by(t.search(last, &now, [0.0; 2])).after(&was);
        let best = |t: &Tracker, from: &Seen, details: &[[f32; 2]], least: f64| {
            let (a, b) = (t.agreed(from, details, &now, shifted, least), t.agreed(from, details, &now, was, least));
            if b.map_or(0.0, |f| f.1) > a.map_or(0.0, |f| f.1) { b } else { a }
        };
        let mut found = best(t, &t.anchor, &t.details, 0.5);
        if found.is_none() {
            if let Some(last) = t.last.take() {
                t.details = t.details_of(&last);
                t.anchor = last;
            }
            found = best(t, &t.anchor, &t.details, 0.25);
        }
        match found {
            Some((m, _)) => {
                now.moved = m;
                t.last = Some(now);
                m
            }
            None => {
                self.blind += 1;
                now.moved = was;
                t.details = t.details_of(&now);
                t.anchor = now;
                was
            }
        }
    }
}

fn bounds(p: &[[f64; 2]]) -> Option<([f64; 2], [f64; 2])> {
    if p.len() < 3 {
        return None;
    }
    Some(p.iter().fold(([f64::MAX; 2], [f64::MIN; 2]), |(lo, hi), p| ([lo[0].min(p[0]), lo[1].min(p[1])], [hi[0].max(p[0]), hi[1].max(p[1])])))
}

fn inside(shape: &[[f64; 2]], x: f64, y: f64) -> bool {
    let mut odd = false;
    for (i, a) in shape.iter().enumerate() {
        let b = shape[(i + 1) % shape.len()];
        if (a[1] > y) != (b[1] > y) && x < (b[0] - a[0]) * (y - a[1]) / (b[1] - a[1]) + a[0] {
            odd = !odd;
        }
    }
    odd
}

/// Zero-mean normalised cross-correlation; -1 with fewer than `least` pairs.
fn likeness(pairs: impl Iterator<Item = (f32, f32)>, least: usize) -> f32 {
    let (mut n, mut a, mut b, mut aa, mut bb, mut ab) = (0usize, 0f64, 0f64, 0f64, 0f64, 0f64);
    for (x, y) in pairs {
        let (x, y) = (x as f64, y as f64);
        n += 1;
        a += x;
        b += y;
        aa += x * x;
        bb += y * y;
        ab += x * y;
    }
    if n < least.max(1) {
        return -1.0;
    }
    let k = n as f64;
    let (va, vb) = (aa - a * a / k, bb - b * b / k);
    if va < k * 0.5 || vb < k * 0.5 {
        return 0.0;
    }
    ((ab - a * b / k) / (va * vb).sqrt()) as f32
}

fn miss(m: &Moved, (p, q): &([f64; 2], [f64; 2])) -> f64 {
    let r = m.point(*p);
    (r[0] - q[0]).hypot(r[1] - q[1])
}

/// The motion at least `need` of `pairs` share to within `slack`.
fn agree(pairs: &[([f64; 2], [f64; 2])], slack: f64, need: usize) -> Option<Moved> {
    if pairs.len() < need {
        return None;
    }
    let (mut best, mut most) = (None, need - 1);
    // The same draws every time: tracking twice gives the same result.
    let mut seed = 0x9e37_79b9u32;
    let mut draw = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed as usize % pairs.len()
    };
    for _ in 0..150 {
        let (i, j) = (draw(), draw());
        if i == j {
            continue;
        }
        let Some(m) = fit([(pairs[i], 1.0), (pairs[j], 1.0)].into_iter()) else { continue };
        // (From one frame to another a little apart, nothing doubles.)
        if !(0.4..2.5).contains(&m.scale()) {
            continue;
        }
        let n = pairs.iter().filter(|p| miss(&m, p) <= slack).count();
        if n > most {
            (best, most) = (Some(m), n);
        }
    }
    let mut m = best?;
    // Then what fits those best, going more by the ones that fit well:
    // half-covered details and those of the background are a little off.
    for _ in 0..8 {
        let with: Vec<_> = pairs.iter().map(|p| (p, miss(&m, p))).filter(|p| p.1 <= slack).collect();
        let mut off: Vec<f64> = with.iter().map(|p| p.1).collect();
        off.sort_by(f64::total_cmp);
        let usual = (off.get(off.len() / 2)? * 2.0).max(slack * 0.02);
        m = fit(with.iter().map(|(p, d)| (**p, 1.0 / (1.0 + (d / usual).powi(2)).powi(2))))?;
    }
    (pairs.iter().filter(|p| miss(&m, p) <= slack).count() >= need).then_some(m)
}

/// The move, turn and growth nearest to taking every pair's first to its
/// second (least squares, each counting for its weight).
fn fit(pairs: impl Iterator<Item = (([f64; 2], [f64; 2]), f64)> + Clone) -> Option<Moved> {
    let (mut n, mut p0, mut q0) = (0.0, [0.0; 2], [0.0; 2]);
    for ((p, q), w) in pairs.clone() {
        n += w;
        for k in 0..2 {
            p0[k] += p[k] * w;
            q0[k] += q[k] * w;
        }
    }
    let (p0, q0) = (p0.map(|v| v / n), q0.map(|v| v / n));
    let (mut dot, mut cross, mut len) = (0.0, 0.0, 0.0);
    for ((p, q), w) in pairs {
        let (px, py, qx, qy) = (p[0] - p0[0], p[1] - p0[1], q[0] - q0[0], q[1] - q0[1]);
        dot += (px * qx + py * qy) * w;
        cross += (px * qy - py * qx) * w;
        len += (px * px + py * py) * w;
    }
    if len.is_nan() || len < 1e-6 {
        return None;
    }
    let (a, b) = (dot / len, cross / len);
    Some(Moved { a, b, tx: q0[0] - (a * p0[0] - b * p0[1]), ty: q0[1] - (b * p0[0] + a * p0[1]) })
}

/// A video's brightness, frame after frame, either way through it.
pub struct LumaReader {
    decoder: Box<dyn VideoDecoder>,
    /// (Its access to the file lasts as long as this.)
    _file: Resolved,
    shrink: usize,
    turn: u16,
    /// Frames in hand, by time: (shown from, until, picture).
    held: VecDeque<(Time, Time, Luma)>,
    /// How many are kept: backwards, a stretch is decoded forwards and then
    /// handed out from its end.
    keep: usize,
    frame: Time,
    ended: bool,
}

/// Memory for the frames of a stretch.
const STRETCH: usize = 96 << 20;

impl LumaReader {
    /// `size`: of the stored picture; `frame`: how long one shows.
    pub fn new(decoder: Box<dyn VideoDecoder>, file: Resolved, size: (u32, u32), frame: Time, shrink: usize, turn: u16) -> LumaReader {
        let bytes = (size.0 as usize / shrink * (size.1 as usize / shrink)).max(1);
        LumaReader { decoder, _file: file, shrink, turn, held: VecDeque::new(), keep: (STRETCH / bytes).clamp(8, 96), frame: frame.max(Time(1)), ended: false }
    }

    /// The frame shown at `t`. `back`: earlier ones will be asked for next.
    pub fn at(&mut self, t: Time, back: bool) -> Result<Luma, String> {
        let mut sought = false;
        loop {
            // The last that starts by `t`, if it is known to last until then.
            let i = self.held.partition_point(|f| f.0 <= t);
            if i > 0 && (i < self.held.len() || self.ended || self.held[i - 1].1 > t) {
                return Ok(self.held[i - 1].2.clone());
            }
            let near = i > 0 && (sought || t - self.held[i - 1].0 < Time(self.frame.ticks() * 48));
            if !near {
                if sought && !self.held.is_empty() {
                    // Before the first frame there is: that one.
                    return Ok(self.held[0].2.clone());
                }
                if !sought {
                    let lead = if back { Time(self.frame.ticks() * (self.keep as i64 - 4)) } else { Time::ZERO };
                    self.held.clear();
                    self.ended = false;
                    self.decoder.seek((t - lead).max(Time::ZERO)).map_err(|e| e.to_string())?;
                    sought = true;
                }
            }
            match self.decoder.next_frame().map_err(|e| e.to_string())? {
                Some(f) => {
                    let l = Luma::of(&f, self.shrink, self.turn).ok_or("its frames cannot be read")?;
                    self.held.push_back((f.pts, f.pts + f.duration, l));
                    if self.held.len() > self.keep {
                        self.held.pop_front();
                    }
                }
                None if self.held.is_empty() => return Err("there is no picture there".into()),
                None => self.ended = true,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Smooth noise: the same everywhere it is asked, between pixels too.
    fn noise(seed: u32, x: f64, y: f64) -> f64 {
        let hash = |x: i64, y: i64| {
            let mut h = (x as u32).wrapping_mul(0x8da6_b343) ^ (y as u32).wrapping_mul(0xd816_3841) ^ seed.wrapping_mul(0xcb1a_b31f);
            h = (h ^ (h >> 13)).wrapping_mul(0x5bd1_e995);
            ((h ^ (h >> 15)) & 0xffff) as f64 / 65535.0
        };
        let (x0, y0) = (x.floor(), y.floor());
        let s = |t: f64| t * t * (3.0 - 2.0 * t);
        let (fx, fy, x0, y0) = (s(x - x0), s(y - y0), x0 as i64, y0 as i64);
        let (a, b) = (hash(x0, y0) * (1.0 - fx) + hash(x0 + 1, y0) * fx, hash(x0, y0 + 1) * (1.0 - fx) + hash(x0 + 1, y0 + 1) * fx);
        a * (1.0 - fy) + b * fy
    }

    const W: usize = 480;
    const H: usize = 270;
    /// Picture pixels to a brightness pixel: not square, as anamorphic is.
    const UNIT: [f64; 2] = [4.0, 3.0];
    const START: [f64; 2] = [700.0, 400.0];
    const HALF: f64 = 150.0;

    /// A shot: a textured disc, `m` from where it began, over a textured
    /// background that moves on its own; `light` times as bright; hidden
    /// left of `wall` (picture pixels).
    fn shot(m: Moved, back: f64, light: f64, wall: f64) -> Luma {
        let undo = m.back();
        let px = (0..W * H)
            .map(|i| {
                let p = [((i % W) as f64 + 0.5) * UNIT[0], ((i / W) as f64 + 0.5) * UNIT[1]];
                let o = undo.point(p);
                let (dx, dy) = (o[0] - START[0], o[1] - START[1]);
                let v = if p[0] < wall {
                    noise(3, p[0] / 30.0, p[1] / 30.0)
                } else if dx.hypot(dy) < HALF {
                    0.6 * noise(1, o[0] / 25.0, o[1] / 25.0) + 0.4 * noise(2, o[0] / 60.0, o[1] / 60.0)
                } else {
                    noise(4, (p[0] + back) / 40.0, p[1] / 40.0)
                };
                // (With a camera's noise on it.)
                let grain = noise(5, i as f64 * 1.7, m.tx * 7.3 + light * 91.0) * 6.0 - 3.0;
                ((40.0 + 150.0 * v) * light + grain).clamp(0.0, 255.0) as u8
            })
            .collect();
        Luma { w: W, h: H, px }
    }

    fn disc(r: f64) -> Vec<[f32; 2]> {
        (0..48).map(|i| (i as f64 / 48.0 * std::f64::consts::TAU).sin_cos()).map(|(s, c)| [(START[0] + c * r) as f32, (START[1] + s * r) as f32]).collect()
    }

    /// Turned by `deg`, `k` times as large, about its middle, and moved.
    fn pose(deg: f64, k: f64, d: [f64; 2]) -> Moved {
        let (s, c) = deg.to_radians().sin_cos();
        let (a, b) = (k * c, k * s);
        Moved { a, b, tx: START[0] - (a * START[0] - b * START[1]) + d[0], ty: START[1] - (b * START[0] + a * START[1]) + d[1] }
    }

    fn off(found: &Moved, truth: &Moved) -> f64 {
        let (a, b) = (found.point(START), truth.point(START));
        (a[0] - b[0]).hypot(a[1] - b[1])
    }

    /// A loose shape around something that swings, turns and doubles in
    /// size while the light goes and the background moves the other way.
    #[test]
    fn follows_moves_turns_and_growth() {
        let mut t = Tracker::new(shot(Moved::NOT, 0.0, 1.0, 0.0), &disc(HALF * 1.1), UNIT).unwrap();
        for i in 1..=60 {
            let x = i as f64;
            let truth = pose(x * 0.75, 1.0 + x / 60.0, [400.0 * (x / 12.0).sin(), 150.0 * (x / 9.0).sin()]);
            let m = t.next(shot(truth, x * 9.0, 1.0 - x / 120.0, 0.0)).unwrap_or_else(|| panic!("lost at {i}"));
            assert!(off(&m, &truth) < 0.6, "frame {i}: {} px off", off(&m, &truth));
            assert!((m.rotation() - truth.rotation()).abs() < 0.2, "frame {i}: {}° for {}°", m.rotation(), truth.rotation());
            assert!((m.scale() / truth.scale() - 1.0).abs() < 0.005, "frame {i}: ×{} for ×{}", m.scale(), truth.scale());
        }
    }

    /// A hand-held shot of a scene with something large going through it, a
    /// cut, and then a blank wall.
    #[test]
    fn the_camera_is_followed_whatever_moves() {
        let scene = |cam: Moved, i: f64| {
            let undo = cam.back();
            let px = (0..W * H).map(|k| {
                let p = [((k % W) as f64 + 0.5) * UNIT[0], ((k / W) as f64 + 0.5) * UNIT[1]];
                let o = undo.point(p);
                let v = if (o[0] - 300.0 - i * 30.0).hypot(o[1] - 450.0) < 200.0 { noise(1, (o[0] - i * 30.0) / 25.0, o[1] / 25.0) } else { noise(4, o[0] / 40.0, o[1] / 40.0) };
                (40.0 + 150.0 * v + noise(5, k as f64 * 1.7, i * 7.3) * 6.0) as u8
            });
            Luma { w: W, h: H, px: px.collect() }
        };
        let middle = [960.0, 405.0];
        let at = |i: f64| Moved::about(middle, 1.5 * (i / 2.3).sin(), 1.0 + 0.03 * (i / 5.0).sin(), [i * 6.0 + 25.0 * i.sin(), 20.0 * (i * 1.3).sin()]);
        let mut c = Camera::new(scene(at(0.0), 0.0), UNIT);
        for i in 1..=40 {
            let i = i as f64;
            let truth = at(i).after(&at(0.0).back());
            let m = c.next(scene(at(i), i));
            for p in [middle, [100.0, 100.0], [1800.0, 700.0]] {
                let (a, b) = (m.point(p), truth.point(p));
                assert!((a[0] - b[0]).hypot(a[1] - b[1]) < 1.0, "frame {i}: {a:?}, wanted {b:?}");
            }
        }
        assert_eq!(c.blind, 0);
        let was = c.next(scene(at(41.0), 41.0));
        assert_eq!(c.next(Luma { w: W, h: H, px: vec![90; W * H] }), was);
        assert_eq!(c.next(shot(Moved::NOT, 0.0, 1.0, 0.0)), was);
        assert_eq!(c.blind, 2);
    }

    /// Partly covered, it is still followed; covered, it is lost, and does
    /// not go on with what covers it.
    #[test]
    fn says_when_it_is_covered() {
        let mut t = Tracker::new(shot(Moved::NOT, 0.0, 1.0, 0.0), &disc(HALF), UNIT).unwrap();
        for i in 1..=40 {
            let truth = pose(0.0, 1.0, [i as f64 * 6.0, 0.0]);
            // A wall slides over it from the left.
            let wall = 400.0 + i as f64 * 20.0;
            let covered = (wall - (START[0] + i as f64 * 6.0 - HALF)) / (2.0 * HALF);
            match t.next(shot(truth, 0.0, 1.0, wall)) {
                Some(m) => assert!(off(&m, &truth) < 0.6 && covered < 0.95, "frame {i}, {covered:.2} covered: {} px off", off(&m, &truth)),
                None => {
                    assert!(covered > 0.35, "lost at frame {i}, only {covered:.2} covered");
                    return;
                }
            }
        }
        panic!("never lost");
    }

    /// Out of the picture, or never anything to hold on to.
    #[test]
    fn says_when_there_is_nothing() {
        let mut t = Tracker::new(shot(Moved::NOT, 0.0, 1.0, 0.0), &disc(HALF), UNIT).unwrap();
        let mut held = 0;
        while held < 60 {
            let truth = pose(0.0, 1.0, [held as f64 * -30.0, 0.0]);
            match t.next(shot(truth, 0.0, 1.0, 0.0)) {
                Some(m) => assert!(off(&m, &truth) < 4.0, "{held}: {}", off(&m, &truth)),
                None => break,
            }
            held += 1;
        }
        // Its middle leaves at frame 23, the last of it at 28.
        assert!((18..=28).contains(&held), "{held}");
        assert!(Tracker::new(Luma { w: W, h: H, px: vec![90; W * H] }, &disc(HALF), UNIT).is_none());
    }

    #[test]
    fn pictures_are_shrunk_and_turned_upright() {
        // 4×2, bright on the left.
        let f = |w: u32, h: u32, px: Vec<u8>| VideoFrame { pts: Time::ZERO, duration: Time(1), width: w, height: h, format: PixelFormat::Nv12, color: Default::default(), data: ve_ports::FrameData::Cpu { strides: vec![w as usize], planes: vec![px, vec![]] } };
        let left = || f(4, 2, vec![200, 200, 0, 0, 200, 200, 0, 0]);
        let l = Luma::of(&left(), 2, 0).unwrap();
        assert_eq!((l.w, l.h, l.px), (2, 1, vec![200, 0]));
        // Turned a quarter clockwise its left is on top.
        let l = Luma::of(&left(), 2, 90).unwrap();
        assert_eq!((l.w, l.h, l.px), (1, 2, vec![200, 0]));
        assert_eq!(Luma::of(&left(), 2, 180).unwrap().px, [0, 200]);
        assert_eq!(Luma::of(&left(), 2, 270).unwrap().px, [0, 200]);
    }

    /// Ten frames a second, a key frame every 20; its brightness is its
    /// number. Counts what it decodes.
    struct Counting(i64, Arc<std::sync::atomic::AtomicUsize>);
    impl VideoDecoder for Counting {
        fn seek(&mut self, t: Time) -> Result<(), ve_ports::MediaError> {
            self.0 = t.ticks() * 10 / ve_time::TICKS_PER_SECOND;
            Ok(())
        }
        fn next_frame(&mut self) -> Result<Option<VideoFrame>, ve_ports::MediaError> {
            if self.0 >= 200 {
                return Ok(None);
            }
            self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tenth = ve_time::TICKS_PER_SECOND / 10;
            let f = VideoFrame { pts: Time(self.0 * tenth), duration: Time(tenth), width: 2, height: 2, format: PixelFormat::Nv12, color: Default::default(), data: ve_ports::FrameData::Cpu { planes: vec![vec![self.0 as u8; 4], vec![]], strides: vec![2] } };
            self.0 += 1;
            Ok(Some(f))
        }
    }

    #[test]
    fn frames_are_read_either_way_without_waste() {
        let tenth = ve_time::TICKS_PER_SECOND / 10;
        let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut r = LumaReader::new(Box::new(Counting(0, n.clone())), Resolved { path: None, guard: Box::new(()) }, (2, 2), Time(tenth), 1, 0);
        let mut at = |i: i64, back| r.at(Time(i * tenth + 5), back).unwrap().px[0] as i64;
        assert!((0..200).all(|i| at(i, false) == i));
        assert_eq!(at(230, false), 199, "the last goes on showing");
        assert!((0..200).rev().all(|i| at(i, true) == i));
        assert_eq!([at(3, false), at(150, false), at(10, true)], [3, 150, 10]);
        let n = n.load(std::sync::atomic::Ordering::Relaxed);
        assert!(n < 480, "{n} frames decoded");
    }
}
