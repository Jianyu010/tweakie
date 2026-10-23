//! A listen-only watch of the user's clicks and scrolls (ADR-0003's event track), and the pause
//! check (Secure Input, screen lock).
//!
//! One CGEventTap serves every watcher. It runs on its own thread with its own run loop and only
//! forwards raw points: the tap is disabled by the system if its callback is slow, so the AX
//! hit-test that names the element under a click runs on a second worker thread. Key events are
//! never in the tap's mask.

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFMachPort, CFRetained, CFRunLoop, CFString, CFType,
    kCFRunLoopCommonModes,
};
use objc2_core_graphics::{
    CGEvent, CGEventMask, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventTapProxy, CGEventType, CGSessionCopyCurrentDictionary,
};
use tweakie_driver::{DriverError, InputEvent, InputEventCallback, PauseReason, Result, WatchId};

use crate::{ax, screen};

/// Scroll bursts arrive at display rate; one note per this interval is enough.
const SCROLL_INTERVAL: Duration = Duration::from_millis(500);
const START_TIMEOUT: Duration = Duration::from_secs(5);

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn IsSecureEventInputEnabled() -> u8;
}

/// What the tap thread hands to the worker: a point in global display coordinates, or a scroll.
enum Raw {
    Click { x: f64, y: f64 },
    Scroll,
}

struct Watchers {
    next: AtomicU32,
    callbacks: Mutex<HashMap<u32, InputEventCallback>>,
}

fn watchers() -> &'static Watchers {
    static W: OnceLock<Watchers> = OnceLock::new();
    W.get_or_init(|| Watchers {
        next: AtomicU32::new(1),
        callbacks: Mutex::new(HashMap::new()),
    })
}

/// The tap's sender, set once the tap thread is running.
static TAP: OnceLock<std::result::Result<Mutex<Sender<Raw>>, DriverError>> = OnceLock::new();
/// The tap's mach port, to re-enable it after the system disables it.
static TAP_PORT: AtomicPtr<CFMachPort> = AtomicPtr::new(ptr::null_mut());

pub fn watch(on_event: InputEventCallback) -> Result<WatchId> {
    TAP.get_or_init(start).as_ref().map_err(Clone::clone)?;
    let w = watchers();
    let id = w.next.fetch_add(1, Ordering::Relaxed);
    w.callbacks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, on_event);
    Ok(WatchId(id))
}

/// The tap keeps running for the process; with no watchers its events are dropped.
pub fn unwatch(id: WatchId) -> Result<()> {
    watchers()
        .callbacks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id.0);
    Ok(())
}

fn start() -> std::result::Result<Mutex<Sender<Raw>>, DriverError> {
    let (raw_tx, raw_rx) = mpsc::channel::<Raw>();
    let (ready_tx, ready_rx) = mpsc::channel::<std::result::Result<(), DriverError>>();
    let tap_tx = raw_tx.clone();
    std::thread::Builder::new()
        .name("tweakie-input-tap".into())
        .spawn(move || run_tap(tap_tx, ready_tx))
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
    Ok(Mutex::new(raw_tx))
}

fn run_tap(tx: Sender<Raw>, ready: Sender<std::result::Result<(), DriverError>>) {
    let mask: CGEventMask = [
        CGEventType::LeftMouseDown,
        CGEventType::RightMouseDown,
        CGEventType::OtherMouseDown,
        CGEventType::ScrollWheel,
    ]
    .iter()
    .fold(0, |m, t| m | (1u64 << t.0));
    // The sender lives as long as the tap: this thread never returns while the run loop runs.
    let user_info = Box::into_raw(Box::new(tx)).cast::<c_void>();
    // SAFETY: `callback` matches CGEventTapCallBack; `user_info` points at a leaked Sender that
    // outlives the tap.
    let port = unsafe {
        CGEvent::tap_create(
            CGEventTapLocation::SessionEventTap,
            CGEventTapPlacement::TailAppendEventTap,
            CGEventTapOptions::ListenOnly,
            mask,
            Some(callback),
            user_info,
        )
    };
    let Some(port) = port else {
        let _ = ready.send(Err(os(
            "could not watch clicks (the system refused the event tap)",
        )));
        return;
    };
    let Some(source) = CFMachPort::new_run_loop_source(None, Some(&port), 0) else {
        let _ = ready.send(Err(os("could not watch clicks (no run loop source)")));
        return;
    };
    let Some(run_loop) = CFRunLoop::current() else {
        let _ = ready.send(Err(os("could not watch clicks (no run loop)")));
        return;
    };
    // SAFETY: reading an immutable framework constant.
    let mode = unsafe { kCFRunLoopCommonModes };
    run_loop.add_source(Some(&source), mode);
    CGEvent::tap_enable(&port, true);
    TAP_PORT.store(CFRetained::as_ptr(&port).as_ptr(), Ordering::Release);
    let _ = ready.send(Ok(()));
    CFRunLoop::run();
}

unsafe extern "C-unwind" fn callback(
    _proxy: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    user_info: *mut c_void,
) -> *mut CGEvent {
    // SAFETY: set in `run_tap` to a leaked Sender<Raw> that is never freed.
    let tx = unsafe { &*user_info.cast::<Sender<Raw>>() };
    match kind {
        CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput => {
            let port = TAP_PORT.load(Ordering::Acquire);
            // SAFETY: the port was stored by the tap thread and is never released.
            if let Some(port) = unsafe { port.as_ref() } {
                CGEvent::tap_enable(port, true);
            }
        }
        CGEventType::ScrollWheel => {
            let _ = tx.send(Raw::Scroll);
        }
        _ => {
            // SAFETY: the system passes a valid event for the duration of the callback.
            let point = CGEvent::location(Some(unsafe { event.as_ref() }));
            let _ = tx.send(Raw::Click {
                x: point.x,
                y: point.y,
            });
        }
    }
    // A listen-only tap passes events through untouched.
    event.as_ptr()
}

fn run_worker(rx: Receiver<Raw>) {
    let mut last_scroll: Option<Instant> = None;
    for raw in rx {
        let event = match raw {
            Raw::Scroll => {
                if last_scroll.is_some_and(|t| t.elapsed() < SCROLL_INTERVAL) {
                    continue;
                }
                last_scroll = Some(Instant::now());
                InputEvent::Scroll
            }
            Raw::Click { x, y } => {
                let (display, fx, fy) = screen::normalize(x, y);
                let element = if ax::trusted() {
                    ax::element_at(x, y).ok().flatten()
                } else {
                    None
                };
                InputEvent::Click {
                    display,
                    x: fx,
                    y: fy,
                    element,
                }
            }
        };
        let callbacks: Vec<InputEventCallback> = watchers()
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        for cb in callbacks {
            cb(event.clone());
        }
    }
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
