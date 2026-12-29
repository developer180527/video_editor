//! A frame of the sequence, resolved for the compositor: which pictures —
//! decoded (from originals or proxies), generated, or nested sequences —
//! transformed how, with which GPU effects, through which transitions.

use std::sync::Arc;
use std::time::Duration;

use ve_media::{Lookup, VideoPool};
use ve_model::*;
use ve_plugin_host::{intrinsic, EffectKind, Implementation, ParamInfo, Registry};
use ve_render::{FramePlan, GpuEffect, Layer, LayerSource, NestedLayers, Quality, RenderLayer, RenderTransition, WorkingSpace};

pub struct Frame {
    pub plan: FramePlan,
    pub layers: Vec<RenderLayer>,
    pub seq_size: (u32, u32),
    pub space: WorkingSpace,
    /// Every layer shows its exact frame (false while decoding catches up).
    pub complete: bool,
    /// Layers that could not be shown at all, and why ("clip.mov: not found").
    pub missing: Vec<String>,
}

fn as_vec4(v: &Value) -> [f32; 4] {
    match v {
        Value::Bool(b) => [*b as u8 as f32, 0.0, 0.0, 0.0],
        Value::Int(i) => [*i as f32, 0.0, 0.0, 0.0],
        Value::Float(f) => [*f as f32, 0.0, 0.0, 0.0],
        Value::Vec2([x, y]) => [*x as f32, *y as f32, 0.0, 0.0],
        Value::Color(c) => *c,
        Value::Choice(c) => [*c as f32, 0.0, 0.0, 0.0],
        Value::Text(_) => [0.0; 4],
    }
}

/// Parameter values as a shader receives them, in declaration order.
/// Colours are stored display-encoded (what the picker shows) and reach
/// the shader linear, in the working space (the ABI's rule).
fn param_values(info: &[ParamInfo], given: &[(String, Value)], space: WorkingSpace) -> Vec<[f32; 4]> {
    info.iter()
        .map(|p| {
            let v = given.iter().find(|(k, _)| *k == p.id).map(|(_, v)| as_vec4(v)).unwrap_or(p.default.map(|d| d as f32));
            match p.kind {
                ve_plugin_host::ParamKind::Color => ve_render::display_color_to_working(v, space),
                _ => v,
            }
        })
        .collect()
}

/// A point of an upright picture `size` big, in the picture as it is stored.
fn stored([x, y]: [f32; 2], size: (u32, u32), turn: u16) -> [f32; 2] {
    let (w, h) = (size.0.max(1) as f32, size.1.max(1) as f32);
    let (sw, sh) = if turn % 180 == 90 { (h, w) } else { (w, h) };
    let [u, v] = ve_render::turn_uv([x / w, y / h], turn);
    [u * sw, v * sh]
}

/// `e`'s masks as they are now, on a picture `size` big that is stored
/// `turn` degrees from upright.
fn gpu_masks(e: &ve_render::ResolvedEffect, size: (u32, u32), turn: u16) -> Vec<ve_render::GpuMask> {
    let get = |name: &str| e.params.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    e.masks
        .iter()
        .filter(|m| m.enabled)
        .map(|m| {
            let at = m.place(get);
            ve_render::GpuMask {
                points: m.outline(&at).into_iter().map(|p| stored(p, size, turn)).collect(),
                feather: at.feather as f32,
                expansion: at.expansion as f32,
                opacity: at.opacity as f32 / 100.0,
                inverted: m.inverted,
                mode: m.mode,
            }
        })
        .collect()
}

/// What the LUT effect's shader needs besides its amount: the table's
/// shape and domain, and the way to display colours and back.
fn lut_values(l: &Lut, space: WorkingSpace) -> Vec<[f32; 4]> {
    let wide = |v: [f32; 3]| [v[0], v[1], v[2], 0.0];
    let mut v = vec![[l.size as f32, l.curves as u8 as f32, 0.0, 0.0], wide(l.domain[0]), wide(l.domain[1])];
    v.extend(ve_render::lut_matrices(space).into_iter().flatten());
    v
}

