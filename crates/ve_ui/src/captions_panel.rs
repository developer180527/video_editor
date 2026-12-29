//! The Captions panel: a caption track's text as a list, with the chosen
//! caption's words to type in, and the look the whole track has.
//!
//! Captions are clips: the timeline moves and trims them. What is here is
//! what a timeline is bad at — reading and typing a film's worth of lines.

use std::sync::Arc;

use libgui::*;
use ve_engine::text::Look;
use ve_engine::{caption_edit, CaptionFormat, Command};
use ve_model::*;
use ve_time::Time;

use crate::features::Dialog;
use crate::font_picker::{font_row, Font};
use crate::graphics::line;
use crate::theme::REEL;
use crate::{EditorUi, HostRequest, Tab};

/// Faster than this (letters a second) is hard to read in time: what
/// broadcasters' style guides allow at most, or a little over.
const READABLE: f32 = 21.0;
const ROW_H: f32 = 40.0;

/// How fast one must read `text` to finish it in `d`.
fn letters_per_second(text: &str, d: Time) -> f32 {
    let n = text.chars().filter(|c| *c != '\n').count() as f32;
    n / (d.as_seconds_f64() as f32).max(0.001)
}

impl EditorUi {
    /// The caption track in hand: the selected caption's, else the one last
    /// picked, else a targeted one, else the first.
    pub(crate) fn caption_track(&self) -> Option<(Arc<Sequence>, Arc<Track>)> {
        let seq = self.active_seq()?;
        let tracks = || seq.tracks.iter().filter(|t| t.kind == TrackKind::Caption);
        let holds = |t: &&Arc<Track>| self.view.selection.first().is_some_and(|id| t.clips.iter().any(|c| c.id == *id));
        let t = tracks()
            .find(holds)
            .or_else(|| tracks().find(|t| self.view.caption_track == Some(t.id)))
            .or_else(|| tracks().find(|t| self.view.targeted.contains(&t.id)))
            .or_else(|| tracks().next())?
            .clone();
        Some((seq, t))
    }

    /// The caption edits act on: the selected one, else the one under the
    /// playhead on the track in hand.
    fn subject_caption(&self) -> Option<Arc<Clip>> {
        let selected = self.view.selection.first().and_then(|id| self.snap().find_clip(*id)).map(|(_, _, c)| c.clone());
        selected.filter(|c| c.caption().is_some()).or_else(|| self.caption_track()?.1.clip_at(self.playhead).cloned())
    }

    /// Bring the Captions panel forward; `typing`: with the cursor in the text.
    pub(crate) fn show_captions(&mut self, typing: bool) {
        self.wanted_tab = Some(Tab::Captions);
        if typing {
            self.view.captions_tab = 0;
            self.caption_focus = true;
        }
    }

    /// A caption at `at` to type in: a new one, or the one already there.
    /// The first one brings its track with it.
    pub(crate) fn add_caption(&mut self, at: Time) {
        self.show_captions(true);
        // Seen in the picture as it is typed.
        if !(self.playhead >= at && self.playhead < at + self.rate().frame_duration()) {
            self.engine.stop();
            self.seek(at);
        }
        let Some((seq, track)) = self.caption_track() else {
            let Some(seq) = self.active_seq() else { return };
            let r = caption_edit::add_track(self.snap(), seq.id, CaptionSettings::default(), &[]).and_then(|(track, make)| {
                let with = make.apply(self.snap())?.project;
                let (id, add) = caption_edit::add(&with, seq.id, track, at)?;
                Ok((track, id, Command::Batch { label: "Add Caption".into(), commands: vec![make, add] }))
            });
            match r {
                Ok((track, id, cmd)) => {
                    self.view.caption_track = Some(track);
                    self.view.selection = vec![id];
                    self.run(cmd);
                }
                Err(e) => self.errors.push(e.to_string()),
            }
            return;
        };
        if let Some(c) = track.clip_at(at) {
            self.view.selection = vec![c.id];
            return;
        }
        match caption_edit::add(self.snap(), seq.id, track.id, at) {
            Ok((id, cmd)) => {
                self.view.selection = vec![id];
                self.run(cmd);
            }
            Err(e) => self.errors.push(e.to_string()),
        }
    }

