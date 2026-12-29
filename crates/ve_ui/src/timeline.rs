//! The timeline: one custom surface with its own zoom, two-way scroll, track
//! headers, tools, snapping and drag-and-drop.
//!
//! Every tool works the same way. While the pointer is down the tool's edit
//! is **built** from the drag (with `ve_command::edit`) and applied to a copy
//! of the project, and that copy is what is drawn — so the preview is exactly
//! the edit that will happen. On release the same command is sent to the
//! engine as one undo step. An edit that would break the project (a move onto
//! another clip) is drawn as the original with a red outline and is not sent.

use std::sync::Arc;

use libgui::*;
use ve_engine::{edit, Command, CommandError, Edge, Snapshot};
use ve_model::*;
use ve_time::{Time, Timecode};

use crate::bands;
use crate::features::{marker_color, GENERATOR_PAYLOAD, TRANSITION_PAYLOAD};
use crate::project::{add_effect, EFFECT_PAYLOAD};
use crate::theme::REEL;
use crate::widgets::{draw_icon, icon_button, Icon};
use crate::{EditorUi, Tool, ASSET_PAYLOAD, FILES_PAYLOAD};

const HEADER_W: f32 = 148.0;
const RULER_H: f32 = 26.0;
const BAR: f32 = 11.0;
/// How close, in px, the pointer must be to an edge to grab it.
const EDGE_PX: f32 = 6.0;
/// How close, in px, the pointer must be to a marker to pick it.
const MARKER_PX: f32 = 5.0;
/// The name strip along a clip's top; below it is the body.
const STRIP_H: f32 = 15.0;
/// A caption track's row: a line of text and the header's buttons.
const CAPTION_H: f32 = 34.0;
/// How close, in px, an edge must come to another to snap.
const SNAP_PX: f32 = 8.0;
/// Rows shorter than this hide clips' rubber bands.
const BAND_MIN_H: f32 = 40.0;
/// Where an audio header's second line (the record button) starts.
const HEADER_LINE2: f32 = 28.0;
/// How low and tall a track can be made.
const TRACK_H: (f32, f32) = (26.0, 320.0);
/// How far out and in the timeline zooms, px per second: a day across a
/// window; a frame as wide as a thumb.
pub(crate) const ZOOM: (f32, f32) = (0.02, 1200.0);
/// A drag this near an end of the view scrolls it.
const SCROLL_PX: f32 = 28.0;

const TOOLS: [(Icon, Tool, &str); 10] = [
    (Icon::Select, Tool::Select, "Selection (V)"),
    (Icon::TrackSelect, Tool::TrackSelect, "Track Select Forward (A)"),
    (Icon::Ripple, Tool::Ripple, "Ripple Edit (B)"),
    (Icon::Rolling, Tool::Rolling, "Rolling Edit (N)"),
    (Icon::Razor, Tool::Razor, "Razor (C)"),
    (Icon::Slip, Tool::Slip, "Slip (Y)"),
    (Icon::Pen, Tool::Pen, "Pen (P)"),
    (Icon::Rect, Tool::Rect, "Rectangle"),
    (Icon::Type, Tool::Type, "Type (T)"),
    (Icon::Hand, Tool::Hand, "Hand (H)"),
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Drag {
    Playhead,
    ScrollX,
    ScrollY,
    Hand,
    /// `anchor` is the time under the pointer at the press; deltas are taken
    /// from it, so the edit is recomputed from scratch every frame.
    Move { clip: ClipId, anchor: Time, track: TrackId },
    /// A box around clips to select, from here: seconds, and height in the
    /// tracks (so it stays put when they scroll).
    Box { x: f32, y: f32 },
    /// A track's lower edge, for its height: what it was, pressed at `y`.
    Height { track: TrackId, was: f32, y: f32 },
    Trim { clip: ClipId, edge: Edge, ripple: bool, anchor: Time },
    Roll { left: ClipId, right: ClipId, anchor: Time },
    Slip { clip: ClipId, anchor: Time },
    /// The rubber band's line, grabbed at clip time `at` and height `y`
    /// (the level before the drag is in `View::band_orig`).
    Band { clip: ClipId, at: Time, y: f32 },
    /// A key on the rubber band.
    BandKey { clip: ClipId, index: usize },
}

/// One track's row on screen.
#[derive(Clone)]
struct Row {
    id: TrackId,
    kind: TrackKind,
    name: String,
    top: f32,
    height: f32,
}

fn rows(app: &EditorUi, seq: &Sequence) -> Vec<Row> {
    let captions = (0..seq.tracks.len()).filter(|&i| seq.tracks[i].kind == TrackKind::Caption).rev();
    let video = (0..seq.tracks.len()).filter(|&i| seq.tracks[i].kind == TrackKind::Video).rev();
    let audio = (0..seq.tracks.len()).filter(|&i| seq.tracks[i].kind == TrackKind::Audio);
    let first_v = seq.tracks.iter().position(|t| t.kind == TrackKind::Video);
    let first_a = seq.tracks.iter().position(|t| t.kind == TrackKind::Audio);
    let mut top = 0.0;
    captions
        .chain(video)
        .chain(audio)
        .map(|i| {
            let t = &seq.tracks[i];
            let default = match t.kind {
                TrackKind::Caption => CAPTION_H,
                _ if Some(i) == first_v || Some(i) == first_a => 58.0,
                _ => 46.0,
            };
            let height = app.view.track_heights.get(&t.id).copied().unwrap_or(default);
            let r = Row { id: t.id, kind: t.kind, name: t.name.clone(), top, height };
            top += height + 1.0;
            r
        })
        .collect()
}

pub fn panel(ui: &mut Ui, app: &mut EditorUi) {
    let t = ui.theme.clone();
    let col = Layout::column().width(Size::Grow(1.0)).height(Size::Grow(1.0));
    ui.container(col, Frame { fill: t.palette.bg_panel, clip: true, ..Frame::none() }, |ui| {
        toolbar(ui, app);
        ui.container(Layout::row().width(Size::Grow(1.0)).height(Size::Grow(1.0)), Frame::none(), |ui| {
            tools(ui, app);
            ui.container(Layout::row().width(Size::Grow(1.0)).height(Size::Grow(1.0)), Frame::none(), |ui| surface(ui, app));
            meters(ui, app.meter_db);
        });
    });
}

fn toolbar(ui: &mut Ui, app: &mut EditorUi) {
    let row = Layout::row()
        .width(Size::Grow(1.0))
        .height(Size::Fixed(30.0))
        .padding(Insets::xy(8.0, 0.0))
        .gap(3.0)
        .align(Align::Start, Align::Center);
    ui.container(row, Frame { fill: REEL.chrome, ..Frame::none() }, |ui| {
        ui.text_with(&app.timecode(app.playhead), 14.0, REEL.timecode);
        ui.space(10.0);
        sequence_picker(ui, app);
        let nest = icon_button(ui, "nest", Icon::Insert, 22.0, false);
        ui.tooltip(&nest, "Nest… (the selected clips into a new sequence)");
        if nest.clicked {
            app.open_nest_dialog();
        }
        let snap = icon_button(ui, "snap", Icon::Snap, 22.0, app.view.snap);
        ui.tooltip(&snap, "Snap (S)");
        if snap.clicked {
            app.view.snap = !app.view.snap;
        }
        let link = icon_button(ui, "link", Icon::LinkedSelection, 22.0, app.view.linked);
        ui.tooltip(&link, "Linked Selection");
        if link.clicked {
            app.view.linked = !app.view.linked;
        }
        let marker = icon_button(ui, "markers", Icon::Marker, 22.0, false);
        ui.tooltip(&marker, "Add Marker (M)");
        if marker.clicked {
            app.add_marker();
        }
        // Tracks: a click opens a small menu (right-click or hold on a track
        // header does the same, with Delete).
        let add = icon_button(ui, "add-track", Icon::AddTrack, 22.0, false);
        ui.tooltip(&add, "Add Track");
        let menu = add.id.with("menu");
        if add.clicked {
            ui.open_popup(menu, add.rect);
        }
        let picked = ui.popup(menu, 160.0, |ui| {
            if ui.menu_item("Add Video Track").clicked {
                return Some(ve_model::TrackKind::Video);
            }
            if ui.menu_item("Add Audio Track").clicked {
                return Some(ve_model::TrackKind::Audio);
            }
            if ui.menu_item("Add Caption Track").clicked {
                return Some(ve_model::TrackKind::Caption);
            }
            None
        });
        if let Some(Some(kind)) = picked {
            ui.close_popup(menu);
            app.add_track(kind);
        }
        ui.flex();
        let tool = TOOLS.iter().find(|(_, t, _)| *t == app.view.tool).map(|x| x.2).unwrap_or("");
        ui.text_with(tool, 11.0, ui.theme.palette.text_faint);
        ui.space(8.0);
        let out = icon_button(ui, "zoom-out", Icon::Zoom, 20.0, false);
        ui.tooltip(&out, "Zoom Out (-)");
        if out.clicked {
            app.zoom_timeline(1.0 / 1.25);
        }
        let zin = icon_button(ui, "zoom-in", Icon::Zoom, 20.0, false);
        ui.tooltip(&zin, "Zoom In (=)");
        if zin.clicked {
            app.zoom_timeline(1.25);
        }
        let fit = icon_button(ui, "zoom-fit", Icon::Expand, 20.0, false);
        ui.tooltip(&fit, "Zoom to Sequence (\\)");
        if fit.clicked {
            app.zoom_to_fit();
        }
    });
}

impl EditorUi {
    /// Zoom the timeline about the playhead, or about the middle of the view
    /// when the playhead is out of it.
    pub(crate) fn zoom_timeline(&mut self, by: f32) {
        let v = &mut self.view;
        let head = self.playhead.as_seconds_f64() as f32 * v.pps - v.scroll_x;
        let at = if (0.0..=v.lanes_w).contains(&head) { head } else { v.lanes_w / 2.0 };
        let t = (v.scroll_x + at) / v.pps;
        v.pps = (v.pps * by).clamp(ZOOM.0, ZOOM.1);
        v.scroll_x = (t * v.pps - at).max(0.0);
        v.unfit = None;
    }

    /// Show the whole sequence; again, go back to how it was.
    pub(crate) fn zoom_to_fit(&mut self) {
        if let Some((pps, x)) = self.view.unfit.take() {
            (self.view.pps, self.view.scroll_x) = (pps, x);
            return;
        }
        let Some(end) = self.active_seq().map(|s| s.extent().as_seconds_f64() as f32).filter(|e| *e > 0.0) else { return };
        self.view.unfit = Some((self.view.pps, self.view.scroll_x));
        self.view.pps = ((self.view.lanes_w - 24.0).max(50.0) / end).clamp(ZOOM.0, ZOOM.1);
        self.view.scroll_x = 0.0;
    }
}

/// Which sequence the timeline shows, when there is more than one.
fn sequence_picker(ui: &mut Ui, app: &mut EditorUi) {
    let seqs: Vec<(SequenceId, String)> = app.snap().sequences.values().map(|s| (s.id, s.name.clone())).collect();
    if seqs.len() < 2 {
        return;
    }
    let active = app.snap().active_sequence;
    let mut i = seqs.iter().position(|(id, _)| Some(*id) == active).unwrap_or(0);
    let before = i;
    let names: Vec<&str> = seqs.iter().map(|(_, n)| n.as_str()).collect();
    ui.container(Layout::row().width(Size::Fixed(150.0)).height(Size::Fixed(20.0)), Frame::none(), |ui| {
        ui.combo("sequence", &mut i, &names);
    });
    if i != before {
        app.open_sequence(seqs[i].0);
    }
    ui.space(4.0);
}

fn tools(ui: &mut Ui, app: &mut EditorUi) {
    let col = Layout::column()
        .width(Size::Fixed(30.0))
        .height(Size::Grow(1.0))
        .padding(Insets::xy(3.0, 6.0))
        .gap(2.0)
        .align(Align::Center, Align::Start);
    ui.container(col, Frame { fill: REEL.chrome, ..Frame::none() }, |ui| {
        for (i, (icon, tool, name)) in TOOLS.iter().enumerate() {
            let r = icon_button(ui, ("tool", i), *icon, 24.0, app.view.tool == *tool);
            ui.tooltip(&r, name);
            if r.clicked {
                app.view.tool = *tool;
            }
        }
    });
}

/// What the pointer is over.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hit {
    Ruler,
    HBar,
    VBar,
    Header(TrackId, f32),
    /// The line under a track's header, to drag for its height.
    HeaderEdge(TrackId),
    /// A sequence marker on the ruler.
    Marker(MarkerId),
    /// A transition: the clip that owns it, and which edge.
    Transition { clip: ClipId, edge: Edge },
    Clip { clip: ClipId, track: TrackId, edge: Option<Edge> },
    /// A clip's rubber band (Opacity / Volume line), or a key on it.
    Band { clip: ClipId, track: TrackId },
    BandKey { clip: ClipId, track: TrackId, index: usize },
    /// Between two adjacent clips.
    Cut { left: ClipId, right: ClipId },
    Empty(TrackId),
    Nothing,
}