/// `l` as a shader reads it: a cube's blue slices side by side. Made once
/// per table while it is in use: the compositor knows it by its address.
fn lut_table(key: &str, l: &Lut) -> Arc<ve_render::Table> {
    use std::sync::Mutex;
    static MADE: Mutex<Vec<(String, Arc<ve_render::Table>)>> = Mutex::new(Vec::new());
    let mut made = MADE.lock().unwrap_or_else(|p| p.into_inner());
    if let Some((_, t)) = made.iter().find(|(k, _)| k == key) {
        return t.clone();
    }
    let n = l.size as usize;
    let (w, h) = if l.curves { (n, 1) } else { (n * n, n) };
    let one = half::f16::ONE.to_le_bytes();
    let mut rgba16f = Vec::with_capacity(w * h * 8);
    for y in 0..h {
        for x in 0..w {
            let i = if l.curves { x } else { (x / n * n + y) * n + x % n };
            for c in &l.table[i * 3..i * 3 + 3] {
                rgba16f.extend(c.to_le_bytes());
            }
            rgba16f.extend(one);
        }
    }
    let t = Arc::new(ve_render::Table { width: w as u32, height: h as u32, rgba16f });
    if made.len() >= 16 {
        made.remove(0);
    }
    made.push((key.to_string(), t.clone()));
    t
}

/// Resolve `plan` (of the active sequence). With `wait`, block for exact
/// frames (export); without, take what the decoders have (playback).
pub fn resolve(project: &Project, plan: FramePlan, registry: &Registry, pool: &Arc<VideoPool>, wait: Option<Duration>) -> Frame {
    let seq = project.active();
    let seq_size = seq.map(|s| (s.format.width, s.format.height)).unwrap_or((1920, 1080));
    let space = WorkingSpace::from_name(seq.map(|s| s.format.working_space.as_str()).unwrap_or("ACEScg"));
    let scale = plan.width as f32 / seq_size.0.max(1) as f32;
    let mut r = Resolver { project, registry, pool, wait, proxies: plan.proxies, scale, space, complete: true, missing: Vec::new() };
    let layers = plan.layers.iter().filter_map(|l| r.layer(l, seq_size)).collect();
    let (complete, missing) = (r.complete, r.missing);
    Frame { plan, layers, seq_size, space, complete, missing }
}

struct Resolver<'a> {
    project: &'a Project,
    registry: &'a Registry,
    pool: &'a Arc<VideoPool>,
    wait: Option<Duration>,
    proxies: bool,
    /// Output pixels per sequence pixel (preview quality).
    scale: f32,
    space: WorkingSpace,
    complete: bool,
    missing: Vec<String>,
}