    pub(crate) fn split_caption(&mut self) {
        // The one under the playhead: a selected one elsewhere cannot be cut here.
        let under = self.caption_track().and_then(|(_, t)| t.clip_at(self.playhead).cloned());
        let r = under.ok_or(()).and_then(|c| caption_edit::split(self.snap(), c.id, self.playhead).map_err(|_| ()));
        match r {
            Ok((id, cmd)) => {
                self.view.selection = vec![id];
                self.caption_text = None;
                self.run(cmd);
            }
            Err(()) => self.errors.push("Put the playhead inside the caption to split.".into()),
        }
    }

    pub(crate) fn merge_captions(&mut self) {
        let Some(c) = self.subject_caption() else {
            self.errors.push("Select a caption to merge with the next.".into());
            return;
        };
        self.view.selection = vec![c.id];
        self.caption_text = None;
        match caption_edit::merge_with_next(self.snap(), c.id) {
            Ok(cmd) => self.run(cmd),
            Err(_) => self.errors.push("There is no caption after this one.".into()),
        }
    }

    pub(crate) fn open_export_captions(&mut self) {
        match self.caption_track().filter(|(_, t)| !t.clips.is_empty()) {
            Some((_, t)) => self.view.dialog = Some(Dialog::ExportCaptions { track: t.id, format: 0 }),
            None => self.errors.push("There are no captions to export.".into()),
        }
    }

    pub(crate) fn export_captions_dialog(&mut self, ui: &mut Ui, track: TrackId, mut format: usize) {
        let Some((_, t)) = self.active_seq().and_then(|s| s.track(track).map(|(i, t)| (i, t.clone()))) else {
            self.view.dialog = None;
            return;
        };
        let count = caption_edit::cues(&t).iter().filter(|c| !c.text.trim().is_empty()).count();
        let opts = ModalOptions { width: 380.0, ..Default::default() };
        let r = ui.modal("export-captions", "Export Captions", &opts, |ui| {
            ui.label(&format!("{}: {count} caption{}", t.name, if count == 1 { "" } else { "s" }));
            ui.space(4.0);
            ui.label_muted("Format");
            ui.combo("Format", &mut format, &CaptionFormat::ALL.map(|f| f.label()));
            ui.space(8.0);
            crate::features::buttons(ui)
        });
        self.view.dialog = Some(Dialog::ExportCaptions { track, format });
        let (cancel, ok) = r.inner;
        if ok || r.submitted {
            self.view.dialog = None;
            let f = CaptionFormat::ALL[format.min(CaptionFormat::ALL.len() - 1)];
            self.caption_file = Some((track, f));
            let lang = t.captions.as_ref().map(|c| c.language.trim()).filter(|l| !l.is_empty()).map(|l| format!(".{}", l.replace(['/', '\\', ':'], "-"))).unwrap_or_default();
            let extension = f.extension().to_string();
            self.requests.push(HostRequest::ExportCaptions { default_name: format!("{}{lang}.{extension}", self.snap().name), extension });
        } else if cancel || r.cancelled || r.clicked_outside {
            self.view.dialog = None;
        }
    }

    /// The host's answer to [`HostRequest::ExportCaptions`].
    pub fn write_captions(&mut self, path: &std::path::Path) {
        let Some((track, format)) = self.caption_file.take() else { return };
        let mut p = path.to_path_buf();
        if p.extension().is_none() {
            p.set_extension(format.extension());
        }
        self.engine.export_captions(track, MediaRef(format!("file:{}", p.display())), format);
    }
}

