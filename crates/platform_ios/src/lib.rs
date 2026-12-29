//! The iPadOS adapters.
//!
//! What iPadOS rules out, and how the engine copes (it asks
//! [`Capabilities`], never the OS name):
//! - **No child processes** → `Platform::processes` is `None`; process add-ons
//!   are unavailable and WASM add-ons take their place.
//! - **No loading code from files** → native plugins are linked into the app
//!   and listed by `linked()`; `load` refuses.
//! - **No JIT** → WASM add-ons are interpreted.
//! - **Sandboxed files** → media the user picks in the document picker is kept
//!   as a security-scoped bookmark. Phase B: `make_ref` creates the bookmark,
//!   `resolve` resolves it and holds the scope open in `Resolved::guard`.
//!   Until then files inside the app container work through `FileStorage`.
//! - **Tight memory** → a smaller cache budget; the OS's memory warnings are
//!   observed and reported through `System::memory_pressure`, which the
//!   frame caches (Phase C) evict on.
//!
//! Written so it also compiles on macOS, which keeps `cargo check` of the
//! whole workspace honest on any machine.

use std::sync::Arc;
use std::time::{Duration, Instant};
use platform_headless::{FileStorage, LinkedOnly};
use ve_ports::*;

#[cfg(target_os = "ios")]
mod audio_session;
#[cfg(target_os = "ios")]
mod background;
mod files;
#[cfg(target_os = "ios")]
mod memory;

pub use files::IosStorage;

pub struct IosSystem {
    start: Instant,
}

impl System for IosSystem {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            platform_name: "iPadOS",
            processes: false,
            dynamic_libraries: false,
            jit: false,
            memory_budget: 1 << 30,
            hw_decode: ["h264", "hevc", "prores"].map(String::from).to_vec(),
            hw_encode: ["h264", "hevc"].map(String::from).to_vec(),
            suspends_in_background: true,
        }
    }

    fn monotonic(&self) -> Duration {
        self.start.elapsed()
    }

    #[cfg(target_os = "ios")]
    fn begin_background_task(&self, reason: &str) -> Option<Box<dyn BackgroundTask>> {
        background::begin(reason)
    }

    #[cfg(target_os = "ios")]
    fn begin_long_task(&self, title: &str, detail: &str, state: LongTaskState) -> Option<Box<dyn LongTask>> {
        background::begin_long(title, detail, state)
    }

    #[cfg(target_os = "ios")]
    fn keep_awake(&self, _reason: &str) -> Option<Box<dyn BackgroundTask>> {
        background::keep_awake()
    }

    /// Critical for 10 s after the OS warns, then Warning for a minute.
    fn memory_pressure(&self) -> MemoryPressure {
        #[cfg(target_os = "ios")]
        if let Some(ago) = memory::since_last_warning() {
            return if ago < Duration::from_secs(10) {
                MemoryPressure::Critical
            } else if ago < Duration::from_secs(60) {
                MemoryPressure::Warning
            } else {
                MemoryPressure::Normal
            };
        }
        MemoryPressure::Normal
    }
}

/// Storage inside the app container. `HOME` is the container on iOS.
pub fn storage() -> IosStorage {
    let home = std::env::var("HOME").map(std::path::PathBuf::from).unwrap_or_else(|_| std::env::temp_dir());
    IosStorage {
        files: FileStorage {
            cache: home.join("Library/Caches"),
            app_data: home.join("Library/Application Support"),
            documents: home.join("Documents"),
        },
        home,
    }
}

/// The calling thread becomes a background one: utility QoS, which iPadOS
/// runs on the efficiency cores.
#[cfg(target_os = "ios")]
fn background_thread() {
    extern "C" {
        fn pthread_set_qos_class_self_np(qos: u32, relative_priority: i32) -> i32;
    }
    unsafe { pthread_set_qos_class_self_np(0x11, 0) };
}

/// The microphone: the session switches to play-and-record while a
/// capture is open (iOS asks the user for the microphone the first time),
/// and back to playback after.
struct IosInput;

struct IosCapture(Box<dyn CaptureStream>);

impl CaptureStream for IosCapture {
    fn config(&self) -> AudioConfig {
        self.0.config()
    }
}

impl Drop for IosCapture {
    fn drop(&mut self) {
        #[cfg(target_os = "ios")]
        audio_session::recording(false);
    }
}

impl AudioInput for IosInput {
    fn preferred(&self) -> Option<AudioConfig> {
        audio_cpal::CpalInput.preferred()
    }
    fn open(&self, capture: CaptureCallback) -> Result<Box<dyn CaptureStream>, AudioError> {
        #[cfg(target_os = "ios")]
        audio_session::recording(true);
        match audio_cpal::CpalInput.open(capture) {
            Ok(s) => Ok(Box::new(IosCapture(s))),
            Err(e) => {
                #[cfg(target_os = "ios")]
                audio_session::recording(false);
                Err(e)
            }
        }
    }
}

pub fn platform(media: Arc<dyn MediaBackend>, linked: Vec<fn() -> Box<dyn NativeLibrary>>) -> Platform {
    #[cfg(target_os = "ios")]
    {
        memory::observe();
        audio_session::configure();
        ve_ports::set_background_thread_hook(background_thread);
    }
    Platform {
        system: Arc::new(IosSystem { start: Instant::now() }),
        storage: Arc::new(storage()),
        media,
        audio: Arc::new(audio_cpal::CpalAudio),
        audio_in: Arc::new(IosInput),
        libraries: Arc::new(LinkedOnly { make: linked }),
        processes: None,
    }
}