struct Geo {
    rect: Rect,
    track_x: f32,
    tracks_y: f32,
    view_w: f32,
    view_h: f32,
    pps: f32,
    scroll_x: f32,
    scroll_y: f32,
}

impl Geo {
    fn time_at(&self, x: f32) -> Time {
        Time::from_seconds_f64((((x - self.track_x + self.scroll_x) / self.pps).max(0.0)) as f64)
    }

    fn x_of(&self, t: Time) -> f32 {
        self.track_x + t.as_seconds_f64() as f32 * self.pps - self.scroll_x
    }

    fn row_at<'a>(&self, rows: &'a [Row], y: f32) -> Option<&'a Row> {
        let y = y - self.tracks_y + self.scroll_y;
        rows.iter().find(|r| y >= r.top && y < r.top + r.height + 1.0)
    }
}

/// `reach` scales how near the pointer must be to the thin targets (more
/// for a finger).
fn hit(g: &Geo, rows: &[Row], seq: &Sequence, pos: Vec2, reach: f32) -> Hit {
    let r = g.rect;
    if pos.y >= r.bottom() - BAR {
        return Hit::HBar;
    }
    if pos.x >= r.right() - BAR {
        return Hit::VBar;
    }
    if pos.y < g.tracks_y {
        if pos.x < g.track_x {
            return Hit::Nothing;
        }
        // Markers sit along the ruler's lower half.
        if pos.y > r.y + RULER_H * 0.45 {
            let m = seq.marks.markers.iter().filter(|m| (g.x_of(m.time) - pos.x).abs() <= MARKER_PX).min_by(|a, b| {
                (g.x_of(a.time) - pos.x).abs().total_cmp(&(g.x_of(b.time) - pos.x).abs())
            });
            if let Some(m) = m {
                return Hit::Marker(m.id);
            }
        }
        return Hit::Ruler;
    }
    let Some(row) = g.row_at(rows, pos.y) else { return Hit::Nothing };
    if pos.x < g.track_x {
        let below = g.tracks_y + row.top + row.height - g.scroll_y - pos.y;
        if below <= 4.0 * reach {
            return Hit::HeaderEdge(row.id);
        }
        return Hit::Header(row.id, pos.x - r.x);
    }
    let Some((_, track)) = seq.track(row.id) else { return Hit::Nothing };
    let t = g.time_at(pos.x);
    // In a clip's body a transition wins (it sits on the cut); in the name
    // strip the edges do, so a cut under a transition can still be trimmed.
    let in_body = pos.y - g.tracks_y + g.scroll_y - row.top >= STRIP_H;
    if in_body {
        for (clip, edge, a, b) in transition_spans(track) {
            if pos.x >= g.x_of(a) && pos.x <= g.x_of(b) {
                return Hit::Transition { clip, edge };
            }
        }
    }
    // Edges next: they are thin targets on top of the clip bodies.
    let near = |x: f32| (pos.x - x).abs() <= EDGE_PX;
    for (i, c) in track.clips.iter().enumerate() {
        let (x0, x1) = (g.x_of(c.timeline_start), g.x_of(c.timeline_range().end()));
        if near(x1) {
            if let Some(next) = track.clips.get(i + 1).filter(|n| n.timeline_start == c.timeline_range().end()) {
                return Hit::Cut { left: c.id, right: next.id };
            }
            return Hit::Clip { clip: c.id, track: row.id, edge: Some(Edge::End) };
        }
        if near(x0) {
            return Hit::Clip { clip: c.id, track: row.id, edge: Some(Edge::Start) };
        }
    }
    match track.clip_at(t) {
        Some(c) => {
            // The rubber band, where the body is tall enough to hold it.
            if in_body && row.height >= BAND_MIN_H {
                if let Some(tg) = bands::target(c, track.kind) {
                    if let Some(p) = bands::stored(c, tg) {
                        let y = g.tracks_y + row.top - g.scroll_y;
                        let area = bands::area(Rect::new(0.0, y, 1.0, row.height - 1.0), STRIP_H);
                        let x_of = |at: Time| g.x_of(c.timeline_start + at);
                        let t_of = |x: f32| (g.time_at(x) - c.timeline_start).clamp_to(Time::ZERO, c.source_range.duration);
                        match bands::over(p, tg.audio, area, x_of, t_of, pos, reach) {
                            Some(bands::Over::Key(index)) => return Hit::BandKey { clip: c.id, track: row.id, index },
                            Some(bands::Over::Line) => return Hit::Band { clip: c.id, track: row.id },
                            None => {}
                        }
                    }
                }
            }
            Hit::Clip { clip: c.id, track: row.id, edge: None }
        }
        None => Hit::Empty(row.id),
    }
}

/// The band is for the Selection and Pen tools; to the others it is the clip.
fn for_tool(tool: Tool, hit: Hit) -> Hit {
    match (tool, hit) {
        (Tool::Select | Tool::Pen, h) => h,
        (_, Hit::Band { clip, track } | Hit::BandKey { clip, track, .. }) => Hit::Clip { clip, track, edge: None },
        (_, h) => h,
    }
}

/// Where a band drag puts things, applied live (one undo step per drag).
fn band_drag(app: &mut EditorUi, snap_proj: &Project, seq: &Sequence, rows: &[Row], g: &Geo, drag: Drag, pos: Vec2) {
    let (clip_id, index) = match drag {
        Drag::Band { clip, .. } => (clip, None),
        Drag::BandKey { clip, index } => (clip, Some(index)),
        _ => return,
    };
    let Some((s, ti, c)) = snap_proj.find_clip(clip_id) else { return };
    let track = &s.tracks[ti];
    let (Some(tg), Some(row)) = (bands::target(c, track.kind), rows.iter().find(|r| r.id == track.id)) else { return };
    let Some(orig) = app.view.band_orig.clone() else { return };
    let y = g.tracks_y + row.top - g.scroll_y;
    let area = bands::area(Rect::new(0.0, y, 1.0, row.height - 1.0), STRIP_H);
    let next = match (drag, index, &orig) {
        (Drag::Band { at, y: y0, .. }, _, _) => bands::lift(&orig, at, (y0 - pos.y) / area.h, tg.audio),
        (_, Some(i), Param::Animated(keys)) if i < keys.len() => {
            let to = g.time_at(pos.x) - c.timeline_start;
            let f = (area.bottom() - pos.y) / area.h;
            let next = bands::drag_key(keys, i, to, f, tg.audio, seq.format.rate, c.source_range.duration);
            app.seek(c.timeline_start + next[i].time);
            Param::Animated(next)
        }
        _ => return,
    };
    if bands::stored(c, tg) != Some(&next) {
        send_band(app, c.id, tg, next);
    }
}

/// Set a band's level, as part of the current drag gesture.
fn send_band(app: &mut EditorUi, clip: ClipId, tg: bands::Target, level: Param) {
    app.pending_band = Some((clip, tg.effect, level.clone(), std::time::Instant::now()));
    let cmd = Command::SetEffectParam { clip, effect: tg.effect, param: tg.param.into(), value: Some(level) };
    app.engine.execute_merging(cmd, app.drag_gesture);
}

/// The band's level as last sent: a drag's last steps may not be published
/// yet, and a press built on the published level would put it back (a key
/// added right after a drag would hold a level from the middle of it).
fn band_level(app: &mut EditorUi, c: &Clip, tg: bands::Target) -> Option<Param> {
    let published = bands::stored(c, tg)?;
    match &app.pending_band {
        Some((clip, effect, level, at)) if (*clip, *effect) == (c.id, tg.effect) && level != published && at.elapsed().as_secs_f32() < 1.0 => {
            Some(level.clone())
        }
        _ => {
            app.pending_band = None;
            Some(published.clone())
        }
    }
}

/// A press on a clip's band: grab the line or a key; the Pen tool (or
/// Cmd/Ctrl with Selection) adds a key on the line first.
fn band_press(app: &mut EditorUi, snap_proj: &Project, seq: &Sequence, g: &Geo, hit: Hit, pos: Vec2, add: bool) -> Option<Drag> {
    let (clip_id, key) = match hit {
        Hit::Band { clip, .. } => (clip, None),
        Hit::BandKey { clip, index, .. } => (clip, Some(index)),
        _ => return None,
    };
    let (s, ti, c) = snap_proj.find_clip(clip_id)?;
    let tg = bands::target(c, s.tracks[ti].kind)?;
    let p = band_level(app, c, tg)?;
    app.view.selection = if app.view.linked { edit::linked(snap_proj, clip_id) } else { vec![clip_id] };
    if let Some(i) = app.view.selection.iter().position(|x| *x == clip_id) {
        app.view.selection.swap(0, i);
    }
    app.drag_gesture = app.next_gesture();
    let at = (g.time_at(pos.x) - c.timeline_start).clamp_to(Time::ZERO, c.source_range.duration);
    let index = match key {
        Some(i) => i,
        None if add => {
            let (keys, i) = bands::add_key(&p, at, seq.format.rate);
            send_band(app, c.id, tg, Param::Animated(keys.clone()));
            app.view.band_orig = Some(Param::Animated(keys));
            app.view.graph_key = Some(crate::graph::GraphKey { effect: tg.effect, param: tg.param.into(), index: i });
            return Some(Drag::BandKey { clip: clip_id, index: i });
        }
        None => {
            app.view.band_orig = Some(p);
            return Some(Drag::Band { clip: clip_id, at, y: pos.y });
        }
    };
    app.view.band_orig = Some(p.clone());
    app.view.graph_key = Some(crate::graph::GraphKey { effect: tg.effect, param: tg.param.into(), index });
    if let Param::Animated(k) = &p {
        if let Some(k) = k.get(index) {
            app.seek(c.timeline_start + k.time);
        }
    }
    Some(Drag::BandKey { clip: clip_id, index })
}

/// Every transition on `track` that plays: its owner, edge, and the
/// timeline span it covers.
fn transition_spans(track: &Track) -> Vec<(ClipId, Edge, Time, Time)> {
    let mut v = Vec::new();
    for (i, c) in track.clips.iter().enumerate() {
        if let Some(t) = &c.transition_in {
            v.push((c.id, Edge::Start, c.timeline_start - t.before, c.timeline_start + t.after));
        }
        let end = c.timeline_range().end();
        // A tail fade only plays where no clip follows directly.
        let followed = track.clips.get(i + 1).is_some_and(|n| n.timeline_start == end);
        if let (Some(t), false) = (&c.transition_out, followed) {
            v.push((c.id, Edge::End, end - t.before, end + t.after));
        }
    }
    v
}

/// Nearest snap point to any of `edges` within the snap distance: the
/// correction to add, and the point.
fn snap(points: &[Time], edges: &[Time], g: &Geo) -> Option<(Time, Time)> {
    let tol = SNAP_PX / g.pps;
    let mut best: Option<(Time, Time)> = None;
    for &e in edges {
        for &p in points {
            let d = p - e;
            if d.as_seconds_f64().abs() as f32 <= tol && best.is_none_or(|b| d.ticks().abs() < b.0.ticks().abs()) {
                best = Some((d, p));
            }
        }
    }
    best
}

/// What a drag stands for right now.
struct Pending {
    edit: Result<Command, CommandError>,
    /// What is selected once it is done, when that changes.
    select: Option<Vec<ClipId>>,
    /// What it says beside the pointer.
    says: String,
    /// Where it has snapped to.
    snapped: Option<Time>,
}

/// "+00:01:05" or "-12": as much as there is to say.
fn signed(t: Time, rate: ve_time::Rate) -> String {
    let tc = Timecode::from_time(Time(t.ticks().abs()), rate, rate.is_drop_frame_rate()).to_string();
    let short = tc.trim_start_matches("00:").trim_start_matches("00;");
    format!("{}{short}", if t < Time::ZERO { "-" } else { "+" })
}

/// The clips a move takes: the selection, when the one dragged is in it.
fn moving(app: &EditorUi, p: &Project, clip: ClipId) -> Vec<ClipId> {
    let sel = &app.view.selection;
    let mut all = if sel.contains(&clip) { sel.clone() } else { vec![clip] };
    if app.view.linked {
        for c in all.clone() {
            all.extend(edit::linked(p, c));
        }
    }
    // Only what is there: the clip dragged first.
    let mut seen = std::collections::HashSet::from([clip]);
    all.retain(|c| p.find_clip(*c).is_some() && seen.insert(*c));
    all.insert(0, clip);
    all
}