pub(crate) fn panel(ui: &mut Ui, app: &mut EditorUi) {
    let t = ui.theme.clone();
    let Some((seq, track)) = app.caption_track() else {
        ui.text_with("No captions yet.", t.metrics.font_size, t.palette.text);
        ui.space(4.0);
        ui.text_with("Add one at the playhead, or import an SRT or WebVTT file.", t.metrics.font_size_small, t.palette.text_faint);
        ui.space(8.0);
        ui.row(|ui| {
            if ui.button_primary("Add Caption").clicked {
                app.add_caption(app.playhead);
            }
            if ui.button("Import…").clicked {
                app.requests.push(HostRequest::ImportMedia);
            }
        });
        return;
    };
    app.view.caption_track = Some(track.id);
    let head = Layout::row().width(Size::Grow(1.0)).height(Size::Fixed(24.0)).gap(8.0).align(Align::Start, Align::Center);
    ui.container(head, Frame::none(), |ui| {
        ui.container(Layout::row().width(Size::Fixed(130.0)).height(Size::Fixed(20.0)), Frame::none(), |ui| {
            ui.segmented("captions-tab", &mut app.view.captions_tab, &["Text", "Style"]);
        });
        let tracks: Vec<(TrackId, String)> = seq.tracks.iter().filter(|t| t.kind == TrackKind::Caption).map(|t| (t.id, name_of(t))).collect();
        if tracks.len() > 1 {
            let mut i = tracks.iter().position(|(id, _)| *id == track.id).unwrap_or(0);
            let before = i;
            ui.container(Layout::row().width(Size::Fixed(110.0)).height(Size::Fixed(20.0)), Frame::none(), |ui| {
                ui.combo("caption-track", &mut i, &tracks.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>());
            });
            if i != before {
                app.view.caption_track = Some(tracks[i].0);
                app.view.selection.clear();
            }
        }
        ui.flex();
        if ui.button("Add").clicked {
            app.add_caption(app.playhead);
        }
        if ui.button("Import…").clicked {
            app.requests.push(HostRequest::ImportMedia);
        }
        if ui.button("Export…").clicked {
            app.open_export_captions();
        }
    });
    ui.space(6.0);
    if app.view.captions_tab == 0 {
        text_tab(ui, app, &track);
    } else {
        style_tab(ui, app, &seq, &track);
    }
}

/// "C1", or "C1 · en" when its language is known.
fn name_of(t: &Track) -> String {
    match t.captions.as_ref().map(|c| c.language.as_str()).filter(|l| !l.is_empty()) {
        Some(l) => format!("{} · {l}", t.name),
        None => t.name.clone(),
    }
}

fn text_tab(ui: &mut Ui, app: &mut EditorUi, track: &Track) {
    let t = ui.theme.clone();
    let under = track.clip_at(app.playhead).map(|c| c.id);
    let selected = app.view.selection.first().copied().filter(|id| track.clips.iter().any(|c| c.id == *id));
    // The list follows the film (or the selection), when that moves on.
    let current = if app.engine.is_playing() { under } else { selected.or(under) };
    let reveal = current.filter(|_| app.caption_shown != current).and_then(|id| track.clips.iter().position(|c| c.id == id));
    if current.is_some() {
        app.caption_shown = current;
    }
    if track.clips.is_empty() {
        ui.container(Layout::column().width(Size::Grow(1.0)).height(Size::Grow(1.0)), Frame::none(), |ui| {
            ui.text_with("This track is empty. Add puts a caption at the playhead.", t.metrics.font_size_small, t.palette.text_faint);
        });
    } else {
        let opts = ListOptions { height: Size::Grow(1.0), gap: 2.0, reveal, ..ListOptions::new(ROW_H) };
        let mut picked = None;
        ui.virtual_list_with("captions", track.clips.len(), opts, |ui, i| {
            let c = &track.clips[i];
            let r = row(ui, app, c, selected == Some(c.id), under == Some(c.id));
            if r.clicked || r.double_clicked {
                picked = Some((c.id, c.timeline_start, r.double_clicked));
            }
        });
        if let Some((id, at, typing)) = picked {
            app.engine.stop();
            app.view.selection = vec![id];
            app.seek(at);
            app.caption_focus |= typing;
        }
    }
    if let Some(c) = selected.or(under).and_then(|id| track.clips.iter().find(|c| c.id == id)).cloned() {
        editor(ui, app, track, &c);
    }
}

