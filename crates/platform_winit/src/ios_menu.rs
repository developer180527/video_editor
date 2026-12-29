//! iPadOS 26 and later: the menus in the system menu bar — shown over a
//! windowed app, and in full screen when pulled down from the top edge (or
//! with the pointer). Items with a shortcut are key commands, which also
//! bring those shortcuts to hardware keyboards.
//!
//! Older systems have no menu bar; there the menus stay in the window.

use std::cell::RefCell;
use std::sync::Mutex;

use block2::RcBlock;
use objc2::runtime::{AnyClass, AnyObject, Bool, Imp, Sel};
use objc2::{class, msg_send, sel, Encoding};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

use crate::{MenuEntry, NativeMenu, Waker};

/// Items chosen since the shell last looked (by id), and how to wake it.
static CHOSEN: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static WAKER: Mutex<Option<Waker>> = Mutex::new(None);

thread_local! {
    static MENUS: RefCell<Vec<NativeMenu>> = const { RefCell::new(Vec::new()) };
    /// The layout guide that keeps clear of the window's buttons.
    static GUIDE: RefCell<Option<(usize, usize)>> = const { RefCell::new(None) };
}

type Obj = *mut AnyObject;

fn string(s: &str) -> Obj {
    let c = std::ffi::CString::new(s.replace('\0', "")).unwrap();
    unsafe { msg_send![class!(NSString), stringWithUTF8String: c.as_ptr()] }
}

fn array(items: &[Obj]) -> Obj {
    unsafe { msg_send![class!(NSArray), arrayWithObjects: items.as_ptr(), count: items.len()] }
}

/// Whether this system has a menu bar for apps.
pub fn available() -> bool {
    AnyClass::get("UIMainMenuSystem").is_some()
}

pub fn take_chosen() -> Vec<u32> {
    std::mem::take(&mut *CHOSEN.lock().unwrap())
}

fn choose(id: u32) {
    CHOSEN.lock().unwrap().push(id);
    if let Some(w) = WAKER.lock().unwrap().as_ref() {
        w();
    }
}

extern "C" fn command(_this: Obj, _sel: Sel, cmd: Obj) {
    unsafe {
        let id: Obj = msg_send![cmd, propertyList];
        if !id.is_null() {
            let n: u32 = msg_send![id, unsignedIntValue];
            choose(n);
        }
    }
}

/// Build the menu bar from our menus from now on. Call once, on the main thread.
pub fn install(waker: Waker) {
    *WAKER.lock().unwrap() = Some(waker);
    if !available() {
        return;
    }
    unsafe {
        // Key commands go up the responder chain, which ends at the application.
        extern "C" {
            fn class_addMethod(cls: *const AnyClass, name: Sel, imp: Imp, types: *const std::ffi::c_char) -> Bool;
        }
        let imp: extern "C" fn(Obj, Sel, Obj) = command;
        class_addMethod(class!(UIApplication), sel!(veMenuCommand:), std::mem::transmute::<extern "C" fn(Obj, Sel, Obj), Imp>(imp), c"v@:@".as_ptr());
        let config: Obj = msg_send![class!(UIMainMenuSystemConfiguration), new];
        // Groups whose items the editor has itself, or has no use for.
        let removed = 1isize;
        let _: () = msg_send![config, setNewScenePreference: removed];
        let _: () = msg_send![config, setDocumentPreference: removed];
        let _: () = msg_send![config, setPrintingPreference: removed];
        let _: () = msg_send![config, setFindingPreference: removed];
        let _: () = msg_send![config, setToolbarPreference: removed];
        let _: () = msg_send![config, setSidebarPreference: removed];
        let _: () = msg_send![config, setInspectorPreference: removed];
        let _: () = msg_send![config, setTextFormattingPreference: removed];
        let handler = RcBlock::new(|builder: Obj| build(builder));
        let system: Obj = msg_send![class!(UIMainMenuSystem), sharedSystem];
        let _: () = msg_send![system, setBuildConfiguration: config, buildHandler: &*handler];
    }
}

/// Show `menus` (the bar is rebuilt when UIKit next needs it).
pub fn set(menus: &[NativeMenu]) {
    MENUS.with(|m| *m.borrow_mut() = menus.to_vec());
    if available() {
        unsafe {
            let system: Obj = msg_send![class!(UIMainMenuSystem), sharedSystem];
            let _: () = msg_send![system, setNeedsRebuild];
        }
    }
}

