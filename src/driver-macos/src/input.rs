//! A listen-only watch of the user's clicks and scrolls (ADR-0003's event track), of pointer
//! movement (a wake-up for a caller that reads the cursor itself), and the pause check (Secure
//! Input, screen lock).
//!
//! Two listen-only CGEventTaps, on one thread and run loop, keep the two kinds of watch apart.
//! The input tap (clicks and scrolls) is enabled only while an input watcher exists, and forwards
//! raw points and the window the event belongs to — for a click also that window's owner process,
//! read next to the window number so a menu torn down by the click still names its app (#164).
//! The motion tap (pointer moves only) is enabled only while a motion watcher exists, and only
//! wakes listeners. A system-disabled tap is re-enabled only while its own kind of watcher is
//! still present, so recording being off observes no click or scroll. The tap is disabled by the
//! system if its callback is slow, so the AX hit-test that names the element under a click runs
//! on a second worker thread, and only names it when the element is still the click's own app's
//! (#164). Key events are never in either tap's mask.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use driver::{
    AppRef, DriverError, InputEvent, InputEventCallback, MotionCallback, PauseReason, Result,
    WatchId,
};
use objc2_app_kit::NSRunningApplication;
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFMachPort, CFNumber, CFNumberType, CFRetained, CFRunLoop, CFString,
    CFType, kCFRunLoopCommonModes,
};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventMask, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventTapProxy, CGEventType, CGSessionCopyCurrentDictionary, CGWindowListCopyWindowInfo,
    CGWindowListOption, kCGWindowOwnerPID,
};

use crate::{ax, screen};

/// Scroll bursts arrive at display rate; one note per this interval is enough.
const SCROLL_INTERVAL: Duration = Duration::from_millis(500);
/// Pointer moves arrive at display rate; one wake-up per this interval is enough, and the
/// listener is only expected to unpark a thread.
const MOTION_INTERVAL: Duration = Duration::from_millis(50);
const START_TIMEOUT: Duration = Duration::from_secs(5);
/// Events waiting for the worker; past this, new ones are dropped rather than queued behind slow
/// AX hit-tests.
const QUEUE: usize = 256;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

/// What the tap thread hands to the worker: a point in global display coordinates, or a scroll,
/// stamped when the tap saw it, with the window under the pointer at that moment. A click also
/// carries that window's owner pid, read in the tap: the window can be torn down before the
/// worker runs (a menu closes on the click), and the app it belonged to must survive that.
enum Raw {
    Click {
        at: SystemTime,
        x: f64,
        y: f64,
        pid: Option<u32>,
    },
    Scroll {
        at: SystemTime,
        x: f64,
        y: f64,
        window: Option<u32>,
    },
}

struct Watchers {
    next: AtomicU32,
    callbacks: Mutex<HashMap<u32, InputEventCallback>>,
    motion: Mutex<HashMap<u32, MotionCallback>>,
}

fn watchers() -> &'static Watchers {
    static W: OnceLock<Watchers> = OnceLock::new();
    W.get_or_init(|| Watchers {
        next: AtomicU32::new(1),
        callbacks: Mutex::new(HashMap::new()),
        motion: Mutex::new(HashMap::new()),
    })
}

/// Monotonic time of the last motion wake, so a display-rate stream of moves costs one listener
/// call per `MOTION_INTERVAL`.
static LAST_MOTION: Mutex<Option<Instant>> = Mutex::new(None);

/// Whether the tap is running. Only a successful start is kept: a start that failed (the tap was
/// refused while Accessibility was off) is tried again on the next watch. Held across a whole
/// watch or unwatch, so enabling and disabling the tap never interleave.
static STARTED: Mutex<bool> = Mutex::new(false);
/// The input tap's mach port, to enable and disable it.
static INPUT_PORT: AtomicPtr<CFMachPort> = AtomicPtr::new(ptr::null_mut());
/// The motion tap's mach port.
static MOTION_PORT: AtomicPtr<CFMachPort> = AtomicPtr::new(ptr::null_mut());
/// Whether an input watcher exists: the input tap is enabled only then, so clicks and scrolls
/// are not observed while recording is off.
static WANTED_INPUT: AtomicBool = AtomicBool::new(false);
/// Whether a motion watcher exists: the motion tap is enabled only then.
static WANTED_MOTION: AtomicBool = AtomicBool::new(false);