/// One caption in the list: when, and what it says.
fn row(ui: &mut Ui, app: &EditorUi, c: &Clip, selected: bool, under: bool) -> Response {
    let t = ui.theme.clone();
    let id = ui.make_id(("caption", c.id));
    let r = ui.interact(id);
    if r.hovered {
        ui.cursor = Cursor::Pointer;
    }
    let text = c.caption().unwrap_or_default();
    let empty = text.trim().is_empty();
    let range = c.timeline_range();
    let (from, to) = (ui.frame_text(&app.timecode(range.start)), ui.frame_text(&app.timecode(range.end())));
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = if empty { "(empty)".to_string() } else { lines.next().unwrap_or_default().to_string() };
    let second = lines.collect::<Vec<_>>().join(" ");
    let (first, second) = (ui.frame_text(&first), (!second.is_empty()).then(|| ui.frame_text(&second)));
    let speed = letters_per_second(text, range.duration);
    let fast = (speed > READABLE).then(|| ui.frame_text(&format!("{speed:.0}/s")));
    let hot = ui.animate_bool(id, 0, r.hovered);
    let (size, small, accent) = (t.metrics.font_size, t.metrics.font_size_small, t.palette.accent);
    let color = if empty || !c.enabled { t.palette.text_faint } else { t.palette.text };
    ui.add_leaf(id, Layout::leaf(Size::Grow(1.0), Size::Grow(1.0)), Vec2::ZERO, true, move |p, r| {
        let fill = if selected { REEL.raised_hi } else { REEL.panel.lerp(REEL.raised, hot.max(if under { 0.7 } else { 0.0 })) };
        p.rect(r, fill, 3.0);
        if under || selected {
            p.rect(Rect::new(r.x, r.y, 2.0, r.h), if selected { accent } else { REEL.playhead }, 0.0);
        }
        p.text_left(Rect::new(r.x + 8.0, r.y + 5.0, 78.0, 14.0), small, REEL.timecode, from);
        p.text_left(Rect::new(r.x + 8.0, r.y + 20.0, 78.0, 14.0), small, REEL.label, to);
        let w = (r.w - 96.0 - if fast.is_some() { 52.0 } else { 14.0 }).max(0.0);
        match second {
            Some(s) => {
                p.text_left(Rect::new(r.x + 90.0, r.y + 4.0, w, 15.0), size, color, first);
                p.text_left(Rect::new(r.x + 90.0, r.y + 20.0, w, 15.0), size, color, s);
            }
            None => p.text_left(Rect::new(r.x + 90.0, r.y, w, r.h), size, color, first),
        }
        if let Some(f) = fast {
            p.text_right(Rect::new(r.right() - 52.0, r.y, 38.0, r.h), small, REEL.record, f);
        }
    });
    r
}

/// The chosen caption: its words, where it sits, and what can be done to it.
fn editor(ui: &mut Ui, app: &mut EditorUi, track: &Track, c: &Clip) {
    let t = ui.theme.clone();
    let ClipSource::Caption { text: stored, place } = &c.source else { return };
    ui.space(6.0);
    // As typed; the document follows (one undo step per stretch of typing).
    let mut text = match &app.caption_text {
        Some((id, typed)) if *id == c.id => typed.clone(),
        _ => stored.clone(),
    };
    let key = format!("caption-{}", c.id);
    if std::mem::take(&mut app.caption_focus) {
        let id = ui.make_id(("text_area", key.as_str()));
        ui.set_focus(Some(id));
    }
    let r = ui.text_area(&key, &mut text, 3);
    if r.changed {
        if app.text_gesture.is_none_or(|(id, _)| id != c.id) {
            app.text_gesture = Some((c.id, app.next_gesture()));
        }
        if let (Ok(cmd), Some((_, g))) = (caption_edit::set_text(app.snap(), c.id, &text), app.text_gesture) {
            app.engine.execute_merging(cmd, g);
        }
        app.view.selection = vec![c.id];
        app.caption_text = Some((c.id, text.clone()));
    }
    if !r.focused {
        if app.text_gesture.is_some_and(|(id, _)| id == c.id) {
            app.text_gesture = None;
        }
        app.caption_text = None;
    }
    ui.space(4.0);
    let strip = Layout::row().width(Size::Grow(1.0)).height(Size::Fixed(22.0)).gap(6.0).align(Align::Start, Align::Center);
    ui.container(strip, Frame::none(), |ui| {
        const PLACES: [Option<CaptionPlace>; 4] = [None, Some(CaptionPlace::Top), Some(CaptionPlace::Middle), Some(CaptionPlace::Bottom)];
        let mut i = PLACES.iter().position(|p| p == place).unwrap_or(0);
        let before = i;
        ui.container(Layout::row().width(Size::Fixed(220.0)).height(Size::Fixed(20.0)), Frame::none(), |ui| {
            ui.segmented("caption-place", &mut i, &["As Track", "Top", "Middle", "Bottom"]);
        });
        if i != before {
            let r = caption_edit::set_place(app.snap(), c.id, PLACES[i.min(3)]);
            app.run_edit(r);
        }
        ui.flex();
        let speed = letters_per_second(&text, c.source_range.duration);
        ui.text_with(&format!("{speed:.0} letters/s"), t.metrics.font_size_small, if speed > READABLE { REEL.record } else { t.palette.text_faint });
    });
    ui.space(4.0);
    ui.container(strip, Frame::none(), |ui| {
        let inside = c.timeline_range().contains(app.playhead) && app.playhead > c.timeline_start;
        let split = ui.button("Split at Playhead");
        ui.tooltip(&split, if inside { "Cut this caption in two here, sharing out its words" } else { "Put the playhead inside the caption first" });
        if split.clicked {
            app.split_caption();
        }
        let last = track.clips.last().is_some_and(|l| l.id == c.id);
        if !last && ui.button("Merge with Next").clicked {
            app.view.selection = vec![c.id];
            app.merge_captions();
        }
        ui.flex();
        if ui.button("Delete").clicked {
            app.view.selection.clear();
            app.caption_text = None;
            app.run(Command::RemoveClip { clip: c.id });
        }
    });
}

