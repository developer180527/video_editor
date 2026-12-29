//! Masks in the interface: their rows in Effect Controls, and their shape on
//! the Program monitor — drag it to move it, a corner to size it, the knob
//! above it to turn it, a path's points to reshape it; or click out a new
//! path, point by point.

use std::sync::Arc;

use libgui::*;
use ve_engine::{intrinsic, Command, EffectInfo, ParamInfo, ParamKind, TrackEnd, TrackMethod, TrackRequest};
use ve_model::*;
use ve_render::Motion;

use crate::effects::set_at;
use crate::EditorUi;

/// The mask on the monitor, or the path being drawn there.
#[derive(Clone, Debug, PartialEq)]
pub enum MaskFocus {
    Mask { clip: ClipId, effect: EffectId, mask: MaskId },
    /// Corners so far, in picture pixels.
    Draw { clip: ClipId, effect: EffectId, points: Vec<[f64; 2]> },
}

/// What a drag on the monitor holds, and how the mask was at the press.
#[derive(Clone, Debug)]
pub(crate) struct MaskDrag {
    what: Part,
    place: MaskPlace,
    /// Where it was pressed, in picture pixels.
    from: [f64; 2],
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Part {
    Body,
    Corner,
    Turn,
    Point(usize),
}

/// How near (px) a handle is picked.
const PICK: f32 = 9.0;

/// Whether `e` can be kept to part of the picture: it draws, or it is the
/// clip's opacity.
pub(crate) fn maskable(e: &Effect, info: Option<&EffectInfo>) -> bool {
    e.plugin.id == intrinsic::OPACITY || info.is_some_and(|i| i.kind == ve_engine::EffectKind::Filter && i.wgsl.is_some())
}

/// A mask's numbers, as Effect Controls shows any effect's.
pub(crate) fn params(m: &Mask) -> Vec<ParamInfo> {
    let inf = f64::INFINITY;
    let p = |id: &str, label: &str, kind, min, max, d: f64| ParamInfo { id: m.param(id), label: label.into(), kind, min, max, default: [d, 0.0, 0.0, 0.0], animatable: true };
    vec![
        p("center", "Mask Position", ParamKind::Vec2, -inf, inf, 0.0),
        p("size", "Mask Size", ParamKind::Vec2, 1.0, inf, 100.0),
        p("rotation", "Mask Rotation", ParamKind::Float, -inf, inf, 0.0),
        p("feather", "Mask Feather", ParamKind::Float, 0.0, 4000.0, 0.0),
        p("expansion", "Mask Expansion", ParamKind::Float, -4000.0, 4000.0, 0.0),
        p("opacity", "Mask Opacity", ParamKind::Float, 0.0, 100.0, 100.0),
    ]
}

impl EditorUi {
    /// The size of `clip`'s picture, in the pixels its masks are in.
    fn picture_size(&self, clip: &Clip) -> [f64; 2] {
        let f = self.active_seq().map(|s| (s.format.width, s.format.height)).unwrap_or((1920, 1080));
        let size = match &clip.source {
            ClipSource::Asset { asset, .. } => self.snap().assets.get(asset).and_then(|a| a.info.as_ref()).and_then(|i| i.video.as_ref()).map(|v| v.display_size()),
            ClipSource::Sequence { sequence, .. } => self.snap().sequences.get(sequence).map(|s| (s.format.width, s.format.height)),
            _ => None,
        };
        let (w, h) = size.unwrap_or(f);
        [w as f64, h as f64]
    }

    /// `clip` with `f` done to the effect `effect`.
    fn change_effect(clip: &Clip, effect: EffectId, f: impl FnOnce(&mut Effect)) -> Command {
        let mut c = clip.clone();
        if let Some(e) = c.effects.iter_mut().find(|e| e.id == effect) {
            f(Arc::make_mut(e));
        }
        Command::SetClip { clip: Arc::new(c) }
    }