/// What one tap's callback needs: the sender the input tap hands raw events to, and the tap's
/// own port so the system can be asked to re-enable it. The motion tap has no sender.
struct TapState {
    tx: Option<SyncSender<Raw>>,
    port: AtomicPtr<CFMachPort>,
}

pub fn watch(on_event: InputEventCallback) -> Result<WatchId> {
    let mut started = STARTED.lock().unwrap_or_else(|e| e.into_inner());
    if !*started {
        start()?;
        *started = true;
    }
    let w = watchers();
    let id = w.next.fetch_add(1, Ordering::Relaxed);
    w.callbacks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, on_event);
    set_input_enabled(true);
    Ok(WatchId(id))
}

/// Watches pointer movement through its own listen-only tap, which carries no other event type.
/// A listener is called at most once per `MOTION_INTERVAL` and should only unpark a thread.
pub fn watch_motion(on_move: MotionCallback) -> Result<WatchId> {
    let mut started = STARTED.lock().unwrap_or_else(|e| e.into_inner());
    if !*started {
        start()?;
        *started = true;
    }
    let w = watchers();
    let id = w.next.fetch_add(1, Ordering::Relaxed);
    w.motion
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, on_move);
    set_motion_enabled(true);
    Ok(WatchId(id))
}

/// The tap thread lives for the process, but the last input unwatch disables the input tap, so no
/// click or scroll reaches Tweakie while nobody is recording. The motion tap is separate and is
/// only ever enabled while a motion watcher exists.
pub fn unwatch(id: WatchId) -> Result<()> {
    let _started = STARTED.lock().unwrap_or_else(|e| e.into_inner());
    let empty = {
        let mut callbacks = watchers()
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        callbacks.remove(&id.0);
        callbacks.is_empty()
    };
    if empty {
        set_input_enabled(false);
    }
    Ok(())
}

pub fn unwatch_motion(id: WatchId) -> Result<()> {
    let _started = STARTED.lock().unwrap_or_else(|e| e.into_inner());
    let empty = {
        let mut motion = watchers().motion.lock().unwrap_or_else(|e| e.into_inner());
        motion.remove(&id.0);
        motion.is_empty()
    };
    if empty {
        set_motion_enabled(false);
    }
    Ok(())
}

fn set_input_enabled(on: bool) {
    WANTED_INPUT.store(on, Ordering::Release);
    set_tap_enabled(&INPUT_PORT, on);
}

fn set_motion_enabled(on: bool) {
    WANTED_MOTION.store(on, Ordering::Release);
    set_tap_enabled(&MOTION_PORT, on);
}

fn set_tap_enabled(port: &AtomicPtr<CFMachPort>, on: bool) {
    let port = port.load(Ordering::Acquire);
    // SAFETY: the port was stored by the tap thread and is never released.
    if let Some(port) = unsafe { port.as_ref() } {
        CGEvent::tap_enable(port, on);
    }
}

fn start() -> Result<()> {
    let (raw_tx, raw_rx) = mpsc::sync_channel::<Raw>(QUEUE);
    let (ready_tx, ready_rx) = mpsc::channel::<std::result::Result<(), DriverError>>();
    std::thread::Builder::new()
        .name("tweakie-input-tap".into())
        .spawn(move || run_tap(raw_tx, ready_tx))
        .map_err(|e| os(&e.to_string()))?;
    match ready_rx.recv_timeout(START_TIMEOUT) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(e),
        Err(_) => return Err(os("the input tap did not start")),
    }
    std::thread::Builder::new()
        .name("tweakie-input-worker".into())
        .spawn(move || run_worker(raw_rx))
        .map_err(|e| os(&e.to_string()))?;
    Ok(())
}