/// The edit a drag stands for right now. `copy`: a move leaves the clips
/// where they are, and puts down copies.
fn pending(app: &EditorUi, snap_proj: &Project, seq: &Sequence, g: &Geo, drag: Drag, pointer: Vec2, copy: bool) -> Option<Pending> {
    let rate = seq.format.rate;
    let now = g.time_at(pointer.x);
    let linked = app.view.linked;
    let points = |except: &[ClipId]| {
        if !app.view.snap {
            return vec![];
        }
        let mut v = edit::snap_points(seq, except, app.playhead);
        v.extend(seq.marks.markers.iter().map(|m| m.time));
        v.extend(seq.marks.in_point.into_iter().chain(seq.marks.out_point));
        v
    };
    let delta_from = |anchor: Time| (now - anchor).round_to_frame(rate);
    let tc = |t: Time| Timecode::from_time(t, rate, rate.is_drop_frame_rate()).to_string();
    // A trim that cannot go all the way goes as far as it can.
    let far = |delta: Time, snapped: Option<(Time, Time)>, says: &dyn Fn(Time) -> String, make: &dyn Fn(Time) -> Result<Command, CommandError>| {
        let want = delta + snapped.map_or(Time::ZERO, |s| s.0);
        if want == Time::ZERO {
            return None;
        }
        Some(match edit::as_far_as(want, rate, make) {
            Ok((c, by)) => Pending { edit: Ok(c), select: None, says: says(by), snapped: snapped.filter(|_| by == want).map(|s| s.1) },
            Err(e) => Pending { says: e.to_string(), edit: Err(e), select: None, snapped: None },
        })
    };
    match drag {
        Drag::Move { clip, anchor, track } => {
            let (_, _, c) = snap_proj.find_clip(clip)?;
            let group = moving(app, snap_proj, clip);
            let spans: Vec<ve_time::TimeRange> = group.iter().filter_map(|id| snap_proj.find_clip(*id)).map(|(_, _, c)| c.timeline_range()).collect();
            let first = spans.iter().map(|r| r.start).min()?;
            let mut by = delta_from(anchor).max(Time::ZERO - first);
            let edges: Vec<Time> = spans.iter().flat_map(|r| [r.start + by, r.end() + by]).collect();
            // (Copied, it can snap to itself.)
            let hold = snap(&points(if copy { &[] } else { &group }), &edges, g).filter(|s| first + by + s.0 >= Time::ZERO);
            by += hold.map_or(Time::ZERO, |s| s.0);
            // Up or down to a track of the same kind under the pointer.
            let rows = rows(app, seq);
            let kind = seq.track(track)?.1.kind;
            let lane = |id: TrackId| seq.tracks.iter().filter(|t| t.kind == kind).position(|t| t.id == id);
            let to = g.row_at(&rows, pointer.y).filter(|r| r.kind == kind).map_or(track, |r| r.id);
            let up = lane(to)? as isize - lane(track)? as isize;
            if by == Time::ZERO && up == 0 {
                return None;
            }
            let says = format!("{}   {}", signed(by, rate), tc(c.timeline_start + by));
            Some(match edit::move_clips(snap_proj, &group, by, kind, up, copy) {
                Ok((cmd, ids)) => Pending { edit: Ok(cmd), select: copy.then_some(ids), says, snapped: hold.map(|s| s.1) },
                Err(e) => Pending { says: e.to_string(), edit: Err(e), select: None, snapped: None },
            })
        }
        Drag::Trim { clip, edge, ripple, anchor } => {
            let (_, _, c) = snap_proj.find_clip(clip)?;
            let delta = delta_from(anchor);
            let at = match edge {
                Edge::Start => c.timeline_start + delta,
                Edge::End => c.timeline_range().end() + delta,
            };
            let group = if linked { edit::linked(snap_proj, clip) } else { vec![clip] };
            let hold = if ripple { None } else { snap(&points(&group), &[at], g) };
            let long = c.source_range.duration;
            let says = |by: Time| format!("{}   {} long", signed(by, rate), tc(if edge == Edge::Start { long - by } else { long + by }));
            far(delta, hold, &says, &|by| {
                if ripple {
                    return edit::ripple_trim(snap_proj, clip, edge, by, linked).and_then(|c| c.apply(snap_proj).map(|_| c));
                }
                let mut b = edit::Builder::new(snap_proj);
                for id in &group {
                    b.push(Command::TrimClip { clip: *id, edge, delta: by })?;
                }
                b.finish("Trim")
            })
        }
        Drag::Roll { left, right, anchor } => {
            let (_, _, l) = snap_proj.find_clip(left)?;
            let delta = delta_from(anchor);
            let cut = l.timeline_range().end();
            let hold = snap(&points(&[left, right]), &[cut + delta], g);
            far(delta, hold, &|by| format!("{}   {}", signed(by, rate), tc(cut + by)), &|by| edit::roll(snap_proj, left, right, by))
        }
        // Dragging right moves the picture right: earlier source frames.
        Drag::Slip { clip, anchor } => far(delta_from(anchor), None, &|by| signed(by, rate), &|by| edit::slip(snap_proj, clip, Time::ZERO - by, linked)),
        _ => None,
    }
}

/// The clips a box from `from` (seconds, height in the tracks) to `to`
/// touches.
fn boxed(seq: &Sequence, rows: &[Row], from: [f32; 2], to: [f32; 2]) -> Vec<ClipId> {
    let order = |a: f32, b: f32| (a.min(b), a.max(b));
    let ((t0, t1), (y0, y1)) = (order(from[0], to[0]), order(from[1], to[1]));
    let mut out = Vec::new();
    for row in rows.iter().filter(|r| r.top <= y1 && r.top + r.height >= y0) {
        let Some((_, t)) = seq.track(row.id) else { continue };
        out.extend(t.clips.iter().filter(|c| c.timeline_start.as_seconds_f64() as f32 <= t1 && c.timeline_range().end().as_seconds_f64() as f32 >= t0).map(|c| c.id));
    }
    out
}