    /// Give `effect` a mask of `shape`, lying at `center`, `size` big.
    pub(crate) fn add_mask(&mut self, clip: &Clip, effect: EffectId, shape: MaskShape, center: [f64; 2], size: [f64; 2]) {
        let Some(e) = clip.effects.iter().find(|e| e.id == effect) else { return };
        let mask = Mask::new(format!("Mask {}", e.masks.len() + 1), shape);
        // Soft by a little: a hard edge is seldom what is wanted.
        let feather = (self.picture_size(clip)[1] / 40.0).round();
        let values = [("center", Value::Vec2(center)), ("size", Value::Vec2(size)), ("rotation", Value::Float(0.0)), ("feather", Value::Float(feather)), ("expansion", Value::Float(0.0)), ("opacity", Value::Float(100.0))];
        self.view.mask = Some(MaskFocus::Mask { clip: clip.id, effect, mask: mask.id });
        let cmd = Self::change_effect(clip, effect, |e| {
            for (k, v) in values {
                e.params.insert(mask.param(k), Param::Constant(v));
            }
            e.masks.push_back(Arc::new(mask));
        });
        self.run(Command::Batch { label: "Add Mask".into(), commands: vec![cmd] });
    }

    fn change_mask(&mut self, clip: &Clip, effect: EffectId, mask: MaskId, label: &str, f: impl FnOnce(&mut Mask)) {
        let cmd = Self::change_effect(clip, effect, |e| {
            if let Some(m) = e.masks.iter_mut().find(|m| m.id == mask) {
                f(Arc::make_mut(m));
            }
        });
        self.run(Command::Batch { label: label.into(), commands: vec![cmd] });
    }