impl Resolver<'_> {
    /// A decoded picture of `media` at `t`, as the mode allows.
    fn picture(&mut self, name: &str, media: &MediaRef, t: ve_time::Time) -> Option<Arc<ve_ports::VideoFrame>> {
        match self.wait {
            Some(timeout) => match self.pool.frame_blocking(media, t, timeout) {
                Ok(f) => Some(f),
                Err(e) => {
                    self.missing.push(format!("{name}: {e}"));
                    None
                }
            },
            None => match self.pool.frame(media, t) {
                Lookup::Exact(f) => Some(f),
                Lookup::Nearest(f) => {
                    self.complete = false;
                    Some(f)
                }
                Lookup::Pending => {
                    self.complete = false;
                    None
                }
                Lookup::Failed(e) => {
                    self.missing.push(format!("{name}: {e}"));
                    None
                }
            },
        }
    }

    /// One evaluated layer of a sequence whose format is `seq_size`.
    fn layer(&mut self, l: &Layer, seq_size: (u32, u32)) -> Option<RenderLayer> {
        let out = |n: u32| ((n as f32 * self.scale).round() as u32).max(1);
        // The picture, and its size as Motion sees it.
        let mut turn = 0;
        // Which moment of the media is shown: the frame's own, where there is one.
        let mut moment = l.source_time;
        let (source, size, generator) = match &l.source {
            ClipSource::Asset { asset, .. } => {
                let a = self.project.assets.get(asset)?;
                let frame = self.picture(&a.name, a.picture_media(self.proxies), l.source_time)?;
                // Upright, at the original's size (a proxy stands in for it;
                // anamorphic pixels are stretched by the size itself).
                let video = a.info.as_ref().and_then(|i| i.video.as_ref());
                turn = video.map_or(0, |v| v.rotation);
                moment = frame.pts + ve_time::Time(frame.duration.ticks() / 2);
                let size = video.map_or((frame.width, frame.height), |v| v.display_size());
                (LayerSource::Frame(frame), size, None)
            }
            ClipSource::Generator { plugin } if plugin.id == intrinsic::ADJUSTMENT => (LayerSource::Backdrop, seq_size, Some(plugin.clone())),
            ClipSource::Generator { plugin } => {
                // Its parameters are its own effect on the clip.
                let params = l.effects.iter().find(|e| e.plugin == *plugin).map(|e| e.params.clone()).unwrap_or_default();
                let source = match ve_render::generate::picture(&plugin.id, &params, out(seq_size.0), out(seq_size.1), self.scale) {
                    Some(f) => LayerSource::Frame(f),
                    None => {
                        let info = self.registry.find(plugin).filter(|i| i.kind == EffectKind::Generator)?;
                        LayerSource::Shader(GpuEffect {
                            key: format!("{}@{}", plugin.id, plugin.major_version),
                            wgsl: info.wgsl.as_deref()?.into(),
                            params: param_values(&info.params, &params, self.space),
                            time: l.clip_time.as_seconds_f64() as f32,
                            mips: info.reads_levels, table: None, masks: vec![]
                        })
                    }
                };
                (source, seq_size, Some(plugin.clone()))
            }
            // (A caption reaches here as the title that draws it.)
            ClipSource::Caption { .. } => return None,
            ClipSource::Sequence { sequence, angle } => {
                let nested = self.project.sequences.get(sequence)?.clone();
                let quality = Quality { scale: self.scale, use_proxies: self.proxies };
                let mut plan = ve_render::evaluate(&nested, l.source_time, quality);
                // Multicam: just the chosen angle (a video track of the nest).
                if let Some(a) = angle {
                    let track = nested.tracks.iter().filter(|t| t.kind == TrackKind::Video).nth(*a as usize).map(|t| t.id);
                    plan.layers.retain(|x| Some(x.track) == track);
                }
                let nsize = (nested.format.width, nested.format.height);
                let layers = plan.layers.iter().filter_map(|x| self.layer(x, nsize)).collect();
                (LayerSource::Nested(Box::new(NestedLayers { width: plan.width, height: plan.height, seq_size: nsize, layers })), nsize, None)
            }
        };
        let (motion, frame) = l.steadied(self.project, seq_size, size, moment);
        let (opacity, blend) = l.opacity();
        let effects = l
            .effects
            .iter()
            .filter(|e| Some(&e.plugin) != generator.as_ref()) // a generator's own parameters are not a filter
            .filter_map(|e| {
                let info = self.registry.find(&e.plugin)?;
                if matches!(info.implementation, Implementation::Intrinsic) || info.kind != EffectKind::Filter {
                    return None;
                }
                let mut params = param_values(&info.params, &e.params, self.space);
                let mut table = None;
                if e.plugin.id == intrinsic::LUT {
                    // One that has not been chosen (or is gone) does nothing.
                    let key = e.params.iter().find_map(|(k, v)| if let ("lut", Value::Text(t)) = (k.as_str(), v) { Some(t) } else { None })?;
                    let lut = self.project.luts.get(key)?;
                    params.extend(lut_values(lut, self.space));
                    table = Some(lut_table(key, lut));
                }
                Some(GpuEffect {
                    key: format!("{}@{}", e.plugin.id, e.plugin.major_version),
                    wgsl: info.wgsl.as_deref()?.into(),
                    params,
                    time: l.clip_time.as_seconds_f64() as f32,
                    mips: info.reads_levels,
                    table,
                    masks: gpu_masks(e, size, turn),
                })
            })
            .collect();
        // Opacity's masks are the clip's own.
        let mut masks = l.effects.iter().find(|e| e.plugin.id == intrinsic::OPACITY).map(|e| gpu_masks(e, size, turn)).unwrap_or_default();
        // Stabilized, it stays within the frame it had.
        if let Some(frame) = frame {
            masks.truncate(8);
            let mode = if masks.is_empty() { MaskMode::Add } else { MaskMode::Intersect };
            masks.push(ve_render::GpuMask { points: frame.map(|p| stored(p, size, turn)).to_vec(), feather: 0.0, expansion: 0.0, opacity: 1.0, inverted: false, mode });
        }
        let transition = l.transition.as_ref().map(|t| {
            // A transition without a picture of its own (an audio crossfade
            // put on video) dissolves.
            let info = self.registry.find(&t.plugin).filter(|i| i.wgsl.is_some()).or_else(|| self.registry.find(&intrinsic::plugin_ref(intrinsic::DISSOLVE)));
            let effect = info.map_or_else(
                || GpuEffect { key: String::new(), wgsl: "".into(), params: vec![], time: 0.0, mips: false, table: None, masks: vec![] },
                |i| GpuEffect {
                    key: format!("{}@{}", i.plugin.id, i.plugin.major_version),
                    wgsl: i.wgsl.as_deref().unwrap_or_default().into(),
                    params: param_values(&i.params, &t.params, self.space),
                    time: 0.0,
                    mips: i.reads_levels, table: None, masks: vec![]
                },
            );
            let incoming = t.incoming.as_ref().and_then(|x| self.layer(x, seq_size));
            Box::new(RenderTransition { effect, progress: t.progress as f32, incoming, self_incoming: t.self_incoming })
        });
        Some(RenderLayer { source, size, motion, opacity, blend, effects, masks, transition, turn })
    }
}