fn run_tap(tx: SyncSender<Raw>, ready: Sender<std::result::Result<(), DriverError>>) {
    let input_mask: CGEventMask = [
        CGEventType::LeftMouseDown,
        CGEventType::RightMouseDown,
        CGEventType::OtherMouseDown,
        CGEventType::ScrollWheel,
    ]
    .iter()
    .fold(0, |m, t| m | (1u64 << t.0));
    // The motion tap subscribes to nothing else, so while recording is off it observes no click
    // or scroll, only the pointer movement the companion loop needs. A drag is movement too:
    // macOS reports it as `*MouseDragged`, never as `MouseMoved`, so a missed drag would leave
    // the loop with no wake while the pointer is being moved.
    let motion_mask: CGEventMask = [
        CGEventType::MouseMoved,
        CGEventType::LeftMouseDragged,
        CGEventType::RightMouseDragged,
        CGEventType::OtherMouseDragged,
    ]
    .iter()
    .fold(0, |m, t| m | (1u64 << t.0));
    // Both states live as long as the taps: this thread never returns while the run loop runs.
    let input_state = Box::into_raw(Box::new(TapState {
        tx: Some(tx),
        port: AtomicPtr::new(ptr::null_mut()),
    }));
    let motion_state = Box::into_raw(Box::new(TapState {
        tx: None,
        port: AtomicPtr::new(ptr::null_mut()),
    }));
    // SAFETY: `callback` matches CGEventTapCallBack; each `user_info` points at a leaked TapState
    // that outlives its tap.
    let Some(input_port) = (unsafe {
        CGEvent::tap_create(
            CGEventTapLocation::SessionEventTap,
            CGEventTapPlacement::TailAppendEventTap,
            CGEventTapOptions::ListenOnly,
            input_mask,
            Some(callback),
            input_state.cast::<c_void>(),
        )
    }) else {
        let _ = ready.send(Err(os(
            "could not watch clicks (the system refused the event tap)",
        )));
        return;
    };
    // SAFETY: same contract as above.
    let Some(motion_port) = (unsafe {
        CGEvent::tap_create(
            CGEventTapLocation::SessionEventTap,
            CGEventTapPlacement::TailAppendEventTap,
            CGEventTapOptions::ListenOnly,
            motion_mask,
            Some(callback),
            motion_state.cast::<c_void>(),
        )
    }) else {
        let _ = ready.send(Err(os(
            "could not watch pointer movement (the system refused the event tap)",
        )));
        return;
    };
    let (Some(input_source), Some(motion_source)) = (
        CFMachPort::new_run_loop_source(None, Some(&input_port), 0),
        CFMachPort::new_run_loop_source(None, Some(&motion_port), 0),
    ) else {
        let _ = ready.send(Err(os("could not watch clicks (no run loop source)")));
        return;
    };
    let Some(run_loop) = CFRunLoop::current() else {
        let _ = ready.send(Err(os("could not watch clicks (no run loop)")));
        return;
    };
    // SAFETY: reading an immutable framework constant.
    let mode = unsafe { kCFRunLoopCommonModes };
    run_loop.add_source(Some(&input_source), mode);
    run_loop.add_source(Some(&motion_source), mode);
    // SAFETY: the states were allocated just above and are never freed; only this thread writes
    // their port fields.
    unsafe {
        (*input_state)
            .port
            .store(CFRetained::as_ptr(&input_port).as_ptr(), Ordering::Release);
        (*motion_state)
            .port
            .store(CFRetained::as_ptr(&motion_port).as_ptr(), Ordering::Release);
    }
    INPUT_PORT.store(CFRetained::as_ptr(&input_port).as_ptr(), Ordering::Release);
    MOTION_PORT.store(CFRetained::as_ptr(&motion_port).as_ptr(), Ordering::Release);
    // A watcher may have been registered while the tap was starting; enable only the kinds that
    // are wanted, so the other tap never observes anything.
    if WANTED_INPUT.load(Ordering::Acquire) {
        CGEvent::tap_enable(&input_port, true);
    }
    if WANTED_MOTION.load(Ordering::Acquire) {
        CGEvent::tap_enable(&motion_port, true);
    }
    let _ = ready.send(Ok(()));
    CFRunLoop::run();
}