    fn remove_mask(&mut self, clip: &Clip, effect: EffectId, mask: &Mask) {
        self.view.mask = None;
        let cmd = Self::change_effect(clip, effect, |e| {
            e.masks.retain(|m| m.id != mask.id);
            e.params = e.params.iter().filter(|(k, _)| !mask.owns(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
        });
        self.run(Command::Batch { label: "Delete Mask".into(), commands: vec![cmd] });
    }
}

impl EditorUi {
    /// Have mask `m` follow what it covers from the playhead on (or back).
    fn track_mask(&mut self, clip: &Clip, effect: EffectId, m: &Mask, backwards: bool) {
        self.engine.stop();
        self.view.mask = Some(MaskFocus::Mask { clip: clip.id, effect, mask: m.id });
        let request = TrackRequest { clip: clip.id, effect, mask: m.id, from: self.playhead, backwards, method: self.view.track_method };
        if let Err(why) = self.engine.track_mask(request) {
            self.errors.push(why);
        }
    }

    /// Say how a mask's tracking ended, once it has: where it was lost, the
    /// playhead goes, for the mask to be put right and tracked on from there.
    pub(crate) fn tracking_over(&mut self) {
        let Some((_, end, last)) = self.engine.tracked() else { return };
        if let (TrackEnd::Lost | TrackEnd::Stopped, Some(t)) = (&end, last) {
            self.seek(t);
        }
        match end {
            TrackEnd::Done => self.notes.push("The mask is tracked.".into()),
            TrackEnd::Stopped => {}
            TrackEnd::Lost => self.notes.push("The mask was followed up to here, then lost. Go on to where it can be seen again, put the mask over it, and track on.".into()),
            TrackEnd::Failed(why) => self.errors.push(why),
        }
    }
}

/// A mask's tracking: which way, what of it follows; or how far it is.
pub(crate) fn track_row(ui: &mut Ui, app: &mut EditorUi, clip: &Clip, e: &Effect, m: &Mask) {
    let t = ui.theme.clone();
    let now = app.engine.tracking();
    let line = Layout::row().width(Size::Grow(1.0)).height(Size::Fixed(20.0)).padding(Insets::xy(22.0, 0.0)).gap(6.0).align(Align::Start, Align::Center);
    ui.container(line, Frame::none(), |ui| {
        ui.text_with("Track", t.metrics.font_size, t.palette.text_muted);
        if let Some(now) = now.as_ref().filter(|n| n.request.mask == m.id) {
            ui.container(Layout::row().width(Size::Grow(1.0)).height(Size::Fixed(18.0)).align(Align::Start, Align::Center), Frame::none(), |ui| {
                ui.progress("", Some(now.progress()));
            });
            let r = ui.button_keyed(("mask-track-stop", m.id), "Stop");
            ui.tooltip(&r, "Stop here, and keep what has been tracked");
            if r.clicked {
                now.stop();
            }
            return;
        }
        for (backwards, label, tip) in [(true, "Backward", "Follow what is inside the mask from the playhead back to the start of the clip"), (false, "Forward", "Follow what is inside the mask from the playhead to the end of the clip")] {
            let r = ui.button_keyed(("mask-track", m.id, backwards), label);
            ui.tooltip(&r, tip);
            if r.clicked {
                app.track_mask(clip, e.id, m, backwards);
            }
        }
        let mut method = TrackMethod::ALL.iter().position(|x| *x == app.view.track_method).unwrap_or(0);
        ui.container(Layout::row().width(Size::Fixed(176.0)).height(Size::Fixed(18.0)), Frame::none(), |ui| {
            ui.combo(&format!("mask-track-{}", m.id), &mut method, &TrackMethod::ALL.map(|m| m.label()));
        });
        app.view.track_method = TrackMethod::ALL[method.min(2)];
    });
}

/// The buttons that give effect `e` a mask.
pub(crate) fn add_row(ui: &mut Ui, app: &mut EditorUi, clip: &Clip, e: &Effect) {
    let t = ui.theme.clone();
    let line = Layout::row().width(Size::Grow(1.0)).height(Size::Fixed(20.0)).padding(Insets::xy(22.0, 0.0)).gap(6.0).align(Align::Start, Align::Center);
    ui.container(line, Frame::none(), |ui| {
        ui.text_with("Mask", t.metrics.font_size, t.palette.text_muted);
        let [w, h] = app.picture_size(clip);
        for (label, shape) in [("Ellipse", MaskShape::Ellipse), ("Rectangle", MaskShape::Rectangle)] {
            if ui.button_keyed(("mask-add", e.id, label), label).clicked {
                app.add_mask(clip, e.id, shape, [w / 2.0, h / 2.0], [(h * 0.5).round(), (h * 0.5).round()]);
            }
        }
        let drawing = matches!(&app.view.mask, Some(MaskFocus::Draw { effect, .. }) if *effect == e.id);
        let r = ui.button_keyed(("mask-draw", e.id), if drawing { "Cancel" } else { "Draw" });
        ui.tooltip(&r, "Click points on the Program monitor; click the first again (or press Return) to close the shape");
        if r.clicked {
            app.view.mask = (!drawing).then(|| MaskFocus::Draw { clip: clip.id, effect: e.id, points: Vec::new() });
        }
    });
}

/// A mask's own row: pick it, how it joins the others, inverted, delete.
pub(crate) fn mask_row(ui: &mut Ui, app: &mut EditorUi, clip: &Clip, e: &Effect, index: usize, m: &Mask) {
    let focused = matches!(&app.view.mask, Some(MaskFocus::Mask { mask, .. }) if *mask == m.id);
    let line = Layout::row().width(Size::Grow(1.0)).height(Size::Fixed(20.0)).padding(Insets::xy(16.0, 0.0)).gap(6.0).align(Align::Start, Align::Center);
    ui.container(line, Frame::none(), |ui| {
        let mut on = m.enabled;
        if ui.checkbox_keyed(("mask-on", m.id), "", &mut on).clicked {
            app.change_mask(clip, e.id, m.id, if on { "Mask On" } else { "Mask Off" }, |m| m.enabled = on);
        }
        let name = ui.button_keyed(("mask-name", m.id), &if focused { format!("● {}", m.name) } else { m.name.clone() });
        ui.tooltip(&name, "Show it on the Program monitor, to move and shape");
        if name.clicked {
            app.view.mask = (!focused).then_some(MaskFocus::Mask { clip: clip.id, effect: e.id, mask: m.id });
        }
        let mut mode = m.mode as usize;
        // (The first has nothing to join, unless it is taken away.)
        if index > 0 || mode != 0 {
            ui.container(Layout::row().width(Size::Fixed(86.0)).height(Size::Fixed(18.0)), Frame::none(), |ui| {
                ui.combo(&format!("mask-mode-{}", m.id), &mut mode, &["Add", "Subtract", "Intersect"]);
            });
            if mode != m.mode as usize {
                app.change_mask(clip, e.id, m.id, "Mask Mode", |m| m.mode = [MaskMode::Add, MaskMode::Subtract, MaskMode::Intersect][mode.min(2)]);
            }
        }
        let mut inverted = m.inverted;
        if ui.checkbox_keyed(("mask-inv", m.id), "Inverted", &mut inverted).clicked {
            app.change_mask(clip, e.id, m.id, "Invert Mask", |m| m.inverted = inverted);
        }
        if let MaskShape::Path { smooth, .. } = &m.shape {
            let mut s = *smooth;
            if ui.checkbox_keyed(("mask-smooth", m.id), "Smooth", &mut s).clicked {
                app.change_mask(clip, e.id, m.id, "Mask Shape", |m| {
                    if let MaskShape::Path { smooth, .. } = &mut m.shape {
                        *smooth = s;
                    }
                });
            }
        }
        ui.flex();
        let rm = crate::widgets::icon_button(ui, ("mask-rm", m.id), crate::widgets::Icon::Trash, 14.0, false);
        ui.tooltip(&rm, "Delete mask");
        if rm.clicked {
            app.remove_mask(clip, e.id, m);
        }
    });
}

/// Between a clip's picture and the sequence it is placed in by Motion.
#[derive(Clone, Copy)]
struct Placed(Motion);

impl Placed {
    fn out(&self, p: [f64; 2]) -> [f64; 2] {
        let m = &self.0;
        let (s, c) = (m.rotation as f64).to_radians().sin_cos();
        let k = m.scale as f64 / 100.0;
        let (x, y) = ((p[0] - m.anchor[0] as f64) * k, (p[1] - m.anchor[1] as f64) * k);
        [x * c - y * s + m.position[0] as f64, x * s + y * c + m.position[1] as f64]
    }

    fn back(&self, p: [f64; 2]) -> [f64; 2] {
        let m = &self.0;
        let (s, c) = (m.rotation as f64).to_radians().sin_cos();
        let k = (m.scale as f64 / 100.0).abs().max(1e-6) * (m.scale as f64).signum();
        let (x, y) = (p[0] - m.position[0] as f64, p[1] - m.position[1] as f64);
        [(x * c + y * s) / k + m.anchor[0] as f64, (y * c - x * s) / k + m.anchor[1] as f64]
    }
}

/// What the monitor draws for the mask in hand: lines and handles, in
/// sequence pixels.
#[derive(Default)]
pub(crate) struct Overlay {
    pub lines: Vec<[[f32; 2]; 2]>,
    pub knobs: Vec<[f32; 2]>,
    pub cursor: Option<Cursor>,
}

/// The mask in hand on the monitor: takes the pointer (`r`), and says what to
/// draw. `None` when there is none, and the monitor is its usual self.
/// `scale`: screen pixels per sequence pixel; `to_seq`: from the screen.
pub(crate) fn on_monitor(ui: &mut Ui, app: &mut EditorUi, r: &Response, scale: f32, to_seq: &dyn Fn(Vec2) -> [f32; 2]) -> Option<Overlay> {
    let (clip_id, effect) = match app.view.mask.as_ref()? {
        MaskFocus::Mask { clip, effect, .. } | MaskFocus::Draw { clip, effect, .. } => (*clip, *effect),
    };
    let found = app.snap().find_clip(clip_id).map(|(s, _, c)| (s.clone(), c.clone()));
    // Gone, or not the clip in hand any more: let go of it.
    let Some((seq, clip)) = found.filter(|_| app.view.selection.is_empty() || app.view.selection.contains(&clip_id)) else {
        app.view.mask = None;
        return None;
    };
    if !clip.timeline_range().contains(app.playhead) {
        return None;
    }
    let [w, h] = app.picture_size(&clip);
    let t = app.playhead - clip.timeline_start;
    let e = clip.effects.iter().find(|e| e.id == effect)?.clone();
    let placed = Placed(ve_render::motion_at(app.snap(), &clip, t, (seq.format.width, seq.format.height), (w as u32, h as u32)));
    let seq_of = |p: [f64; 2]| placed.out(p).map(|v| v as f32);
    let pointer_seq = to_seq(r.mouse_pos);
    let pointer = placed.back(pointer_seq.map(|v| v as f64));
    let near = |p: [f32; 2]| ((p[0] - pointer_seq[0]).hypot(p[1] - pointer_seq[1])) * scale <= PICK;
    let mut o = Overlay::default();
    let loop_of = |pts: &[[f32; 2]], closed: bool| -> Vec<[[f32; 2]; 2]> {
        let n = if closed { pts.len() } else { pts.len().saturating_sub(1) };
        (0..n).map(|i| [pts[i], pts[(i + 1) % pts.len()]]).collect()
    };

    // Drawing a path: each click a corner; the first again closes it.
    if let Some(MaskFocus::Draw { points, .. }) = &app.view.mask {
        let mut points = points.clone();
        let on: Vec<[f32; 2]> = points.iter().map(|p| seq_of(*p)).collect();
        let at_first = points.len() >= 3 && near(on[0]);
        let enter = !ui.any_popup_open() && ui.consume_shortcut(Shortcut::plain(Key::Enter));
        if ui.consume_shortcut(Shortcut::plain(Key::Escape)) {
            app.view.mask = None;
            return None;
        }
        if points.len() >= 3 && (enter || (r.clicked && at_first)) {
            let (fractions, center, size) = Mask::fit(&points);
            app.add_mask(&clip, effect, MaskShape::Path { points: fractions, smooth: false }, center, size);
            return Some(o);
        }
        if r.clicked && points.len() < MASK_POINTS {
            points.push(pointer);
            app.view.mask = Some(MaskFocus::Draw { clip: clip_id, effect, points });
        }
        o.lines = loop_of(&on, false);
        if let (Some(last), true) = (on.last(), r.hovered) {
            o.lines.push([*last, if at_first { on[0] } else { pointer_seq }]);
        }
        o.knobs = on;
        o.cursor = Some(if at_first { Cursor::Pointer } else { Cursor::Crosshair });
        return Some(o);
    }

    let Some(MaskFocus::Mask { mask, .. }) = app.view.mask else { return None };
    // (Just added: the document has it in a moment.)
    let m = e.masks.iter().find(|m| m.id == mask)?.clone();
    let place = m.place(|k| e.params.get(k).map(|p| p.value_at(t)));
    let turned = |p: &MaskPlace, x: f64, y: f64| {
        let (s, c) = p.rotation.to_radians().sin_cos();
        [p.center[0] + x * c - y * s, p.center[1] + x * s + y * c]
    };
    let (hw, hh) = (place.size[0] / 2.0, place.size[1] / 2.0);
    let corners = [[-hw, -hh], [hw, -hh], [hw, hh], [-hw, hh]].map(|[x, y]| seq_of(turned(&place, x, y)));
    // The knob stands clear of the box, whatever the zoom.
    let up = 24.0 / (scale as f64 * (placed.0.scale as f64 / 100.0).abs().max(1e-3));
    let (top, knob) = (seq_of(turned(&place, 0.0, -hh)), seq_of(turned(&place, 0.0, -hh - up)));
    let points: Vec<[f32; 2]> = match &m.shape {
        MaskShape::Path { points, .. } => points.iter().map(|p| seq_of(turned(&place, p[0] as f64 * place.size[0], p[1] as f64 * place.size[1]))).collect(),
        _ => Vec::new(),
    };
    let local = |p: [f64; 2], place: &MaskPlace| {
        let (s, c) = place.rotation.to_radians().sin_cos();
        let (x, y) = (p[0] - place.center[0], p[1] - place.center[1]);
        [x * c + y * s, y * c - x * s]
    };
    let l = local(pointer, &place);
    let part = if near(knob) {
        Some(Part::Turn)
    } else if let Some(i) = points.iter().position(|p| near(*p)) {
        Some(Part::Point(i))
    } else if corners.iter().any(|c| near(*c)) {
        Some(Part::Corner)
    } else if l[0].abs() <= hw && l[1].abs() <= hh {
        Some(Part::Body)
    } else {
        None
    };
    if r.pressed {
        app.drag_gesture = app.next_gesture();
        app.mask_drag = part.map(|what| MaskDrag { what, place, from: pointer });
        if part.is_some() {
            app.engine.stop();
        }
    }
    let held = app.mask_drag.clone();
    if let (Some(d), Some(_)) = (&held, crate::drag_from(&mut app.drag_start, r, [0.0; 2])) {
        let by = [pointer[0] - d.from[0], pointer[1] - d.from[1]];
        let set = |app: &mut EditorUi, name: &str, v: Value| {
            let key = m.param(name);
            let stored = e.params.get(&key).cloned().unwrap_or(Param::Constant(v.clone()));
            let value = Some(set_at(&stored, t, v));
            app.engine.execute_merging(Command::SetEffectParam { clip: clip_id, effect, param: key, value }, app.drag_gesture);
        };
        let tenth = |v: f64| (v * 10.0).round() / 10.0;
        match d.what {
            Part::Body => set(app, "center", Value::Vec2([tenth(d.place.center[0] + by[0]), tenth(d.place.center[1] + by[1])])),
            Part::Corner => {
                let l = local(pointer, &d.place);
                let mut size = [(l[0].abs() * 2.0).max(1.0), (l[1].abs() * 2.0).max(1.0)];
                if r.modifiers.shift {
                    // In proportion to what it was.
                    let k = (size[0] / d.place.size[0].max(1.0)).max(size[1] / d.place.size[1].max(1.0));
                    size = [d.place.size[0] * k, d.place.size[1] * k];
                }
                set(app, "size", Value::Vec2(size.map(tenth)));
            }
            Part::Turn => {
                let angle = |p: [f64; 2]| (p[1] - d.place.center[1]).atan2(p[0] - d.place.center[0]).to_degrees();
                let mut turn = d.place.rotation + angle(pointer) - angle(d.from);
                if r.modifiers.shift {
                    turn = (turn / 15.0).round() * 15.0;
                }
                set(app, "rotation", Value::Float(tenth(turn)));
            }
            Part::Point(i) => {
                let l = local(pointer, &d.place);
                let to = [(l[0] / d.place.size[0].max(1.0)) as f32, (l[1] / d.place.size[1].max(1.0)) as f32];
                let cmd = EditorUi::change_effect(&clip, effect, |e| {
                    if let Some(MaskShape::Path { points, .. }) = e.masks.iter_mut().find(|x| x.id == mask).map(|m| &mut Arc::make_mut(m).shape) {
                        if let Some(p) = points.get_mut(i) {
                            *p = to;
                        }
                    }
                });
                app.engine.execute_merging(cmd, app.drag_gesture);
            }
        }
    }
    if !r.active {
        app.mask_drag = None;
    }
    // A click beside it lets go of it.
    if r.clicked && held.is_none() && part.is_none() {
        app.view.mask = None;
    }
    o.lines = loop_of(&m.outline(&place).into_iter().map(|p| seq_of(p.map(|v| v as f64))).collect::<Vec<_>>(), true);
    o.lines.push([top, knob]);
    o.knobs = if points.is_empty() { corners.to_vec() } else { points };
    o.knobs.push(knob);
    o.cursor = held.map(|d| d.what).or(part).map(|p| match p {
        Part::Body => Cursor::Grab,
        _ => Cursor::Pointer,
    });
    Some(o)
}
