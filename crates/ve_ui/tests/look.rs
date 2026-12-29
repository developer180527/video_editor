//! Renders the editor to PNGs with libgui's CPU renderer, so the layout can be
//! looked at (and diffed) without a window or a GPU. Writes into
//! `target/ui-look/`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use libgui::*;
use libgui_soft::SoftRenderer;
use ve_engine::{edit, make_clip, Command, Engine, EngineClient};
use ve_model::*;
use ve_time::{Rate, Time};
use ve_ui::EditorUi;

const FONT: &[u8] = include_bytes!("../../../third_party/libgui/assets/Inter.ttf");

fn asset(name: &str, secs: i64, video: bool, audio: bool) -> Asset {
    Asset {
        id: AssetId::new(),
        name: name.into(),
        media: MediaRef(format!("file:/media/{name}")),
        info: Some(MediaInfo {
            duration: Time::from_seconds(secs),
            video: video.then(|| VideoStreamInfo::new(1920, 1080, Rate::FPS_24, "h264")),
            audio: audio.then(|| AudioStreamInfo { sample_rate: 48000, channels: 2, codec: "aac".into(), layout: "stereo".into(), decodable: true }).into_iter().collect(),
        }),
        variants: Vec::new(),
        marks: Default::default(),
    }
}

fn wait(client: &EngineClient, f: impl Fn(&EngineClient) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !f(client) {
        assert!(Instant::now() < deadline, "engine did not catch up");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// An engine holding a small hiking edit like the reference screenshot.
fn editor() -> EditorUi {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("look");
    // With the plugins the app links in (the standard effects).
    let mut platform = platform_headless::platform(&dir, Arc::new(platform_headless::NoMedia));
    platform.libraries = Arc::new(platform_headless::LinkedOnly { make: ve_builtins::linked() });
    let mut e = Engine::new(platform);
    e.new_project("Hiking");
    let assets = [
        asset("DockAtitlanTL.mp4", 60, true, true),
        asset("Explosive Colors | Fantastic HDR 4K 120 FPS Dolby Vision - 4K Video [3FdY6vrK4y8].webm", 245, true, false),
        asset("Tikal.mp4", 22, true, true),
        asset("AntiguaArchTL.mp4", 134, true, true),
        asset("Atitlan.mp4", 48, true, true),
        asset("Music_Bed.wav", 211, false, true),
    ];
    for a in &assets {
        e.execute(Command::AddAsset { asset: Arc::new(a.clone()) }).unwrap();
    }
    let seq = e.snapshot().active().unwrap().clone();
    let (v1, v2, a1, a2) = (seq.tracks[0].id, seq.tracks[1].id, seq.tracks[2].id, seq.tracks[3].id);
    let s = Time::from_seconds;
    let mut place = |a: &Asset, at: i64, len: i64, vt: Option<TrackId>, at_track: Option<TrackId>| {
        let link = (vt.is_some() && at_track.is_some()).then(LinkId::new);
        let snap = e.snapshot();
        let mut items = Vec::new();
        if let Some(t) = vt {
            items.push((t, Arc::new(make_clip(e.plugins(), &seq.format, a, TrackKind::Video, s(len), link))));
        }
        if let Some(t) = at_track {
            items.push((t, Arc::new(make_clip(e.plugins(), &seq.format, a, TrackKind::Audio, s(len), link))));
        }
        let cmd = edit::overwrite(&snap, seq.id, s(at), &items).unwrap();
        e.execute(cmd).unwrap();
    };
    place(&assets[2], 0, 6, Some(v1), Some(a1));
    place(&assets[4], 6, 2, Some(v1), Some(a1));
    place(&assets[3], 8, 7, Some(v1), Some(a1));
    place(&assets[0], 3, 5, Some(v2), None);
    place(&assets[5], 0, 14, None, Some(a2));

    // The features on show: a dissolve on the cut at 6 s, a fade out of the
    // music, the last shot at half speed, a title on V2, in/out and markers.
    let snap = e.snapshot();
    let v1_clips = snap.active().unwrap().tracks[0].clips.clone();
    let tr = |id: &str, before: Time, after: Time| Transition {
        id: EffectId::new(),
        plugin: ve_engine::intrinsic::plugin_ref(id),
        before,
        after,
        params: Default::default(),
    };
    let half = Time::from_seconds_f64(0.5);
    e.execute(edit::set_transition(&snap, v1_clips[1].id, ve_engine::Edge::Start, Some(tr(ve_engine::intrinsic::DISSOLVE, half, half))).unwrap()).unwrap();
    let snap = e.snapshot();
    let music = snap.active().unwrap().tracks[3].clips[0].id;
    e.execute(edit::set_transition(&snap, music, ve_engine::Edge::End, Some(tr(ve_engine::intrinsic::CROSSFADE, s(2), Time::ZERO))).unwrap()).unwrap();
    let snap = e.snapshot();
    for id in edit::linked(&snap, v1_clips[2].id) {
        let snap = e.snapshot();
        e.execute(edit::set_speed(&snap, id, Ratio::new(1, 2), false).unwrap()).unwrap();
    }
    let title = ve_engine::make_generator_clip(e.plugins(), &seq.format, &ve_engine::intrinsic::plugin_ref(ve_engine::intrinsic::TITLE), s(4)).unwrap();
    let snap = e.snapshot();
    e.execute(edit::overwrite(&snap, seq.id, s(10), &[(v2, Arc::new(title))]).unwrap()).unwrap();
    let mut marks = Marks { in_point: Some(s(1)), out_point: Some(s(12)), ..Default::default() };
    for (t, name, color) in [(4, "Pan starts", MarkerColor::Green), (9, "Music swell", MarkerColor::Orange)] {
        marks.markers.push_back(Marker {
            id: MarkerId::new(),
            time: s(t),
            duration: Time::ZERO,
            name: name.into(),
            comment: String::new(),
            color,
            kind: MarkerKind::Comment,
        });
    }
    e.execute(Command::SetMarks { owner: ve_engine::MarksOwner::Sequence(seq.id), marks }).unwrap();
    e.seek(Time::from_seconds(2));
    let client = e.spawn(Arc::new(|| {}));
    wait(&client, |c| c.snapshot().active().is_some_and(|s| s.duration() > Time::ZERO));
    let mut ui = EditorUi::new(client, false);
    ui.view.selected_asset = Some(assets[1].id);
    ui
}

fn render(app: &mut EditorUi, w: u32, h: u32, name: &str, setup: impl Fn(&mut EditorUi)) {
    render_framed(app, w, h, name, ve_ui::WindowFrame::default(), setup);
}

fn render_framed(app: &mut EditorUi, w: u32, h: u32, name: &str, frame: ve_ui::WindowFrame, setup: impl Fn(&mut EditorUi)) {
    render_surface(app, w, h, name, SurfaceId::MAIN, frame, setup);
}

fn render_surface(app: &mut EditorUi, w: u32, h: u32, name: &str, surface: SurfaceId, frame: ve_ui::WindowFrame, setup: impl Fn(&mut EditorUi)) {
    let mut ui = Ui::new(ve_ui::theme(), FONT).expect("font");
    ui.reserve(8_000);
    let info = FrameInfo { screen_size: Vec2::new(w as f32, h as f32), scale: 1.0, dt: 1.0 / 60.0 };
    for _ in 0..4 {
        ui.begin_frame(info);
        app.ui_framed(&mut ui, surface, frame);
        let _ = ui.end_frame();
    }
    setup(app);
    for _ in 0..3 {
        ui.begin_frame(info);
        app.ui_framed(&mut ui, surface, frame);
        let _ = ui.end_frame();
    }
    ui.begin_frame(info);
    app.ui_framed(&mut ui, surface, frame);
    let out = ui.end_frame();
    save(&out, w, h, name);
    drop(out);
    // Everything the frame showed, cached subtrees and modals included.
    let nodes = ui.frame_cost().described_nodes();
    let min = if surface == SurfaceId::MAIN { 120 } else { 20 };
    assert!(nodes > min, "the window did not build ({nodes} nodes)");
}

/// Draw a frame into `target/ui-look/<name>`.
fn save(out: &FrameOutput, w: u32, h: u32, name: &str) {
    let img = SoftRenderer::new().render_to_image(out, w, h);
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-look");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    let file = std::fs::File::create(&path).expect("create");
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), img.width, img.height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(&img.data).unwrap();
    println!("{}", path.display());
}

#[test]
fn desktop_editor() {
    let mut app = editor();
    render(&mut app, 2000, 1129, "editor.png", |app| {
        // Select the first clip, as the reference has Effect Controls showing it.
        let snap = app.engine.snapshot();
        let first = snap.active().unwrap().tracks[0].clips[0].id;
        app.view.selection = edit::linked(&snap, first);
    });
}

/// The feature UI: a selected transition in Effect Controls, and the
/// Speed/Duration dialog over it all.
#[test]
fn features() {
    let mut app = editor();
    render(&mut app, 2000, 1129, "features.png", |app| {
        let snap = app.engine.snapshot();
        let cut = snap.active().unwrap().tracks[0].clips[1].id;
        app.view.selected_transition = Some((cut, ve_engine::Edge::Start));
        app.view.selection = vec![snap.active().unwrap().tracks[0].clips[2].id];
        app.view.dialog = Some(ve_ui::Dialog::Speed { clip: app.view.selection[0], percent: 50.0, reverse: false, ripple: true });
        app.view.selection.clear();
    });
}

/// The Effects panel with the standard pack (whole, and searched), and a
/// plugin transition's parameters in Effect Controls.
#[test]
fn effects_panel_and_transition_parameters() {
    let mut app = editor();
    let show = |app: &mut EditorUi, tab: ve_ui::Tab| {
        let at = app.dock().find_tab(|t| *t == tab).expect("panel in the layout");
        app.dock_mut().focus_tab(at);
    };
    assert!(app.engine.plugins().effects().len() > 70, "the standard pack is loaded");
    render(&mut app, 2000, 1129, "panel-effects.png", |app| show(app, ve_ui::Tab::Effects));
    render(&mut app, 2000, 1129, "panel-effects-search.png", |app| {
        show(app, ve_ui::Tab::Effects);
        app.view.effects_search = "iris".into();
    });
    render(&mut app, 2000, 1129, "panel-effects-audio.png", |app| {
        show(app, ve_ui::Tab::Effects);
        app.view.effects_search = "compression".into();
    });
    // A Clock Wipe on the cut, its direction set to counter-clockwise.
    let snap = app.engine.snapshot();
    let cut = snap.active().unwrap().tracks[0].clips[1].id;
    let wipe = app.engine.plugins().effects().iter().find(|e| e.name == "Clock Wipe").unwrap().plugin.clone();
    let mut params = OrdMap::new();
    params.insert("direction".to_string(), Param::Constant(Value::Choice(1)));
    let half = Time::from_seconds_f64(0.5);
    let tr = Transition { id: EffectId::new(), plugin: wipe.clone(), before: half, after: half, params };
    app.engine.execute(edit::set_transition(&snap, cut, ve_engine::Edge::Start, Some(tr)).unwrap());
    wait(&app.engine, |c| c.snapshot().active().unwrap().tracks[0].clips[1].transition_in.as_ref().is_some_and(|t| t.plugin == wipe));
    render(&mut app, 2000, 1129, "transition-parameters.png", |app| {
        app.view.selected_transition = Some((cut, ve_engine::Edge::Start));
        app.view.selection.clear();
    });
}

/// In a narrow window the tabs that do not fit scroll sideways: the wheel
/// over a pane's tab bar brings the hidden ones into view.
#[test]
fn tabs_scroll_when_they_do_not_fit() {
    let mut app = editor();
    render(&mut app, 1200, 800, "tabs-narrow.png", |_| {});
    let mut ui = Ui::new(ve_ui::theme(), FONT).expect("font");
    ui.reserve(8_000);
    let info = FrameInfo { screen_size: Vec2::new(1200.0, 800.0), scale: 1.0, dt: 1.0 / 60.0 };
    let frame = |ui: &mut Ui, app: &mut EditorUi| {
        ui.begin_frame(info);
        app.ui(ui);
        let _ = ui.end_frame();
    };
    for _ in 0..3 {
        frame(&mut ui, &mut app);
    }
    // The wheel, turned down over the upper-left pane's tab bar.
    ui.push(InputEvent::PointerMoved { pos: Vec2::new(300.0, 52.0) });
    frame(&mut ui, &mut app);
    for _ in 0..4 {
        ui.push(InputEvent::Wheel { delta: Vec2::new(0.0, -10.0), unit: WheelUnit::Line });
        frame(&mut ui, &mut app);
    }
    for _ in 0..30 {
        frame(&mut ui, &mut app);
    }
    ui.begin_frame(info);
    app.ui(&mut ui);
    let out = ui.end_frame();
    let img = SoftRenderer::new().render_to_image(&out, 1200, 800);
    drop(out);
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-look");
    let file = std::fs::File::create(dir.join("tabs-scrolled.png")).unwrap();
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), img.width, img.height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(&img.data).unwrap();
}

