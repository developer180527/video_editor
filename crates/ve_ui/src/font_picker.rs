//! Choosing a font: a menu of every family there is, each in its own
//! letters, with a search; and the looks (weights, italics) of the chosen one.

use libgui::*;
use ve_engine::text::{self, Look};

use crate::theme::REEL;
use crate::ui_font::in_own_face;
use crate::{EditorUi, HostRequest};

/// A font as a title or a caption track holds it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Font {
    /// Empty: the built-in one.
    pub family: String,
    pub look: Look,
}

const ROW_H: f32 = 26.0;

/// The family and look of `font`, to choose. The new font, when it changed.
pub(crate) fn font_row(ui: &mut Ui, app: &mut EditorUi, key: &str, font: &Font) -> Option<Font> {
    let mut out = None;
    let family = if font.family.is_empty() { text::BUNDLED } else { &font.family };
    let here = text::has_family(family);
    let button = ui.button_keyed(("font", key), family);
    ui.tooltip(&button, if here { "Choose a font" } else { "This font is not on this device: the built-in one stands in for it" });
    let menu = button.id.with("menu");
    if button.clicked {
        app.view.font_search.clear();
        app.font_reveal = 3;
        ui.open_popup(menu, button.rect);
    }
    let picked = ui.popup(menu, 300.0, |ui| families(ui, app, family)).flatten();
    if let Some(p) = picked {
        ui.close_popup(menu);
        if p != family {
            // The nearest look the new family has.
            let looks = text::looks(&p);
            let near = |l: &Look| ((l.italic != font.look.italic) as u16 * 1000) + l.weight.abs_diff(font.look.weight);
            let look = looks.into_iter().min_by_key(near).unwrap_or(Look::REGULAR);
            out = Some(Font { family: p, look });
        }
    }
    let looks = text::looks(family);
    let mut i = looks.iter().position(|l| *l == font.look).or_else(|| looks.iter().position(|l| l.name() == font.look.name())).unwrap_or(0);
    let before = i;
    ui.container(Layout::row().width(Size::Fixed(130.0)).height(Size::Fixed(20.0)), Frame::none(), |ui| {
        let names: Vec<String> = looks.iter().map(|l| l.name()).collect();
        ui.combo(&format!("font-look-{key}"), &mut i, &names.iter().map(String::as_str).collect::<Vec<_>>());
    });
    if i != before && i < looks.len() {
        out = Some(Font { family: font.family.clone(), look: looks[i] });
    }
    if !here {
        ui.text_with("Not on this device", ui.theme.metrics.font_size_small, REEL.record);
    }
    out
}

/// The menu: search, the families, and a way to add one.
fn families(ui: &mut Ui, app: &mut EditorUi, current: &str) -> Option<String> {
    let t = ui.theme.clone();
    ui.text_input("font-search", &mut app.view.font_search, "Search fonts");
    ui.space(4.0);
    let mut picked = None;
    match text::families() {
        None => {
            ui.text_with("Reading the fonts on this device…", t.metrics.font_size, t.palette.text_faint);
            ui.request_repaint_in(0.1);
        }
        Some(all) => {
            let q = app.view.font_search.trim().to_lowercase();
            let shown: Vec<&String> = all.iter().filter(|f| q.is_empty() || f.to_lowercase().contains(&q)).collect();
            // Opened on the one in use.
            let reveal = shown.iter().position(|f| *f == current).filter(|_| app.font_reveal > 0);
            app.font_reveal = app.font_reveal.saturating_sub(1);
            if app.font_reveal > 0 {
                ui.request_repaint();
            }
            if shown.is_empty() {
                ui.text_with("No font is called that.", t.metrics.font_size, t.palette.text_faint);
            }
            let height = (shown.len() as f32 * ROW_H).clamp(ROW_H, 340.0);
            let opts = ListOptions { height: Size::Fixed(height), reveal, ..ListOptions::new(ROW_H) };
            ui.virtual_list_with("font-list", shown.len(), opts, |ui, i| {
                if row(ui, shown[i], shown[i] == current).clicked {
                    picked = Some(shown[i].clone());
                }
            });
        }
    }
    ui.menu_separator();
    if ui.menu_item("Add Font Files…").clicked {
        app.requests.push(HostRequest::AddFonts);
        ui.close_popups();
    }
    picked
}

/// One family: its name in its own letters.
fn row(ui: &mut Ui, family: &str, current: bool) -> Response {
    let id = ui.make_id(("font-row", family));
    let r = ui.interact(id);
    if r.hovered {
        ui.cursor = Cursor::Pointer;
    }
    let name = ui.frame_text(&in_own_face(family));
    let hot = r.hovered;
    let (accent, text) = (ui.theme.palette.accent, ui.theme.palette.text);
    ui.add_leaf(id, Layout::leaf(Size::Grow(1.0), Size::Grow(1.0)), Vec2::ZERO, true, move |p, r| {
        if hot || current {
            p.rect(r, if hot { REEL.raised_hi } else { REEL.raised }, 3.0);
        }
        if current {
            p.rect(Rect::new(r.x, r.y + 4.0, 2.0, r.h - 8.0), accent, 1.0);
        }
        // (Some fonts are far taller than their line.)
        if let Some(clip) = p.draw.clip().intersect(&r) {
            p.draw.push_clip(clip);
            p.text_left(r.shrink(8.0, 0.0, 4.0, 0.0), 15.0, text, name);
            p.draw.pop_clip();
        }
    });
    r
}