fn surface(ui: &mut Ui, app: &mut EditorUi) {
    let snap_proj: Snapshot = app.st.snapshot.clone();
    let Some(seq) = snap_proj.active().cloned() else {
        ui.label_muted("No sequence.");
        return;
    };
    let rows = rows(app, &seq);

    // Media and effects dropped onto the timeline.
    let zone = ui.drop_zone(&[ASSET_PAYLOAD, FILES_PAYLOAD, EFFECT_PAYLOAD, TRANSITION_PAYLOAD, GENERATOR_PAYLOAD, crate::graphics::TEMPLATE_PAYLOAD]);

    let id = ui.make_id("timeline");
    let r = ui.interact_drag(id);
    let rect = r.rect;
    let content_h = rows.last().map_or(0.0, |r| r.top + r.height + 1.0);
    let end = seq.extent().as_seconds_f64() as f32 + 10.0;
    let mut g = Geo {
        rect,
        track_x: rect.x + HEADER_W,
        tracks_y: rect.y + RULER_H,
        view_w: (rect.w - HEADER_W - BAR).max(1.0),
        view_h: (rect.h - RULER_H - BAR).max(1.0),
        pps: app.view.pps,
        scroll_x: app.view.scroll_x,
        scroll_y: app.view.scroll_y,
    };
    let content_w = end * g.pps;
    app.view.lanes_w = g.view_w;
    let max_x = (content_w - g.view_w).max(0.0);
    let max_y = (content_h - g.view_h).max(0.0);

    // --- wheel: Cmd/Ctrl zooms about the pointer, Shift scrolls sideways ----
    if r.hovered || r.active {
        let s = ui.input().scroll;
        let m = ui.input().modifiers;
        if m.ctrl || m.logo {
            if s.y != 0.0 {
                app.view.unfit = None;
            }
            let anchor = (r.mouse_pos.x - g.track_x + app.view.scroll_x) / app.view.pps;
            app.view.pps = (app.view.pps * (1.0 + s.y * 0.0015).clamp(0.5, 2.0)).clamp(ZOOM.0, ZOOM.1);
            app.view.scroll_x = (anchor * app.view.pps - (r.mouse_pos.x - g.track_x)).clamp(0.0, (end * app.view.pps - g.view_w).max(0.0));
        } else if m.shift {
            app.view.scroll_x = (app.view.scroll_x - s.y - s.x).clamp(0.0, max_x);
        } else {
            app.view.scroll_y = (app.view.scroll_y - s.y).clamp(0.0, max_y);
            app.view.scroll_x = (app.view.scroll_x - s.x).clamp(0.0, max_x);
        }
        g.pps = app.view.pps;
        g.scroll_x = app.view.scroll_x;
        g.scroll_y = app.view.scroll_y;
    }

    let reach = if ui.input().pointer_kind == PointerKind::Touch { 2.5 } else { 1.0 };
    let under = for_tool(app.view.tool, hit(&g, &rows, &seq, r.mouse_pos, reach));
    let shift = r.modifiers.shift;
    let alt = r.modifiers.alt;

    // --- press: what the drag will be ---------------------------------------
    if r.pressed {
        app.view.drag_moved = false;
        app.view.selected_gap = None;
        // A press anywhere else in the tracks lets go of a picked transition
        // or marker, so Delete then means the clips.
        if matches!(under, Hit::Clip { .. } | Hit::Cut { .. } | Hit::Empty(_) | Hit::Ruler) {
            app.view.selected_transition = None;
            app.view.selected_marker = None;
        }
        app.view.drag = match under {
            Hit::HBar if max_x > 0.0 => Some(Drag::ScrollX),
            Hit::VBar if max_y > 0.0 => Some(Drag::ScrollY),
            Hit::Ruler => {
                app.engine.stop();
                app.seek(g.time_at(r.mouse_pos.x).round_to_frame(seq.format.rate));
                Some(Drag::Playhead)
            }
            Hit::Header(track, x) => {
                let y = rows.iter().find(|r| r.id == track).map_or(0.0, |row| r.mouse_pos.y - (g.tracks_y + row.top - g.scroll_y));
                header_click(app, &seq, track, x, y);
                None
            }
            Hit::HeaderEdge(track) => rows.iter().find(|r| r.id == track).map(|row| Drag::Height { track, was: row.height, y: r.mouse_pos.y }),
            Hit::Marker(id) => {
                app.engine.stop();
                app.view.selected_marker = Some(id);
                app.view.selected_transition = None;
                if let Some(m) = seq.marks.markers.iter().find(|m| m.id == id) {
                    app.seek(m.time);
                }
                None
            }
            Hit::Transition { clip, edge } => {
                app.view.selected_transition = Some((clip, edge));
                app.view.selected_marker = None;
                app.view.selection.clear();
                None
            }
            _ if app.view.tool == Tool::Hand => Some(Drag::Hand),
            Hit::Band { .. } | Hit::BandKey { .. } => {
                app.engine.stop();
                let _ = crate::drag_from(&mut app.drag_start, &r, [0.0, 0.0]);
                let add = app.view.tool == Tool::Pen || r.modifiers.logo || r.modifiers.ctrl;
                band_press(app, &snap_proj, &seq, &g, under, r.mouse_pos, add)
            }
            hit => press_tool(app, &snap_proj, &seq, &g, hit, r.mouse_pos, shift, alt),
        };
    }
    // A click that shakes a little is not a drag.
    if matches!(app.view.drag, Some(Drag::Move { .. } | Drag::Trim { .. } | Drag::Roll { .. } | Drag::Slip { .. } | Drag::Box { .. })) && crate::drag_from(&mut app.drag_start, &r, [0.0, 0.0]).is_some() {
        app.view.drag_moved = true;
    }

    // --- right-click (or touch and hold): a menu for what is under it -------
    if r.secondary_pressed {
        app.view.drag = None;
        let at = g.time_at(r.mouse_pos.x).round_to_frame(seq.format.rate);
        // What a menu item acts on is what was clicked: select it first.
        match under {
            Hit::Clip { clip, .. } if !app.view.selection.contains(&clip) => {
                app.view.selection = if app.view.linked { edit::linked(&snap_proj, clip) } else { vec![clip] };
            }
            Hit::Transition { clip, edge } => {
                app.view.selected_transition = Some((clip, edge));
                app.view.selection.clear();
            }
            Hit::Marker(id) => app.view.selected_marker = Some(id),
            Hit::Empty(track) if seq.track(track).and_then(|(_, t)| edit::gap_at(t, g.time_at(r.mouse_pos.x))).is_some() => {
                app.view.selection.clear();
                app.view.selected_gap = Some((track, g.time_at(r.mouse_pos.x)));
            }
            // "Add Caption Here" and "Export Captions" mean this track.
            Hit::Header(track, _) | Hit::Empty(track) if seq.track(track).is_some_and(|(_, t)| t.kind == TrackKind::Caption) => {
                app.view.selection.clear();
                app.view.caption_track = Some(track);
            }
            Hit::BandKey { clip, index, .. } => {
                app.view.selection = vec![clip];
                if let Some(tg) = snap_proj.find_clip(clip).and_then(|(s, ti, c)| bands::target(c, s.tracks[ti].kind)) {
                    app.view.graph_key = Some(crate::graph::GraphKey { effect: tg.effect, param: tg.param.into(), index });
                }
            }
            Hit::Band { clip, .. } if !app.view.selection.contains(&clip) => {
                app.view.selection = if app.view.linked { edit::linked(&snap_proj, clip) } else { vec![clip] };
            }
            _ => {}
        }
        let under = match under {
            Hit::Band { clip, track } => Hit::Clip { clip, track, edge: None },
            h => h,
        };
        app.view.timeline_menu = Some((under, at));
    }
    if let Some((Hit::BandKey { clip, index, .. }, _)) = app.view.timeline_menu {
        let found = snap_proj.find_clip(clip).and_then(|(s, ti, c)| {
            let tg = bands::target(c, s.tracks[ti].kind)?;
            match bands::stored(c, tg)? {
                Param::Animated(k) if index < k.len() => Some((tg, k.clone())),
                _ => None,
            }
        });
        match found {
            Some((tg, keys)) => {
                let choice = ui.context_menu(&r, |ui| {
                    let mut c = None;
                    for (label, interp) in crate::keys::INTERPS {
                        if ui.menu_item_ex(label, None, index + 1 < keys.len() || interp == Interp::Hold).clicked {
                            c = Some(Some(interp));
                        }
                    }
                    ui.menu_separator();
                    if ui.menu_item("Delete Keyframe").clicked {
                        c = Some(None);
                    }
                    c
                });
                match choice {
                    Some(Some(c)) => {
                        app.view.timeline_menu = None;
                        let next = match c {
                            Some(interp) => {
                                let mut k = keys;
                                k[index].interp = interp;
                                Param::Animated(k)
                            }
                            // The last key gone: the level it held, constant.
                            None if keys.len() == 1 => Param::Constant(keys[0].value.clone()),
                            None => {
                                let mut k = keys;
                                k.remove(index);
                                Param::Animated(k)
                            }
                        };
                        app.view.graph_key = None;
                        app.run(Command::SetEffectParam { clip, effect: tg.effect, param: tg.param.into(), value: Some(next) });
                    }
                    Some(None) => {}
                    None => app.view.timeline_menu = None,
                }
            }
            None => app.view.timeline_menu = None,
        }
    } else if let Some((target, at)) = app.view.timeline_menu {
        let info = MenuInfo::of(&snap_proj, &seq, target, &app.view.selection, app.engine.source().is_some(), !app.view.copied.is_empty(), app.view.selected_gap.is_some());
        match ui.context_menu(&r, |ui| menu_items(ui, &info, target, at)) {
            Some(Some(choice)) => {
                app.view.timeline_menu = None;
                choose(app, &snap_proj, &seq, choice, at);
            }
            Some(None) => {}
            None => app.view.timeline_menu = None,
        }
    }

    // --- double-click: edit a marker, open a nest -------------------------------
    if r.double_clicked {
        match under {
            Hit::Marker(id) => app.edit_marker(id),
            Hit::Clip { clip, .. } => {
                if let Some(ClipSource::Sequence { sequence, .. }) = snap_proj.find_clip(clip).map(|(_, _, c)| c.source.clone()) {
                    app.view.drag = None;
                    app.open_sequence(sequence);
                    return;
                }
                if snap_proj.find_clip(clip).is_some_and(|(_, _, c)| c.caption().is_some()) {
                    app.show_captions(true);
                }
            }
            _ => {}
        }
    }

    // --- drag ----------------------------------------------------------------
    let mut preview: Option<(Project, bool)> = None; // (project to draw, valid)
    let mut says: Option<(String, Option<Time>)> = None;
    app.view.edge_scroll = false;
    if let Some(drag) = app.view.drag {
        // At an end of the view the timeline comes along.
        let carried = matches!(drag, Drag::Playhead) || (app.view.drag_moved && matches!(drag, Drag::Move { .. } | Drag::Trim { .. } | Drag::Roll { .. } | Drag::Box { .. }));
        if r.active && carried {
            let x = r.mouse_pos.x - g.track_x;
            let over = if x < SCROLL_PX { x - SCROLL_PX } else { (x - (g.view_w - SCROLL_PX)).max(0.0) };
            let to = (app.view.scroll_x + over.clamp(-120.0, 120.0) * 12.0 * ui.input().dt.min(0.05)).clamp(0.0, max_x.max(app.view.scroll_x));
            if over != 0.0 && to != app.view.scroll_x {
                app.view.scroll_x = to;
                g.scroll_x = to;
                app.view.edge_scroll = true;
            }
        }
        if r.active {
            match drag {
                Drag::Playhead => app.seek(g.time_at(r.mouse_pos.x).round_to_frame(seq.format.rate)),
                Drag::ScrollX => {
                    let span = (g.view_w / content_w.max(1.0) * g.view_w).max(28.0);
                    let travel = (g.view_w - span).max(1.0);
                    app.view.scroll_x = (app.view.scroll_x + r.drag_delta.x * max_x / travel).clamp(0.0, max_x);
                }
                Drag::ScrollY => {
                    let span = (g.view_h / content_h.max(1.0) * g.view_h).max(28.0);
                    let travel = (g.view_h - span).max(1.0);
                    app.view.scroll_y = (app.view.scroll_y + r.drag_delta.y * max_y / travel).clamp(0.0, max_y);
                }
                Drag::Hand => {
                    app.view.scroll_x = (app.view.scroll_x - r.drag_delta.x).clamp(0.0, max_x);
                    app.view.scroll_y = (app.view.scroll_y - r.drag_delta.y).clamp(0.0, max_y);
                }
                Drag::Height { track, was, y } => {
                    app.view.track_heights.insert(track, (was + r.mouse_pos.y - y).clamp(TRACK_H.0, TRACK_H.1));
                }
                Drag::Box { x, y } if app.view.drag_moved => {
                    let to = [(r.mouse_pos.x - g.track_x + g.scroll_x) / g.pps, r.mouse_pos.y - g.tracks_y + g.scroll_y];
                    let mut sel = app.view.box_base.clone();
                    for c in boxed(&seq, &rows, [x, y], to) {
                        let group = if app.view.linked && !alt { edit::linked(&snap_proj, c) } else { vec![c] };
                        sel.extend(group.into_iter().filter(|c| !app.view.box_base.contains(c)));
                    }
                    let mut seen = std::collections::HashSet::new();
                    sel.retain(|c| seen.insert(*c));
                    app.view.selection = sel;
                }
                // Past the dead zone only: a click is not a drag.
                Drag::Band { .. } | Drag::BandKey { .. } if crate::drag_from(&mut app.drag_start, &r, [0.0, 0.0]).is_some() => {
                    band_drag(app, &snap_proj, &seq, &rows, &g, drag, r.mouse_pos);
                }
                _ => {}
            }
        }
        let doing = if app.view.drag_moved { pending(app, &snap_proj, &seq, &g, drag, r.mouse_pos, alt) } else { None };
        if let Some(p) = doing {
            let applied = p.edit.and_then(|cmd| cmd.apply(&snap_proj).map(|a| (cmd, a.project)));
            preview = Some(match applied {
                Ok((cmd, project)) => {
                    if r.released {
                        if let Some(ids) = p.select {
                            app.view.selection = ids;
                        }
                        app.run(cmd);
                    }
                    (project, true)
                }
                Err(_) => ((*snap_proj).clone(), false),
            });
            says = Some((p.says, p.snapped));
        }
        // Let go of where it was pressed: a click. One of several selected
        // clips is then the one meant; on nothing, the gap there.
        if r.released && !app.view.drag_moved {
            match drag {
                Drag::Move { clip, .. } if !shift => app.view.selection = if app.view.linked { edit::linked_first(&snap_proj, clip) } else { vec![clip] },
                Drag::Box { x, y } => {
                    let at = Time::from_seconds_f64(x.max(0.0) as f64);
                    let track = rows.iter().find(|r| y >= r.top && y < r.top + r.height + 1.0).map(|r| r.id);
                    app.view.selected_gap = track.filter(|t| seq.track(*t).is_some_and(|(_, t)| edit::gap_at(t, at).is_some())).map(|t| (t, at));
                }
                _ => {}
            }
        }
        if r.released || !r.active {
            app.view.drag = None;
        }
    }

    // --- cursor ----------------------------------------------------------------
    if r.hovered || r.active {
        ui.cursor = match (app.view.tool, under) {
            (_, Hit::Ruler) => Cursor::ResizeHorizontal,
            (_, Hit::HeaderEdge(_)) => Cursor::ResizeVertical,
            (Tool::Hand, _) => Cursor::Grab,
            (Tool::Pen, Hit::Band { .. }) => Cursor::Crosshair,
            (_, Hit::Band { .. }) => Cursor::ResizeVertical,
            (_, Hit::BandKey { .. }) => Cursor::Pointer,
            (Tool::Razor, Hit::Clip { .. }) => Cursor::Crosshair,
            (Tool::Slip, Hit::Clip { .. }) => Cursor::ResizeHorizontal,
            (Tool::Select | Tool::Ripple, Hit::Clip { edge: Some(_), .. }) => Cursor::ResizeHorizontal,
            (_, Hit::Cut { .. }) => Cursor::ResizeHorizontal,
            (_, Hit::Header(..) | Hit::Marker(_) | Hit::Transition { .. }) => Cursor::Pointer,
            _ => Cursor::Default,
        };
    }

    // --- drops -------------------------------------------------------------------
    let mut drop_line = None;
    if zone.hovered {
        let t = g.time_at(zone.pointer.x).round_to_frame(seq.format.rate);
        drop_line = Some(t);
    }
    if let Some(p) = zone.dropped {
        let t = g.time_at(zone.pointer.x).round_to_frame(seq.format.rate);
        let track = g.row_at(&rows, zone.pointer.y).map(|r| r.id);
        let insert = ui.input().modifiers.logo || ui.input().modifiers.ctrl;
        match p.kind() {
            ASSET_PAYLOAD => {
                if let Ok(asset) = p.take::<AssetId>() {
                    app.place_asset(asset, t, track, insert);
                }
            }
            EFFECT_PAYLOAD => {
                if let Ok(plugin) = p.take::<PluginRef>() {
                    let target = track.and_then(|tr| seq.track(tr)).and_then(|(_, tr)| tr.clip_at(t).map(|c| c.id));
                    match target {
                        Some(c) => {
                            app.view.selection = vec![c];
                            add_effect(app, c, &plugin);
                        }
                        None => app.errors.push("Drop effects onto a clip.".into()),
                    }
                }
            }
            TRANSITION_PAYLOAD => {
                if let Ok(plugin) = p.take::<PluginRef>() {
                    let exact = g.time_at(zone.pointer.x);
                    let near = |at: Time| ((at - exact).as_seconds_f64() as f32 * g.pps).abs();
                    let target = track.and_then(|tr| seq.track(tr)).and_then(|(_, tr)| match tr.clip_at(exact) {
                        // On a clip: its nearer edge.
                        Some(c) => Some(if near(c.timeline_start) <= near(c.timeline_range().end()) { (c.id, Edge::Start) } else { (c.id, Edge::End) }),
                        // In a gap: the nearest edge, if it is close.
                        None => tr
                            .clips
                            .iter()
                            .flat_map(|c| [(c.timeline_start, c.id, Edge::Start), (c.timeline_range().end(), c.id, Edge::End)])
                            .filter(|(at, ..)| near(*at) < 40.0)
                            .min_by(|a, b| near(a.0).total_cmp(&near(b.0)))
                            .map(|(_, c, e)| (c, e)),
                    });
                    match target {
                        Some((clip, edge)) => app.add_transition(clip, edge, plugin),
                        None => app.errors.push("Drop transitions onto a clip's edge.".into()),
                    }
                }
            }
            crate::graphics::TEMPLATE_PAYLOAD => {
                if let Ok(i) = p.take::<usize>() {
                    let all = crate::graphics::templates();
                    if let Some(tpl) = all.get(i) {
                        // Onto the video track under the pointer, else the top free one.
                        let video = track.filter(|t| seq.track(*t).is_some_and(|(_, tr)| tr.kind == TrackKind::Video));
                        app.add_title(&tpl.params, t, video);
                    }
                }
            }
            GENERATOR_PAYLOAD => {
                if let Ok(plugin) = p.take::<PluginRef>() {
                    app.new_generator(&plugin, t, track);
                }
            }
            _ => {
                if let Ok(paths) = p.take::<Vec<std::path::PathBuf>>() {
                    app.engine.import(paths.iter().map(|p| p.to_string_lossy().into_owned()).collect());
                }
            }
        }
    }

    // Keep the playhead in view while playing.
    if app.engine.is_playing() {
        let x = app.playhead.as_seconds_f64() as f32 * app.view.pps - app.view.scroll_x;
        if x > g.view_w * 0.9 || x < 0.0 {
            app.view.scroll_x = (app.playhead.as_seconds_f64() as f32 * app.view.pps - g.view_w * 0.1).clamp(0.0, max_x);
        }
    }

    // --- paint ---------------------------------------------------------------
    let (draw_proj, valid) = match &preview {
        Some((p, v)) => (p, *v),
        None => (&*snap_proj, true),
    };
    let draw_seq = draw_proj.sequence(seq.id).cloned().unwrap_or_else(|| Arc::new((*seq).clone()));
    let mut shot = Shot::new(ui, app, &draw_seq, draw_proj, &rows, &g, content_w, content_h, valid, drop_line);
    if let Some((text, snapped)) = says {
        let size = ui.theme.metrics.font_size;
        let w = ui.fonts.measure(ui.font, size, &text).x + 14.0;
        shot.says = Some((ui.frame_text(&text), w, r.mouse_pos));
        shot.snapped = snapped.map(|t| t.as_seconds_f64() as f32);
    }
    if let (Some(Drag::Box { x, y }), true) = (app.view.drag, app.view.drag_moved) {
        let from = Vec2::new(g.track_x + x * g.pps - g.scroll_x, g.tracks_y + y - g.scroll_y);
        let to = r.mouse_pos;
        shot.boxed = Some(Rect::new(from.x.min(to.x), from.y.min(to.y), (to.x - from.x).abs(), (to.y - from.y).abs()));
    }
    ui.add_leaf(id, Layout::leaf(Size::Grow(1.0), Size::Grow(1.0)), Vec2::ZERO, true, move |p, rect| shot.paint(p, rect));
}