/// The light theme, chosen in Settings (and Settings itself in it).
#[test]
fn light_theme() {
    let mut app = editor();
    let mut s = app.settings().clone();
    s.theme = ve_ui::ThemeMode::Light;
    app.load_settings(s);
    render(&mut app, 2000, 1129, "editor-light.png", |app| {
        let snap = app.engine.snapshot();
        app.view.selection = edit::linked(&snap, snap.active().unwrap().tracks[0].clips[0].id);
    });
    assert_eq!(app.appearance(), ve_ui::Appearance::Light);
    render(&mut app, 2000, 1129, "settings-light.png", |app| {
        let at = app.dock().find_tab(|t| *t == ve_ui::Tab::Settings).or_else(|| app.dock().find_tab(|t| *t == ve_ui::Tab::Info)).unwrap();
        app.dock_mut().focus_tab(at);
    });
    // System, with the OS in dark mode: dark.
    let mut s = app.settings().clone();
    s.theme = ve_ui::ThemeMode::System;
    app.load_settings(s);
    app.set_system_dark(Some(true));
    assert_eq!(app.appearance(), ve_ui::Appearance::Dark);
    app.set_system_dark(Some(false));
    assert_eq!(app.appearance(), ve_ui::Appearance::Light);
}

/// A long file name in the bin loses its middle; Effect Controls rows keep
/// one lane even where a row's controls are wide (a narrow, iPad-like window).
#[test]
fn long_names_and_narrow_effect_controls() {
    let mut app = editor();
    render(&mut app, 1180, 1000, "narrow-ipad.png", |app| {
        app.view.search = "explosive".into();
        let snap = app.engine.snapshot();
        app.view.selection = edit::linked(&snap, snap.active().unwrap().tracks[0].clips[0].id);
    });
}

/// Tracks are added and deleted (one undo step each); a right-click on a
/// clip opens its menu, and Disable disables it.
#[test]
fn tracks_and_timeline_context_menus() {
    let mut app = editor();
    let mut ui = Ui::new(ve_ui::theme(), FONT).expect("font");
    for _ in 0..4 {
        frame(&mut ui, &mut app);
    }
    // Right-click DockAtitlan (V2, 3 s - 8 s; V2 lane at y ≈ 815, 78 px a second from x ≈ 831).
    for _ in 0..3 {
        frame(&mut ui, &mut app);
    }
    let at = |s: f32| 831.0 + s * 78.0;
    let clip = clip_on(&app, 1, 0);
    assert!(clip.enabled);
    ui.push(InputEvent::PointerMoved { pos: Vec2::new(at(5.0), 815.0) });
    frame(&mut ui, &mut app);
    ui.push(InputEvent::PointerButton { button: PointerButton::Secondary, pressed: true });
    frame(&mut ui, &mut app);
    ui.push(InputEvent::PointerButton { button: PointerButton::Secondary, pressed: false });
    frame(&mut ui, &mut app);
    assert!(matches!(app.view.timeline_menu, Some((ve_ui::Hit::Clip { .. }, _))), "the clip's menu is open");
    shot(&mut ui, &mut app, "clip-menu.png");
    // The first item, "Disable": the menu opens upwards, there being no room
    // for it below (clip-menu.png).
    ui.push(InputEvent::PointerMoved { pos: Vec2::new(at(5.0) + 30.0, 501.0) });
    frame(&mut ui, &mut app);
    ui.push(InputEvent::PointerButton { button: PointerButton::Primary, pressed: true });
    frame(&mut ui, &mut app);
    ui.push(InputEvent::PointerButton { button: PointerButton::Primary, pressed: false });
    frame(&mut ui, &mut app);
    wait(&app.engine, |_| !clip_on(&app, 1, 0).enabled);

    let kinds = |app: &EditorUi| -> Vec<(TrackKind, String)> {
        app.engine.snapshot().active().unwrap().tracks.iter().map(|t| (t.kind, t.name.clone())).collect()
    };
    let before = kinds(&app);
    app.perform(&ve_ui::Action::AddVideoTrack);
    wait(&app.engine, |_| kinds(&app).len() == before.len() + 1);
    app.perform(&ve_ui::Action::AddAudioTrack);
    wait(&app.engine, |_| kinds(&app).len() == before.len() + 2);
    let after = kinds(&app);
    let names: Vec<&str> = after.iter().map(|(_, n)| n.as_str()).collect();
    assert_eq!(names, ["V1", "V2", "V3", "A1", "A2", "A3"], "V3 above the video tracks, A3 below the audio");
    let v3 = app.engine.snapshot().active().unwrap().tracks[2].id;
    app.perform(&ve_ui::Action::DeleteTrack(v3));
    wait(&app.engine, |_| kinds(&app).len() == before.len() + 1);
    app.engine.undo();
    wait(&app.engine, |_| kinds(&app).len() == before.len() + 2);

}

/// The rubber band on a timeline clip: drag the Opacity line down, add a
/// key with the Pen tool, drag the key, delete it from its menu.
#[test]
fn rubber_band_keyframes_on_clips() {
    let mut app = editor();
    let mut ui = Ui::new(ve_ui::theme(), FONT).expect("font");
    for _ in 0..6 {
        frame(&mut ui, &mut app);
    }
    let at = |s: f32| 831.0 + s * 78.0;
    let op = |c: &EngineClient| -> Param {
        let clip = c.snapshot().active().unwrap().tracks[1].clips[0].clone();
        let e = clip.effects.iter().find(|e| e.plugin.id == "ve.opacity").unwrap();
        e.params.get("opacity").unwrap().clone()
    };
    let opacity = |app: &EditorUi| op(&app.engine);
    let click = |ui: &mut Ui, app: &mut EditorUi, pos: Vec2, to: Option<Vec2>| {
        ui.push(InputEvent::PointerMoved { pos });
        frame(ui, app);
        ui.push(InputEvent::PointerButton { button: PointerButton::Primary, pressed: true });
        frame(ui, app);
        let grabbed = format!("{:?}", app.view.drag);
        if let Some(to) = to {
            for k in 1..=6 {
                ui.push(InputEvent::PointerMoved { pos: pos + (to - pos) * (k as f32 / 6.0) });
                frame(ui, app);
            }
        }
        ui.push(InputEvent::PointerButton { button: PointerButton::Primary, pressed: false });
        frame(ui, app);
        grabbed
    };
    // Find the line on DockAtitlan (V2, 3 s - 8 s): at 100 % it runs along
    // the top of the clip's body.
    let x = at(5.0);
    let y = (760..880).map(|y| y as f32).find(|y| click(&mut ui, &mut app, Vec2::new(x, *y), None).starts_with("Some(Band {")).expect("the band's line is under the pointer somewhere");
    assert_eq!(opacity(&app), Param::Constant(Value::Float(100.0)), "a click is not a drag");
    // Down by a few pixels: a lower constant level, one undo step.
    click(&mut ui, &mut app, Vec2::new(x, y), Some(Vec2::new(x, y + 8.0)));
    wait(&app.engine, |a| matches!(op(a), Param::Constant(Value::Float(v)) if v < 100.0));
    // Pen: a click on the line adds a key there.
    app.view.tool = ve_ui::Tool::Pen;
    let line_y = y + 8.0;
    click(&mut ui, &mut app, Vec2::new(at(4.0), line_y), None);
    wait(&app.engine, |a| matches!(op(a), Param::Animated(_)));
    let Param::Animated(keys) = opacity(&app) else { panic!() };
    assert_eq!(keys.len(), 1);
    // The drag's steps reach the engine one by one, so the level read while
    // it lands may be a step behind (a slow machine). The engine takes
    // requests in order: once the key is there the drag has landed, and
    // undoing the key gives back exactly the level it was added on.
    app.engine.undo();
    wait(&app.engine, |a| matches!(op(a), Param::Constant(_)));
    let Param::Constant(lowered) = opacity(&app) else { panic!() };
    assert!(matches!(lowered, Value::Float(v) if v < 100.0), "the drag lowered the level: {lowered:?}");
    assert_eq!(keys[0].value, lowered, "the key holds the level that was there");
    app.engine.redo();
    wait(&app.engine, |a| matches!(op(a), Param::Animated(k) if k.len() == 1));
    // A second key, then drag it up to the top: the line now ramps.
    click(&mut ui, &mut app, Vec2::new(at(7.0), line_y), Some(Vec2::new(at(7.0), line_y - 60.0)));
    wait(&app.engine, |a| matches!(op(a), Param::Animated(k) if k.len() == 2 && k[1].value == Value::Float(100.0)));
    // Right-click the first key: its menu; Delete Keyframe is the last item.
    app.view.tool = ve_ui::Tool::Select;
    ui.push(InputEvent::PointerMoved { pos: Vec2::new(at(4.0), line_y) });
    frame(&mut ui, &mut app);
    ui.push(InputEvent::PointerButton { button: PointerButton::Secondary, pressed: true });
    frame(&mut ui, &mut app);
    ui.push(InputEvent::PointerButton { button: PointerButton::Secondary, pressed: false });
    frame(&mut ui, &mut app);
    assert!(matches!(app.view.timeline_menu, Some((ve_ui::Hit::BandKey { index: 0, .. }, _))), "the key's menu: {:?}", app.view.timeline_menu);
    render(&mut app, 2000, 1129, "rubber-band.png", |_| {});
    app.engine.undo();
    wait(&app.engine, |a| matches!(op(a), Param::Animated(k) if k.len() == 1));
}

/// Record Voice-over (Sequence menu): the targeted audio track's record
/// light, REC on the Program monitor; the same command ends the take.
#[test]
fn voice_over_recording_shows_and_stops() {
    let mut app = editor();
    let menu_checked = |app: &EditorUi| {
        let seq = app.menus().into_iter().find(|m| m.title == "Sequence").unwrap();
        seq.entries.iter().any(|e| matches!(e, ve_ui::Entry::Item(i) if i.label == "Record Voice-over" && i.checked == Some(true)))
    };
    assert!(!menu_checked(&app));
    app.perform(&ve_ui::Action::RecordVoiceOver);
    assert!(app.engine.is_recording(), "the stand-in microphone opened");
    let a1 = app.engine.snapshot().active().unwrap().tracks.iter().find(|t| t.kind == TrackKind::Audio).unwrap().id;
    assert_eq!(app.engine.recording_track(), Some(a1), "the targeted audio track");
    assert!(menu_checked(&app));
    std::thread::sleep(Duration::from_millis(1100));
    render(&mut app, 2000, 1129, "voice-over.png", |_| {});
    app.perform(&ve_ui::Action::RecordVoiceOver);
    assert!(!app.engine.is_recording());
    assert!(!app.engine.is_playing(), "the take's playback stopped with it");
}

/// The Jobs panel: queued exports and proxies (no GPU here, so they wait),
/// one paused, one cancelled; the tab's title counts what is left to do.
#[test]
fn jobs_panel_lists_the_queue() {
    let mut app = editor();
    let out = |n: &str| MediaRef(format!("file:/tmp/{n}"));
    let a = app.engine.queue_export(ve_engine::ExportPreset::H264Mp4, out("Hiking.mp4"));
    let b = app.engine.queue_export(ve_engine::ExportPreset::ProResMov, out("Hiking master.mov"));
    let c = app.engine.queue_export(ve_engine::ExportPreset::HevcMp4, out("Hiking HEVC.mp4"));
    app.engine.jobs().pause(b, true);
    app.engine.jobs().cancel(c);
    let states: Vec<_> = app.engine.jobs().list().into_iter().map(|j| (j.title, j.state)).collect();
    assert_eq!(states[0], ("Hiking.mp4".to_string(), ve_engine::JobState::Queued), "{states:?}");
    assert_eq!(states[1].1, ve_engine::JobState::Paused);
    assert_eq!(states[2].1, ve_engine::JobState::Cancelled);
    let _ = a;
    render(&mut app, 2000, 1129, "panel-jobs.png", |app| {
        let at = app.dock().find_tab(|t| *t == ve_ui::Tab::Jobs).expect("Jobs is in the layout");
        app.dock_mut().focus_tab(at);
    });
}

