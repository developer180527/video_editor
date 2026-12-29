//! The shell that hosts the UI: windows, input, clipboard, file dialogs and
//! the wgpu surfaces libgui draws into. The same code runs on desktop and
//! iPadOS; the differences are `cfg`s in this crate.
//!
//! The app hands the shell a [`ShellApp`]. The shell knows nothing about
//! video editing, and the app knows nothing about winit.
//!
//! **Windows.** One OS window per dock surface: the main window, plus a real
//! window for every panel torn off it (desktop). An app with no dock, or a
//! platform without windows (iPadOS), gets the main window only. The host
//! logic follows the `libgui_cut` demo host: swapchains are reconfigured once
//! per drawn frame, and frames are gated on `needs_frame_for`.
//!
//! **Title bars.** On desktop the app draws the title bar: the OS's own is
//! removed. On macOS the traffic lights stay native, moved onto the app's
//! bar, and the menus go to the system menu bar; elsewhere the app draws
//! minimize / maximize / close, and the shell resizes the borderless
//! window from its edges. Pressing empty space in the bar's strip moves
//! the window; double-clicking it maximizes.
//!
//! **Waking.** Other threads (the engine) wake the event loop through a
//! [`Waker`], so an idle window redraws when there is news and otherwise
//! sleeps.

mod canvas;
/// What changed on screen between frames (public for the editor's tests).
pub mod damage;
#[cfg(target_os = "ios")]
mod ios_scene;
#[cfg(target_os = "ios")]
mod ios_picker;
#[cfg(any(target_os = "ios", test))]
mod inbox;
#[cfg(target_os = "ios")]
mod ios_menu;
#[cfg(target_os = "macos")]
mod macos;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use libgui::{Backend, Batch, Color, FrameInfo, InputEvent, Key, Modifiers, PlatformOutput, PointerButton, Shortcut, SurfaceId, Theme, Ui, Vec2};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition};
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{CursorIcon, ResizeDirection, Window, WindowId};

pub use libgui_winit::FILES as FILES_PAYLOAD;

/// libgui's bundled UI font (Inter, SIL OFL 1.1).
pub const DEFAULT_FONT: &[u8] = include_bytes!("../../../third_party/libgui/assets/Inter.ttf");

const IOS: bool = cfg!(target_os = "ios");
const MAC: bool = cfg!(target_os = "macos");
/// The app draws the window buttons and the shell does the resizing.
const BORDERLESS: bool = !IOS && !MAC;
/// How close to a borderless window's edge (logical px) resizes it.
const RESIZE_PX: f32 = 5.0;
/// Two presses on the title strip this close together maximize.
const DOUBLE_CLICK_S: f32 = 0.4;

/// Wakes the shell from any thread.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// The GPU everything shares: the UI, the compositor, decoders' imports.
pub struct Gpu {
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
}

/// A file dialog the app wants shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileDialog {
    /// Pick media files to import.
    OpenMedia,
    /// Pick font files to add.
    OpenFonts,
    /// Pick colour tables (`.cube`) to add.
    OpenLuts,
    OpenProject,
    SaveProject { default_name: String },
    /// Where to write an export; `extension` without the dot.
    SaveMedia { default_name: String, extension: String },
}

/// One dock surface, as the shell needs to know it.
#[derive(Clone, Debug)]
pub struct SurfaceInfo {
    pub id: SurfaceId,
    pub visible: bool,
    pub floating: bool,
    pub window_size: Vec2,
    pub window_pos: Option<Vec2>,
    pub title: String,
}

/// What the shell needs from an app's dock to give torn-off panels their
/// own windows. Implemented by the app over its `libgui::DockState`.
pub trait DockHost {
    fn set_pointer(&mut self, screen: Vec2, down: bool);
    fn set_pointer_down(&mut self, down: bool);
    fn set_surface_frame(&mut self, id: SurfaceId, origin: Vec2, scale: f32);
    fn update(&mut self);
    fn surfaces(&self) -> Vec<SurfaceInfo>;
    fn close_surface(&mut self, id: SurfaceId);
    fn is_dragging(&self) -> bool;
    fn cancel_drag(&mut self);
    fn needs_frame(&self, id: SurfaceId) -> bool;
}

/// One menu of the system menu bar.
#[derive(Clone, Debug, PartialEq)]
pub struct NativeMenu {
    pub title: String,
    pub entries: Vec<MenuEntry>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MenuEntry {
    /// Choosing it calls [`ShellApp::menu_action`] with `id` — or, with a
    /// `shortcut`, presses that chord in the focused window, so the item
    /// does exactly what its key does (text fields, dialogs and all).
    Item { id: u32, label: String, shortcut: Option<Shortcut>, enabled: bool, checked: bool },
    Separator,
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
/// AppKit's key-equivalent string for a key, if it has one.
fn key_equivalent(key: libgui::Key) -> Option<String> {
    use libgui::Key::*;
    let s = format!("{key:?}");
    Some(match key {
        A | B | C | D | E | F | G | H | I | J | K | L | M | N | O | P | Q | R | S | T | U | V | W | X | Y | Z => s.to_lowercase(),
        Num0 | Num1 | Num2 | Num3 | Num4 | Num5 | Num6 | Num7 | Num8 | Num9 => s[3..].to_string(),
        Comma => ",".into(),
        Period => ".".into(),
        Slash => "/".into(),
        Minus => "-".into(),
        Equal => "=".into(),
        _ => return None,
    })
}

/// Who draws a window's buttons, as the app needs to know to draw its bar.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Chrome {
    /// The OS frames the window.
    #[default]
    Os,
    /// The OS draws its buttons over the bar's left end: keep `inset`
    /// logical px clear (macOS; 0 in full screen, where they are hidden).
    Leading { inset: f32 },
    /// The app draws minimize / maximize / close.
    Drawn { maximized: bool },
}

/// A window button the app drew was pressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowRequest {
    Minimize,
    ToggleMaximize,
    Close,
}

/// Where a window is and how big, as an app saves it to put back later.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WindowGeometry {
    /// Outer top-left, physical screen px (`None` where the OS won't say).
    pub position: Option<(i32, i32)>,
    /// Inner size, logical px.
    pub size: Vec2,
    pub maximized: bool,
}

/// What the shell tells the app about the window being built, and what the
/// app asks of the shell during the frame.
#[derive(Default)]
pub struct ShellCtx {
    menu_bar: bool,
    menu_reachable: bool,
    dialogs: Vec<FileDialog>,
    chrome: Chrome,
    geometry: WindowGeometry,
    menu: Option<Vec<NativeMenu>>,
    windows: Vec<WindowRequest>,
    strip: Option<f32>,
    dark: Option<bool>,
}