/// A press in the track area, by tool.
#[allow(clippy::too_many_arguments)]
fn press_tool(app: &mut EditorUi, proj: &Project, seq: &Sequence, g: &Geo, hit: Hit, pos: Vec2, shift: bool, alt: bool) -> Option<Drag> {
    let rate = seq.format.rate;
    let at = g.time_at(pos.x).round_to_frame(rate);
    let anchor = g.time_at(pos.x);
    let select = |app: &mut EditorUi, clip: ClipId| {
        let group = if app.view.linked { edit::linked(proj, clip) } else { vec![clip] };
        if shift {
            if app.view.selection.contains(&clip) {
                app.view.selection.retain(|c| !group.contains(c));
            } else {
                app.view.selection.extend(group);
            }
        } else if !app.view.selection.contains(&clip) {
            app.view.selection = group;
        }
        // The clicked clip is the one Effect Controls shows.
        if let Some(i) = app.view.selection.iter().position(|c| *c == clip) {
            app.view.selection.swap(0, i);
        }
    };
    match (app.view.tool, hit) {
        (Tool::Razor, Hit::Clip { clip, .. }) => {
            // Snap the cut to the playhead when close.
            let at = if ((at - app.playhead).as_seconds_f64() as f32 * g.pps).abs() < SNAP_PX { app.playhead } else { at };
            let r = edit::razor(proj, &[clip], at, app.view.linked && !alt);
            app.run_edit(r);
            None
        }
        (Tool::TrackSelect, Hit::Clip { track, .. } | Hit::Empty(track)) => {
            app.view.selection = seq
                .tracks
                .iter()
                .filter(|t| shift || t.id == track)
                .flat_map(|t| t.clips.iter())
                .filter(|c| c.timeline_range().end() > at)
                .map(|c| c.id)
                .collect();
            None
        }
        (Tool::Rolling | Tool::Select | Tool::Ripple, Hit::Cut { left, right }) => {
            // The clip on the pointer's side of the cut is the one trimmed.
            let cut = proj.find_clip(right).map_or(Time::ZERO, |(_, _, c)| c.timeline_start);
            let (clip, edge) = if anchor < cut { (left, Edge::End) } else { (right, Edge::Start) };
            app.view.selection = if app.view.linked { edit::linked_first(proj, clip) } else { vec![clip] };
            match app.view.tool {
                Tool::Rolling => Some(Drag::Roll { left, right, anchor }),
                tool => Some(Drag::Trim { clip, edge, ripple: tool == Tool::Ripple, anchor }),
            }
        }
        (Tool::Select | Tool::Ripple | Tool::Rolling, Hit::Clip { clip, edge: Some(edge), .. }) => {
            select(app, clip);
            Some(Drag::Trim { clip, edge, ripple: app.view.tool == Tool::Ripple, anchor })
        }
        (Tool::Slip, Hit::Clip { clip, .. }) => {
            select(app, clip);
            Some(Drag::Slip { clip, anchor })
        }
        (_, Hit::Clip { clip, track, .. }) => {
            select(app, clip);
            Some(Drag::Move { clip, anchor, track })
        }
        (_, Hit::Empty(_) | Hit::Nothing) if pos.x >= g.track_x && pos.y >= g.tracks_y => {
            if !shift {
                app.view.selection.clear();
            }
            app.view.box_base = app.view.selection.clone();
            Some(Drag::Box { x: (pos.x - g.track_x + g.scroll_x) / g.pps, y: pos.y - g.tracks_y + g.scroll_y })
        }
        _ => None,
    }
}

/// Header buttons: lock, target patch, eye / mute, solo, mono / stereo.
/// A click at (`x`, `y`) in `track`'s header (from its top left).
fn header_click(app: &mut EditorUi, seq: &Sequence, track: TrackId, x: f32, y: f32) {
    let Some((_, t)) = seq.track(track) else { return };
    let mut st = ve_engine::TrackState::of(t);
    let audio = t.kind == TrackKind::Audio;
    // The second line of an audio header: the voice-over record button.
    if audio && y >= HEADER_LINE2 {
        if (84.0..104.0).contains(&x) {
            app.toggle_recording(track);
        } else if (106.0..146.0).contains(&x) {
            app.toggle_layout(track);
        }
        return;
    }
    match x {
        x if (5.0..23.0).contains(&x) => st.locked = !st.locked,
        x if (28.0..48.0).contains(&x) => {
            if !app.view.targeted.remove(&track) {
                app.view.targeted.insert(track);
            }
            return;
        }
        x if (84.0..104.0).contains(&x) => {
            if audio {
                st.muted = !st.muted
            } else {
                st.enabled = !st.enabled
            }
        }
        x if (104.0..124.0).contains(&x) && audio => st.solo = !st.solo,
        _ => return,
    }
    app.run(Command::SetTrackState { sequence: seq.id, track, state: st });
}

// ---- paint ------------------------------------------------------------------

/// Everything the paint closure needs, copied out before it runs.
struct Shot {
    rows: Vec<RowShot>,
    clips: Vec<ClipShot>,
    ticks: Vec<(f32, FrameText)>,
    track_x_off: f32,
    pps: f32,
    scroll_x: f32,
    scroll_y: f32,
    playhead: f32,
    work_end: f32,
    content_w: f32,
    content_h: f32,
    view_w: f32,
    view_h: f32,
    valid: bool,
    drop_line: Option<f32>,
    /// While dragging: what to say, how wide that is, and where the pointer is.
    says: Option<(FrameText, f32, Vec2)>,
    /// Where the drag has snapped to, seconds.
    snapped: Option<f32>,
    /// The box being drawn around clips, on screen.
    boxed: Option<Rect>,
    /// A gap that was clicked: its row, and from when to when.
    gap: Option<(usize, f32, f32)>,
    /// In and out points, seconds.
    mark_in: Option<f32>,
    mark_out: Option<f32>,
    /// Markers: seconds, colour, selected.
    markers: Vec<(f32, Color, bool)>,
    transitions: Vec<TransitionShot>,
    text: Color,
    faint: Color,
    accent: Color,
    size: f32,
    solo_label: FrameText,
}

struct RowShot {
    name: FrameText,
    top: f32,
    height: f32,
    /// Shown or not (an eye), rather than heard or not.
    video: bool,
    locked: bool,
    on: bool,
    solo: bool,
    recording: bool,
    targeted: bool,
    /// Audio tracks: "S" or "M".
    layout: Option<FrameText>,
}

struct TransitionShot {
    row: usize,
    /// Seconds.
    start: f32,
    end: f32,
    name: FrameText,
    selected: bool,
}

struct ClipShot {
    name: FrameText,
    row: usize,
    start: f32,
    len: f32,
    kind: ClipKind,
    fx: bool,
    enabled: bool,
    selected: bool,
    tint: Color,
    /// Filmstrip cells: offset from the clip's left edge, and the thumbnail
    /// once it exists.
    cells: Vec<(f32, Option<TextureId>)>,
    /// Its waveform where it is on screen: offset from the clip's left edge,
    /// and how loud.
    peaks: Option<Vec<(f32, f32)>>,
    band: Option<BandShot>,
}

/// A clip's rubber band: the line (seconds from the clip's start, height
/// 0–1) and its keys, the selected one lit.
struct BandShot {
    line: Vec<(f32, f32)>,
    keys: Vec<(f32, f32)>,
    selected: Option<usize>,
}

#[derive(Clone, Copy, PartialEq)]
enum ClipKind {
    Video,
    Audio,
    Title,
    Nest,
    Caption,
}

fn tint_of(name: &str) -> Color {
    let h = name.bytes().fold(2166136261u32, |h, b| (h ^ b as u32).wrapping_mul(16777619));
    Color::hex(0x204060 + (h & 0x3f3f3f))
}

impl Shot {
    #[allow(clippy::too_many_arguments)]
    fn new(ui: &mut Ui, app: &mut EditorUi, seq: &Sequence, proj: &Project, rows: &[Row], g: &Geo, content_w: f32, content_h: f32, valid: bool, drop_line: Option<Time>) -> Self {
        let t = ui.theme.clone();
        let step = tick_step(g.pps);
        let first = (g.scroll_x / g.pps / step).floor() * step;
        let mut ticks = Vec::new();
        let mut time = first;
        while time * g.pps - g.scroll_x < g.view_w + 80.0 {
            let tc = Timecode::from_time(Time::from_seconds_f64(time as f64), seq.format.rate, true).to_string();
            ticks.push((time, ui.frame_text(&tc)));
            time += step;
        }
        let mut row_shots = Vec::new();
        let mut clips = Vec::new();
        let mut transitions = Vec::new();
        for (ri, row) in rows.iter().enumerate() {
            let Some((_, tr)) = seq.track(row.id) else { continue };
            row_shots.push(RowShot {
                name: ui.frame_text(&row.name),
                top: row.top,
                height: row.height,
                video: row.kind != TrackKind::Audio,
                locked: tr.locked,
                on: if row.kind == TrackKind::Audio { !tr.muted } else { tr.enabled },
                solo: tr.solo,
                recording: app.engine.recording_track() == Some(row.id),
                targeted: app.view.targeted.contains(&row.id),
                layout: (row.kind == TrackKind::Audio).then(|| ui.frame_text(if tr.layout == ChannelLayout::Mono { "Mono" } else { "Stereo" })),
            });
            for (clip, edge, a, b) in transition_spans(tr) {
                let name = tr
                    .clips
                    .iter()
                    .find(|c| c.id == clip)
                    .and_then(|c| if edge == Edge::Start { c.transition_in.clone() } else { c.transition_out.clone() })
                    .and_then(|t| app.st.plugins.find(&t.plugin).map(|i| i.name.clone()))
                    .unwrap_or_default();
                transitions.push(TransitionShot {
                    row: ri,
                    start: a.as_seconds_f64() as f32,
                    end: b.as_seconds_f64() as f32,
                    name: ui.frame_text(&name),
                    selected: app.view.selected_transition == Some((clip, edge)),
                });
            }
            for c in &tr.clips {
                // Off screen: nothing to prepare (a film has a thousand captions).
                let (x0, x1) = (g.x_of(c.timeline_start), g.x_of(c.timeline_range().end()));
                if x1 < g.track_x || x0 > g.track_x + g.view_w {
                    continue;
                }
                let kind = match (&c.source, row.kind) {
                    (ClipSource::Caption { .. }, _) | (_, TrackKind::Caption) => ClipKind::Caption,
                    (ClipSource::Generator { .. }, _) => ClipKind::Title,
                    (ClipSource::Sequence { .. }, _) => ClipKind::Nest,
                    (_, TrackKind::Video) => ClipKind::Video,
                    (_, TrackKind::Audio) => ClipKind::Audio,
                };
                let asset_name = match &c.source {
                    ClipSource::Asset { asset, .. } => proj.assets.get(asset).map(|a| a.name.clone()).unwrap_or_default(),
                    _ => c.name.clone(),
                };
                // Effects it was given, and what it has of its own put to use.
                let own = [ve_engine::intrinsic::MOTION, ve_engine::intrinsic::OPACITY, ve_engine::intrinsic::VOLUME, ve_engine::intrinsic::PANNER];
                let fx = c.effects.iter().any(|e| {
                    let made = matches!(&c.source, ClipSource::Generator { plugin } if *plugin == e.plugin);
                    !(made || own.contains(&e.plugin.id.as_str())) || !e.masks.is_empty() || e.params.values().any(|p| matches!(p, Param::Animated(_)))
                });
                let asset = match &c.source {
                    ClipSource::Asset { asset, .. } => proj.assets.get(asset).cloned(),
                    _ => None,
                };
                let start = c.timeline_start.as_seconds_f64() as f32;
                let len = c.source_range.duration.as_seconds_f64() as f32;
                // Clip time to media time, through its speed.
                let media = |off: f32| c.media_time(Time::from_seconds_f64(off as f64)).as_seconds_f64() as f32;
                // Thumbnails for the filmstrip cells that are on screen.
                let mut cells = Vec::new();
                if let (ClipKind::Video, Some(a)) = (kind, &asset) {
                    let body_h = (row.height - 1.0 - 15.0).max(1.0);
                    let cell_w = body_h * 16.0 / 9.0;
                    let clip_x = start * g.pps - g.scroll_x; // relative to the track area
                    for k in 0..256 {
                        let off = k as f32 * cell_w;
                        if off >= len * g.pps || clip_x + off > g.view_w {
                            break;
                        }
                        if clip_x + off + cell_w < 0.0 {
                            continue;
                        }
                        let t = Time::from_seconds_f64(media(off / g.pps).max(0.0) as f64);
                        cells.push((off, app.thumb_tex(a, t)));
                    }
                }
                let peaks = match (kind, &asset, &c.source) {
                    (ClipKind::Audio, Some(a), ClipSource::Asset { audio_stream, .. }) => app.peaks(a, *audio_stream as usize),
                    _ => None,
                }
                .map(|p| wave(&p, len, g, start, &media));
                // The name, with what is unusual about its timing, and the
                // angle a multicam clip shows.
                let mut label = match c.caption() {
                    Some(text) if text.trim().is_empty() => "(empty)".into(),
                    Some(text) => text.split_whitespace().collect::<Vec<_>>().join(" "),
                    None => c.name.clone(),
                };
                if let ClipSource::Sequence { angle: Some(a), .. } = &c.source {
                    label = format!("{label} · Angle {}", a + 1);
                }
                if let Some(b) = speed_badge(&c.retime) {
                    label = format!("{label} [{b}]");
                }
                let band = (row.height >= BAND_MIN_H)
                    .then(|| bands::target(c, row.kind))
                    .flatten()
                    .and_then(|tg| {
                        let p = bands::stored(c, tg)?;
                        let samples = ((len * g.pps) / 6.0).clamp(2.0, 240.0) as usize;
                        let (line, keys) = bands::shape(p, len as f64, tg.audio, samples);
                        let selected = app.view.graph_key.as_ref().filter(|k| k.effect == tg.effect && k.param == tg.param).map(|k| k.index);
                        Some(BandShot { line, keys, selected })
                    });
                clips.push(ClipShot {
                    name: ui.frame_text(&label),
                    row: ri,
                    start,
                    len,
                    kind,
                    fx,
                    enabled: c.enabled && tr.enabled,
                    selected: app.view.selection.contains(&c.id),
                    tint: tint_of(&asset_name),
                    cells,
                    peaks,
                    band,
                });
            }
        }
        Shot {
            rows: row_shots,
            clips,
            ticks,
            track_x_off: HEADER_W,
            pps: g.pps,
            scroll_x: g.scroll_x,
            scroll_y: g.scroll_y,
            playhead: app.playhead.as_seconds_f64() as f32,
            work_end: seq.duration().as_seconds_f64() as f32,
            content_w,
            content_h,
            view_w: g.view_w,
            view_h: g.view_h,
            valid,
            drop_line: drop_line.map(|t| t.as_seconds_f64() as f32),
            says: None,
            snapped: None,
            boxed: None,
            gap: app.view.selected_gap.and_then(|(track, at)| {
                let row = rows.iter().position(|r| r.id == track)?;
                let gap = edit::gap_at(seq.track(track)?.1, at)?;
                Some((row, gap.start.as_seconds_f64() as f32, gap.end().as_seconds_f64() as f32))
            }),
            mark_in: seq.marks.in_point.map(|t| t.as_seconds_f64() as f32),
            mark_out: seq.marks.out_point.map(|t| t.as_seconds_f64() as f32),
            markers: seq
                .marks
                .markers
                .iter()
                .map(|m| (m.time.as_seconds_f64() as f32, marker_color(m.color), app.view.selected_marker == Some(m.id)))
                .collect(),
            transitions,
            text: t.palette.text,
            faint: t.palette.text_faint,
            accent: t.palette.accent,
            size: t.metrics.font_size,
            solo_label: ui.frame_text("S"),
        }
    }