/// Ask the decoders to get ready for the clips that start on each video track
/// within `ahead` of `t`, so a cut plays without a stall.
pub fn prefetch(project: &Project, t: ve_time::Time, ahead: ve_time::Time, proxies: bool, pool: &Arc<VideoPool>) {
    let Some(seq) = project.active() else { return };
    for track in seq.tracks.iter().filter(|tr| tr.kind == TrackKind::Video && tr.enabled) {
        let next = track.clips.get(track.insertion_index(t)).filter(|c| c.enabled && c.timeline_start <= t + ahead);
        if let Some((ClipSource::Asset { asset, .. }, c)) = next.map(|c| (&c.source, c)) {
            if let Some(a) = project.assets.get(asset) {
                pool.prefetch(a.picture_media(proxies), c.media_time(ve_time::Time::ZERO));
            }
        }
    }
}

/// Every effect shader `project` uses — filters, generators, transitions,
/// in every sequence — keyed as frames resolve them, so they can be
/// compiled ahead of the first frame that shows them
/// ([`ve_render::EffectPipelines::warm`]).
pub fn effect_shaders(project: &Project, registry: &Registry) -> Vec<GpuEffect> {
    let mut out: Vec<GpuEffect> = Vec::new();
    let mut add = |r: &PluginRef| {
        let Some(info) = registry.find(r) else { return };
        let Some(wgsl) = info.wgsl.as_deref() else { return };
        let key = format!("{}@{}", r.id, r.major_version);
        if !out.iter().any(|e| e.key == key) {
            out.push(GpuEffect { key, wgsl: wgsl.into(), params: vec![], time: 0.0, mips: info.reads_levels, table: None, masks: vec![] });
        }
    };
    for seq in project.sequences.values() {
        for track in seq.tracks.iter().filter(|t| t.kind == TrackKind::Video) {
            for clip in track.clips.iter() {
                if let ClipSource::Generator { plugin } = &clip.source {
                    add(plugin);
                }
                clip.effects.iter().for_each(|e| add(&e.plugin));
                for t in [&clip.transition_in, &clip.transition_out].into_iter().flatten() {
                    add(&t.plugin);
                }
            }
        }
    }
    out
}