impl ShellCtx {
    pub fn file_dialog(&mut self, d: FileDialog) {
        self.dialogs.push(d);
    }

    /// Whether the OS is in dark mode (`None` where it cannot say).
    pub fn system_dark(&self) -> Option<bool> {
        self.dark
    }

    /// How this window is framed.
    pub fn chrome(&self) -> Chrome {
        self.chrome
    }

    /// Where this window is and how big.
    pub fn geometry(&self) -> WindowGeometry {
        self.geometry
    }

    /// The menus belong in the system menu bar ([`ShellCtx::set_menu`]),
    /// not in the window.
    pub fn system_menu(&self) -> bool {
        self.menu_bar
    }

    /// There is a system menu bar to fill ([`ShellCtx::set_menu`]), whether
    /// or not it is on screen now (iPadOS hides it in full screen).
    pub fn has_menu_bar(&self) -> bool {
        self.menu_bar || self.menu_reachable
    }

    /// The system menu bar's menus (macOS; ignored elsewhere). Cheap to call
    /// every frame: the bar is rebuilt only when they change.
    pub fn set_menu(&mut self, menus: Vec<NativeMenu>) {
        self.menu = Some(menus);
    }

    /// Press a window button.
    pub fn window(&mut self, r: WindowRequest) {
        self.windows.push(r);
    }

    /// The height of the strip at the window's top that acts as its title
    /// bar: empty space there moves the window.
    pub fn set_title_strip(&mut self, height: f32) {
        self.strip = Some(height);
    }
}

pub trait ShellApp {
    /// Once, when the GPU is ready.
    fn gpu_ready(&mut self, _gpu: &Gpu, _renderer: &mut libgui_wgpu::Renderer) {}
    /// Every drawn frame of every window, before its UI is built: render and
    /// register the textures the UI will show (each window has its own
    /// renderer).
    fn prepare(&mut self, _gpu: &Gpu, _renderer: &mut libgui_wgpu::Renderer, _surface: SurfaceId) {}
    /// The main window's screen can show things `now` times as bright as
    /// white, and `at_most` when it is dimmer (both 1: no HDR). Whether the
    /// windows are to take pictures with highlights above white: the
    /// surfaces, and the renderers, are then 16-bit float, sRGB-encoded with
    /// white at 1.0 and going on above it. Asked before every frame.
    fn wants_hdr(&mut self, _now: f32, _at_most: f32) -> bool {
        false
    }
    /// `surface`'s window has a new renderer, holding no textures: register
    /// what the old one had, under the same ids.
    fn renderer_replaced(&mut self, _gpu: &Gpu, _renderer: &mut libgui_wgpu::Renderer, _surface: SurfaceId) {}
    /// Build one window's UI. `surface` is `SurfaceId::MAIN` for the main window.
    fn ui(&mut self, ui: &mut Ui, surface: SurfaceId, shell: &mut ShellCtx);
    /// The registered textures whose pictures changed since `surface` last
    /// asked (called once per frame built, after `prepare`): only where
    /// they are shown is repainted. `None`: unknown, every one may have.
    fn textures_changed(&mut self, _surface: SurfaceId) -> Option<Vec<libgui::TextureId>> {
        None
    }
    /// GPU work `prepare` recorded for `surface`'s frame (a monitor's
    /// picture): submitted together with the frame, ahead of it.
    fn commands(&mut self, _surface: SurfaceId) -> Vec<wgpu::CommandBuffer> {
        Vec::new()
    }
    /// True while something changes every frame on its own (playback).
    fn animating(&self) -> bool {
        false
    }
    /// The app is on screen again after being in the background (iPadOS),
    /// where the OS takes away decoder sessions and refuses GPU work:
    /// anything made of either is to be made again.
    fn foregrounded(&mut self) {}
    /// Another app is being used (iPadOS). This one may still be on screen
    /// and running, or on its way to the background; it can be ended from
    /// here without another word.
    fn deactivated(&mut self) {}
    /// The app has just left the screen (iPadOS), and may be suspended, or
    /// ended without another word, once this returns. No GPU work after it.
    fn backgrounded(&mut self) {}
    /// The app is ending; the process may not outlive this call by much.
    fn ending(&mut self) {}
    /// A system menu item without a shortcut was chosen.
    fn menu_action(&mut self, _id: u32) {}
    /// The user answered a [`FileDialog`]; empty when cancelled.
    fn dialog_result(&mut self, _dialog: FileDialog, _paths: Vec<PathBuf>) {}
    /// The app's dock, for tear-off windows. `None`: one window only.
    fn dock(&mut self) -> Option<&mut dyn DockHost> {
        None
    }
}

/// Makes what draws the interface's text from its font file.
pub type MakeRasterizer = fn(&[u8]) -> Box<dyn libgui::FontRasterizer>;

pub struct ShellConfig {
    pub title: String,
    /// Initial window size in logical px (ignored on iPadOS: full screen).
    pub size: Vec2,
    /// Initial outer position, physical px (`None`: the OS decides).
    pub position: Option<(i32, i32)>,
    pub maximized: bool,
    pub theme: Theme,
    pub font: &'static [u8],
    /// What draws text, made from `font`; libgui's own when `None`.
    pub rasterizer: Option<MakeRasterizer>,
    /// The windows' icon, a PNG (Windows and Linux: title bar, taskbar,
    /// switcher). macOS and iPadOS take the bundle's icon instead.
    pub icon_png: Option<&'static [u8]>,
}

impl Default for ShellConfig {
    fn default() -> Self {
        ShellConfig {
            title: "Video Editor".into(),
            size: Vec2::new(1860.0, 1040.0),
            position: None,
            maximized: false,
            theme: Theme::dark(),
            font: DEFAULT_FONT,
            rasterizer: None,
            icon_png: None,
        }
    }
}

/// Messages to the event loop from other threads.
#[derive(Debug)]
pub enum UserEvent {
    Wake,
    /// The iPadOS document picker finished.
    #[allow(dead_code)]
    Picked(FileDialog, Vec<PathBuf>),
}

/// The surface HDR pictures need: 16-bit float, sRGB as ever up to white, and
/// going on above it.
const HDR: (wgpu::TextureFormat, wgpu::SurfaceColorSpace) = (wgpu::TextureFormat::Rgba16Float, wgpu::SurfaceColorSpace::ExtendedSrgb);

/// How many times as bright as white the screen `window` is on can show
/// things: now, and at most (at a lower brightness). 1 and 1 without HDR, or
/// where the OS does not say.
#[cfg(not(target_os = "ios"))]
fn headroom(_window: &Window, surface: &wgpu::Surface, adapter: &wgpu::Adapter) -> (f32, f32) {
    let h = surface.display_hdr_info(adapter).headroom;
    let of = |v: Option<f32>| v.filter(|v| *v > 1.0).unwrap_or(1.0);
    h.map_or((1.0, 1.0), |h| (of(h.current), of(h.potential)))
}