unsafe extern "C-unwind" fn callback(
    _proxy: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    user_info: *mut c_void,
) -> *mut CGEvent {
    // SAFETY: set in `run_tap` to a leaked TapState that is never freed.
    let state = unsafe { &*user_info.cast::<TapState>() };
    let input = state.tx.as_ref();
    match kind {
        CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput => {
            // Re-enable this tap only while its own kind of watcher is still present, so a
            // system reset cannot turn the input tap back on after recording stopped.
            let wanted = if input.is_some() {
                WANTED_INPUT.load(Ordering::Acquire)
            } else {
                WANTED_MOTION.load(Ordering::Acquire)
            };
            if !wanted {
                return event.as_ptr();
            }
            let port = state.port.load(Ordering::Acquire);
            // SAFETY: the port was stored by the tap thread and is never released.
            if let Some(port) = unsafe { port.as_ref() } {
                CGEvent::tap_enable(port, true);
            }
        }
        CGEventType::MouseMoved
        | CGEventType::LeftMouseDragged
        | CGEventType::RightMouseDragged
        | CGEventType::OtherMouseDragged => {
            // Moved events arrive at display rate; one wake per interval is enough, and the
            // listeners only unpark a thread. A drag is the same wake, and it never reaches the
            // input tap: the input mask does not carry it. Collect before calling so no lock is
            // held then.
            let due = {
                let mut last = LAST_MOTION.lock().unwrap_or_else(|e| e.into_inner());
                match *last {
                    Some(at) if at.elapsed() < MOTION_INTERVAL => false,
                    _ => {
                        *last = Some(Instant::now());
                        true
                    }
                }
            };
            if due {
                let motion: Vec<MotionCallback> = watchers()
                    .motion
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .values()
                    .cloned()
                    .collect();
                for on_move in motion {
                    on_move();
                }
            }
        }
        CGEventType::ScrollWheel => {
            // Only the input tap carries this kind; without an input watcher nothing is built.
            let Some(tx) = input else {
                return event.as_ptr();
            };
            // SAFETY: the system passes a valid event for the duration of the callback.
            let event = unsafe { event.as_ref() };
            let point = CGEvent::location(Some(event));
            let _ = tx.try_send(Raw::Scroll {
                at: SystemTime::now(),
                x: point.x,
                y: point.y,
                window: window_under(event),
            });
        }
        _ => {
            // Only the input tap carries this kind; without an input watcher nothing is built.
            let Some(tx) = input else {
                return event.as_ptr();
            };
            // SAFETY: the system passes a valid event for the duration of the callback.
            let event = unsafe { event.as_ref() };
            let point = CGEvent::location(Some(event));
            let window = window_under(event);
            // One window-server lookup per click; scrolls stay on the worker, since they arrive
            // at display rate and the tap must stay fast.
            let pid = window.and_then(window_pid);
            let _ = tx.try_send(Raw::Click {
                at: SystemTime::now(),
                x: point.x,
                y: point.y,
                pid,
            });
        }
    }
    // A listen-only tap passes events through untouched.
    event.as_ptr()
}

fn callbacks() -> Vec<InputEventCallback> {
    watchers()
        .callbacks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .cloned()
        .collect()
}

fn run_worker(rx: Receiver<Raw>) {
    let mut last_scroll: Option<Instant> = None;
    for raw in rx {
        // Nobody watching (recording is off): drop it before any AX call to another app.
        if callbacks().is_empty() {
            continue;
        }
        let event = match raw {
            Raw::Scroll { at, x, y, window } => {
                if last_scroll.is_some_and(|t| t.elapsed() < SCROLL_INTERVAL) {
                    continue;
                }
                let (display, _, _) = screen::normalize(x, y);
                last_scroll = Some(Instant::now());
                InputEvent::Scroll {
                    at,
                    display,
                    app: window.and_then(window_pid).and_then(event_app),
                }
            }
            Raw::Click { at, x, y, pid } => {
                let (display, fx, fy) = screen::normalize(x, y);
                let app = pid.and_then(event_app);
                // The AX hit-test runs after the tap: only the click's own app may name it (#164).
                let element = match app.as_ref().and_then(|app| app.pid) {
                    Some(pid) if ax::trusted() => ax::element_at(x, y, pid).ok().flatten(),
                    _ => None,
                };
                InputEvent::Click {
                    at,
                    display,
                    x: fx,
                    y: fy,
                    element,
                    app,
                }
            }
        };
        for cb in callbacks() {
            cb(event.clone());
        }
    }
}