/// The title bar as the editor draws it: the window buttons it draws
/// itself (Windows, Linux), and room left for the OS's (macOS).
/// Unsaved work left by earlier sessions is asked about at the start;
/// restoring it opens it, unsaved.
#[test]
fn recovery_is_offered_at_the_start() {
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("look_recover");
    let _ = std::fs::remove_dir_all(&dir);
    let engine = |name: &str| {
        let mut e = Engine::new(platform_headless::platform(&dir, Arc::new(platform_headless::NoMedia)));
        e.new_project(name);
        e.enable_recovery();
        e
    };
    for (name, saved) in [("Holiday in Kerala", true), ("Untitled", false)] {
        let mut e = engine(name);
        if saved {
            e.save_as(MediaRef(format!("file:{}", dir.join("k.veproj").display()))).unwrap();
        }
        let seq = e.snapshot().active().unwrap().id;
        e.execute(Command::SetMarks { owner: ve_engine::MarksOwner::Sequence(seq), marks: Marks { in_point: Some(Time::from_seconds(1)), ..Default::default() } }).unwrap();
        assert!(e.autosave().unwrap());
    }
    let mut app = EditorUi::new(engine("New").spawn(Arc::new(|| {})), false);
    assert_eq!(app.view.dialog, Some(ve_ui::Dialog::Recover { delete: None }));
    render(&mut app, 1280, 800, "recover", |_| {});
    app.view.dialog = Some(ve_ui::Dialog::Recover { delete: Some(1) });
    render(&mut app, 1280, 800, "recover_delete", |_| {});
    let i = app.engine.recoverable().iter().position(|r| r.0 == "Holiday in Kerala").unwrap();
    app.engine.recover(i);
    wait(&app.engine, |c| c.snapshot().name == "Holiday in Kerala");
    assert!(app.engine.published().dirty && app.engine.published().file.is_some());
}

#[test]
fn title_bars() {
    let mut app = editor();
    let drawn = ve_ui::WindowFrame { controls: ve_ui::WindowControls::Drawn { maximized: false }, system_menu: false };
    render_framed(&mut app, 2000, 1129, "titlebar-drawn.png", drawn, |_| {});
    let mac = ve_ui::WindowFrame { controls: ve_ui::WindowControls::Leading { inset: 78.0 }, system_menu: true };
    render_framed(&mut app, 2000, 1129, "titlebar-mac.png", mac, |_| {});
    // Every panel is listed in View, and toggling one closes and reopens it.
    let view = |app: &EditorUi| app.menus().into_iter().find(|m| m.title == "View").unwrap();
    let checked = |app: &EditorUi, name: &str| {
        view(app).entries.iter().any(|e| matches!(e, ve_ui::Entry::Item(i) if i.label == name && i.checked == Some(true)))
    };
    assert!(checked(&app, "Program"));
    app.perform(&ve_ui::Action::TogglePanel(ve_ui::Tab::Program));
    assert!(!checked(&app, "Program"), "closed");
    app.perform(&ve_ui::Action::TogglePanel(ve_ui::Tab::Program));
    assert!(checked(&app, "Program"), "back");
    app.perform(&ve_ui::Action::ResetWorkspace);
    assert!(checked(&app, "Timeline"));
}

/// Torn-off windows with the editor's own title bar (Windows, Linux): the
/// tab bar is the title bar, taller than a docked one, with the window
/// buttons at its right end.
#[test]
fn torn_off_windows() {
    let mut app = editor();
    let drawn = ve_ui::WindowFrame { controls: ve_ui::WindowControls::Drawn { maximized: false }, system_menu: false };
    let floating = |app: &EditorUi, tab: ve_ui::Tab| {
        app.dock()
            .surfaces()
            .iter()
            .find(|s| s.floating && s.first_tab() == Some(&tab))
            .map(|s| s.id)
            .expect("a window for the panel")
    };
    // As if torn off: out of the main window, into one of its own.
    app.perform(&ve_ui::Action::TogglePanel(ve_ui::Tab::Program));
    app.open_floating(ve_ui::Tab::Program, Vec2::new(960.0, 600.0));
    let program = floating(&app, ve_ui::Tab::Program);
    render_surface(&mut app, 960, 600, "torn-off-program.png", program, drawn, |_| {});
    app.open_floating(ve_ui::Tab::Settings, Vec2::new(560.0, 520.0));
    let settings = floating(&app, ve_ui::Tab::Settings);
    render_surface(&mut app, 560, 520, "settings-window.png", settings, drawn, |_| {});
    assert_eq!(app.title_strip(settings), ve_ui::FLOATING_TAB_HEIGHT, "a torn-off title bar is the tall one");
    // The layout survives a round trip, torn-off windows included.
    let saved = app.layout_toml().expect("layout");
    app.perform(&ve_ui::Action::ResetWorkspace);
    assert!(app.dock().surfaces().len() == 1);
    assert!(app.restore_layout(&saved));
    assert_eq!(app.dock().surfaces().len(), 3);
}

/// The Color, Scopes and Audio Track Mixer panels, each brought to the
/// front of its pane.
#[test]
fn color_scopes_and_mixer_panels() {
    let mut app = editor();
    let show = |app: &mut EditorUi, tab: ve_ui::Tab| {
        let at = app.dock().find_tab(|t| *t == tab).expect("panel in the layout");
        app.dock_mut().focus_tab(at);
    };
    render(&mut app, 2000, 1129, "panel-color.png", |app| {
        show(app, ve_ui::Tab::Color);
        let snap = app.engine.snapshot();
        app.view.selection = vec![snap.active().unwrap().tracks[0].clips[0].id];
    });
    render(&mut app, 2000, 1129, "panel-scopes.png", |app| {
        show(app, ve_ui::Tab::Scopes);
        app.view.scope = ve_render::scopes::ScopeKind::Vectorscope;
    });
    render(&mut app, 2000, 1129, "panel-mixer.png", |app| show(app, ve_ui::Tab::TrackMixer));
    // The Source monitor with a clip marked.
    let snap = app.engine.snapshot();
    let tikal = snap.assets.values().find(|a| a.name == "Tikal.mp4").unwrap().id;
    let marks = Marks { in_point: Some(Time::from_seconds(4)), out_point: Some(Time::from_seconds(12)), ..Default::default() };
    app.engine.execute(Command::SetMarks { owner: ve_engine::MarksOwner::Asset(tikal), marks });
    app.engine.set_source(tikal);
    wait(&app.engine, |c| c.source().is_some());
    render(&mut app, 2000, 1129, "panel-source.png", |app| show(app, ve_ui::Tab::Source));
}

fn frame(ui: &mut Ui, app: &mut EditorUi) {
    let info = FrameInfo { screen_size: Vec2::new(2000.0, 1129.0), scale: 1.0, dt: 1.0 / 60.0 };
    ui.begin_frame(info);
    app.ui(ui);
    let _ = ui.end_frame();
}

/// A frame of a UI in use (its popups, drags and all), as a picture.
fn shot(ui: &mut Ui, app: &mut EditorUi, name: &str) {
    ui.begin_frame(FrameInfo { screen_size: Vec2::new(2000.0, 1129.0), scale: 1.0, dt: 1.0 / 60.0 });
    app.ui(ui);
    let out = ui.end_frame();
    save(&out, 2000, 1129, name);
}

fn clip_on(app: &EditorUi, track: usize, i: usize) -> Arc<Clip> {
    app.engine.snapshot().active().unwrap().tracks[track].clips[i].clone()
}

/// Drive the real UI with pointer events: drag a clip on V2, then razor one
/// on V1, then undo — through libgui input, the tool preview, the engine
/// thread and back.
#[test]
fn drag_and_razor_through_the_ui() {
    let mut app = editor();
    let mut ui = Ui::new(ve_ui::theme(), FONT).expect("font");
    for _ in 0..4 {
        frame(&mut ui, &mut app);
    }
    let before = clip_on(&app, 1, 0); // DockAtitlan on V2, 3 s – 8 s
    assert_eq!(before.timeline_start, Time::from_seconds(3));

    // Same layout as editor.png: V2 lane at y ≈ 815, 78 px per second from x ≈ 831.
    let at = |s: f32| 831.0 + s * 78.0;
    let mv = |ui: &mut Ui, x: f32, y: f32| ui.push(InputEvent::PointerMoved { pos: Vec2::new(x, y) });
    let button = |ui: &mut Ui, down: bool| ui.push(InputEvent::PointerButton { button: PointerButton::Primary, pressed: down });

    mv(&mut ui, at(5.0), 815.0);
    frame(&mut ui, &mut app);
    button(&mut ui, true);
    frame(&mut ui, &mut app);
    for k in 1..=10 {
        mv(&mut ui, at(5.0) - 10.0 * k as f32, 815.0); // 100 px left ≈ 1.28 s
        frame(&mut ui, &mut app);
    }
    button(&mut ui, false);
    frame(&mut ui, &mut app);
    wait(&app.engine, |c| c.published().undo_label.as_deref() == Some("Move"));
    let moved = clip_on(&app, 1, 0);
    let secs = moved.timeline_start.as_seconds_f64();
    assert!((1.6..1.9).contains(&secs), "moved to {secs}");
    assert_eq!(moved.timeline_start, moved.timeline_start.round_to_frame(Rate::FPS_24), "lands on a frame");

    // Razor (C) on V1 at 3 s: Tikal splits, and its linked audio with it.
    ui.push(InputEvent::Key { key: Key::C, pressed: true, repeat: false });
    frame(&mut ui, &mut app);
    ui.push(InputEvent::Key { key: Key::C, pressed: false, repeat: false });
    mv(&mut ui, at(3.0), 870.0);
    frame(&mut ui, &mut app);
    button(&mut ui, true);
    frame(&mut ui, &mut app);
    button(&mut ui, false);
    frame(&mut ui, &mut app);
    wait(&app.engine, |c| c.published().undo_label.as_deref() == Some("Razor"));
    let seq = app.engine.snapshot().active().unwrap().clone();
    assert_eq!(seq.tracks[0].clips.len(), 4, "V1: Tikal split in two");
    assert_eq!(seq.tracks[2].clips.len(), 4, "A1: its audio split with it");

    // Undo puts it back.
    app.engine.undo();
    wait(&app.engine, |c| c.published().undo_label.as_deref() == Some("Move"));
    assert_eq!(app.engine.snapshot().active().unwrap().tracks[0].clips.len(), 3);
}

fn press(ui: &mut Ui, app: &mut EditorUi, key: Key, mods: Modifiers) {
    ui.push(InputEvent::ModifiersChanged(mods));
    ui.push(InputEvent::Key { key, pressed: true, repeat: false });
    frame(ui, app);
    ui.push(InputEvent::Key { key, pressed: false, repeat: false });
    ui.push(InputEvent::ModifiersChanged(Modifiers::NONE));
    frame(ui, app);
}

/// The marking and transition shortcuts, through the real UI: I and O set
/// in and out, M drops a marker, Cmd+D puts a dissolve on the nearest cut,
/// and Delete takes the selected transition off again.
#[test]
fn marks_and_transitions_from_the_keyboard() {
    let mut app = editor();
    let mut ui = Ui::new(ve_ui::theme(), FONT).expect("font");
    for _ in 0..4 {
        frame(&mut ui, &mut app);
    }
    let marks = |app: &EditorUi| app.engine.snapshot().active().unwrap().marks.clone();
    let markers_before = marks(&app).markers.len();

    app.engine.seek(Time::from_seconds(3));
    frame(&mut ui, &mut app);
    press(&mut ui, &mut app, Key::I, Modifiers::NONE);
    wait(&app.engine, |_| marks(&app).in_point == Some(Time::from_seconds(3)));
    press(&mut ui, &mut app, Key::M, Modifiers::NONE);
    wait(&app.engine, |_| marks(&app).markers.len() == markers_before + 1);

    // Out at 5 s is the end of the frame under the playhead.
    app.engine.seek(Time::from_seconds(5));
    frame(&mut ui, &mut app);
    press(&mut ui, &mut app, Key::O, Modifiers::NONE);
    let out = Time::from_seconds(5) + Rate::FPS_24.frame_to_time(1);
    wait(&app.engine, |_| marks(&app).out_point == Some(out));

    // Cmd+D at 5 s: the nearest edit point on V1 is the cut at 6 s, which
    // already has a dissolve from the fixture — so first take that off.
    let cut = clip_on(&app, 0, 1);
    assert!(cut.transition_in.is_some());
    app.view.selected_transition = Some((cut.id, ve_engine::Edge::Start));
    press(&mut ui, &mut app, Key::Delete, Modifiers::NONE);
    wait(&app.engine, |_| clip_on(&app, 0, 1).transition_in.is_none());
    press(&mut ui, &mut app, Key::D, Modifiers { logo: true, ..Modifiers::NONE });
    wait(&app.engine, |_| clip_on(&app, 0, 1).transition_in.is_some());
    let t = clip_on(&app, 0, 1).transition_in.clone().unwrap();
    assert_eq!(t.plugin.id, ve_engine::intrinsic::DISSOLVE);
    assert_eq!(t.before + t.after, Time::from_seconds(1), "one second, centred");
    assert_eq!(t.before, t.after);
}

