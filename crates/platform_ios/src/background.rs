//! Working while the app is not in front.
//!
//! - [`begin`]: a few seconds to finish something (`beginBackgroundTask`).
//! - [`begin_long`]: iPadOS 26's continued processing tasks: work the user
//!   started runs on in the background, the system showing its progress and
//!   letting the user stop it. Exports need the GPU, which takes a device
//!   that allows it and the entitlement
//!   `com.apple.developer.background-tasks.continued-processing.gpu`;
//!   without it iPadOS 27 takes the request and never starts the task, and
//!   exports wait for the app instead. (A task asked for *without* the GPU
//!   does start, but its GPU work is dropped without an error: exports then
//!   repeat stale pictures. Never do that.)
//! - [`keep_awake`]: no auto-lock while the app works in front: locking
//!   sends it to the background.

use std::ffi::{c_void, CString};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use block2::RcBlock;
use objc2::runtime::{AnyClass, AnyObject, Bool};
use objc2::{class, msg_send};
use ve_ports::{BackgroundTask, LongTask, LongTaskState};

// Linked for its classes, which are looked up by name.
#[link(name = "BackgroundTasks", kind = "framework")]
extern "C" {}

type Obj = *mut AnyObject;

/// The one task's identifier, as Info.plist permits it.
const EXPORT_TASK: &str = "org.ve.videoeditor.export";
const GPU: isize = 1; // BGContinuedProcessingTaskRequestResourcesGPU
const FAIL: isize = 0; // …SubmissionStrategyFail: now or not at all
const UNITS: i64 = 1000;

fn string(s: &str) -> Obj {
    let c = CString::new(s.replace('\0', "")).unwrap();
    unsafe { msg_send![class!(NSString), stringWithUTF8String: c.as_ptr()] }
}

fn application() -> Obj {
    unsafe { msg_send![class!(UIApplication), sharedApplication] }
}

// ---- a few seconds ---------------------------------------------------------

struct Few(Arc<AtomicUsize>);

fn end(id: &AtomicUsize) {
    // UIBackgroundTaskInvalid is 0. Ended exactly once: by whoever is first.
    let id = id.swap(0, Ordering::SeqCst);
    if id != 0 {
        let _: () = unsafe { msg_send![application(), endBackgroundTask: id] };
    }
}

impl Drop for Few {
    fn drop(&mut self) {
        end(&self.0);
    }
}

pub fn begin(reason: &str) -> Option<Box<dyn BackgroundTask>> {
    let id = Arc::new(AtomicUsize::new(0));
    let expired = {
        let id = id.clone();
        // Out of time: iPadOS ends an app that does not let go.
        RcBlock::new(move || end(&id))
    };
    let n: usize = unsafe { msg_send![application(), beginBackgroundTaskWithName: string(reason), expirationHandler: &*expired] };
    id.store(n, Ordering::SeqCst);
    (n != 0).then(|| Box::new(Few(id)) as Box<dyn BackgroundTask>)
}

// ---- no auto-lock ----------------------------------------------------------

static AWAKE: AtomicUsize = AtomicUsize::new(0);

struct Awake;

fn set_idle_timer() {
    #[repr(C)]
    struct Queue([u8; 0]);
    extern "C" {
        static _dispatch_main_q: Queue;
        fn dispatch_async_f(queue: *const Queue, context: *mut c_void, work: extern "C" fn(*mut c_void));
    }
    extern "C" fn apply(_: *mut c_void) {
        let off = AWAKE.load(Ordering::SeqCst) > 0;
        let _: () = unsafe { msg_send![application(), setIdleTimerDisabled: Bool::new(off)] };
    }
    unsafe { dispatch_async_f(&raw const _dispatch_main_q, std::ptr::null_mut(), apply) };
}

impl Drop for Awake {
    fn drop(&mut self) {
        AWAKE.fetch_sub(1, Ordering::SeqCst);
        set_idle_timer();
    }
}

pub fn keep_awake() -> Option<Box<dyn BackgroundTask>> {
    AWAKE.fetch_add(1, Ordering::SeqCst);
    set_idle_timer();
    Some(Box::new(Awake))
}

// ---- long work -------------------------------------------------------------

/// The request in flight, for the launch handler (registered once).
static REQUESTED: Mutex<Option<Arc<Shared>>> = Mutex::new(None);

struct Shared {
    state: LongTaskState,
    /// The system's task (retained), once it has started.
    task: Mutex<usize>,
    /// Our side is done with it.
    over: AtomicBool,
}