fn build(builder: Obj) {
    let menus = MENUS.with(|m| m.borrow().clone());
    unsafe {
        // Ours, under the same names, in their place.
        for id in ["com.apple.menu.preferences", "com.apple.menu.file", "com.apple.menu.edit", "com.apple.menu.format", "com.apple.menu.view"] {
            let id = string(id);
            let there: Obj = msg_send![builder, menuForIdentifier: id];
            if !there.is_null() {
                let _: () = msg_send![builder, removeMenuForIdentifier: id];
            }
        }
        let mut after = string("com.apple.menu.application");
        for (i, m) in menus.iter().enumerate() {
            let name = format!("ve.menu.{i}");
            // UIKit refuses a whole menu when one of its shortcuts is taken
            // (by the system's own items): then it goes in without them.
            for keys in [true, false] {
                let menu = menu(&m.title, &name, 0, &groups(m, &name, keys));
                let _: () = msg_send![builder, insertSiblingMenu: menu, afterMenuForIdentifier: after];
                let there: Obj = msg_send![builder, menuForIdentifier: string(&name)];
                if !there.is_null() {
                    after = string(&name);
                    break;
                }
            }
        }
    }
}

/// `m`'s items, in an inline group between each two separators.
fn groups(m: &NativeMenu, name: &str, keys: bool) -> Vec<Obj> {
    m.entries
        .split(|e| matches!(e, MenuEntry::Separator))
        .filter(|g| !g.is_empty())
        .enumerate()
        .map(|(k, g)| {
            let items: Vec<Obj> = g.iter().filter_map(|e| item(e, keys)).collect();
            unsafe { menu("", &format!("{name}.{k}"), 1, &items) } // UIMenuOptionsDisplayInline
        })
        .collect()
}

unsafe fn menu(title: &str, id: &str, options: usize, children: &[Obj]) -> Obj {
    let none: Obj = std::ptr::null_mut();
    unsafe { msg_send![class!(UIMenu), menuWithTitle: string(title), image: none, identifier: string(id), options: options, children: array(children)] }
}

fn item(e: &MenuEntry, keys: bool) -> Option<Obj> {
    let MenuEntry::Item { id, label, shortcut, enabled, checked } = e else { return None };
    let none: Obj = std::ptr::null_mut();
    unsafe {
        let tag: Obj = msg_send![class!(NSNumber), numberWithUnsignedInt: *id];
        // As on the Mac: only chords with ⌘, or typing would be taken.
        let chord = shortcut.filter(|s| keys && s.mods.logo).and_then(|s| crate::key_equivalent(s.key).map(|k| (k, s.mods)));
        let cmd: Obj = match chord {
            Some((k, m)) => {
                let mut flags = 1isize << 20; // UIKeyModifierCommand
                flags |= if m.shift { 1 << 17 } else { 0 };
                flags |= if m.ctrl { 1 << 18 } else { 0 };
                flags |= if m.alt { 1 << 19 } else { 0 };
                msg_send![class!(UIKeyCommand), commandWithTitle: string(label), image: none, action: sel!(veMenuCommand:), input: string(&k), modifierFlags: flags, propertyList: tag]
            }
            None => msg_send![class!(UICommand), commandWithTitle: string(label), image: none, action: sel!(veMenuCommand:), propertyList: tag],
        };
        if !*enabled {
            let _: () = msg_send![cmd, setAttributes: 1usize]; // UIMenuElementAttributesDisabled
        }
        if *checked {
            let _: () = msg_send![cmd, setState: 1isize]; // UIMenuElementStateOn
        }
        Some(cmd)
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Bounds([f64; 4]);
unsafe impl objc2::Encode for Bounds {
    const ENCODING: Encoding = Encoding::Struct(
        "CGRect",
        &[Encoding::Struct("CGPoint", &[Encoding::Double, Encoding::Double]), Encoding::Struct("CGSize", &[Encoding::Double, Encoding::Double])],
    );
}

/// In a window rather than full screen (iPadOS 26 and later): how much of
/// the top left the window's buttons take, in points. `None` in full screen.
pub fn windowed(window: &Window) -> Option<f32> {
    if !available() {
        return None;
    }
    let RawWindowHandle::UiKit(h) = window.window_handle().ok()?.as_raw() else { return None };
    let view = h.ui_view.as_ptr() as Obj;
    unsafe {
        let win: Obj = msg_send![view, window];
        if win.is_null() {
            return None;
        }
        let screen: Obj = msg_send![win, screen];
        let (w, s): (Bounds, Bounds) = (msg_send![win, bounds], msg_send![screen, bounds]);
        if (w.0[2] - s.0[2]).abs() < 1.0 && (w.0[3] - s.0[3]).abs() < 1.0 {
            return None;
        }
        let guide = GUIDE.with(|g| {
            let mut g = g.borrow_mut();
            if g.is_none_or(|(v, _)| v != view as usize) {
                // UIViewLayoutRegionAdaptivityAxisHorizontal: beside the buttons.
                let region: Obj = msg_send![class!(UIViewLayoutRegion), marginsLayoutRegionWithCornerAdaptation: 1usize];
                let guide: Obj = msg_send![view, layoutGuideForLayoutRegion: region];
                let _: Obj = msg_send![guide, retain];
                *g = Some((view as usize, guide as usize));
            }
            g.unwrap().1 as Obj
        });
        let frame: Bounds = msg_send![guide, layoutFrame];
        Some((frame.0[0] as f32).clamp(0.0, 200.0))
    }
}