/// Three-point editing through the UI: open a clip in the Source monitor,
/// mark it with I and O, shuttle with L, then cut it in with comma.
#[test]
fn source_monitor_three_point_insert() {
    let mut app = editor();
    let mut ui = Ui::new(ve_ui::theme(), FONT).expect("font");
    for _ in 0..4 {
        frame(&mut ui, &mut app);
    }
    let snap = app.engine.snapshot();
    let atitlan = snap.assets.values().find(|a| a.name == "Atitlan.mp4").unwrap().id;
    app.engine.set_source(atitlan);
    wait(&app.engine, |c| c.viewer() == ve_engine::Viewer::Source);
    frame(&mut ui, &mut app);
    let s = Time::from_seconds;

    // Marks go on the clip, not the sequence.
    app.engine.seek(s(2));
    frame(&mut ui, &mut app);
    press(&mut ui, &mut app, Key::I, Modifiers::NONE);
    app.engine.seek(s(5));
    frame(&mut ui, &mut app);
    press(&mut ui, &mut app, Key::O, Modifiers::NONE);
    let out = s(5) + Rate::FPS_24.frame_to_time(1);
    wait(&app.engine, |c| c.snapshot().assets.get(&atitlan).unwrap().marks.out_point.is_some());
    let marks = app.engine.snapshot().assets.get(&atitlan).unwrap().marks.clone();
    assert_eq!(marks.in_point, Some(s(2)));
    assert_eq!(marks.out_point, Some(out), "the end of the frame at 5 s");
    let seq_marks = app.engine.snapshot().active().unwrap().marks.clone();
    assert_ne!(seq_marks.in_point, Some(s(2)), "the sequence's marks are untouched");

    // L plays the source, L again doubles, K stops: the program stays put.
    let program = app.engine.playhead_of(ve_engine::Viewer::Program);
    press(&mut ui, &mut app, Key::L, Modifiers::NONE);
    assert!(matches!(app.engine.published().transport.state(), ve_engine::State::Playing { rate } if rate == 1.0));
    press(&mut ui, &mut app, Key::L, Modifiers::NONE);
    assert!(matches!(app.engine.published().transport.state(), ve_engine::State::Playing { rate } if rate == 2.0));
    press(&mut ui, &mut app, Key::K, Modifiers::NONE);
    assert!(!app.engine.is_playing());
    assert_eq!(app.engine.playhead_of(ve_engine::Viewer::Program), program);

    // Clear the sequence's in/out and park the program at 22 s (the end).
    app.engine.execute(Command::SetMarks { owner: ve_engine::MarksOwner::Sequence(app.engine.snapshot().active().unwrap().id), marks: Default::default() });
    // The fixture's sequence In (1 s) would place the edit: wait for the clear.
    wait(&app.engine, |c| c.snapshot().active().unwrap().marks.in_point.is_none());
    app.engine.set_viewer(ve_engine::Viewer::Program);
    app.engine.seek(s(22));
    frame(&mut ui, &mut app);
    // Comma inserts the marked part at the program playhead.
    press(&mut ui, &mut app, Key::Comma, Modifiers::NONE);
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.engine.snapshot().active().unwrap().tracks[0].clips.len() != 4 {
        if Instant::now() > deadline {
            panic!(
                "no insert: V1 {:?}, undo {:?}, source {:?}, program at {:?}, events {:?}",
                spans(&app, 0),
                app.engine.published().undo_label,
                app.engine.source().map(|s| s.asset),
                app.engine.playhead_of(ve_engine::Viewer::Program),
                app.engine.drain_events()
            );
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let seq = app.engine.snapshot().active().unwrap().clone();
    let clip = seq.tracks[0].clips.iter().find(|c| c.timeline_start == s(22)).expect("cut in at the playhead");
    assert_eq!(clip.source_range, ve_time::TimeRange::new(s(2), out - s(2)), "just the marked part");
    let audio = seq.tracks[2].clips.iter().find(|c| c.timeline_start == s(22)).expect("with its sound");
    assert_eq!(audio.source_range, clip.source_range);
    // The program playhead parks after the new clip.
    frame(&mut ui, &mut app);
    assert_eq!(app.engine.playhead_of(ve_engine::Viewer::Program), s(22) + (out - s(2)));
}

fn set_sequence_marks(app: &EditorUi, i: i64, o: i64) {
    let seq = app.engine.snapshot().active().unwrap().id;
    let marks = Marks {
        in_point: Some(Time::from_seconds(i)),
        out_point: Some(Time::from_seconds(o)),
        ..Default::default()
    };
    app.engine.execute(Command::SetMarks {
        owner: ve_engine::MarksOwner::Sequence(seq),
        marks,
    });
}

/// (start, length) in whole seconds of each clip on track `i`.
fn spans(app: &EditorUi, i: usize) -> Vec<(f64, f64)> {
    let r = |t: Time| (t.as_seconds_f64() * 100.0).round() / 100.0;
    app.engine.snapshot().active().unwrap().tracks[i]
        .clips
        .iter()
        .map(|c| (r(c.timeline_start), r(c.source_range.duration)))
        .collect()
}

/// Lift (;) leaves a gap on the targeted tracks; Extract (') closes it on
/// every track and parks the playhead at the join.
#[test]
fn lift_and_extract_from_the_keyboard() {
    let mut app = editor();
    let mut ui = Ui::new(ve_ui::theme(), FONT).expect("font");
    for _ in 0..4 {
        frame(&mut ui, &mut app);
    }
    // V1: Tikal 0–6, Atitlan 6–8, Antigua 8–22 (half speed). V1 and A1 targeted.
    let v2_before = spans(&app, 1);
    set_sequence_marks(&app, 1, 3);
    // The fixture has marks already (1–12 s): wait for these.
    wait(&app.engine, |c| {
        c.snapshot().active().unwrap().marks.out_point == Some(Time::from_seconds(3))
    });
    frame(&mut ui, &mut app);
    press(&mut ui, &mut app, Key::Semicolon, Modifiers::NONE);
    wait(&app.engine, |c| {
        c.published().undo_label.as_deref() == Some("Lift")
    });
    assert_eq!(
        spans(&app, 0)[..2],
        [(0.0, 1.0), (3.0, 3.0)],
        "a gap 1–3 on V1"
    );
    assert_eq!(spans(&app, 1), v2_before, "untargeted V2 untouched");

    app.engine.undo();
    wait(&app.engine, |c| {
        c.published().undo_label.as_deref() != Some("Lift")
    });
    frame(&mut ui, &mut app);
    press(&mut ui, &mut app, Key::Quote, Modifiers::NONE);
    wait(&app.engine, |c| {
        c.published().undo_label.as_deref() == Some("Extract")
    });
    assert_eq!(
        spans(&app, 0)[..2],
        [(0.0, 1.0), (1.0, 3.0)],
        "closed up on V1"
    );
    assert_eq!(
        spans(&app, 1)[0].0,
        1.0,
        "V2's clip (was at 3) moved up 2 s too: in sync"
    );
    let seq = app.engine.snapshot().active().unwrap().clone();
    assert_eq!(
        (seq.marks.in_point, seq.marks.out_point),
        (None, None),
        "the range is gone, so are its marks"
    );
    frame(&mut ui, &mut app);
    assert_eq!(
        app.engine.playhead_of(ve_engine::Viewer::Program),
        Time::from_seconds(1)
    );
}

/// Match Frame (F) opens the clip under the playhead in the Source monitor
/// at the same frame, marked to the part used; Shift+R goes back.
#[test]
fn match_frame_and_back() {
    let mut app = editor();
    let mut ui = Ui::new(ve_ui::theme(), FONT).expect("font");
    for _ in 0..4 {
        frame(&mut ui, &mut app);
    }
    let s = Time::from_seconds;
    let tikal = app
        .engine
        .snapshot()
        .assets
        .values()
        .find(|a| a.name == "Tikal.mp4")
        .unwrap()
        .id;
    app.engine.seek(s(4)); // Tikal on V1, 0–6
    frame(&mut ui, &mut app);
    press(&mut ui, &mut app, Key::F, Modifiers::NONE);
    wait(&app.engine, |c| {
        c.source().is_some_and(|x| x.asset == tikal)
    });
    for _ in 0..3 {
        frame(&mut ui, &mut app);
    }
    assert_eq!(
        app.engine.playhead_of(ve_engine::Viewer::Source),
        s(4),
        "the matching frame"
    );
    let marks = app
        .engine
        .snapshot()
        .assets
        .get(&tikal)
        .unwrap()
        .marks
        .clone();
    assert_eq!(
        (marks.in_point, marks.out_point),
        (Some(s(0)), Some(s(6))),
        "marked to the clip's part"
    );

    // In the Source monitor, go to 5 s; Shift+R finds it in the sequence.
    app.engine.seek(s(5));
    app.engine.set_viewer(ve_engine::Viewer::Program);
    app.engine.seek(s(15));
    frame(&mut ui, &mut app);
    press(
        &mut ui,
        &mut app,
        Key::R,
        Modifiers {
            shift: true,
            ..Modifiers::NONE
        },
    );
    frame(&mut ui, &mut app);
    assert_eq!(app.engine.playhead_of(ve_engine::Viewer::Program), s(5));
}

/// The keyframe graph through the pointer: drag a key up, undo it in one
/// step, double-click to add a key, Delete to remove it; and how it looks.
#[test]
fn keyframe_graph_editing() {
    let mut app = editor();
    let mut ui = Ui::new(ve_ui::theme(), FONT).expect("font");
    let snap = app.engine.snapshot();
    let clip = snap.active().unwrap().tracks[0].clips[0].clone(); // Tikal, 0–6 s
    let opacity = clip.effects.iter().find(|e| e.plugin.id == ve_engine::intrinsic::OPACITY).unwrap().id;
    let key = |t: i64, v: f64, interp| Keyframe { time: Time::from_seconds(t), value: Value::Float(v), interp };
    let keys = vec![key(0, 100.0, Interp::EASE_IN_OUT), key(4, 0.0, Interp::Linear)];
    app.engine.execute(Command::SetEffectParam { clip: clip.id, effect: opacity, param: "opacity".into(), value: Some(Param::Animated(keys)) });
    let opacity_keys = |app: &EditorUi| match app.engine.snapshot().find_clip(clip.id).unwrap().2.effects.iter().find(|e| e.id == opacity).unwrap().params["opacity"].clone() {
        Param::Animated(k) => k,
        _ => Vec::new(), // not yet
    };
    wait(&app.engine, |_| opacity_keys(&app).len() == 2);
    app.view.selection = edit::linked(&app.engine.snapshot(), clip.id);
    app.view.graphs.insert((opacity, "opacity".into()));
    for _ in 0..4 {
        frame(&mut ui, &mut app);
    }
    let r = app.graph_rect().expect("the graph is drawn");

    // The second key: 4 s on a lane spanning 0–9.6 s; 0 % on a 0–100 range
    // padded 8 % each way, in the value band above the velocity strip.
    let band = (r.y + 10.0, r.bottom() - 42.0 - 10.0);
    let y_of = |v: f32| band.1 - (v + 8.0) / 116.0 * (band.1 - band.0);
    let x = r.x + r.w * 4.0 / 9.6;
    let mv = |ui: &mut Ui, x: f32, y: f32| ui.push(InputEvent::PointerMoved { pos: Vec2::new(x, y) });
    let button = |ui: &mut Ui, down: bool| ui.push(InputEvent::PointerButton { button: PointerButton::Primary, pressed: down });
    mv(&mut ui, x, y_of(0.0));
    frame(&mut ui, &mut app);
    button(&mut ui, true);
    frame(&mut ui, &mut app);
    for k in 1..=10 {
        mv(&mut ui, x, y_of(5.0 * k as f32));
        frame(&mut ui, &mut app);
    }
    button(&mut ui, false);
    frame(&mut ui, &mut app);
    // The drag sends a change each frame (5, 10, … 50): wait for the last.
    wait(&app.engine, |_| matches!(opacity_keys(&app)[1].value, Value::Float(v) if (v - 50.0).abs() < 3.0));
    let k = opacity_keys(&app);
    assert!(matches!(k[1].value, Value::Float(v) if (v - 50.0).abs() < 3.0), "dragged to ~50: {:?}", k[1].value);
    assert_eq!(k[1].time, Time::from_seconds(4), "straight up: same time");
    render_surface(&mut app, 2000, 1129, "graph-editor.png", SurfaceId::MAIN, ve_ui::WindowFrame::default(), |_| {});

    // The whole drag is one undo step.
    app.engine.undo();
    wait(&app.engine, |_| matches!(opacity_keys(&app)[1].value, Value::Float(v) if v == 0.0));

    // Double-click the curve at 2 s: a key there, on the curve.
    for _ in 0..3 {
        frame(&mut ui, &mut app);
    }
    let x2 = r.x + r.w * 2.0 / 9.6;
    mv(&mut ui, x2, band.0 + 4.0);
    frame(&mut ui, &mut app);
    for _ in 0..2 {
        button(&mut ui, true);
        frame(&mut ui, &mut app);
        button(&mut ui, false);
        frame(&mut ui, &mut app);
    }
    wait(&app.engine, |_| opacity_keys(&app).len() == 3);
    let k = opacity_keys(&app);
    assert_eq!(k[1].time, Time::from_seconds(2));
    assert!(matches!(k[1].value, Value::Float(v) if (v - 50.0).abs() < 1.0), "half-way on an ease: {:?}", k[1].value);
    // Delete removes the selected (new) key.
    press(&mut ui, &mut app, Key::Delete, Modifiers::NONE);
    wait(&app.engine, |_| opacity_keys(&app).len() == 2);
}

/// Titles: a template lands on a free track (a new one when none is), one
/// undo step; the Type tool makes one where the monitor is clicked; a drag
/// on the monitor moves it; and the panels as they look.
#[test]
fn essential_graphics_titles() {
    let mut app = editor();
    let mut ui = Ui::new(ve_ui::theme(), FONT).expect("font");
    for _ in 0..4 {
        frame(&mut ui, &mut app);
    }
    let s = Time::from_seconds;
    let title_clips = |app: &EditorUi| {
        let seq = app.engine.snapshot().active().unwrap().clone();
        seq.tracks
            .iter()
            .enumerate()
            .flat_map(|(i, t)| t.clips.iter().filter(|c| matches!(&c.source, ClipSource::Generator { plugin } if plugin.id == ve_engine::intrinsic::TITLE)).map(move |c| (i, c.clone())))
            .collect::<Vec<_>>()
    };
    let before = title_clips(&app).len();
    let tracks_before = app.engine.snapshot().active().unwrap().tracks.len();

    // At 4 s both video tracks are busy: the lower third gets a new V3.
    app.engine.seek(s(4));
    frame(&mut ui, &mut app);
    app.perform(&ve_ui::Action::NewTitle);
    wait(&app.engine, |_| title_clips(&app).len() == before + 1);
    let seq = app.engine.snapshot().active().unwrap().clone();
    assert_eq!(seq.tracks.len(), tracks_before + 1, "a new video track");
    let (ti, clip) = title_clips(&app).into_iter().find(|(_, c)| c.timeline_start == s(4)).unwrap();
    assert_eq!(seq.tracks[ti].name, "V3");
    assert_eq!(clip.name, "Title", "named after its text");
    assert_eq!(seq.tracks[ti].kind, TrackKind::Video);
    // One undo takes both away.
    app.engine.undo();
    wait(&app.engine, |c| c.snapshot().active().unwrap().tracks.len() == tracks_before);

    // The Type tool: click right of centre on the monitor, a title there.
    for _ in 0..3 {
        frame(&mut ui, &mut app);
    }
    let f = app.monitor_rect().expect("the monitor is drawn");
    let scale = f.w / 1920.0;
    press(&mut ui, &mut app, Key::T, Modifiers::NONE);
    let mv = |ui: &mut Ui, x: f32, y: f32| ui.push(InputEvent::PointerMoved { pos: Vec2::new(x, y) });
    let button = |ui: &mut Ui, down: bool| ui.push(InputEvent::PointerButton { button: PointerButton::Primary, pressed: down });
    let (cx, cy) = (f.x + 1400.0 * scale, f.y + 300.0 * scale);
    mv(&mut ui, cx, cy);
    frame(&mut ui, &mut app);
    button(&mut ui, true);
    frame(&mut ui, &mut app);
    button(&mut ui, false);
    frame(&mut ui, &mut app);
    wait(&app.engine, |_| title_clips(&app).len() == before + 1);
    let (_, clip) = title_clips(&app).into_iter().find(|(_, c)| c.timeline_start == s(4)).unwrap();
    let position = |app: &EditorUi, id: ClipId| {
        let c = app.engine.snapshot().find_clip(id).unwrap().2.clone();
        let e = c.effects.iter().find(|e| e.plugin.id == ve_engine::intrinsic::TITLE).unwrap().clone();
        match e.params["position"].value_at(Time::ZERO) {
            Value::Vec2([x, y]) => (x, y),
            v => panic!("{v:?}"),
        }
    };
    let (x, y) = position(&app, clip.id);
    assert!((x - 1400.0).abs() < 2.0 && (y - 300.0).abs() < 2.0, "made where clicked: ({x}, {y})");

    // Drag it 60 px left on screen: it moves 60 / scale in the sequence.
    for _ in 0..3 {
        frame(&mut ui, &mut app);
    }
    press(&mut ui, &mut app, Key::V, Modifiers::NONE);
    button(&mut ui, true);
    frame(&mut ui, &mut app);
    for k in 1..=6 {
        mv(&mut ui, cx - 10.0 * k as f32, cy);
        frame(&mut ui, &mut app);
    }
    button(&mut ui, false);
    frame(&mut ui, &mut app);
    let moved = 1400.0 - 60.0 / scale as f64;
    wait(&app.engine, |_| (position(&app, clip.id).0 - moved).abs() < 2.0);

    // How it looks: Essential Graphics (Browse, then Edit) and the outline.
    let show = |app: &mut EditorUi, tab: ve_ui::Tab| {
        let at = app.dock().find_tab(|t| *t == tab).expect("panel");
        app.dock_mut().focus_tab(at);
    };
    render(&mut app, 2000, 1129, "graphics-browse.png", |app| {
        show(app, ve_ui::Tab::Graphics);
        app.view.graphics_tab = 0;
    });
    render(&mut app, 2000, 1129, "graphics-edit.png", |app| {
        show(app, ve_ui::Tab::Graphics);
        app.view.graphics_tab = 1;
    });
}

/// Every title template draws something; a contact sheet of them over a
/// dark frame goes to target/ui-look/templates.png to look at.
#[test]
fn title_templates_draw() {
    let app = editor();
    let pictures = app.template_pictures();
    assert_eq!(pictures.len(), 7);
    let (cols, cw, ch) = (4u32, 320u32, 180u32);
    let rows = (pictures.len() as u32).div_ceil(cols);
    let (w, h) = (cols * cw, rows * ch);
    let mut sheet = vec![0u8; (w * h * 4) as usize];
    for (i, (name, pw, ph, px)) in pictures.iter().enumerate() {
        let inked = px.chunks(4).filter(|p| p[3] > 128).count();
        assert!(inked > 200, "{name} draws ({inked} px)");
        let (ox, oy) = ((i as u32 % cols) * cw, (i as u32 / cols) * ch);
        for y in 0..*ph {
            for x in 0..*pw {
                let s = ((y * pw + x) * 4) as usize;
                let a = px[s + 3] as f32 / 255.0;
                let d = (((oy + y) * w + ox + x) * 4) as usize;
                // Over a slate grey, as the cards show them.
                let bg = [42.0, 52.0, 64.0];
                for k in 0..3 {
                    sheet[d + k] = (px[s + k] as f32 * a + bg[k] * (1.0 - a)) as u8;
                }
                sheet[d + 3] = 255;
            }
        }
    }
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-look");
    std::fs::create_dir_all(&dir).unwrap();
    let file = std::fs::File::create(dir.join("templates.png")).unwrap();
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(&sheet).unwrap();
}


/// Captions through the real UI: add one with its track, type in it (one
/// undo step), pick another from the list, split, merge, restyle.
#[test]
fn captions_panel() {
    let mut app = editor();
    let mut ui = Ui::new(ve_ui::theme(), FONT).expect("font");
    for _ in 0..4 {
        frame(&mut ui, &mut app);
    }
    let tracks_before = app.engine.snapshot().active().unwrap().tracks.len();
    let texts = |app: &EditorUi| -> Vec<String> {
        let seq = app.engine.snapshot().active().unwrap().clone();
        seq.tracks.iter().filter(|t| t.kind == TrackKind::Caption).flat_map(|t| t.clips.iter()).map(|c| c.caption().unwrap().to_string()).collect()
    };
    let step = |ui: &mut Ui, app: &mut EditorUi| {
        for _ in 0..3 {
            frame(ui, app);
        }
    };
    press(&mut ui, &mut app, Key::C, Modifiers { logo: true, alt: true, ..Modifiers::NONE });
    wait(&app.engine, |c| c.snapshot().active().unwrap().tracks.len() == tracks_before + 1);
    step(&mut ui, &mut app);
    // The cursor is in its text: type, letters that are tools elsewhere.
    for ch in ["C", "u", "t", " ", "v", "b"] {
        ui.push(InputEvent::Text(ch.into()));
        frame(&mut ui, &mut app);
    }
    wait(&app.engine, |_| texts(&app) == ["Cut vb"]);
    assert_eq!(app.view.tool, ve_ui::Tool::Select, "typing picks no tools");
    app.engine.undo();
    wait(&app.engine, |_| texts(&app) == [""]);
    app.engine.redo();
    wait(&app.engine, |_| texts(&app) == ["Cut vb"]);

    // A film's worth from a file, on a track of their own.
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("captions-ui");
    std::fs::create_dir_all(&dir).unwrap();
    let mut srt = String::from("1\n00:00:00,500 --> 00:00:02,500\nWe left before sunrise,\nwhile the lake was still.\n\n2\n00:00:02,500 --> 00:00:04,000\nNobody said much, and nobody needed to say anything at all.\n\n3\n00:00:05,000 --> 00:00:08,000\n{\\an8}Santiago Atitlán, Guatemala\n\n");
    for i in 0..1200 {
        let s = 10 + i * 3;
        srt.push_str(&format!("{}\n{:02}:{:02}:{:02},000 --> {:02}:{:02}:{:02},000\nLine {i}\n\n", i + 4, s / 3600, s / 60 % 60, s % 60, (s + 2) / 3600, (s + 2) / 60 % 60, (s + 2) % 60));
    }
    std::fs::write(dir.join("film.en.srt"), srt).unwrap();
    app.engine.import(vec![dir.join("film.en.srt").to_string_lossy().into_owned()]);
    wait(&app.engine, |_| texts(&app).len() == 1204);
    let seq = app.engine.snapshot().active().unwrap().clone();
    let track = seq.tracks.last().unwrap().clone();
    assert_eq!(seq.duration(), Time::from_seconds(22), "as long as the film was");

    app.view.selection = vec![track.clips[1].id];
    app.engine.seek(Time::from_seconds_f64(3.25));
    step(&mut ui, &mut app);
    app.perform(&ve_ui::Action::SplitCaption);
    wait(&app.engine, |_| texts(&app).len() == 1205);
    assert_eq!(texts(&app)[2..4], ["Nobody said much, and nobody", "needed to say anything at all."]);
    app.view.selection = vec![track.clips[1].id];
    step(&mut ui, &mut app);
    app.perform(&ve_ui::Action::MergeCaptions);
    wait(&app.engine, |_| texts(&app).len() == 1204);

    // A double-click on a caption in the timeline ("Santiago", 5 s to 8 s on
    // the top row) opens the panel, from behind another, with the cursor in
    // the caption's text.
    let front = app.dock().find_tab(|t| *t == ve_ui::Tab::EffectControls).unwrap();
    app.dock_mut().focus_tab(front);
    app.view.selection.clear();
    step(&mut ui, &mut app);
    ui.push(InputEvent::PointerMoved { pos: Vec2::new(1400.0, 808.0) });
    for pressed in [true, false, true, false] {
        ui.push(InputEvent::PointerButton { button: PointerButton::Primary, pressed });
        frame(&mut ui, &mut app);
    }
    step(&mut ui, &mut app);
    ui.push(InputEvent::Text("!".into()));
    frame(&mut ui, &mut app);
    wait(&app.engine, |_| texts(&app)[3] == "!Santiago Atitlán, Guatemala");

    // Building a frame with a film of captions stays quick.
    let t = Instant::now();
    for _ in 0..60 {
        frame(&mut ui, &mut app);
    }
    eprintln!("a frame with 1204 captions: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0 / 60.0);

    app.engine.seek(Time::from_seconds(1));
    app.view.selection = vec![track.clips[0].id];
    render(&mut app, 2000, 1129, "captions-text.png", |_| {});
    render(&mut app, 2000, 1129, "captions-style.png", |app| app.view.captions_tab = 1);
    render(&mut app, 1194, 834, "captions-ipad.png", |app| app.view.captions_tab = 0);
    render(&mut app, 2000, 1129, "captions-export.png", |app| app.view.dialog = Some(ve_ui::Dialog::ExportCaptions { track: track.id, format: 0 }));
}

/// Fonts through the real UI: the font menu opens on the font in use, a
/// search and a click choose another (one undo step), and what is written in
/// other scripts reads in the editor's own text.
#[test]
fn fonts_are_chosen_and_other_scripts_read() {
    use ve_engine::text;
    let mut app = editor();
    let mut ui = Ui::with_rasterizer(ve_ui::theme(), ve_ui::ui_font(FONT));
    let seq = app.engine.snapshot().active().unwrap().id;
    let cue = |a: i64, b: i64, text: &str| ve_engine::captions::Cue { range: ve_time::TimeRange::from_bounds(Time::from_seconds(a), Time::from_seconds(b)), text: text.into(), place: None };
    let cues = [cue(0, 2, "हम सूरज निकलने से पहले चल पड़े"), cue(2, 4, "غادرنا قبل شروق الشمس (بهدوء)"), cue(4, 6, "日出之前我们就出发了 ok"), cue(6, 8, "日の出前に出発した 🎬"), cue(8, 10, "Nous sommes partis avant l’aube")];
    let (track, add) = ve_engine::caption_edit::add_track(&app.engine.snapshot(), seq, Default::default(), &cues).unwrap();
    app.engine.execute(add);
    wait(&app.engine, |c| c.snapshot().active().unwrap().track(track).is_some());
    // As the app does at its start (here, waiting for it).
    let (tx, rx) = std::sync::mpsc::channel();
    text::warm(move || tx.send(()).unwrap());
    let _ = rx.recv_timeout(Duration::from_secs(20));
    let families = text::families().expect("read");

    let show = |app: &mut EditorUi| {
        let at = app.dock().find_tab(|t| *t == ve_ui::Tab::Captions).unwrap();
        app.dock_mut().focus_tab(at);
    };
    show(&mut app);
    let draw = |app: &mut EditorUi, ui: &mut Ui, name: &str| {
        let info = FrameInfo { screen_size: Vec2::new(2000.0, 1129.0), scale: 1.0, dt: 1.0 / 60.0 };
        for _ in 0..3 {
            frame(ui, app);
        }
        ui.begin_frame(info);
        app.ui(ui);
        let out = ui.end_frame();
        save(&out, 2000, 1129, name);
    };
    draw(&mut app, &mut ui, "fonts-captions.png");

    app.view.captions_tab = 1;
    for _ in 0..3 {
        frame(&mut ui, &mut app);
    }
    let font = |app: &EditorUi| app.engine.snapshot().active().unwrap().track(track).unwrap().1.captions.as_ref().unwrap().style.font.clone();
    let click = |ui: &mut Ui, app: &mut EditorUi, x: f32, y: f32| {
        ui.push(InputEvent::PointerMoved { pos: Vec2::new(x, y) });
        frame(ui, app);
        for pressed in [true, false] {
            ui.push(InputEvent::PointerButton { button: PointerButton::Primary, pressed });
            frame(ui, app);
        }
        frame(ui, app);
    };
    // The Font row's button, on the Style tab.
    click(&mut ui, &mut app, 130.0, 211.0);
    draw(&mut app, &mut ui, "fonts-menu.png");
    assert!(ui.any_popup_open(), "the font menu is open");
    // A family this machine has, by name; its row is the first under the search.
    let want = families.iter().find(|f| *f != "Inter").cloned();
    let Some(want) = want else { return eprintln!("no other fonts here") };
    app.view.font_search = want.clone();
    draw(&mut app, &mut ui, "fonts-search.png");
    click(&mut ui, &mut app, 220.0, 272.0);
    wait(&app.engine, |_| !font(&app).is_empty());
    assert!(font(&app).to_lowercase().contains(&want.to_lowercase()), "{} for {want}", font(&app));
    app.engine.undo();
    wait(&app.engine, |_| font(&app).is_empty());
}

/// New Adjustment Layer: over the selected clips and above all that is
/// there; else over the marked range; one undo step each.
#[test]
fn adjustment_layers_and_looks() {
    let mut app = editor();
    let mut ui = Ui::new(ve_ui::theme(), FONT).expect("font");
    for _ in 0..4 {
        frame(&mut ui, &mut app);
    }
    let layers = |app: &EditorUi| -> Vec<(String, f64, f64, ClipId)> {
        let seq = app.engine.snapshot().active().unwrap().clone();
        let is = |c: &Clip| matches!(&c.source, ClipSource::Generator { plugin } if plugin.id == ve_engine::intrinsic::ADJUSTMENT);
        let secs = |t: Time| t.as_seconds_f64();
        seq.tracks.iter().flat_map(|t| t.clips.iter().filter(|c| is(c)).map(|c| (t.name.clone(), secs(c.timeline_start), secs(c.timeline_range().end()), c.id))).collect()
    };
    // The first two clips of V1 (0 s to 8 s): V2 is busy there, so V3.
    app.view.selection = vec![clip_on(&app, 0, 0).id, clip_on(&app, 0, 1).id];
    app.perform(&ve_ui::Action::NewAdjustmentLayer);
    wait(&app.engine, |_| layers(&app).len() == 1);
    assert_eq!((layers(&app)[0].0.as_str(), layers(&app)[0].1, layers(&app)[0].2), ("V3", 0.0, 8.0));
    app.engine.undo();
    wait(&app.engine, |c| c.snapshot().active().unwrap().tracks.len() == 4);
    // Nothing selected: the marks, 1 s to 12 s.
    app.view.selection.clear();
    frame(&mut ui, &mut app);
    app.perform(&ve_ui::Action::NewAdjustmentLayer);
    wait(&app.engine, |_| layers(&app).len() == 1);
    assert_eq!((layers(&app)[0].1, layers(&app)[0].2), (1.0, 12.0));

    // A look for it, chosen by name.
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("look-luts");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("Golden Hour.cube"), "LUT_1D_SIZE 2\n0 0 0\n1 0.9 0.7\n").unwrap();
    app.engine.import(vec![dir.join("Golden Hour.cube").to_string_lossy().into_owned()]);
    wait(&app.engine, |c| c.published().luts.iter().any(|n| n == "Golden Hour"));
    let id = layers(&app)[0].3;
    app.engine.set_clip_lut(id, Some("Golden Hour".into()));
    wait(&app.engine, |c| c.snapshot().luts.len() == 1);
    render(&mut app, 2000, 1129, "adjustment-look.png", |app| {
        app.view.selection = vec![id];
        let at = app.dock().find_tab(|t| *t == ve_ui::Tab::Color).unwrap();
        app.dock_mut().focus_tab(at);
    });
}

/// Masks with the pointer: dragged by the middle, sized by a corner, turned
/// by the knob, a path clicked out and a point of it moved — each drag one
/// undo step — on a clip that Motion has scaled.
#[test]
fn masks_on_the_monitor() {
    use ve_ui::MaskFocus;
    let mut app = editor();
    let mut ui = Ui::with_rasterizer(ve_ui::theme(), ve_ui::ui_font(FONT));
    let clip = clip_on(&app, 0, 0); // Tikal on V1, 0 s to 6 s
    let effect = clip.effects.iter().find(|e| e.plugin.id == ve_engine::intrinsic::OPACITY).unwrap().id;
    let motion = clip.effects.iter().find(|e| e.plugin.id == ve_engine::intrinsic::MOTION).unwrap().id;
    app.engine.execute(Command::SetEffectParam { clip: clip.id, effect: motion, param: "scale".into(), value: Some(Param::Constant(Value::Float(50.0))) });
    let mask = Mask::new("Mask 1", MaskShape::Ellipse);
    let mut c = (*clip_on(&app, 0, 0)).clone();
    let e = Arc::make_mut(c.effects.iter_mut().find(|e| e.id == effect).unwrap());
    for (k, v) in [("center", [960.0, 540.0]), ("size", [800.0, 400.0])] {
        e.params.insert(mask.param(k), Param::Constant(Value::Vec2(v)));
    }
    e.masks.push_back(Arc::new(mask.clone()));
    wait(&app.engine, |c| c.published().undo_label.as_deref() == Some("Change scale"));
    let scaled = clip_on(&app, 0, 0);
    let m = c.effects.iter().position(|e| e.id == motion).unwrap();
    c.effects.set(m, scaled.effects[m].clone());
    app.engine.execute(Command::SetClip { clip: Arc::new(c) });
    app.view.selection = vec![clip.id];
    app.view.mask = Some(MaskFocus::Mask { clip: clip.id, effect, mask: mask.id });
    let place = |app: &EditorUi, m: &Mask| {
        let c = clip_on(app, 0, 0);
        let e = c.effects.iter().find(|e| e.id == effect).unwrap().clone();
        m.place(|k| e.params.get(k).map(|p| p.value_at(Time::from_seconds(2))))
    };
    wait(&app.engine, |_| place(&app, &mask).size == [800.0, 400.0]);
    for _ in 0..4 {
        frame(&mut ui, &mut app);
    }
    let f = app.monitor_rect().unwrap();
    // Picture pixels to the screen: the clip at half size in the middle.
    let k = f.w / 1920.0;
    let at = move |x: f32, y: f32| Vec2::new(f.x + (960.0 + (x - 960.0) * 0.5) * k, f.y + (540.0 + (y - 540.0) * 0.5) * k);
    let drag = |ui: &mut Ui, app: &mut EditorUi, from: Vec2, to: Vec2| {
        ui.push(InputEvent::PointerMoved { pos: from });
        frame(ui, app);
        ui.push(InputEvent::PointerButton { button: PointerButton::Primary, pressed: true });
        frame(ui, app);
        for i in 1..=5 {
            let t = i as f32 / 5.0;
            ui.push(InputEvent::PointerMoved { pos: Vec2::new(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t) });
            frame(ui, app);
        }
        ui.push(InputEvent::PointerButton { button: PointerButton::Primary, pressed: false });
        for _ in 0..3 {
            frame(ui, app);
        }
    };
    let close = |a: f64, b: f64, by: f64| (a - b).abs() < by;
    // Moved by 200 across and 100 up, in the clip's own pixels.
    drag(&mut ui, &mut app, at(960.0, 540.0), at(1160.0, 440.0));
    wait(&app.engine, |_| { let p = place(&app, &mask); close(p.center[0], 1160.0, 6.0) && close(p.center[1], 440.0, 6.0) });
    app.engine.undo();
    wait(&app.engine, |_| place(&app, &mask).center == [960.0, 540.0]);
    for _ in 0..3 {
        frame(&mut ui, &mut app);
    }
    // Sized by its lower right corner.
    drag(&mut ui, &mut app, at(1360.0, 740.0), at(1460.0, 840.0));
    wait(&app.engine, |_| { let p = place(&app, &mask); close(p.size[0], 1000.0, 12.0) && close(p.size[1], 600.0, 12.0) });
    // Turned by the knob above it, a quarter round.
    let knob = at(960.0, 240.0);
    drag(&mut ui, &mut app, Vec2::new(knob.x, knob.y - 24.0), at(1600.0, 540.0));
    wait(&app.engine, |_| close(place(&app, &mask).rotation, 90.0, 3.0));
    render(&mut app, 2000, 1129, "masks.png", |app| {
        let at = app.dock().find_tab(|t| *t == ve_ui::Tab::EffectControls).unwrap();
        app.dock_mut().focus_tab(at);
    });

    // A path: three clicks, then the first again.
    app.view.mask = Some(MaskFocus::Draw { clip: clip.id, effect, points: vec![] });
    frame(&mut ui, &mut app);
    for p in [at(600.0, 300.0), at(1300.0, 300.0), at(900.0, 800.0), at(600.0, 300.0)] {
        drag(&mut ui, &mut app, p, p);
    }
    let path = |app: &EditorUi| clip_on(app, 0, 0).effects.iter().find(|e| e.id == effect).unwrap().masks.get(1).cloned();
    wait(&app.engine, |_| path(&app).is_some());
    let drawn = path(&app).unwrap();
    let p = place(&app, &drawn);
    assert!(close(p.center[0], 950.0, 6.0) && close(p.size[0], 700.0, 10.0) && close(p.size[1], 500.0, 10.0), "{p:?}");
    for _ in 0..3 {
        frame(&mut ui, &mut app);
    }
    drag(&mut ui, &mut app, at(900.0, 800.0), at(900.0, 600.0));
    let low = |app: &EditorUi| {
        let m = path(app).unwrap();
        m.outline(&place(app, &m)).iter().map(|p| p[1]).fold(0.0, f32::max) as f64
    };
    wait(&app.engine, |_| close(low(&app), 600.0, 8.0));
    app.engine.undo();
    wait(&app.engine, |_| close(low(&app), 800.0, 8.0));
    app.engine.undo();
    wait(&app.engine, |_| path(&app).is_none());
}

/// Tracking from Effect Controls: the row under the mask starts it, and what
/// cannot be tracked is said, not swallowed. (What it finds is tested on real
/// video in ve_engine; here there is no media.)
#[test]
fn masks_are_tracked_from_effect_controls() {
    use ve_ui::MaskFocus;
    let mut app = editor();
    let clip = clip_on(&app, 0, 0);
    let mask = Mask::new("Mask 1", MaskShape::Ellipse);
    let mut c = (*clip).clone();
    let e = Arc::make_mut(c.effects.iter_mut().find(|e| e.plugin.id == ve_engine::intrinsic::OPACITY).unwrap());
    for (k, v) in [("center", [960.0, 540.0]), ("size", [600.0, 600.0])] {
        e.params.insert(mask.param(k), Param::Constant(Value::Vec2(v)));
    }
    e.masks.push_back(Arc::new(mask.clone()));
    let effect = e.id;
    app.engine.execute(Command::SetClip { clip: Arc::new(c) });
    wait(&app.engine, |c| c.snapshot().find_clip(clip.id).is_some_and(|(_, _, c)| c.effects.iter().any(|e| !e.masks.is_empty())));
    app.view.selection = vec![clip.id];
    app.view.mask = Some(MaskFocus::Mask { clip: clip.id, effect, mask: mask.id });
    let at = app.dock().find_tab(|t| *t == ve_ui::Tab::EffectControls).unwrap();
    app.dock_mut().focus_tab(at);
    render(&mut app, 2000, 1129, "mask-track.png", |_| {});
    let mut ui = Ui::with_rasterizer(ve_ui::theme(), ve_ui::ui_font(FONT));
    for _ in 0..4 {
        frame(&mut ui, &mut app);
    }
    let r = ve_engine::TrackRequest { clip: clip.id, effect, mask: mask.id, from: Time::from_seconds(2), backwards: false, method: app.view.track_method };
    app.engine.track_mask(r.clone()).unwrap();
    // Its file is not there: over, and said so.
    wait(&app.engine, |c| c.tracking().is_none());
    let (of, end, _) = app.engine.tracked().unwrap();
    assert!(of == r && matches!(&end, ve_engine::TrackEnd::Failed(why) if why.contains("Tikal")), "{end:?}");
    assert!(app.engine.track_mask(ve_engine::TrackRequest { from: Time::from_seconds(100), ..r }).is_err(), "not on the clip");
}

/// The Stabilizer is among the effects, goes on once, and says what it needs.
#[test]
fn stabilizer_in_effect_controls() {
    let mut app = editor();
    let clip = clip_on(&app, 0, 0);
    app.view.selection = vec![clip.id];
    let plugin = ve_engine::intrinsic::plugin_ref(ve_engine::intrinsic::STABILIZE);
    ve_ui::add_effect(&mut app, clip.id, &plugin);
    let has = |c: &EngineClient| c.snapshot().find_clip(clip.id).unwrap().2.effects.iter().filter(|e| e.plugin == plugin).count();
    // Its file is not there: over at once, nothing measured.
    wait(&app.engine, |c| has(c) == 1 && c.analyses().is_empty());
    assert!(app.engine.snapshot().paths.is_empty());
    let mut ui = Ui::with_rasterizer(ve_ui::theme(), ve_ui::ui_font(FONT));
    frame(&mut ui, &mut app);
    ve_ui::add_effect(&mut app, clip.id, &plugin);
    render(&mut app, 2000, 1129, "stabilizer.png", |app| {
        for t in [ve_ui::Tab::EffectControls, ve_ui::Tab::Effects] {
            let at = app.dock().find_tab(|x| *x == t).unwrap();
            app.dock_mut().focus_tab(at);
        }
    });
    assert_eq!(has(&app.engine), 1);
}

/// The timeline by hand. At this size V2's row is at y 815, V1's 870; the
/// tracks begin at x 831, 78 px to the second.
struct Hand {
    ui: Ui,
    app: EditorUi,
}

impl Hand {
    fn new() -> Hand {
        let mut h = Hand { app: editor(), ui: Ui::with_rasterizer(ve_ui::theme(), ve_ui::ui_font(FONT)) };
        for _ in 0..4 {
            h.frame();
        }
        h
    }
    fn frame(&mut self) {
        frame(&mut self.ui, &mut self.app);
    }
    fn to(&mut self, s: f32, y: f32) {
        self.ui.push(InputEvent::PointerMoved { pos: Vec2::new(831.0 + s * 78.0, y) });
        self.frame();
    }
    fn button(&mut self, pressed: bool) {
        self.ui.push(InputEvent::PointerButton { button: PointerButton::Primary, pressed });
        self.frame();
    }
    fn mods(&mut self, m: Modifiers) {
        self.ui.push(InputEvent::ModifiersChanged(m));
        self.frame();
    }
    /// Press at the first, go to the second; not let go yet.
    fn pull(&mut self, a: (f32, f32), b: (f32, f32)) {
        self.to(a.0, a.1);
        self.button(true);
        for k in 1..=8 {
            let t = k as f32 / 8.0;
            self.to(a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
        }
    }
    fn drag(&mut self, a: (f32, f32), b: (f32, f32)) {
        self.pull(a, b);
        self.button(false);
        self.frame();
    }
    fn key(&mut self, k: Key, m: Modifiers) {
        press(&mut self.ui, &mut self.app, k, m);
        self.frame();
    }
    /// What the engine last did is `label`; then this is on `track`: (start,
    /// end), in seconds, to the hundredth.
    fn after(&mut self, label: &str, track: usize) -> Vec<(f64, f64)> {
        wait(&self.app.engine, |c| c.published().undo_label.as_deref() == Some(label));
        self.frame();
        self.on(track)
    }
    fn on(&self, track: usize) -> Vec<(f64, f64)> {
        let r = |t: Time| (t.as_seconds_f64() * 100.0).round() / 100.0;
        self.app.engine.snapshot().active().unwrap().tracks[track].clips.iter().map(|c| (r(c.timeline_start), r(c.timeline_range().end()))).collect()
    }
    fn undo(&mut self, to: &[(f64, f64)], track: usize) {
        self.app.engine.undo();
        let since = Instant::now();
        while self.on(track) != to {
            assert!(since.elapsed() < Duration::from_secs(5), "{:?}", self.on(track));
            std::thread::sleep(Duration::from_millis(2));
        }
        self.frame();
    }
}

const CMD: Modifiers = Modifiers { logo: true, ..Modifiers::NONE };
const ALT: Modifiers = Modifiers { alt: true, ..Modifiers::NONE };
const SHIFT: Modifiers = Modifiers { shift: true, ..Modifiers::NONE };

/// Clips are boxed, moved together, put over others, duplicated; a trim
/// stops where it must; a click is only a click.
#[test]
fn many_clips_by_hand() {
    let mut h = Hand::new();
    let v2 = [(3.0, 8.0), (10.0, 14.0)];
    assert_eq!(h.on(1), v2);
    let [dock, title] = [0, 1].map(|i| clip_on(&h.app, 1, i).id);
    // A box from the empty start of V2 to within the title: V2's two.
    h.drag((1.0, 800.0), (10.5, 822.0));
    assert_eq!(h.app.view.selection, [dock, title]);
    // Both a second later, neither snapped off its frame.
    h.app.view.snap = false;
    h.drag((5.0, 815.0), (6.0, 815.0));
    assert_eq!(h.after("Move", 1), [(4.0, 9.0), (11.0, 15.0)]);
    h.undo(&v2, 1);
    // A click on one of them leaves that one.
    h.to(5.0, 815.0);
    h.button(true);
    h.button(false);
    assert_eq!(h.app.view.selection, [dock]);
    // Over the title: its start goes.
    h.drag((5.0, 815.0), (9.0, 815.0));
    assert_eq!(h.after("Move", 1), [(7.0, 12.0), (12.0, 14.0)]);
    h.undo(&v2, 1);
    // Down onto V1, through what is there; its sound tracks are untouched.
    let v1 = h.on(0);
    h.drag((4.0, 815.0), (4.0, 870.0));
    assert_eq!(h.after("Move", 0)[..3], [(0.0, 3.0), (3.0, 8.0), v1[2]]);
    assert_eq!(h.on(2)[..2], [(0.0, 6.0), (6.0, 8.0)]);
    h.undo(&v2, 1);
    // With Alt, a copy goes and it stays; the copy is what is selected.
    h.pull((5.0, 815.0), (17.0, 815.0));
    h.mods(ALT);
    h.button(false);
    h.mods(Modifiers::NONE);
    // (How far depends on how much the timeline scrolled to it, at the end.)
    let now = h.after("Duplicate", 1);
    assert!(now[..2] == v2 && now[2].0 >= 14.0 && (now[2].1 - now[2].0 - 5.0).abs() < 0.02, "{now:?}");
    assert_eq!(h.app.view.selection, [clip_on(&h.app, 1, 2).id]);
    h.undo(&v2, 1);
    h.app.view.scroll_x = 0.0;
    h.frame();
    // Its end pulled far to the right stops at the title.
    h.drag((7.98, 806.0), (12.0, 806.0));
    assert_eq!(h.after("Trim", 1), [(3.0, 10.0), (10.0, 14.0)]);
    h.undo(&v2, 1);
    // A shaky click moves nothing.
    h.drag((5.0, 815.0), (5.02, 815.0));
    assert_eq!(h.on(1), v2);
    // Snapping: dropped a little short of 8 s, it is at the cut there.
    h.app.view.snap = true;
    h.pull((11.0, 815.0), (9.06, 815.0));
    shot(&mut h.ui, &mut h.app, "timeline-drag.png");
    h.button(false);
    assert_eq!(h.after("Move", 1), [(3.0, 8.0), (8.0, 12.0)]);
}

/// Cut, copy, paste; attributes; select all; the gap between two clips; the
/// keys that trim to the playhead and nudge.
#[test]
fn timeline_from_the_keyboard() {
    let mut h = Hand::new();
    let v2 = [(3.0, 8.0), (10.0, 14.0)];
    let v1 = h.on(0);
    h.app.view.selection = vec![clip_on(&h.app, 1, 0).id];
    h.key(Key::C, CMD);
    h.app.engine.seek(Time::from_seconds(20));
    h.frame();
    let seq = h.app.engine.snapshot().active().unwrap().clone();
    h.app.view.targeted = [seq.tracks[1].id].into();
    h.key(Key::V, CMD);
    assert_eq!(h.after("Paste", 1), [(3.0, 8.0), (10.0, 14.0), (20.0, 25.0)]);
    for _ in 0..3 {
        h.frame();
    }
    assert_eq!(h.app.engine.playhead(), Time::from_seconds(25), "ready for the next");
    h.key(Key::X, CMD);
    assert_eq!(h.after("Cut", 1), v2);
    h.undo(&[(3.0, 8.0), (10.0, 14.0), (20.0, 25.0)], 1);
    h.undo(&v2, 1);
    // Half the size, given to V1's three clips.
    let c = clip_on(&h.app, 1, 0);
    let motion = c.effects.iter().find(|e| e.plugin.id == ve_engine::intrinsic::MOTION).unwrap().id;
    h.app.engine.execute(Command::SetEffectParam { clip: c.id, effect: motion, param: "scale".into(), value: Some(Param::Constant(Value::Float(50.0))) });
    h.after("Change scale", 1);
    h.app.view.selection = vec![c.id];
    h.key(Key::C, CMD);
    h.app.view.selection = (0..3).map(|i| clip_on(&h.app, 0, i).id).collect();
    h.key(Key::V, Modifiers { alt: true, ..CMD });
    h.after("Paste Attributes", 1);
    for i in 0..3 {
        let c = clip_on(&h.app, 0, i);
        assert!(c.effects.iter().any(|e| e.params.get("scale") == Some(&Param::Constant(Value::Float(50.0)))), "clip {i}");
    }
    assert_eq!(h.on(0), v1);
    h.key(Key::A, CMD);
    assert_eq!(h.app.view.selection.len(), 2 + 3 + 3 + 1);
    h.key(Key::A, Modifiers { shift: true, ..CMD });
    assert!(h.app.view.selection.is_empty());

    // The gap on V2, from 8 to 10: clicked, and closed.
    h.to(9.0, 815.0);
    h.button(true);
    h.button(false);
    assert!(h.app.view.selected_gap.is_some());
    h.key(Key::Delete, Modifiers::NONE);
    assert_eq!(h.after("Close Gap", 1), [(3.0, 8.0), (8.0, 12.0)]);
    h.undo(&v2, 1);

    // Nudged by a frame, and by five back.
    h.app.view.selection = vec![clip_on(&h.app, 1, 1).id];
    h.key(Key::ArrowRight, ALT);
    assert_eq!(h.after("Move", 1)[1], (10.04, 14.04));
    h.undo(&v2, 1);
    h.key(Key::ArrowLeft, Modifiers { alt: true, ..SHIFT });
    assert_eq!(h.after("Move", 1)[1], (9.79, 13.79));
    h.undo(&v2, 1);

    // Q: what is before the playhead of V1's first goes, and it closes up;
    // W: what is after it.
    h.app.view.targeted = [seq.tracks[0].id].into();
    h.app.engine.seek(Time::from_seconds(2));
    h.frame();
    h.key(Key::Q, Modifiers::NONE);
    assert_eq!(h.after("Ripple Trim", 0)[..2], [(0.0, 4.0), (4.0, 6.0)]);
    assert_eq!(h.on(2)[..2], [(0.0, 4.0), (4.0, 6.0)], "its sound with it");
    assert_eq!(h.app.engine.playhead(), Time::ZERO);
    h.undo(&v1, 0);
    h.app.engine.seek(Time::from_seconds(2));
    h.frame();
    h.key(Key::W, Modifiers::NONE);
    assert_eq!(h.after("Ripple Trim", 0)[..2], [(0.0, 2.0), (2.0, 4.0)]);
}

/// The view: a track made taller by its header's edge, everything in sight
/// and back, zooming about the playhead, and a drag that scrolls.
#[test]
fn timeline_zooms_scrolls_and_grows() {
    let mut h = Hand::new();
    let seq = h.app.engine.snapshot().active().unwrap().clone();
    let (pps, end) = (h.app.view.pps, seq.extent().as_seconds_f64() as f32);
    h.key(Key::Backslash, Modifiers::NONE);
    let fit = h.app.view.pps;
    assert!((900.0..1100.0).contains(&(fit * end)), "{} px", fit * end);
    h.key(Key::Backslash, Modifiers::NONE);
    assert_eq!(h.app.view.pps, pps);
    // Zoomed in, the playhead (2 s) stays where it is on screen.
    let x = |h: &Hand| h.app.engine.playhead().as_seconds_f64() as f32 * h.app.view.pps - h.app.view.scroll_x;
    let was = x(&h);
    h.key(Key::Equal, Modifiers::NONE);
    h.key(Key::Equal, Modifiers::NONE);
    assert!(h.app.view.pps > pps * 1.5 && (x(&h) - was).abs() < 1.0);
    h.key(Key::Minus, Modifiers::NONE);
    h.key(Key::Minus, Modifiers::NONE);
    // (Back at the start of it, to the pixel or so.)
    h.app.view.scroll_x = 0.0;
    h.frame();
    // V2's lower edge, 836 or so, under its header.
    h.drag((-1.0, 835.0), (-1.0, 875.0));
    let tall = h.app.view.track_heights[&seq.tracks[1].id];
    assert!((84.0..88.0).contains(&tall), "{tall}");
    h.app.view.track_heights.clear();
    h.frame();
    // Held at the right end, a drag brings the rest along.
    h.app.view.pps = 200.0;
    h.frame();
    h.pull((3.0, 815.0), (13.95, 815.0));
    let start = h.app.view.scroll_x;
    for _ in 0..30 {
        h.frame();
    }
    assert!(h.app.view.scroll_x > start + 50.0, "{start} → {}", h.app.view.scroll_x);
    assert!(h.app.next_frame_in().is_some(), "it goes on without the pointer moving");
}

/// Export Timeline: the format is chosen, the host asked where; what does not
/// carry over is listed.
#[test]
fn timeline_export_dialog_and_report() {
    let mut app = editor();
    app.perform(&ve_ui::Action::ExportTimeline);
    let mut ui = Ui::with_rasterizer(ve_ui::theme(), ve_ui::ui_font(FONT));
    for _ in 0..3 {
        frame(&mut ui, &mut app);
    }
    shot(&mut ui, &mut app, "timeline-export.png");
    let mut click = |app: &mut EditorUi, x: f32, y: f32| {
        ui.push(InputEvent::PointerMoved { pos: Vec2::new(x, y) });
        frame(&mut ui, app);
        for pressed in [true, false] {
            ui.push(InputEvent::PointerButton { button: PointerButton::Primary, pressed });
            frame(&mut ui, app);
        }
    };
    // Nothing is there, inside the dialog: it stays.
    click(&mut app, 900.0, 640.0);
    assert!(app.view.dialog.is_some());
    // OK.
    click(&mut app, 1187.0, 662.0);
    let asked = app.take_requests();
    assert_eq!(asked, [ve_ui::HostRequest::ExportTimeline { default_name: "Sequence 01.xml".into(), extension: "xml".into() }]);
    let to = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("look").join("Sequence 01.xml");
    std::fs::create_dir_all(to.parent().unwrap()).unwrap();
    app.write_timeline(&to);
    let since = Instant::now();
    while !matches!(app.view.dialog, Some(ve_ui::Dialog::Report(_))) {
        assert!(since.elapsed() < Duration::from_secs(5));
        frame(&mut ui, &mut app);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(std::fs::read_to_string(&to).unwrap().contains("Tikal.mp4"));
    render(&mut app, 2000, 1129, "timeline-report.png", |_| {});
}

/// HDR is offered where the format can hold it.
#[test]
fn export_dialog_offers_hdr() {
    let mut app = editor();
    app.perform(&ve_ui::Action::Export);
    let mut ui = Ui::with_rasterizer(ve_ui::theme(), ve_ui::ui_font(FONT));
    for _ in 0..3 {
        frame(&mut ui, &mut app);
    }
    shot(&mut ui, &mut app, "export-sdr.png");
    app.set_export(2, 1);
    for _ in 0..3 {
        frame(&mut ui, &mut app);
    }
    shot(&mut ui, &mut app, "export-hdr.png");
    app.start_export(std::path::Path::new("/tmp/hiking"));
    let job = app.engine.jobs().list().pop().unwrap();
    assert!(job.title == "hiking.mp4" && job.detail.ends_with("HEVC (MP4) · HDR (HLG)"), "{job:?}");
    // The choice stays, but a format that cannot hold it goes without.
    app.set_export(0, 1);
    app.start_export(std::path::Path::new("/tmp/hiking"));
    assert!(app.engine.jobs().list().pop().unwrap().detail.ends_with("H.264 (MP4)"));
}

/// The window drawn by the GPU as the shell does it, HDR preview switched on
/// and off as it goes: pictures keep their places, the interface its colours,
/// and what is brighter than white in the monitor is so in the window.
#[test]
fn hdr_preview_in_the_window() {
    if std::env::var_os("VE_NO_GPU").is_some() {
        return eprintln!("skipped: VE_NO_GPU");
    }
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let Ok(adapter) = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions { force_fallback_adapter: std::env::var_os("VE_GPU_FALLBACK").is_some(), ..Default::default() })) else { return eprintln!("skipped: no GPU") };
    let (device, queue) = pollster::block_on(adapter.request_device(&Default::default())).unwrap();
    let mut app = editor();
    // White bars' worth of light, tripled: a matte, 1.6 stops up.
    let seq = app.engine.snapshot().active().unwrap().clone();
    let plugins = app.engine.plugins();
    let find = |id| ve_engine::intrinsic::plugin_ref(id);
    let mut matte = ve_engine::make_generator_clip(&plugins, &seq.format, &find(ve_engine::intrinsic::COLOR_MATTE), Time::from_seconds(5)).unwrap();
    Arc::make_mut(&mut matte.effects[0]).params.insert("color".into(), Param::Constant(Value::Color([1.0; 4])));
    let grade = Effect { id: EffectId::new(), plugin: find(ve_engine::intrinsic::GRADE), enabled: true, params: [("exposure".to_string(), Param::Constant(Value::Float(3f64.log2())))].into_iter().collect(), masks: Default::default() };
    matte.effects.push_back(Arc::new(grade));
    app.engine.execute(edit::overwrite(&app.engine.snapshot(), seq.id, Time::ZERO, &[(seq.tracks[1].id, Arc::new(matte))]).unwrap());
    wait(&app.engine, |c| c.published().undo_label.as_deref() == Some("Overwrite"));

    // A screen without HDR never gets it, whatever the setting.
    let mut s = app.settings().clone();
    s.hdr_preview = true;
    app.load_settings(s);
    assert!(!app.wants_hdr());
    app.set_headroom(1.2, 16.0);
    assert!(app.wants_hdr());

    let mut ui = Ui::with_rasterizer(ve_ui::theme(), ve_ui::ui_font(FONT));
    let plain = wgpu::TextureFormat::Bgra8Unorm;
    let mut renderer = libgui_wgpu::Renderer::new(&device, &queue, plain);
    let mut format = plain;
    // The colour of the window in the middle of the monitor, and of a button.
    let mut draw = |app: &mut EditorUi| -> [[f32; 3]; 2] {
        let want = if app.wants_hdr() { wgpu::TextureFormat::Rgba16Float } else { plain };
        if want != format {
            format = want;
            renderer = libgui_wgpu::Renderer::new(&device, &queue, format);
            app.renderer_replaced(&device, SurfaceId::MAIN, &mut renderer);
        }
        let (w, h) = (2000u32, 1129u32);
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: None, size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 }, mip_level_count: 1, sample_count: 1, dimension: wgpu::TextureDimension::D2,
            format, usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC, view_formats: &[],
        });
        for _ in 0..3 {
            let commands = app.prepare_gpu(&device, &queue, &mut renderer);
            ui.begin_frame(FrameInfo { screen_size: Vec2::new(w as f32, h as f32), scale: 1.0, dt: 1.0 / 60.0 });
            app.ui(&mut ui);
            let out = ui.end_frame();
            renderer.prepare(&out);
            let mut enc = device.create_command_encoder(&Default::default());
            {
                let view = tex.create_view(&Default::default());
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: None,
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment { view: &view, depth_slice: None, resolve_target: None, ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store } })],
                    depth_stencil_attachment: None, timestamp_writes: None, occlusion_query_set: None, multiview_mask: None,
                });
                renderer.render_batches(&mut pass, &out.draw.batches);
            }
            queue.submit(commands.into_iter().chain([enc.finish()]));
        }
        let bpp = if format == plain { 4 } else { 8 };
        let row = (w * bpp).div_ceil(256) * 256;
        let buf = device.create_buffer(&wgpu::BufferDescriptor { label: None, size: (row * h) as u64, usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ, mapped_at_creation: false });
        let mut enc = device.create_command_encoder(&Default::default());
        enc.copy_texture_to_buffer(tex.as_image_copy(), wgpu::TexelCopyBufferInfo { buffer: &buf, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: None } }, tex.size());
        queue.submit([enc.finish()]);
        buf.map_async(wgpu::MapMode::Read, .., |r| r.unwrap());
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        let px = buf.get_mapped_range(..).unwrap().to_vec();
        let r = app.monitor_rect().unwrap();
        // (The selected tool's button, blue, in the timeline.)
        [(r.center().x as u32, r.center().y as u32), (657, 822)].map(|(x, y)| {
            let at = (y * row + x * bpp) as usize;
            if bpp == 4 { [px[at + 2], px[at + 1], px[at]].map(|v| v as f32 / 255.0) } else { [0, 2, 4].map(|k| half::f16::from_le_bytes([px[at + k], px[at + k + 1]]).to_f32()) }
        })
    };
    let near = |a: [f32; 3], b: [f32; 3]| a.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.01);
    // (Room for 1.2 times: a little above white.)
    let [monitor, button] = draw(&mut app);
    assert!(monitor[1] > 1.02 && monitor[1] < 1.1, "{monitor:?}");
    assert!(button[2] > button[0] + 0.3, "{button:?}");
    // The screen makes room: brighter. Three times white is 1.61 in sRGB.
    app.set_headroom(8.0, 16.0);
    let [monitor, same] = draw(&mut app);
    assert!(near(monitor, [1.612; 3]) && near(button, same), "{monitor:?} {same:?}");
    // Off: as ever. And on again.
    app.perform(&ve_ui::Action::ToggleHdr);
    assert_eq!(app.take_requests(), [ve_ui::HostRequest::SaveSettings]);
    let [monitor, same] = draw(&mut app);
    assert!(near(monitor, [1.0; 3]) && near(button, same), "{monitor:?} {same:?}");
    app.perform(&ve_ui::Action::ToggleHdr);
    let [monitor, _] = draw(&mut app);
    assert!(near(monitor, [1.612; 3]), "{monitor:?}");
    shot(&mut ui, &mut app, "hdr-preview.png");
}