impl Shared {
    /// Tell the system the work is over, once.
    fn complete(&self) {
        let t = std::mem::take(&mut *self.task.lock().unwrap()) as Obj;
        if !t.is_null() {
            unsafe {
                let _: () = msg_send![t, setTaskCompletedWithSuccess: Bool::YES];
                let _: () = msg_send![t, release];
            }
        }
    }
}

struct Long(Arc<Shared>);

impl LongTask for Long {
    fn progress(&self, fraction: f32) {
        let t = self.0.task.lock().unwrap();
        if *t != 0 {
            unsafe {
                let p: Obj = msg_send![*t as Obj, progress];
                let _: () = msg_send![p, setCompletedUnitCount: (fraction.clamp(0.0, 1.0) as f64 * UNITS as f64) as i64];
            }
        }
    }
}

impl Drop for Long {
    fn drop(&mut self) {
        self.0.over.store(true, Ordering::SeqCst);
        self.0.complete();
        unsafe {
            if let Some(s) = scheduler() {
                let _: () = msg_send![s, cancelTaskRequestWithIdentifier: string(EXPORT_TASK)];
            }
        }
    }
}

fn scheduler() -> Option<Obj> {
    let cls = AnyClass::get("BGTaskScheduler")?;
    let s: Obj = unsafe { msg_send![cls, sharedScheduler] };
    (!s.is_null()).then_some(s)
}

/// The system started our task (on a queue of its own).
fn launched(task: Obj) {
    let Some(shared) = REQUESTED.lock().unwrap().take() else {
        let _: () = unsafe { msg_send![task, setTaskCompletedWithSuccess: Bool::YES] };
        return;
    };
    unsafe {
        let task: Obj = msg_send![task, retain];
        let progress: Obj = msg_send![task, progress];
        let _: () = msg_send![progress, setTotalUnitCount: UNITS];
        let s = shared.clone();
        // The system needs the room, or the user stopped it: off the GPU,
        // then over. (The export itself waits for the app.)
        let expired = RcBlock::new(move || {
            (s.state)(false);
            s.complete();
        });
        let _: () = msg_send![task, setExpirationHandler: &*expired];
        *shared.task.lock().unwrap() = task as usize;
    }
    if shared.over.load(Ordering::SeqCst) {
        shared.complete(); // finished before it began
    } else {
        (shared.state)(true);
    }
}

fn refused(why: &str) {
    static SAID: OnceLock<()> = OnceLock::new();
    SAID.get_or_init(|| eprintln!("exports wait while the app is in the background: {why}"));
}

pub fn begin_long(title: &str, detail: &str, state: LongTaskState) -> Option<Box<dyn LongTask>> {
    let request = AnyClass::get("BGContinuedProcessingTaskRequest")?; // iPadOS 26
    let scheduler = scheduler()?;
    unsafe {
        let supported: isize = msg_send![AnyClass::get("BGTaskScheduler")?, supportedResources];
        if supported & GPU == 0 {
            refused("this device allows no GPU work in the background");
            return None;
        }
        static REGISTERED: OnceLock<bool> = OnceLock::new();
        let registered = *REGISTERED.get_or_init(|| {
            let handler = RcBlock::new(|task: Obj| launched(task));
            let ok: Bool = msg_send![scheduler, registerForTaskWithIdentifier: string(EXPORT_TASK), usingQueue: std::ptr::null_mut::<AnyObject>(), launchHandler: &*handler];
            ok.as_bool()
        });
        if !registered {
            refused("the task is not in Info.plist");
            return None;
        }
        let r: Obj = msg_send![request, alloc];
        let r: Obj = msg_send![r, initWithIdentifier: string(EXPORT_TASK), title: string(title), subtitle: string(detail)];
        let _: () = msg_send![r, setRequiredResources: GPU];
        let _: () = msg_send![r, setStrategy: FAIL];
        let shared = Arc::new(Shared { state, task: Mutex::new(0), over: AtomicBool::new(false) });
        *REQUESTED.lock().unwrap() = Some(shared.clone());
        let mut error: Obj = std::ptr::null_mut();
        let ok: Bool = msg_send![scheduler, submitTaskRequest: r, error: &mut error];
        let _: () = msg_send![r, release];
        if !ok.as_bool() {
            REQUESTED.lock().unwrap().take();
            let code: isize = if error.is_null() { 0 } else { msg_send![error, code] };
            refused(&format!("BGTaskScheduler error {code}")); // 3: no entitlement
            return None;
        }
        Some(Box::new(Long(shared)))
    }
}
