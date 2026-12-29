//! The application bar, which is also the window's title bar: the OS's
//! window buttons (or ours), the menus (where they live in the window),
//! the project title, and the right side's utilities.

use crate::theme::REEL;
use libgui::*;

use crate::widgets::{icon_button, Icon};
use crate::{EditorUi, HostRequest, WindowAction, WindowControls};

/// The bar's height.
pub const HEIGHT: f32 = 38.0;
/// Its height in a window on iPadOS, whose window buttons sit lower.
const HEIGHT_TOUCH_WINDOW: f32 = 48.0;
/// One drawn window button's width, as Chrome and Windows draw them.
const BUTTON_W: f32 = 46.0;
/// All three drawn window buttons.
pub const CONTROLS_W: f32 = BUTTON_W * 3.0;

/// The bar's height as `app`'s main window is framed now.
pub fn height(app: &EditorUi) -> f32 {
    match app.frame.controls {
        WindowControls::Leading { .. } if app.touch => HEIGHT_TOUCH_WINDOW,
        _ => HEIGHT,
    }
}

pub fn bar(ui: &mut Ui, app: &mut EditorUi) {
    let height = height(app);
    let controls = app.frame.controls;
    // Drawn window buttons sit flush with the window's right edge.
    let right = if matches!(controls, WindowControls::Drawn { .. }) { 0.0 } else { 10.0 };
    let row = Layout::row()
        .width(Size::Grow(1.0))
        .height(Size::Fixed(height))
        .padding(Insets { left: 10.0, top: 0.0, right, bottom: 0.0 })
        .gap(6.0)
        .align(Align::Start, Align::Center);
    ui.container(row, Frame { fill: REEL.chrome, ..Frame::none() }, |ui| {
        if let WindowControls::Leading { inset } = controls {
            // The traffic lights are drawn here by the OS.
            ui.space((inset - 10.0).max(0.0));
        }
        // Where menus live in the window (not macOS), they are the bar's left end.
        if !app.frame.system_menu {
            app.menu_bar(ui);
        }
        // The title is centred on the window, not between its neighbours.
        title(ui, app);
        ui.flex();
        if let Some(busy) = &app.st.busy {
            ui.text_with(busy, 11.0, ui.theme.palette.text_muted);
        }
        // The running job (and how many wait), with a way to the Jobs panel.
        let jobs = app.engine.jobs().list();
        let waiting = jobs.iter().filter(|j| matches!(j.state, ve_engine::JobState::Queued | ve_engine::JobState::Paused)).count();
        if let Some(j) = jobs.iter().find(|j| matches!(j.state, ve_engine::JobState::Running | ve_engine::JobState::Held)) {
            let more = if waiting > 0 { format!(" (+{waiting} queued)") } else { String::new() };
            let verb = if j.state == ve_engine::JobState::Held { "Waiting" } else if j.kind == "Proxy" { "Proxy" } else { "Exporting" };
            ui.text_with(&format!("{verb} {} — {:.0}%{more}", j.title, j.progress * 100.0), 11.0, ui.theme.palette.text_muted);
            ui.container(Layout::row().width(Size::Fixed(120.0)).height(Size::Fixed(20.0)).align(Align::Start, Align::Center), Frame::none(), |ui| {
                ui.progress("", Some(j.progress));
            });
            if ui.button_keyed("open-jobs", "Jobs").clicked {
                crate::dock::show_tab(&mut app.dock, crate::Tab::Jobs);
            }
        }
        let save = icon_button(ui, "save", Icon::Panel, 24.0, false);
        ui.tooltip(&save, "Save Project As…");
        if save.clicked {
            app.requests.push(HostRequest::SaveProjectAs);
        }
        let share = icon_button(ui, "share", Icon::Share, 24.0, false);
        ui.tooltip(&share, "Export… (Cmd+M)");
        if share.clicked {
            app.show_export = true;
        }
        if let WindowControls::Drawn { maximized } = controls {
            ui.space(4.0);
            for a in window_controls(ui, maximized, height) {
                app.window_actions.push((SurfaceId::MAIN, a));
            }
        }
    });
}

/// Minimize, maximize (or restore) and close, drawn the way Chrome and
/// Windows draw them: flat, full height, the close button red on hover.
pub fn window_controls(ui: &mut Ui, maximized: bool, height: f32) -> Vec<WindowAction> {
    let mut out = Vec::new();
    for (i, action) in [WindowAction::Minimize, WindowAction::ToggleMaximize, WindowAction::Close].into_iter().enumerate() {
        let id = ui.make_id(("window-button", i));
        let r = ui.interact(id);
        if r.clicked {
            out.push(action);
        }
        let hot = ui.animate_bool(id, 0, r.hovered);
        let pressed = r.active;
        let ink = ui.theme.palette.text;
        ui.add_leaf(id, Layout::leaf(Size::Fixed(BUTTON_W), Size::Fixed(height)), Vec2::ZERO, true, move |p, rect| {
            let close = action == WindowAction::Close;
            let fill = if close { Color::hex(0xc42b1c) } else { REEL.raised_hi };
            let a = if pressed { 0.75 } else { hot };
            p.rect(rect, fill.with_alpha(fill.a * a), 0.0);
            let ink = if close { ink.lerp(Color::WHITE, hot) } else { ink };
            let c = Vec2::new(rect.center().x.round() + 0.5, rect.center().y.round() + 0.5);
            let s = 5.0; // half the glyph: a 10 px square
            match action {
                WindowAction::Minimize => p.line(Vec2::new(c.x - s, c.y), Vec2::new(c.x + s, c.y), 1.0, ink),
                WindowAction::ToggleMaximize if maximized => {
                    // Restore: two overlapping squares.
                    p.rect_bordered(Rect::new(c.x - s, c.y - s + 2.0, 2.0 * s - 2.0, 2.0 * s - 2.0), Color::TRANSPARENT, 1.0, 1.0, ink);
                    p.line(Vec2::new(c.x - s + 2.0, c.y - s), Vec2::new(c.x + s, c.y - s), 1.0, ink);
                    p.line(Vec2::new(c.x + s, c.y - s), Vec2::new(c.x + s, c.y + s - 2.0), 1.0, ink);
                }
                WindowAction::ToggleMaximize => {
                    p.rect_bordered(Rect::new(c.x - s, c.y - s, 2.0 * s, 2.0 * s), Color::TRANSPARENT, 1.0, 1.0, ink);
                }
                WindowAction::Close => {
                    p.line(Vec2::new(c.x - s, c.y - s), Vec2::new(c.x + s, c.y + s), 1.0, ink);
                    p.line(Vec2::new(c.x + s, c.y - s), Vec2::new(c.x - s, c.y + s), 1.0, ink);
                }
            }
        });
    }
    out
}

fn title(ui: &mut Ui, app: &EditorUi) {
    let t = ui.theme.clone();
    let id = ui.make_id("title");
    let name = ui.frame_text(&app.snap().name);
    let state = ui.frame_text(if app.st.dirty { " - Edited" } else { "" });
    let size = 14.0;
    let rect = Rect::new(0.0, 0.0, ui.screen_size().x, height(app));
    ui.add_leaf_at(id, rect, LeafOptions::default(), move |p, rect| {
        let (w, sw) = (p.measure(size, name).x, p.measure(size, state).x);
        let x = (rect.center().x - (w + sw) / 2.0).round();
        let line = Rect::new(x, rect.y, w + sw, rect.h);
        p.text_left(line, size, REEL.bright, name);
        p.text_left(line.shrink(w, 0.0, 0.0, 0.0), size, t.palette.text_muted, state);
    });
}