/// The window number under the pointer when the event happened. Read in the tap itself, because
/// the window under the pointer can change before the worker runs (#164). The window that can
/// handle the event comes first: a click-through overlay or tooltip under the point is not where
/// the click goes.
fn window_under(event: &CGEvent) -> Option<u32> {
    [
        CGEventField::MouseEventWindowUnderMousePointerThatCanHandleThisEvent,
        CGEventField::MouseEventWindowUnderMousePointer,
    ]
    .into_iter()
    .find_map(|field| {
        let window = CGEvent::integer_value_field(Some(event), field);
        u32::try_from(window).ok().filter(|window| *window != 0)
    })
}

/// The app a click or scroll belonged to: the process that owned the window under the pointer
/// when it happened, resolved from the pid the tap read next to the window number. `None` when
/// it cannot be named, which the Recorder treats as excluded while a list exists (#164).
fn event_app(pid: u32) -> Option<AppRef> {
    let app =
        NSRunningApplication::runningApplicationWithProcessIdentifier(i32::try_from(pid).ok()?)?;
    Some(AppRef {
        id: app.bundleIdentifier().map(|id| id.to_string()),
        name: app.localizedName().map(|name| name.to_string()),
        pid: Some(pid),
    })
}

/// The process that owned a window number, from the window server's description of it.
fn window_pid(window: u32) -> Option<u32> {
    let list = CGWindowListCopyWindowInfo(CGWindowListOption::OptionIncludingWindow, window)?;
    if list.is_empty() {
        return None;
    }
    // SAFETY: the window server describes a window with a dictionary whose owner pid is a
    // CFNumber; the index is in range, the key is the framework's own, and the out-pointer
    // matches SInt32Type.
    let owner = unsafe {
        let info = list.value_at_index(0).cast::<CFDictionary>().as_ref()?;
        let owner = info.value(kCGWindowOwnerPID as *const CFString as *const c_void);
        owner.cast::<CFNumber>().as_ref()?
    };
    let mut pid = 0i32;
    let read = unsafe { owner.value(CFNumberType::SInt32Type, ptr::from_mut(&mut pid).cast()) };
    read.then_some(pid).and_then(|pid| u32::try_from(pid).ok())
}

/// Secure Input first: it also covers a password prompt on an unlocked screen.
pub fn pause() -> Result<Option<PauseReason>> {
    // SAFETY: no arguments; reads the window server's state.
    if unsafe { IsSecureEventInputEnabled() } != 0 {
        return Ok(Some(PauseReason::SecureInput));
    }
    Ok(screen_locked().then_some(PauseReason::ScreenLocked))
}

fn screen_locked() -> bool {
    let Some(session) = CGSessionCopyCurrentDictionary() else {
        // No session dictionary: not logged in at the console.
        return true;
    };
    // SAFETY: the session dictionary maps CFString keys to CF values.
    let session: &CFDictionary<CFString, CFType> = unsafe { session.cast_unchecked() };
    let flag = |key: &'static str| {
        session
            .get(&CFString::from_static_str(key))
            .and_then(|v| v.downcast::<CFBoolean>().ok())
            .map(|b| b.as_bool())
    };
    flag("CGSSessionScreenIsLocked") == Some(true) || flag("kCGSSessionOnConsoleKey") == Some(false)
}

fn os(message: &str) -> DriverError {
    DriverError::Os {
        operation: "watch_input",
        message: message.into(),
    }
}