#[cfg(target_os = "ios")]
fn headroom(window: &Window, _surface: &wgpu::Surface, _adapter: &wgpu::Adapter) -> (f32, f32) {
    ios_scene::headroom(window)
}

struct Gfx {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    gpu: Gpu,
}

struct Win {
    window: Arc<Window>,
    /// The surface's usual format, for when HDR is off; and whether it can
    /// be made for HDR, and is.
    plain: (wgpu::TextureFormat, wgpu::SurfaceColorSpace),
    can_hdr: bool,
    hdr: bool,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    renderer: libgui_wgpu::Renderer,
    ui: Ui,
    platform: libgui_winit::PlatformState,
    files: libgui_winit::FileDrop,
    dock_id: SurfaceId,
    last: Instant,
    idle: f32,
    visible: bool,
    /// The app is in the background (iPadOS): nothing is drawn.
    away: bool,
    title: String,
    batches: Vec<Batch>,
    clear: Color,
    /// Woken by another thread: rebuild the UI on the next draw.
    rebuild: bool,
    /// The title strip's height (logical px), as the app last said.
    strip: f32,
    /// How far right the OS's window buttons reach (macOS).
    inset: f32,
    /// The pointer, logical px in the window.
    pointer: Vec2,
    /// The edge a press would resize from (borderless windows).
    resize: Option<ResizeDirection>,
    last_press: Option<Instant>,
    mods: Modifiers,
    /// A key pressed on a menu item's behalf, to release after a frame.
    release: Option<Key>,
    /// When the UI asked for its next frame (an animation, a caret blink).
    wake: Option<Instant>,
    /// The swapchain shows the latest build: nothing to present until the
    /// UI changes or the window is resized.
    presented: bool,
    /// Frames built and presented this second (VE_PROFILE_FPS=1 prints them).
    stats: (u32, u32, Instant),
    /// The picture kept between frames, when the swapchain can be copied
    /// into (else every frame is drawn whole, straight to it).
    canvas: Option<canvas::Canvas>,
    damage: damage::Tracker,
    /// What the next present repaints.
    pending: damage::Damage,
    /// Window areas repainted this second (VE_PROFILE_FPS).
    painted: f64,
    /// The app's commands for the frame being built (see `ShellApp::commands`).
    commands: Vec<wgpu::CommandBuffer>,
    /// Why frames were built this second: rebuild asked (another thread,
    /// an event), the app animating, the dock, libgui (input, a due wake).
    why: [u32; 4],
}

struct Shell<A: ShellApp> {
    cfg: ShellConfig,
    app: A,
    gfx: Option<Gfx>,
    /// Boxed: a draw takes its window out of the map and puts it back, and
    /// a `Win` (with its whole `Ui`) is far too big to copy every frame.
    wins: HashMap<WindowId, Box<Win>>,
    clipboard: Clipboard,
    #[cfg_attr(not(target_os = "ios"), allow(dead_code))]
    proxy: EventLoopProxy<UserEvent>,
    /// Inner minus outer position: what `set_outer_position` has to undo.
    decoration: Vec2,
    /// How many times white the main window's screen shows, and since when
    /// it has; and whether the app wants windows for that.
    headroom: (f32, Instant),
    hdr: bool,
    /// The headroom last printed (`VE_HDR_DEBUG`).
    said: f32,
    left_down: bool,
    /// The system menu bar's menus as last set.
    menu: Vec<NativeMenu>,
    focused: Option<WindowId>,
    exit: bool,
}