    fn paint(&self, p: &mut Painter, rect: Rect) {
        let track_x = rect.x + self.track_x_off;
        let tracks_y = rect.y + RULER_H;
        let view = Rect::new(track_x, tracks_y, self.view_w, self.view_h);
        p.rect(rect, REEL.track_bg, 0.0);
        self.ruler(p, rect, track_x);
        self.tracks(p, view, track_x, tracks_y);
        self.headers(p, rect, tracks_y);
        self.playhead(p, rect, track_x);
        self.scrollbars(p, rect);
        if let Some((text, w, at)) = &self.says {
            // Above the pointer, and inside the panel.
            let x = (at.x + 12.0).min(rect.right() - w - 4.0).max(track_x);
            let y = (at.y - 28.0).max(rect.y + 2.0);
            let b = Rect::new(x, y, *w, 19.0);
            p.rect_bordered(b, REEL.chrome_deep, 4.0, 1.0, REEL.line);
            p.text_centered(b, self.size, if self.valid { self.text } else { REEL.meter_hi }, *text);
        }
    }

    fn ruler(&self, p: &mut Painter, rect: Rect, track_x: f32) {
        let r = Rect::new(rect.x, rect.y, rect.w, RULER_H);
        p.rect(r, REEL.ruler_bg, 0.0);
        p.rect(Rect::new(rect.x, r.bottom() - 1.0, rect.w, 1.0), REEL.line, 0.0);
        if let Some(clip) = p.draw.clip().intersect(&Rect::new(track_x, r.y, self.view_w, r.h)) {
            p.draw.push_clip(clip);
            // The work area: the sequence's length.
            p.rect(Rect::new(track_x - self.scroll_x, r.y, self.work_end * self.pps, 3.0), REEL.in_out.with_alpha(0.85), 0.0);
            for (time, label) in &self.ticks {
                let x = (track_x + time * self.pps - self.scroll_x).round();
                p.rect(Rect::new(x, r.y + 6.0, 1.0, RULER_H - 7.0), REEL.tick, 0.0);
                p.text_left(Rect::new(x + 4.0, r.y + 5.0, 90.0, 14.0), self.size - 1.0, self.faint, *label);
            }
            let xs = |t: f32| (track_x + t * self.pps - self.scroll_x).round();
            if let Some((a, b)) = self.in_out_span() {
                p.rect(Rect::new(xs(a), r.y + 3.0, xs(b) - xs(a), RULER_H - 4.0), REEL.in_out_range, 0.0);
                // Brackets: [ at the in, ] at the out.
                if let Some(t) = self.mark_in {
                    let x = xs(t);
                    p.rect(Rect::new(x, r.y + 3.0, 2.0, RULER_H - 4.0), REEL.in_out, 0.0);
                    p.rect(Rect::new(x, r.y + 3.0, 6.0, 2.0), REEL.in_out, 0.0);
                    p.rect(Rect::new(x, r.bottom() - 3.0, 6.0, 2.0), REEL.in_out, 0.0);
                }
                if let Some(t) = self.mark_out {
                    let x = xs(t);
                    p.rect(Rect::new(x - 2.0, r.y + 3.0, 2.0, RULER_H - 4.0), REEL.in_out, 0.0);
                    p.rect(Rect::new(x - 6.0, r.y + 3.0, 6.0, 2.0), REEL.in_out, 0.0);
                    p.rect(Rect::new(x - 6.0, r.bottom() - 3.0, 6.0, 2.0), REEL.in_out, 0.0);
                }
            }
            // Markers: a flag along the ruler's foot.
            for (t, c, selected) in &self.markers {
                let x = xs(*t);
                let (top, mid) = (r.bottom() - 13.0, r.bottom() - 6.0);
                if *selected {
                    p.rect(Rect::new(x - 5.0, top - 1.0, 10.0, 8.0), REEL.selected, 1.0);
                }
                p.rect(Rect::new(x - 4.0, top, 8.0, mid - top), *c, 1.0);
                p.draw.triangle(Vec2::new(x - 4.0, mid), Vec2::new(x + 4.0, mid), Vec2::new(x, r.bottom() - 2.0), 0b110, *c);
            }
            p.draw.pop_clip();
        }
    }

    /// The in-to-out span in seconds, when either is set (to the sequence's
    /// ends otherwise).
    fn in_out_span(&self) -> Option<(f32, f32)> {
        if self.mark_in.is_none() && self.mark_out.is_none() {
            return None;
        }
        Some((self.mark_in.unwrap_or(0.0), self.mark_out.unwrap_or(self.work_end)))
    }

    fn tracks(&self, p: &mut Painter, view: Rect, track_x: f32, tracks_y: f32) {
        let Some(clip) = p.draw.clip().intersect(&view) else { return };
        p.draw.push_clip(clip);
        for (i, tr) in self.rows.iter().enumerate() {
            let y = tracks_y + tr.top - self.scroll_y;
            let bg = if i % 2 == 0 { REEL.track_bg } else { REEL.track_bg_alt };
            p.rect(Rect::new(track_x, y, self.view_w, tr.height), bg, 0.0);
            p.rect(Rect::new(track_x, y + tr.height, self.view_w, 1.0), REEL.line, 0.0);
        }
        for c in &self.clips {
            let Some(tr) = self.rows.get(c.row) else { continue };
            let x = track_x + c.start * self.pps - self.scroll_x;
            let w = c.len * self.pps;
            if x + w < view.x || x > view.right() {
                continue;
            }
            let y = tracks_y + tr.top - self.scroll_y;
            self.clip(p, Rect::new(x, y, w, tr.height - 1.0), c);
        }
        for t in &self.transitions {
            let Some(tr) = self.rows.get(t.row) else { continue };
            let x0 = track_x + t.start * self.pps - self.scroll_x;
            let x1 = track_x + t.end * self.pps - self.scroll_x;
            let y = tracks_y + tr.top - self.scroll_y;
            transition(p, Rect::new(x0, y + STRIP_H, (x1 - x0).max(4.0), (tr.height - 1.0 - STRIP_H).max(4.0)), t, self.size, self.accent);
        }
        // Locked tracks wear diagonal hatching, as NLEs show them.
        for tr in self.rows.iter().filter(|t| t.locked) {
            let lane = Rect::new(view.x, tracks_y + tr.top - self.scroll_y, view.w, tr.height);
            let Some(clip) = p.draw.clip().intersect(&lane) else { continue };
            p.draw.push_clip(clip);
            // (It goes with the clips when they scroll.)
            let mut x = lane.x - lane.h - (self.scroll_x % 12.0);
            while x < lane.right() {
                p.line(Vec2::new(x, lane.bottom()), Vec2::new(x + lane.h, lane.y), 1.0, Color::WHITE.with_alpha(0.13));
                x += 12.0;
            }
            p.draw.pop_clip();
        }
        // The in-to-out range, faintly across the tracks.
        if let Some((a, b)) = self.in_out_span() {
            let (xa, xb) = (track_x + a * self.pps - self.scroll_x, track_x + b * self.pps - self.scroll_x);
            p.rect(Rect::new(xa, view.y, xb - xa, view.h), REEL.in_out_range.with_alpha(REEL.in_out_range.a * 0.35), 0.0);
        }
        if let Some(t) = self.drop_line {
            let x = (track_x + t * self.pps - self.scroll_x).round();
            p.rect(Rect::new(x - 1.0, view.y, 2.0, view.h), Color::WHITE.with_alpha(0.8), 0.0);
        }
        if let Some((row, a, b)) = self.gap {
            let (tr, xs) = (&self.rows[row], |t: f32| track_x + t * self.pps - self.scroll_x);
            p.rect_bordered(Rect::new(xs(a), tracks_y + tr.top - self.scroll_y, (b - a) * self.pps, tr.height - 1.0), Color::WHITE.with_alpha(0.10), 3.0, 1.0, REEL.selected);
        }
        if let Some(t) = self.snapped {
            let x = (track_x + t * self.pps - self.scroll_x).round();
            p.rect(Rect::new(x - 0.5, view.y, 1.0, view.h), REEL.selected.with_alpha(0.9), 0.0);
        }
        if let Some(b) = self.boxed {
            p.rect_bordered(b, self.accent.with_alpha(0.15), 0.0, 1.0, self.accent);
        }
        if !self.valid {
            p.rect_bordered(view.shrink(1.0, 1.0, 1.0, 1.0), Color::TRANSPARENT, 0.0, 2.0, REEL.meter_hi);
        }
        p.draw.pop_clip();
    }

