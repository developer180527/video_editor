//! Windows: the app's icon goes into the .exe (Explorer, the taskbar, a
//! shortcut). Other platforms take it from the bundle (macOS) or the window
//! (Linux).

fn main() {
    println!("cargo:rerun-if-changed=icons/video-editor.ico");
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("icons/video-editor.ico");
        res.compile().expect("the Windows icon resource");
    }
}