/// OS clipboard where there is one in reach (desktop).
struct Clipboard(#[cfg(not(target_os = "ios"))] Option<arboard::Clipboard>);

impl Clipboard {
    fn new() -> Self {
        #[cfg(not(target_os = "ios"))]
        return Clipboard(arboard::Clipboard::new().ok());
        #[cfg(target_os = "ios")]
        Clipboard()
    }
    fn get(&mut self) -> Option<String> {
        #[cfg(not(target_os = "ios"))]
        return self.0.as_mut().and_then(|c| c.get_text().ok());
        #[cfg(target_os = "ios")]
        None
    }
    fn set(&mut self, _text: String) {
        #[cfg(not(target_os = "ios"))]
        if let Some(c) = self.0.as_mut() {
            let _ = c.set_text(_text);
        }
    }
}

fn vec(p: PhysicalPosition<i32>) -> Vec2 {
    Vec2::new(p.x as f32, p.y as f32)
}

/// iOS reports the safe area as the inner size, but the layer covers the
/// screen. On macOS the size comes from AppKit itself (see `macos::backing`).
fn surface_size(w: &Window) -> winit::dpi::PhysicalSize<u32> {
    #[cfg(target_os = "macos")]
    if let Some((x, y, _)) = macos::backing(w) {
        return winit::dpi::PhysicalSize::new(x, y);
    }
    if IOS {
        w.outer_size()
    } else {
        w.inner_size()
    }
}

/// Pixels per logical pixel: AppKit's own on macOS, winit's elsewhere.
fn scale_of(w: &Window) -> f32 {
    #[cfg(target_os = "macos")]
    if let Some((_, _, s)) = macos::backing(w) {
        return s as f32;
    }
    w.scale_factor() as f32
}

/// Top-left of the window's content in screen px: the dock hit-tests there.
/// A PNG as a window icon (RGBA, 8 bits); `None` if it is not one.
fn window_icon(png: &[u8]) -> Option<winit::window::Icon> {
    let mut d = png::Decoder::new(std::io::Cursor::new(png));
    d.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut r = d.read_info().ok()?;
    let mut buf = vec![0; r.output_buffer_size()?];
    let info = r.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba {
        return None;
    }
    buf.truncate(info.buffer_size());
    winit::window::Icon::from_rgba(buf, info.width, info.height).ok()
}

fn content_origin(w: &Window) -> Vec2 {
    let p = if IOS { w.outer_position() } else { w.inner_position() };
    p.map(vec).unwrap_or(Vec2::ZERO)
}

impl<A: ShellApp> Shell<A> {
    fn create_window(&mut self, el: &ActiveEventLoop, dock_id: SurfaceId, title: &str, size: Vec2, inner_pos: Option<Vec2>) -> WindowId {
        let main = dock_id == SurfaceId::MAIN;
        let mut attrs = Window::default_attributes().with_title(title).with_active(main);
        // The app draws the title bar.
        #[cfg(target_os = "macos")]
        {
            use winit::platform::macos::WindowAttributesExtMacOS;
            attrs = attrs.with_titlebar_transparent(true).with_title_hidden(true).with_fullsize_content_view(true);
        }
        if BORDERLESS {
            attrs = attrs.with_decorations(false);
        }
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            attrs = attrs.with_undecorated_shadow(true);
        }
        if !IOS {
            attrs = attrs.with_inner_size(LogicalSize::new(size.x, size.y));
        }
        if let Some(icon) = self.cfg.icon_png.and_then(window_icon) {
            attrs = attrs.with_window_icon(Some(icon));
        }
        if main && !IOS {
            if let Some((x, y)) = self.cfg.position {
                attrs = attrs.with_position(PhysicalPosition::new(x, y));
            }
            attrs = attrs.with_maximized(self.cfg.maximized);
        }
        if let Some(p) = inner_pos {
            let outer = p - self.decoration;
            attrs = attrs.with_position(PhysicalPosition::new(outer.x as i32, outer.y as i32));
        }
        let window = Arc::new(el.create_window(attrs).expect("window"));
        #[cfg(target_os = "ios")]
        ios_scene::window_created(&window);

        if self.gfx.is_none() {
            let instance =
                wgpu::Instance::new(wgpu::InstanceDescriptor::new_with_display_handle(Box::new(el.owned_display_handle())));
            let probe = instance.create_surface(window.clone()).expect("surface");
            let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&probe),
                ..Default::default()
            }))
            .expect("no GPU adapter");
            // 16-bit normalized textures carry 10-bit video to the compositor.
            let features = adapter.features() & wgpu::Features::TEXTURE_FORMAT_16BIT_NORM;
            let desc = wgpu::DeviceDescriptor { required_features: features, required_limits: adapter.limits(), ..Default::default() };
            let (device, queue) = pollster::block_on(adapter.request_device(&desc)).expect("device");
            drop(probe);
            self.gfx = Some(Gfx { instance, adapter, gpu: Gpu { device, queue } });
        }
        let g = self.gfx.as_ref().unwrap();
        let surface = g.instance.create_surface(window.clone()).expect("surface");
        let px = surface_size(&window);
        let mut config = surface.get_default_config(&g.adapter, px.width.max(1), px.height.max(1)).expect("surface config");
        let caps = surface.get_capabilities(&g.adapter);
        config.format = caps.formats.iter().copied().find(|f| !f.is_srgb()).unwrap_or(caps.formats[0]);
        config.present_mode = wgpu::PresentMode::AutoVsync;
        // Repaint only what changed into a kept canvas, then copy it over.
        let keep = caps.usages.contains(wgpu::TextureUsages::COPY_DST);
        if keep {
            config.usage |= wgpu::TextureUsages::COPY_DST;
        }
        let format = config.format;
        let plain = (config.format, config.color_space);
        let can_hdr = caps.format_capabilities.iter().any(|f| f.format == HDR.0 && f.color_spaces.contains(wgpu::SurfaceColorSpaces::EXTENDED_SRGB));
        surface.configure(&g.gpu.device, &config);
        let mut renderer = libgui_wgpu::Renderer::new(&g.gpu.device, &g.gpu.queue, config.format);
        if main {
            self.app.gpu_ready(&g.gpu, &mut renderer);
            if let (Ok(o), Ok(i)) = (window.outer_position(), window.inner_position()) {
                self.decoration = vec(i) - vec(o);
            }
        }

        // Every window has its own `Ui`; secondary ones share the main one's fonts.
        let mut ui = match self.wins.values().find(|w| w.dock_id == SurfaceId::MAIN) {
            Some(m) => Ui::sharing_fonts(self.cfg.theme.clone(), &m.ui),
            None => match self.cfg.rasterizer {
                Some(make) => Ui::with_rasterizer(self.cfg.theme.clone(), make(self.cfg.font)),
                None => Ui::new(self.cfg.theme.clone(), self.cfg.font).expect("font"),
            },
        };
        ui.theme = self.cfg.theme.clone();
        libgui_keymap::Keymap::<u8>::for_current_platform().install(&mut ui);
        ui.reserve(8_000);
        let clear = ui.theme.palette.bg_app;
        let strip = if main { 38.0 } else { ui.theme.tab.height };
        #[cfg(target_os = "macos")]
        let inset = macos::place_traffic_lights(&window, strip as f64);
        #[cfg(not(target_os = "macos"))]
        let inset = 0.0;
        let id = window.id();
        self.wins.insert(
            id,
            Box::new(Win {
                window,
                plain,
                can_hdr,
                hdr: false,
                surface,
                config,
                renderer,
                ui,
                platform: Default::default(),
                files: Default::default(),
                dock_id,
                last: Instant::now(),
                idle: 0.0,
                visible: true,
                away: false,
                title: title.to_string(),
                batches: Vec::new(),
                clear,
                rebuild: true,
                strip,
                inset,
                pointer: Vec2::ZERO,
                resize: None,
                last_press: None,
                mods: Modifiers::NONE,
                release: None,
                wake: None,
                presented: false,
                stats: (0, 0, Instant::now()),
                why: [0; 4],
                canvas: keep.then(|| canvas::Canvas::new(format)),
                damage: damage::Tracker::default(),
                pending: damage::Damage::All,
                painted: 0.0,
                commands: Vec::new(),
            }),
        );
        id
    }

    fn report_frame(&mut self, wid: WindowId) {
        let Some(w) = self.wins.get(&wid) else { return };
        let (id, origin, scale) = (w.dock_id, content_origin(&w.window), w.window.scale_factor() as f32);
        if let Some(d) = self.app.dock() {
            d.set_surface_frame(id, origin, scale);
        }
    }

    /// Make the OS windows match the dock: create, destroy, move, show, hide.
    fn sync_windows(&mut self, el: &ActiveEventLoop) {
        if IOS {
            return; // one window; panels float inside it
        }
        let Some(surfaces) = self.app.dock().map(|d| d.surfaces()) else { return };
        self.wins.retain(|_, w| surfaces.iter().any(|s| s.id == w.dock_id));
        // A torn-off tab gets a window once it is actually visible (dropped
        // on the desktop), not while it hovers over drop targets.
        let missing: Vec<SurfaceInfo> = surfaces
            .iter()
            .filter(|s| s.visible && !self.wins.values().any(|w| w.dock_id == s.id))
            .cloned()
            .collect();
        for s in missing {
            let wid = self.create_window(el, s.id, &s.title, s.window_size, s.window_pos);
            self.report_frame(wid);
            self.draw(wid);
        }
        for w in self.wins.values_mut() {
            let Some(s) = surfaces.iter().find(|s| s.id == w.dock_id) else { continue };
            if let Some(p) = s.window_pos {
                let outer = p - self.decoration;
                w.window.set_outer_position(PhysicalPosition::new(outer.x.round() as i32, outer.y.round() as i32));
            }
            if s.visible != w.visible {
                w.visible = s.visible;
                w.window.set_visible(s.visible);
            }
            if w.dock_id != SurfaceId::MAIN && s.title != w.title {
                w.title = s.title.clone();
                w.window.set_title(&s.title);
            }
        }
        let ids: Vec<WindowId> = self.wins.keys().copied().collect();
        for wid in ids {
            self.report_frame(wid);
        }
    }

    fn draw(&mut self, wid: WindowId) {
        if self.wins.get(&wid).is_some_and(|w| w.away) {
            return;
        }
        let Some(mut w) = self.wins.remove(&wid) else { return };
        let Some(g) = self.gfx.as_ref() else {
            self.wins.insert(wid, w);
            return;
        };
        // A window for HDR while the app wants one, and a plain one otherwise:
        // it takes twice the memory, and more power.
        if w.dock_id == SurfaceId::MAIN {
            let (now, most) = if w.can_hdr { headroom(&w.window, &w.surface, &g.adapter) } else { (1.0, 1.0) };
            if (now - self.headroom.0).abs() > 0.02 {
                self.headroom = (now, Instant::now());
                w.rebuild = true;
            }
            let want = self.app.wants_hdr(now, most);
            if (want != self.hdr || (now - self.said).abs() > 0.02) && std::env::var_os("VE_HDR_DEBUG").is_some() {
                self.said = now;
                eprintln!("[hdr] {}: {now:.2} of {most:.2} times white", if want { "on" } else { "off" });
            }
            self.hdr = want;
        }
        if (self.hdr && w.can_hdr) != w.hdr {
            w.hdr = !w.hdr;
            (w.config.format, w.config.color_space) = if w.hdr { HDR } else { w.plain };
            w.surface.configure(&g.gpu.device, &w.config);
            w.renderer = libgui_wgpu::Renderer::new(&g.gpu.device, &g.gpu.queue, w.config.format);
            self.app.renderer_replaced(&g.gpu, &mut w.renderer, w.dock_id);
            w.canvas = w.canvas.is_some().then(|| canvas::Canvas::new(w.config.format));
            w.presented = false;
            w.pending = damage::Damage::All;
            w.rebuild = true;
            self.headroom.1 = Instant::now();
        }
        let px = surface_size(&w.window);
        if px.width.max(1) != w.config.width || px.height.max(1) != w.config.height {
            w.config.width = px.width.max(1);
            w.config.height = px.height.max(1);
            w.surface.configure(&g.gpu.device, &w.config);
            w.presented = false;
            w.rebuild = true;
        }
        let now = Instant::now();
        w.idle += (now - w.last).as_secs_f32();
        w.last = now;
        let scale = scale_of(&w.window);
        let info = FrameInfo {
            screen_size: Vec2::new(w.config.width as f32 / scale, w.config.height as f32 / scale),
            scale,
            dt: w.idle,
        };

        let dock_wants = self.app.dock().is_some_and(|d| d.needs_frame(w.dock_id));
        let mut platform = PlatformOutput::default();
        // iPadOS in a window: its buttons over the bar's left end, and the
        // system's menu bar above. In full screen neither shows.
        #[cfg(target_os = "ios")]
        let (windowed, menu_reachable) = (ios_menu::windowed(&w.window), ios_menu::available());
        #[cfg(not(target_os = "ios"))]
        let (windowed, menu_reachable): (Option<f32>, bool) = (None, false);
        let chrome = if IOS {
            windowed.map_or(Chrome::Os, |inset| Chrome::Leading { inset })
        } else if MAC {
            Chrome::Leading { inset: if w.window.fullscreen().is_some() { 0.0 } else { w.inset } }
        } else {
            Chrome::Drawn { maximized: w.window.is_maximized() }
        };
        let geometry = WindowGeometry {
            position: w.window.outer_position().ok().map(|p| (p.x, p.y)),
            size: Vec2::new(w.config.width as f32 / scale, w.config.height as f32 / scale),
            maximized: w.window.is_maximized(),
        };
        let dark = w.window.theme().map(|t| t == winit::window::Theme::Dark);
        let mut ctx = ShellCtx { chrome, geometry, dark, menu_bar: MAC || windowed.is_some(), menu_reachable, ..ShellCtx::default() };
        let (rebuild, animating) = (w.rebuild, self.app.animating());
        // A wake the UI asked for has come: build, whatever libgui's own
        // clock says. (The two measure from slightly different moments; if
        // they disagreed, the event loop would ask for this frame again and
        // again, spinning a core, until libgui's clock caught up.)
        let due = w.wake.is_some_and(|t| t <= now);
        if rebuild || animating || dock_wants || due || w.ui.needs_frame_for(&info, w.idle) {
            w.stats.0 += 1;
            let k = if rebuild { 0 } else if animating { 1 } else if dock_wants { 2 } else { 3 };
            w.why[k] += 1;
            w.idle = 0.0;
            w.rebuild = false;
            self.app.prepare(&g.gpu, &mut w.renderer, w.dock_id);
            w.ui.begin_frame(info);
            self.app.ui(&mut w.ui, w.dock_id, &mut ctx);
            let out = w.ui.end_frame();
            platform = out.platform.clone();
            w.clear = out.clear_color;
            w.renderer.prepare(&out);
            w.batches.clear();
            w.batches.extend_from_slice(&out.draw.batches);
            w.wake = platform.repaint_after.map(|s| now + std::time::Duration::from_secs_f32(s.max(0.0)));
            // An HDR screen makes room above white bit by bit once something
            // asks for it: follow it there.
            if w.hdr && w.dock_id == SurfaceId::MAIN && self.headroom.1.elapsed().as_secs_f32() < 3.0 {
                let soon = now + std::time::Duration::from_millis(100);
                w.wake = Some(w.wake.map_or(soon, |t| t.min(soon)));
            }
            w.commands.extend(self.app.commands(w.dock_id));
            let changed = self.app.textures_changed(w.dock_id);
            let c = w.clear;
            let d = w.damage.diff(&out.draw.instances, &out.draw.batches, changed.as_deref(), (w.config.width, w.config.height), scale, [c.r, c.g, c.b, 1.0]);
            // A build that was never presented left its damage unpainted.
            w.pending = if w.presented { d } else { damage::Damage::All };
            // Built, and nothing on screen differs: no GPU work at all.
            w.presented = w.presented && w.pending == damage::Damage::Nothing;
        }
        if w.presented {
            // Nothing changed since the last present: no GPU work at all
            // (but what the app recorded, should it have).
            if !w.commands.is_empty() {
                g.gpu.queue.submit(w.commands.drain(..));
            }
            self.wins.insert(wid, w);
            return;
        }

        let frame = match w.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f) | wgpu::CurrentSurfaceTexture::Suboptimal(f) => Some(f),
            _ => {
                w.surface.configure(&g.gpu.device, &w.config);
                w.pending = damage::Damage::All;
                None
            }
        };
        if let Some(frame) = frame {
            let mut enc = g.gpu.device.create_command_encoder(&Default::default());
            let c = w.clear;
            let damage = std::mem::replace(&mut w.pending, damage::Damage::Nothing);
            if std::env::var_os("VE_DAMAGE_DEBUG").is_some() {
                eprintln!("[damage] {:?} of {}x{}", damage, w.config.width, w.config.height);
            }
            w.painted += match &damage {
                damage::Damage::Rects(r) => r.iter().map(|r| ((r[2] - r[0]) as u64 * (r[3] - r[1]) as u64) as f64).sum::<f64>() / (w.config.width as f64 * w.config.height as f64),
                _ => 1.0,
            };
            if let Some(canvas) = w.canvas.as_mut() {
                canvas.paint(&g.gpu.device, &mut enc, &mut w.renderer, &w.batches, &damage, &w.damage, [c.r, c.g, c.b, 1.0], (w.config.width, w.config.height), &frame.texture);
            } else {
                let view = frame.texture.create_view(&Default::default());
                let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("ui"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color { r: c.r as f64, g: c.g as f64, b: c.b as f64, a: 1.0 }),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                w.renderer.render_batches(&mut pass, &w.batches);
            }
            g.gpu.queue.submit(w.commands.drain(..).chain([enc.finish()]));
            w.window.pre_present_notify();
            g.gpu.queue.present(frame);
            w.presented = true;
            w.stats.1 += 1;
            if w.stats.2.elapsed().as_secs_f32() >= 1.0 {
                if std::env::var_os("VE_PROFILE_FPS").is_some() {
                    let secs = w.stats.2.elapsed().as_secs_f64();
                    let cpu = cpu_seconds();
                    let used = PROFILE_CPU.with(|c| cpu - c.replace(cpu));
                    let [r, a, d, l] = w.why;
                    eprintln!(
                        "[fps] window {:?}: {} built (rebuild {r}, animating {a}, dock {d}, ui {l}), {} presented ({:.0}% of the window repainted each), process {:.0}% CPU, peak {:.0} MB",
                        w.dock_id, w.stats.0, w.stats.1, 100.0 * w.painted / w.stats.1.max(1) as f64, used / secs * 100.0, peak_mb()
                    );
                    w.why = [0; 4];
                }
                w.stats = (0, 0, Instant::now());
                w.painted = 0.0;
            }
        }
        // An output from a frame that was only re-presented is ignored.
        w.platform.apply(&w.window, &platform);
        if let Some(dir) = w.resize {
            w.window.set_cursor(resize_cursor(dir));
        }
        if let Some(key) = w.release.take() {
            w.ui.push(InputEvent::Key { key, pressed: false, repeat: false });
            w.ui.push(InputEvent::ModifiersChanged(w.mods));
            w.rebuild = true;
        }
        if let Some(text) = platform.copied_text {
            self.clipboard.set(text);
        }
        if platform.paste_requested {
            if let Some(text) = self.clipboard.get() {
                w.ui.push(InputEvent::Paste(text));
            }
        }
        if let Some(h) = ctx.strip.filter(|h| *h != w.strip) {
            w.strip = h;
            #[cfg(target_os = "macos")]
            {
                w.inset = macos::place_traffic_lights(&w.window, h as f64);
            }
        }
        let dock_id = w.dock_id;
        for r in &ctx.windows {
            match r {
                WindowRequest::Minimize => w.window.set_minimized(true),
                WindowRequest::ToggleMaximize => w.window.set_maximized(!w.window.is_maximized()),
                WindowRequest::Close => {}
            }
        }
        self.wins.insert(wid, w);
        if ctx.windows.contains(&WindowRequest::Close) {
            self.close(dock_id);
        }
        if let Some(menus) = ctx.menu.filter(|m| *m != self.menu) {
            #[cfg(target_os = "macos")]
            macos::set_menu(&self.cfg.title, &menus);
            #[cfg(target_os = "ios")]
            ios_menu::set(&menus);
            self.menu = menus;
        }
        for d in ctx.dialogs {
            self.show_dialog(d);
        }
    }

    /// A window's close button: the main window quits; a torn-off one gives
    /// its panels back to the main window.
    fn close(&mut self, dock_id: SurfaceId) {
        if dock_id == SurfaceId::MAIN {
            self.exit = true;
        } else if let Some(d) = self.app.dock() {
            d.close_surface(dock_id);
        }
    }

    /// System menu items chosen since last time: an item with a shortcut
    /// presses it in the focused window; the rest go to the app.
    fn menu_chosen(&mut self, el: &ActiveEventLoop) {
        #[cfg(target_os = "ios")]
        let chosen = ios_menu::take_chosen();
        #[cfg(target_os = "macos")]
        let chosen = macos::take_chosen();
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        let chosen: Vec<u32> = Vec::new();
        for id in chosen {
            #[cfg(target_os = "macos")]
            if id == macos::QUIT {
                el.exit();
                return;
            }
            let shortcut = self.menu.iter().flat_map(|m| &m.entries).find_map(|e| match e {
                MenuEntry::Item { id: i, shortcut, .. } if *i == id => Some(*shortcut),
                _ => None,
            });
            match shortcut.flatten() {
                Some(sc) => {
                    let main = self.wins.iter().find(|(_, w)| w.dock_id == SurfaceId::MAIN).map(|(id, _)| *id);
                    let target = self.focused.filter(|id| self.wins.contains_key(id)).or(main);
                    if let Some(w) = target.and_then(|id| self.wins.get_mut(&id)) {
                        w.ui.push(InputEvent::ModifiersChanged(sc.mods));
                        w.ui.push(InputEvent::Key { key: sc.key, pressed: true, repeat: false });
                        w.release = Some(sc.key);
                        w.rebuild = true;
                        w.window.request_redraw();
                    }
                }
                None => self.app.menu_action(id),
            }
        }
        let _ = el;
    }

    /// Desktop: a native dialog, answered at once. iPadOS: the document
    /// picker, answered later through `UserEvent::Picked`.
    fn show_dialog(&mut self, d: FileDialog) {
        #[cfg(not(target_os = "ios"))]
        {
            let media = ["mov", "mp4", "m4v", "mkv", "mxf", "avi", "webm", "mts", "wav", "aif", "aiff", "mp3", "m4a", "flac", "png", "jpg", "jpeg", "srt", "vtt", "otio", "fcpxml", "xml", "edl"];
            let paths: Vec<PathBuf> = match &d {
                FileDialog::OpenMedia => {
                    rfd::FileDialog::new().set_title("Import Media").add_filter("Media", &media).pick_files().unwrap_or_default()
                }
                FileDialog::OpenFonts => {
                    rfd::FileDialog::new().set_title("Add Fonts").add_filter("Fonts", &["ttf", "otf", "ttc", "otc"]).pick_files().unwrap_or_default()
                }
                FileDialog::OpenLuts => rfd::FileDialog::new().set_title("Add LUTs").add_filter("LUTs", &["cube"]).pick_files().unwrap_or_default(),
                FileDialog::OpenProject => rfd::FileDialog::new()
                    .set_title("Open Project")
                    .add_filter("Project", &["veproj"])
                    .pick_file()
                    .into_iter()
                    .collect(),
                FileDialog::SaveMedia { default_name, extension } => rfd::FileDialog::new()
                    .set_title("Export")
                    .add_filter(match extension.as_str() { "srt" | "vtt" => "Captions", "otio" | "fcpxml" | "xml" | "edl" => "Timeline", _ => "Movie" }, &[extension.as_str()])
                    .set_file_name(default_name)
                    .save_file()
                    .into_iter()
                    .collect(),
                FileDialog::SaveProject { default_name } => rfd::FileDialog::new()
                    .set_title("Save Project")
                    .add_filter("Project", &["veproj"])
                    .set_file_name(default_name)
                    .save_file()
                    .into_iter()
                    .collect(),
            };
            self.app.dialog_result(d, paths);
        }
        #[cfg(target_os = "ios")]
        {
            let window = self.wins.values().find(|w| w.dock_id == SurfaceId::MAIN).map(|w| w.window.clone());
            if let Some(window) = window {
                ios_picker::present(&window, d, self.proxy.clone());
            }
        }
    }
}