    fn clip(&self, p: &mut Painter, r: Rect, c: &ClipShot) {
        let (fill, head) = match c.kind {
            ClipKind::Video => (REEL.video_fill, REEL.video_head),
            ClipKind::Audio => (REEL.audio_fill, REEL.audio_head),
            ClipKind::Title => (REEL.title_fill, REEL.title_head),
            ClipKind::Nest => (REEL.nest_fill, REEL.nest_head),
            ClipKind::Caption => (REEL.caption_fill, REEL.caption_head),
        };
        let dim = if c.enabled { 1.0 } else { 0.45 };
        if c.kind == ClipKind::Caption {
            // Its text is what it is: across the whole of it.
            p.rect(r, head.with_alpha(dim), 3.0);
            p.rect(Rect::new(r.x, r.y, r.w, 3.0_f32.min(r.h)), fill.with_alpha(dim), 1.5);
            if r.w > 14.0 {
                let inner = r.shrink(5.0, 3.0, 4.0, 0.0);
                if let Some(clip) = p.draw.clip().intersect(&inner) {
                    p.draw.push_clip(clip);
                    p.text_left(inner, self.size, REEL.clip_text, c.name);
                    p.draw.pop_clip();
                }
            }
            let border = if c.selected { REEL.selected } else { REEL.clip_border };
            p.rect_bordered(r, Color::TRANSPARENT, 3.0, if c.selected { 2.0 } else { 1.0 }, border);
            return;
        }
        p.rect(r, fill.with_alpha(dim), 3.0);
        let strip = Rect::new(r.x, r.y, r.w, 15.0_f32.min(r.h));
        p.rect(strip, head.with_alpha(dim), 3.0);
        p.rect(Rect::new(r.x, strip.bottom() - 3.0, r.w, 3.0), head.with_alpha(dim), 0.0);
        if r.w > 26.0 {
            p.text_left(strip.shrink(5.0, 0.0, 18.0, 0.0), self.size - 1.0, REEL.clip_text, c.name);
        }
        if c.fx && r.w > 40.0 {
            let b = Rect::new(r.right() - 16.0, r.y + 2.0, 13.0, 11.0);
            p.rect(b, Color::rgba(0.0, 0.0, 0.0, 0.35), 2.0);
            draw_icon(p, b, Icon::Effects, Color::hex(0xc9e2f5));
        }
        let body = Rect::new(r.x, strip.bottom(), r.w, (r.bottom() - strip.bottom()).max(0.0));
        if body.h > 4.0 {
            match c.kind {
                ClipKind::Audio => waveform(p, body, c.peaks.as_deref()),
                ClipKind::Title => p.rect(body.shrink(4.0, 3.0, 4.0, 3.0), Color::WHITE.with_alpha(0.10), 2.0),
                ClipKind::Nest => nest_body(p, body),
                ClipKind::Video => filmstrip(p, body, c.tint, &c.cells),
                ClipKind::Caption => {}
            }
        }
        if let Some(b) = &c.band {
            let area = bands::area(r, STRIP_H);
            let pt = |(t, f): (f32, f32)| Vec2::new(r.x + t * self.pps, area.bottom() - f * area.h);
            let color = REEL.band;
            for w in b.line.windows(2) {
                p.line(pt(w[0]), pt(w[1]), 1.0, color);
            }
            for (i, k) in b.keys.iter().enumerate() {
                let q = pt(*k);
                let on = b.selected == Some(i) && c.selected;
                let s = if on { 4.5 } else { 3.5 };
                let fill = if on { self.accent } else { color };
                p.draw.triangle(Vec2::new(q.x - s, q.y), Vec2::new(q.x, q.y - s), Vec2::new(q.x + s, q.y), 0b011, fill);
                p.draw.triangle(Vec2::new(q.x - s, q.y), Vec2::new(q.x + s, q.y), Vec2::new(q.x, q.y + s), 0b110, fill);
            }
        }
        let border = if c.selected { REEL.selected } else { REEL.clip_border };
        p.rect_bordered(r, Color::TRANSPARENT, 3.0, if c.selected { 2.0 } else { 1.0 }, border);
    }

    fn headers(&self, p: &mut Painter, rect: Rect, tracks_y: f32) {
        let col = Rect::new(rect.x, tracks_y, HEADER_W, self.view_h);
        let Some(clip) = p.draw.clip().intersect(&col) else { return };
        p.draw.push_clip(clip);
        p.rect(col, REEL.chrome_deep, 0.0);
        for tr in &self.rows {
            let y = tracks_y + tr.top - self.scroll_y;
            let r = Rect::new(col.x, y, HEADER_W, tr.height);
            p.rect(r, REEL.track_head, 0.0);
            p.rect(Rect::new(r.x, r.bottom(), r.w, 1.0), REEL.line, 0.0);
            let mid = r.y + 9.0;
            let icon = |p: &mut Painter, x: f32, icon: Icon, on: bool| {
                let b = Rect::new(r.x + x, mid, 16.0, 16.0);
                if on {
                    p.rect(b, REEL.raised_hi, 2.0);
                }
                draw_icon(p, b.shrink(3.0, 3.0, 3.0, 3.0), icon, if on { REEL.icon } else { REEL.label });
            };
            icon(p, 5.0, Icon::Lock, tr.locked);
            let patch = Rect::new(r.x + 28.0, mid, 20.0, 16.0);
            p.rect(patch, if tr.targeted { self.accent } else { REEL.raised }, 2.0);
            p.text_centered(patch, self.size - 1.0, if tr.targeted { Color::WHITE } else { self.faint }, tr.name);
            p.text_left(Rect::new(r.x + 54.0, mid, 30.0, 16.0), self.size, self.text, tr.name);
            if tr.video {
                icon(p, 86.0, Icon::Eye, tr.on);
            } else {
                icon(p, 86.0, Icon::Speaker, tr.on);
                let s = Rect::new(r.x + 106.0, mid, 16.0, 16.0);
                p.rect(s, if tr.solo { REEL.solo } else { REEL.raised }, 2.0);
                p.text_centered(s, self.size - 1.0, if tr.solo { Color::BLACK } else { REEL.text_soft }, self.solo_label);
                // Voice-over: on a second line, when the track is tall enough.
                if tr.height >= HEADER_LINE2 + 17.0 {
                    let b = Rect::new(r.x + 86.0, r.y + HEADER_LINE2, 16.0, 16.0);
                    if tr.recording {
                        p.rect(b, REEL.record, 8.0);
                    }
                    draw_icon(p, b.shrink(3.0, 3.0, 3.0, 3.0), Icon::Mic, if tr.recording { Color::WHITE } else { REEL.label });
                    // The track's channel layout, beside it (click to switch).
                    if let Some(l) = tr.layout {
                        let b = Rect::new(r.x + 108.0, r.y + HEADER_LINE2, 36.0, 16.0);
                        p.rect(b, REEL.raised, 2.0);
                        p.text_centered(b, self.size - 2.0, REEL.text_soft, l);
                    }
                }

            }
        }
        p.draw.pop_clip();
    }

    fn playhead(&self, p: &mut Painter, rect: Rect, track_x: f32) {
        let x = (track_x + self.playhead * self.pps - self.scroll_x).round();
        if x < track_x || x > track_x + self.view_w {
            return;
        }
        let area = Rect::new(track_x, rect.y, self.view_w, rect.h - BAR);
        let Some(clip) = p.draw.clip().intersect(&area) else { return };
        p.draw.push_clip(clip);
        p.rect(Rect::new(x - 0.5, rect.y, 1.0, area.h), REEL.playhead, 0.0);
        p.rect(Rect::new(x - 6.0, rect.y, 12.0, 11.0), REEL.playhead, 2.0);
        p.draw.pop_clip();
    }

    fn scrollbars(&self, p: &mut Painter, rect: Rect) {
        let track = Rect::new(rect.x + HEADER_W, rect.bottom() - BAR, self.view_w, BAR);
        p.rect(Rect::new(rect.x, track.y, rect.w, BAR), REEL.chrome_deep, 0.0);
        if self.content_w > self.view_w {
            let span = (self.view_w / self.content_w * self.view_w).max(28.0);
            let travel = (self.view_w - span).max(1.0);
            let t = (self.scroll_x / (self.content_w - self.view_w).max(1.0)).clamp(0.0, 1.0);
            p.rect(Rect::new(track.x + travel * t, track.y + 2.0, span, BAR - 4.0), REEL.tick, (BAR - 4.0) * 0.5);
        }
        let vt = Rect::new(rect.right() - BAR, rect.y + RULER_H, BAR, self.view_h);
        p.rect(vt, REEL.chrome_deep, 0.0);
        if self.content_h > self.view_h {
            let span = (self.view_h / self.content_h * self.view_h).max(28.0);
            let travel = (self.view_h - span).max(1.0);
            let t = (self.scroll_y / (self.content_h - self.view_h).max(1.0)).clamp(0.0, 1.0);
            p.rect(Rect::new(vt.x + 2.0, vt.y + travel * t, BAR - 4.0, span), REEL.tick, (BAR - 4.0) * 0.5);
        }
    }
}

/// A transition across the body of the clip(s) it joins: a light box with
/// the diagonal NLEs draw, and its name when there is room.
fn transition(p: &mut Painter, r: Rect, t: &TransitionShot, size: f32, accent: Color) {
    p.rect(r, REEL.transition.with_alpha(0.88), 2.0);
    p.line(Vec2::new(r.x + 1.0, r.bottom() - 1.0), Vec2::new(r.right() - 1.0, r.y + 1.0), 1.0, REEL.clip_border.with_alpha(0.55));
    if r.w > 60.0 && r.h > 12.0 {
        p.text_centered(r, size - 1.0, REEL.transition_text, t.name);
    }
    let (w, c) = if t.selected { (2.0, accent) } else { (1.0, REEL.clip_border) };
    p.rect_bordered(r, Color::TRANSPARENT, 2.0, w, c);
}

/// A nest's body: stacked bars, standing for the tracks inside.
fn nest_body(p: &mut Painter, r: Rect) {
    let inner = r.shrink(4.0, 3.0, 4.0, 3.0);
    let n = ((inner.h / 7.0) as usize).clamp(1, 4);
    for k in 0..n {
        let y = inner.y + k as f32 * (inner.h / n as f32);
        p.rect(Rect::new(inner.x, y, inner.w, (inner.h / n as f32 - 2.0).max(1.0)), Color::WHITE.with_alpha(0.08), 1.5);
    }
}

/// "200%", "Reverse 50%", "Hold", "Remap" — or nothing at normal speed.
fn speed_badge(r: &Retime) -> Option<String> {
    match r {
        Retime::Speed(s) if s.num == s.den => None,
        Retime::Speed(s) => {
            let pct = s.as_f64().abs() * 100.0;
            let pct = if (pct - pct.round()).abs() < 0.05 { format!("{pct:.0}%") } else { format!("{pct:.1}%") };
            Some(if s.num < 0 { format!("Reverse {pct}") } else { pct })
        }
        Retime::Remap(k) if k.len() == 1 => Some("Hold".into()),
        Retime::Remap(_) => Some("Remap".into()),
    }
}

/// A tick every frame, ¼ s, ½ s, 1, 2, 5 … s, whichever keeps labels apart.
fn tick_step(pps: f32) -> f32 {
    for step in [1.0 / 24.0, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 300.0, 600.0, 1800.0, 3600.0, 7200.0] {
        if step * pps >= 76.0 {
            return step;
        }
    }
    21600.0
}

/// A clip's waveform from its asset's peaks (100 per second), where it is on
/// screen: each 3 px column has the loudest peak it covers.
fn wave(peaks: &[f32], len: f32, g: &Geo, start: f32, media: &dyn Fn(f32) -> f32) -> Vec<(f32, f32)> {
    let rate = ve_engine::PEAKS_PER_SECOND as f32;
    let left = start * g.pps - g.scroll_x;
    let first = ((-left).max(0.0) / 3.0) as usize;
    let last = ((len * g.pps).min(g.view_w - left).max(0.0) / 3.0).ceil() as usize;
    (first..last)
        .map(|i| {
            let x = i as f32 * 3.0;
            let (a, b) = (media(x / g.pps) * rate, media((x + 3.0) / g.pps) * rate);
            let i0 = a.min(b).max(0.0) as usize;
            let i1 = (a.max(b).max(0.0) as usize).max(i0 + 1).min(peaks.len());
            (x, peaks.get(i0..i1).map_or(0.0, |s| s.iter().copied().fold(0.0, f32::max)))
        })
        .collect()
}

/// [`wave`], drawn. Square-rooted, so quiet passages still read. A flat line
/// until the peaks are computed.
fn waveform(p: &mut Painter, r: Rect, peaks: Option<&[(f32, f32)]>) {
    let mid = r.center().y;
    p.rect(Rect::new(r.x, mid - 0.5, r.w, 1.0), REEL.wave.with_alpha(0.35), 0.0);
    for (x, a) in peaks.unwrap_or_default() {
        let h = (a.sqrt() * r.h * 0.95).max(1.0);
        p.rect(Rect::new(r.x + x, mid - h * 0.5, 2.0_f32.min(r.w - x), h), REEL.wave.with_alpha(0.8), 0.0);
    }
}