/// Looks to start from: the names of the buttons, and what they set. The
/// place on the picture stays as it is.
fn presets() -> [(&'static str, CaptionStyle); 4] {
    let plain = CaptionStyle { background: None, ..Default::default() };
    [
        ("Box", CaptionStyle::default()),
        ("Outline", CaptionStyle { outline: Some([0.0, 0.0, 0.0, 1.0]), ..plain.clone() }),
        ("Film Yellow", CaptionStyle { color: [1.0, 0.87, 0.2, 1.0], shadow: true, ..plain.clone() }),
        ("Big & Bold", CaptionStyle { size: 88.0, weight: 800, width: 70.0, outline: Some([0.0, 0.0, 0.0, 1.0]), ..plain }),
    ]
}

fn style_tab(ui: &mut Ui, app: &mut EditorUi, seq: &Sequence, track: &Track) {
    let old = track.captions.clone().unwrap_or_default();
    let mut new = (*old).clone();
    let s = &mut new.style;
    // The drag (or stretch of typing) a change is part of.
    let mut gesture = None;
    ui.scroll_area_with("caption-style", ScrollOptions::new(Size::Grow(1.0)), |ui| {
        line(ui, "Start from", |ui| {
            for (name, p) in presets() {
                if ui.button(name).clicked {
                    *s = CaptionStyle { place: s.place, margin: s.margin, align: s.align, font: s.font.clone(), ..p };
                }
            }
        });
        ui.section("Text");
        let mut drag = |ui: &mut Ui, app: &mut EditorUi, key: &str, v: &mut f32, range: std::ops::RangeInclusive<f32>| {
            let r = ui.drag_value_range_keyed(("caption-style", key, track.id), "", v, 0.5, range);
            if r.pressed {
                app.drag_gesture = app.next_gesture();
            }
            if r.active {
                gesture = Some(app.drag_gesture);
            }
        };
        line(ui, "Size", |ui| drag(ui, app, "size", &mut s.size, 10.0..=300.0));
        line(ui, "Line width (%)", |ui| drag(ui, app, "width", &mut s.width, 20.0..=100.0));
        line(ui, "Font", |ui| {
            let weight = s.weight.max(if s.bold { 700 } else { 0 });
            let now = Font { family: s.font.clone(), look: Look { weight, italic: s.italic } };
            if let Some(f) = font_row(ui, app, &track.id.to_string(), &now) {
                (s.font, s.weight, s.italic, s.bold) = (f.family, f.look.weight, f.look.italic, false);
            }
        });
        line(ui, "Color", |ui| {
            if let Some(g) = swatch(ui, app, "caption-color", &mut s.color) {
                gesture = Some(g);
            }
        });
        ui.section("Appearance");
        for (label, key, slot, first) in [("Background", "caption-box", &mut s.background, [0.0, 0.0, 0.0, 0.65]), ("Outline", "caption-outline", &mut s.outline, [0.0, 0.0, 0.0, 1.0])] {
            line(ui, label, |ui| {
                let mut on = slot.is_some();
                if ui.checkbox_keyed(("caption-on", key), "", &mut on).clicked {
                    *slot = on.then_some(first);
                }
                if let Some(c) = slot {
                    if let Some(g) = swatch(ui, app, key, c) {
                        gesture = Some(g);
                    }
                }
            });
        }
        line(ui, "Shadow", |ui| {
            ui.checkbox_keyed("caption-shadow", "", &mut s.shadow);
        });
        ui.section("Position");
        line(ui, "Place", |ui| {
            const PLACES: [CaptionPlace; 3] = [CaptionPlace::Top, CaptionPlace::Middle, CaptionPlace::Bottom];
            let mut i = PLACES.iter().position(|p| *p == s.place).unwrap_or(2);
            ui.container(Layout::row().width(Size::Fixed(180.0)).height(Size::Fixed(20.0)), Frame::none(), |ui| {
                ui.segmented("caption-style-place", &mut i, &["Top", "Middle", "Bottom"]);
            });
            s.place = PLACES[i.min(2)];
        });
        line(ui, "Alignment", |ui| {
            const ALIGNS: [CaptionAlign; 3] = [CaptionAlign::Left, CaptionAlign::Center, CaptionAlign::Right];
            let mut i = ALIGNS.iter().position(|a| *a == s.align).unwrap_or(1);
            ui.container(Layout::row().width(Size::Fixed(180.0)).height(Size::Fixed(20.0)), Frame::none(), |ui| {
                ui.segmented("caption-style-align", &mut i, &["Left", "Center", "Right"]);
            });
            s.align = ALIGNS[i.min(2)];
        });
        let mut drag = |ui: &mut Ui, app: &mut EditorUi, v: &mut f32| {
            let r = ui.drag_value_range_keyed(("caption-style", "margin", track.id), "", v, 0.1, 0.0..=45.0);
            if r.pressed {
                app.drag_gesture = app.next_gesture();
            }
            if r.active {
                gesture = Some(app.drag_gesture);
            }
        };
        line(ui, "From edge (%)", |ui| drag(ui, app, &mut s.margin));
        ui.section("Track");
        line(ui, "Language", |ui| {
            let r = ui.text_input(&format!("caption-language-{}", track.id), &mut new.language, "en, pt-BR …");
            if r.changed {
                // (Kept under the track's id, which no clip has.)
                if app.text_gesture.is_none_or(|(id, _)| id.0 != track.id.0) {
                    app.text_gesture = Some((ClipId(track.id.0), app.next_gesture()));
                }
                gesture = app.text_gesture.map(|(_, g)| g);
            }
        });
    });
    if new != *old {
        let cmd = Command::SetCaptionSettings { sequence: seq.id, track: track.id, settings: Arc::new(new) };
        match gesture {
            Some(g) => app.engine.execute_merging(cmd, g),
            None => app.run(cmd),
        }
    }
}

/// A colour to pick; while its picker is open, the undo step its changes
/// belong to.
fn swatch(ui: &mut Ui, app: &mut EditorUi, key: &'static str, c: &mut [f32; 4]) -> Option<u64> {
    let mut col = Color::rgba(c[0], c[1], c[2], c[3]);
    let r = ui.color_button(key, &mut col);
    if r.changed && app.color_gesture.is_none_or(|(k, _)| k != key) {
        app.color_gesture = Some((key, app.next_gesture()));
    }
    let g = app.color_gesture.filter(|(k, _)| *k == key).map(|(_, g)| g);
    if r.changed {
        *c = [col.r, col.g, col.b, col.a];
    }
    if r.finished {
        app.color_gesture = None;
    }
    g
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_speed() {
        assert_eq!(letters_per_second("Twenty letters, okay", Time::from_seconds(2)), 10.0);
        assert_eq!(letters_per_second("a\nb", Time::from_seconds(1)), 2.0);
        assert!(letters_per_second("x", Time::ZERO).is_finite());
    }
}