impl<A: ShellApp> ApplicationHandler<UserEvent> for Shell<A> {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.wins.is_empty() {
            let title = self.cfg.title.clone();
            let size = self.cfg.size;
            self.create_window(el, SurfaceId::MAIN, &title, size, None);
            #[cfg(target_os = "ios")]
            {
                let p = self.proxy.clone();
                ios_menu::install(Arc::new(move || {
                    let _ = p.send_event(UserEvent::Wake);
                }));
            }
        }
    }

    fn user_event(&mut self, el: &ActiveEventLoop, event: UserEvent) {
        self.menu_chosen(el);
        match event {
            UserEvent::Wake => {}
            UserEvent::Picked(d, paths) => self.app.dialog_result(d, paths),
        }
        // News from another thread: the UI must be rebuilt, not just
        // re-presented. (libgui's own repaint request only counts mid-frame.)
        for w in self.wins.values_mut() {
            w.rebuild = true;
            w.window.request_redraw();
        }
    }

    fn window_event(&mut self, _el: &ActiveEventLoop, wid: WindowId, event: WindowEvent) {
        let dragging_tab = self.app.dock().is_some_and(|d| d.is_dragging());
        let Some(w) = self.wins.get_mut(&wid) else { return };
        match &event {
            WindowEvent::CursorMoved { position, .. } => {
                let scale = w.window.scale_factor() as f32;
                w.pointer = Vec2::new(position.x as f32 / scale, position.y as f32 / scale);
                if BORDERLESS {
                    let resize = edge(&w.window, w.pointer);
                    if resize != w.resize {
                        w.resize = resize;
                        if let Some(dir) = resize {
                            w.window.set_cursor(resize_cursor(dir));
                        }
                    }
                }
            }
            WindowEvent::ModifiersChanged(m) => {
                let s = m.state();
                w.mods = Modifiers { shift: s.shift_key(), ctrl: s.control_key(), alt: s.alt_key(), logo: s.super_key() };
            }
            WindowEvent::Focused(true) => self.focused = Some(wid),
            // The title bar is the app's: a press on its empty space moves
            // the window (double: maximizes), one on a borderless window's
            // edge resizes it. Neither reaches the UI.
            WindowEvent::MouseInput { state: ElementState::Pressed, button: MouseButton::Left, .. } if !IOS && !dragging_tab => {
                if let Some(dir) = w.resize {
                    let _ = w.window.drag_resize_window(dir);
                    return;
                }
                if w.pointer.y < w.strip && w.ui.hit_test(w.pointer).is_none() {
                    let now = Instant::now();
                    let double = w.last_press.is_some_and(|t| (now - t).as_secs_f32() < DOUBLE_CLICK_S);
                    w.last_press = if double { None } else { Some(now) };
                    if double {
                        w.window.set_maximized(!w.window.is_maximized());
                    } else {
                        let _ = w.window.drag_window();
                    }
                    return;
                }
            }
            _ => {}
        }
        if !w.files.push_window_event(&mut w.ui, &event) {
            libgui_winit::push_window_event(&mut w.ui, &event, w.window.scale_factor());
        }
        let dock_id = w.dock_id;
        let origin = w.window.inner_position().ok().map(vec);
        // iPadOS: off screen, no drawing (GPU work is refused there, and what
        // it would have drawn is lost); back on it, everything again.
        if IOS {
            if let WindowEvent::Occluded(away) = event {
                w.away = away;
                if away {
                    self.app.backgrounded();
                } else {
                    w.damage = Default::default();
                    if let Some(c) = &mut w.canvas {
                        c.forget();
                    }
                    w.presented = false;
                    self.app.foregrounded();
                }
            }
        }
        let Some(w) = self.wins.get_mut(&wid) else { return };
        match event {
            WindowEvent::CloseRequested => self.close(dock_id),
            // Back from Mission Control, Exposé or another Space too: redraw
            // at whatever size the window really is now.
            WindowEvent::Resized(_)
            | WindowEvent::ScaleFactorChanged { .. }
            | WindowEvent::Focused(_)
            | WindowEvent::Occluded(false)
            | WindowEvent::ThemeChanged(_) => {
                // AppKit puts the traffic lights back on these.
                #[cfg(target_os = "macos")]
                {
                    w.inset = macos::place_traffic_lights(&w.window, w.strip as f64);
                }
                // Rebuilt, not just re-presented: the size, scale or theme
                // the last build used may be stale.
                w.rebuild = true;
                w.window.request_redraw();
            }
            WindowEvent::RedrawRequested => self.draw(wid),
            WindowEvent::CursorMoved { position, .. } => {
                // The dock hit-tests in screen coordinates: during a tab drag
                // the source window keeps receiving moves outside its bounds.
                if let Some(o) = origin {
                    let screen = o + Vec2::new(position.x as f32, position.y as f32);
                    let down = self.left_down;
                    if let Some(d) = self.app.dock() {
                        d.set_pointer(screen, down);
                    }
                }
            }
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                let down = state == ElementState::Pressed;
                if let Some(d) = self.app.dock() {
                    if down && d.is_dragging() {
                        d.cancel_drag(); // a press while "dragging" means a missed release
                    }
                    d.set_pointer_down(down);
                }
                self.left_down = down;
                if !down {
                    // A drag may end over another window: release everywhere.
                    let up = InputEvent::PointerButton { button: PointerButton::Primary, pressed: false };
                    for (id, other) in self.wins.iter_mut() {
                        if *id != wid {
                            other.ui.push(up.clone());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// (iOS: the app resigned active. Desktops never send it.)
    fn suspended(&mut self, _el: &ActiveEventLoop) {
        self.app.deactivated();
    }

    fn exiting(&mut self, _el: &ActiveEventLoop) {
        self.app.ending();
    }

    fn device_event(&mut self, _el: &ActiveEventLoop, _id: winit::event::DeviceId, event: winit::event::DeviceEvent) {
        for w in self.wins.values_mut() {
            libgui_winit::push_device_event(&mut w.ui, &event);
        }
    }

    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        if self.exit {
            el.exit();
            return;
        }
        if self.gfx.is_none() {
            return;
        }
        if let Some(d) = self.app.dock() {
            d.update();
        }
        self.sync_windows(el);
        // Draw only windows with something to show: input, a due animation,
        // playback, the dock, news from another thread, or a new size. An
        // idle editor sleeps until one of those arrives.
        let now = Instant::now();
        let animating = self.app.animating();
        let mut next: Option<Instant> = None;
        let ids: Vec<WindowId> = self.wins.keys().copied().collect();
        for wid in ids {
            let dock_wants = self.app.dock().is_some_and(|d| self.wins.get(&wid).is_some_and(|w| d.needs_frame(w.dock_id)));
            let Some(w) = self.wins.get(&wid) else { continue };
            if !w.visible || w.away {
                continue;
            }
            let scale = w.window.scale_factor() as f32;
            let px = surface_size(&w.window);
            let info = FrameInfo {
                screen_size: Vec2::new(px.width.max(1) as f32 / scale, px.height.max(1) as f32 / scale),
                scale,
                dt: 0.0,
            };
            let idle = w.idle + (now - w.last).as_secs_f32();
            let due = w.wake.is_some_and(|t| t <= now);
            if animating || dock_wants || w.rebuild || due || !w.presented || w.release.is_some() || w.ui.needs_frame_for(&info, idle) {
                w.window.request_redraw();
            } else if let Some(t) = w.wake {
                next = Some(next.map_or(t, |n| n.min(t)));
            }
        }
        el.set_control_flow(match next {
            Some(t) => ControlFlow::WaitUntil(t),
            None => ControlFlow::Wait,
        });
    }
}

/// The edge of a borderless window under `p` (logical px), if any.
fn edge(window: &Window, p: Vec2) -> Option<ResizeDirection> {
    if window.is_maximized() || window.fullscreen().is_some() {
        return None;
    }
    let scale = window.scale_factor() as f32;
    let size = window.inner_size();
    let (w, h) = (size.width as f32 / scale, size.height as f32 / scale);
    let (l, r, t, b) = (p.x < RESIZE_PX, p.x > w - RESIZE_PX, p.y < RESIZE_PX, p.y > h - RESIZE_PX);
    Some(match (l, r, t, b) {
        (true, _, true, _) => ResizeDirection::NorthWest,
        (_, true, true, _) => ResizeDirection::NorthEast,
        (true, _, _, true) => ResizeDirection::SouthWest,
        (_, true, _, true) => ResizeDirection::SouthEast,
        (true, ..) => ResizeDirection::West,
        (_, true, ..) => ResizeDirection::East,
        (_, _, true, _) => ResizeDirection::North,
        (_, _, _, true) => ResizeDirection::South,
        _ => return None,
    })
}

fn resize_cursor(dir: ResizeDirection) -> CursorIcon {
    match dir {
        ResizeDirection::East | ResizeDirection::West => CursorIcon::EwResize,
        ResizeDirection::North | ResizeDirection::South => CursorIcon::NsResize,
        ResizeDirection::NorthEast | ResizeDirection::SouthWest => CursorIcon::NeswResize,
        ResizeDirection::NorthWest | ResizeDirection::SouthEast => CursorIcon::NwseResize,
    }
}

/// Run until the main window closes. `make_app` receives the [`Waker`] other
/// threads use to wake the UI. Never returns on iPadOS.
pub fn run<A: ShellApp + 'static>(cfg: ShellConfig, make_app: impl FnOnce(Waker) -> A) {
    #[cfg(target_os = "ios")]
    ios_scene::register();
    let el = EventLoop::<UserEvent>::with_user_event().build().expect("event loop");
    let proxy = el.create_proxy();
    let p = proxy.clone();
    let waker: Waker = Arc::new(move || {
        let _ = p.send_event(UserEvent::Wake);
    });
    #[cfg(target_os = "macos")]
    macos::install(waker.clone());
    let mut shell = Shell {
        app: make_app(waker),
        cfg,
        gfx: None,
        wins: HashMap::new(),
        clipboard: Clipboard::new(),
        proxy,
        decoration: Vec2::ZERO,
        headroom: (1.0, Instant::now()),
        hdr: false,
        said: 0.0,
        left_down: false,
        menu: Vec::new(),
        focused: None,
        exit: false,
    };
    el.run_app(&mut shell).expect("event loop");
}

thread_local! {
    /// Process CPU seconds at the last profile line.
    static PROFILE_CPU: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
}

/// The most memory the process has held, MB.
fn peak_mb() -> f64 {
    #[cfg(unix)]
    unsafe {
        let mut u: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut u);
        // Bytes on Apple, kilobytes elsewhere.
        let b = if cfg!(target_vendor = "apple") { u.ru_maxrss as f64 } else { u.ru_maxrss as f64 * 1024.0 };
        b / 1_048_576.0
    }
    #[cfg(not(unix))]
    0.0
}

/// CPU time the whole process has used (every thread), seconds.
fn cpu_seconds() -> f64 {
    #[cfg(unix)]
    unsafe {
        let mut u: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut u);
        let tv = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
        tv(u.ru_utime) + tv(u.ru_stime)
    }
    #[cfg(not(unix))]
    0.0
}

#[cfg(test)]
mod icon_tests {
    /// The icon the desktop app ships decodes to a window icon (every size).
    #[test]
    fn shipped_icon_pngs_decode() {
        for n in [16, 32, 48, 256] {
            let path = format!("{}/../../apps/editor_desktop/icons/video-editor-{n}.png", env!("CARGO_MANIFEST_DIR"));
            let png = std::fs::read(&path).unwrap();
            assert!(super::window_icon(&png).is_some(), "{path}");
        }
        assert!(super::window_icon(b"not a png").is_none());
    }
}