/// Thumbnail cells along a video clip; a tinted placeholder where a thumbnail
/// is still being made.
fn filmstrip(p: &mut Painter, r: Rect, tint: Color, cells: &[(f32, Option<TextureId>)]) {
    let w = r.h * 16.0 / 9.0;
    if w < 6.0 {
        return;
    }
    for (off, tex) in cells {
        let cell = Rect::new(r.x + off, r.y, w.min(r.right() - r.x - off), r.h);
        if cell.w <= 0.0 {
            continue;
        }
        match tex {
            // Cropped at the clip's end rather than squeezed.
            Some(t) => p.image_uv(cell, *t, [0.0, 0.0, cell.w / w, 1.0], 0.0),
            None => {
                p.rect(Rect::new(cell.x, cell.y, cell.w, cell.h * 0.6), tint.lerp(Color::hex(0xbcd4e8), 0.55), 0.0);
                p.rect(Rect::new(cell.x, cell.y + cell.h * 0.6, cell.w, cell.h * 0.4), tint.lerp(Color::hex(0x1e3a22), 0.35), 0.0);
            }
        }
        p.rect(Rect::new(cell.right() - 1.0, cell.y, 1.0, cell.h), Color::rgba(0.0, 0.0, 0.0, 0.25), 0.0);
    }
}

/// The audio meters down the right edge: peak dBFS per channel.
fn meters(ui: &mut Ui, levels: [f32; 2]) {
    let id = ui.make_id("meters");
    let size = ui.theme.metrics.font_size_small;
    let marks = [0, -6, -12, -18, -24, -30, -36, -42, -48];
    let labels: Vec<FrameText> = marks.iter().map(|d| ui.frame_text(&d.to_string())).collect();
    let db = ui.frame_text("dB");
    let ss = ui.frame_text("S");
    ui.add_leaf(id, Layout::leaf(Size::Fixed(62.0), Size::Grow(1.0)), Vec2::ZERO, false, move |p, r| {
        p.rect(r, REEL.chrome, 0.0);
        p.rect(Rect::new(r.x, r.y, 1.0, r.h), REEL.line, 0.0);
        let top = r.y + 8.0;
        let bottom = r.bottom() - 30.0;
        let h = (bottom - top).max(10.0);
        for (i, label) in labels.iter().enumerate() {
            let y = top + h * (i as f32 / (labels.len() - 1) as f32);
            p.text_right(Rect::new(r.x + 24.0, y - 6.0, 34.0, 12.0), size - 1.0, REEL.label, *label);
            p.rect(Rect::new(r.x + 20.0, y, 3.0, 1.0), REEL.raised_hi, 0.0);
        }
        p.text_right(Rect::new(r.x + 24.0, bottom + 4.0, 34.0, 12.0), size - 1.0, REEL.label, db);
        for (i, level) in levels.iter().enumerate() {
            let bar = Rect::new(r.x + 5.0 + i as f32 * 8.0, top, 6.0, h);
            p.rect(bar, REEL.inset, 1.0);
            // The scale runs 0 dB at the top to -48 at the bottom.
            let lit = ((level + 48.0) / 48.0).clamp(0.0, 1.0) * h;
            if lit > 0.0 {
                let y0 = bar.bottom() - lit;
                let warn = top + h * (6.0 / 48.0); // -6 dB
                let clip = top + h * (0.5 / 48.0);
                p.rect(Rect::new(bar.x, y0.max(warn), bar.w, bar.bottom() - y0.max(warn)), REEL.meter_lo, 1.0);
                if y0 < warn {
                    p.rect(Rect::new(bar.x, y0.max(clip), bar.w, warn - y0.max(clip)), REEL.meter_mid, 0.0);
                }
                if y0 < clip {
                    p.rect(Rect::new(bar.x, y0, bar.w, clip - y0), REEL.meter_hi, 0.0);
                }
            }
        }
        for i in 0..2 {
            let b = Rect::new(r.x + 5.0 + i as f32 * 8.0, r.bottom() - 16.0, 6.0, 10.0);
            p.rect(b, REEL.raised, 1.0);
            p.text_centered(b, size - 2.0, REEL.label, ss);
        }
    });
}

/// What a timeline menu needs to know about its target, read before it is
/// drawn (the menu itself borrows nothing).
struct MenuInfo {
    clip_on: bool,
    clip_audio: bool,
    clip_linked: bool,
    is_nest: bool,
    is_caption: bool,
    track_name: String,
    track_kind: Option<TrackKind>,
    can_delete_track: bool,
    has_source: bool,
    /// Something has been copied.
    has_copied: bool,
    /// It is in a gap that can be closed.
    gap: bool,
}

impl MenuInfo {
    fn of(p: &Project, seq: &Sequence, target: Hit, selection: &[ClipId], has_source: bool, has_copied: bool, gap: bool) -> Self {
        let clip = match target {
            Hit::Clip { clip, .. } => p.find_clip(clip).map(|(_, _, c)| c.clone()),
            _ => None,
        };
        let track = match target {
            Hit::Clip { track, .. } | Hit::Header(track, _) | Hit::HeaderEdge(track) | Hit::Empty(track) => seq.track(track).map(|(_, t)| t.clone()),
            _ => None,
        };
        let kind = track.as_ref().map(|t| t.kind);
        MenuInfo {
            clip_on: clip.as_ref().is_none_or(|c| c.enabled),
            clip_audio: kind == Some(TrackKind::Audio),
            clip_linked: selection.iter().any(|id| p.find_clip(*id).is_some_and(|(_, _, c)| c.link.is_some())),
            is_nest: clip.as_ref().is_some_and(|c| matches!(c.source, ClipSource::Sequence { .. })),
            is_caption: clip.as_ref().is_some_and(|c| c.caption().is_some()),
            track_name: track.as_ref().map(|t| t.name.clone()).unwrap_or_default(),
            track_kind: kind,
            can_delete_track: kind.is_some_and(|k| k == TrackKind::Caption || seq.tracks.iter().filter(|t| t.kind == k).count() > 1),
            has_source,
            has_copied,
            gap,
        }
    }
}

/// A timeline menu's choice.
enum Choice {
    Do(crate::menu::Action),
    Lift,
    RippleDelete,
    Enable(bool),
    Unlink,
    OpenNest(ClipId),
    EditCaption,
    AddCaptionHere,
    TransitionDuration,
    RemoveTransition(ClipId, Edge),
    RemoveMarker(MarkerId),
    MarkInHere,
    MarkOutHere,
}

/// The items for what was right-clicked (or held, on touch).
fn menu_items(ui: &mut Ui, info: &MenuInfo, target: Hit, _at: Time) -> Option<Choice> {
    use crate::menu::Action as A;
    let mut out = None;
    let mut item = |ui: &mut Ui, label: &str, enabled: bool, c: Choice| {
        if ui.menu_item_ex(label, None, enabled).clicked {
            out = Some(c);
        }
    };
    match target {
        Hit::Clip { .. } if info.is_caption => {
            item(ui, "Edit Caption…", true, Choice::EditCaption);
            item(ui, "Split at Playhead", true, Choice::Do(A::SplitCaption));
            item(ui, "Merge with Next", true, Choice::Do(A::MergeCaptions));
            ui.menu_separator();
            item(ui, if info.clip_on { "Disable" } else { "Enable" }, true, Choice::Enable(!info.clip_on));
            ui.menu_separator();
            item(ui, "Clear", true, Choice::Lift);
            item(ui, "Ripple Delete", true, Choice::RippleDelete);
        }
        Hit::Clip { clip, .. } => {
            item(ui, if info.clip_on { "Disable" } else { "Enable" }, true, Choice::Enable(!info.clip_on));
            item(ui, "Unlink", info.clip_linked, Choice::Unlink);
            ui.menu_separator();
            item(ui, "Cut", true, Choice::Do(A::Cut));
            item(ui, "Copy", true, Choice::Do(A::Copy));
            item(ui, "Paste Attributes", info.has_copied, Choice::Do(A::PasteAttributes));
            ui.menu_separator();
            item(ui, "Speed/Duration…", true, Choice::Do(A::Speed));
            item(ui, "Frame Hold", !info.clip_audio, Choice::Do(A::FrameHold));
            item(ui, "Audio Channels…", info.clip_audio, Choice::Do(A::Channels));
            ui.menu_separator();
            item(ui, "Nest…", true, Choice::Do(A::Nest));
            if info.is_nest {
                item(ui, "Open Nested Sequence", true, Choice::OpenNest(clip));
            }
            item(ui, "Match Frame", true, Choice::Do(A::MatchFrame));
            item(ui, "Add Edit at Playhead", true, Choice::Do(A::AddEdit));
            ui.menu_separator();
            item(ui, "Apply Video Transition", !info.clip_audio, Choice::Do(A::VideoTransition));
            item(ui, "Apply Audio Transition", info.clip_audio, Choice::Do(A::AudioTransition));
            ui.menu_separator();
            item(ui, "Clear", true, Choice::Lift);
            item(ui, "Ripple Delete", true, Choice::RippleDelete);
        }
        // (A band key has its own menu; the band's line is the clip's.)
        Hit::Band { .. } | Hit::BandKey { .. } => {}
        Hit::Transition { clip, edge } => {
            item(ui, "Set Duration…", true, Choice::TransitionDuration);
            item(ui, "Clear", true, Choice::RemoveTransition(clip, edge));
        }
        Hit::Marker(id) => {
            item(ui, "Edit Marker…", true, Choice::Do(A::EditMarker));
            item(ui, "Clear Marker", true, Choice::RemoveMarker(id));
        }
        Hit::Ruler => {
            item(ui, "Mark In Here", true, Choice::MarkInHere);
            item(ui, "Mark Out Here", true, Choice::MarkOutHere);
            item(ui, "Clear In and Out", true, Choice::Do(A::ClearInOut));
            ui.menu_separator();
            item(ui, "Add Marker", true, Choice::Do(A::AddMarker));
        }
        Hit::Header(track, _) | Hit::HeaderEdge(track) | Hit::Empty(track) => {
            if matches!(target, Hit::Empty(_)) {
                item(ui, "Close Gap", info.gap, Choice::Do(A::CloseGap));
                item(ui, "Paste at Playhead", info.has_copied, Choice::Do(A::Paste));
                ui.menu_separator();
            }
            if info.track_kind == Some(TrackKind::Caption) {
                if matches!(target, Hit::Empty(_)) {
                    item(ui, "Add Caption Here", true, Choice::AddCaptionHere);
                }
                item(ui, "Export Captions…", true, Choice::Do(A::ExportCaptions));
                ui.menu_separator();
            }
            item(ui, "Add Video Track", true, Choice::Do(A::AddVideoTrack));
            item(ui, "Add Audio Track", true, Choice::Do(A::AddAudioTrack));
            item(ui, "Add Caption Track", true, Choice::Do(A::AddCaptionTrack));
            ui.menu_separator();
            let label = format!("Delete Track {}", info.track_name);
            item(ui, &label, info.can_delete_track, Choice::Do(A::DeleteTrack(track)));
            if info.has_source && info.track_kind.is_some() {
                ui.menu_separator();
                item(ui, "Insert from Source", true, Choice::Do(A::InsertFromSource));
                item(ui, "Overwrite from Source", true, Choice::Do(A::OverwriteFromSource));
            }
        }
        Hit::Cut { .. } | Hit::HBar | Hit::VBar | Hit::Nothing => {
            item(ui, "Add Video Track", true, Choice::Do(A::AddVideoTrack));
            item(ui, "Add Audio Track", true, Choice::Do(A::AddAudioTrack));
            item(ui, "Add Caption Track", true, Choice::Do(A::AddCaptionTrack));
        }
    }
    out
}

/// Carry out a timeline menu's choice.
fn choose(app: &mut EditorUi, p: &Project, seq: &Sequence, c: Choice, at: Time) {
    let sel = app.view.selection.clone();
    match c {
        Choice::Do(a) => app.perform(&a),
        Choice::Lift => {
            app.view.selection.clear();
            let r = edit::lift(p, &sel, app.view.linked);
            app.run_edit(r);
        }
        Choice::RippleDelete => {
            app.view.selection.clear();
            let r = edit::ripple_delete(p, &sel, app.view.linked);
            app.run_edit(r);
        }
        Choice::Enable(on) => {
            let r = edit::set_enabled(p, &sel, on);
            app.run_edit(r);
        }
        Choice::Unlink => {
            let r = edit::unlink(p, &sel);
            app.run_edit(r);
        }
        Choice::OpenNest(clip) => {
            if let Some(ClipSource::Sequence { sequence, .. }) = p.find_clip(clip).map(|(_, _, c)| c.source.clone()) {
                app.open_sequence(sequence);
            }
        }
        Choice::EditCaption => app.show_captions(true),
        Choice::AddCaptionHere => app.add_caption(at),
        // Effect Controls shows a selected transition's duration.
        Choice::TransitionDuration => app.wanted_tab = Some(crate::Tab::EffectControls),
        Choice::RemoveTransition(clip, edge) => app.remove_transition(clip, edge),
        Choice::RemoveMarker(id) => app.put_marker(id, None),
        Choice::MarkInHere | Choice::MarkOutHere => {
            let mut marks = seq.marks.clone();
            if matches!(c, Choice::MarkInHere) {
                marks.in_point = Some(at);
            } else {
                marks.out_point = Some(at + seq.format.rate.frame_duration());
            }
            app.run(Command::SetMarks { owner: ve_engine::MarksOwner::Sequence(seq.id), marks });
        }
    }
}

