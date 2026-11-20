//! A listen-only watch of the user's clicks and scrolls (ADR-0003's event track).
//!
//! One low-level mouse hook (`WH_MOUSE_LL`) runs on its own thread with a message loop. The hook
//! callback only stamps the event and hands a raw point to a worker: naming the element under a
//! click is a UI Automation call into another process and must not run inside the hook, where a
//! slow callback would make Windows remove the hook. Keys are never in the hook's messages.
//!
//! Every mouse event is reported, including one another tool injects (an on-screen keyboard,
//! automation, remote desktop): those are still what the user did. Once `perform` exists (#17) it
//! must suppress the events Tweakie itself injects, rather than the watch dropping all of them.
//!
//! Scroll bursts are coalesced at the hook (one per 500 ms) so a wheel burst cannot fill the queue
//! while a click's hit-test is slow, and again in the worker as the macOS driver does. The worker
//! normalizes points to the display they are on, names the element under a click through the
//! driver's dedicated hit-test UI Automation client, and only then calls the Recorder's callback.
//! The hook records the window under the point and its owner process, so every event carries the
//! app it belonged to at the moment it happened, even when the click closes that window: a
//! hit-test that runs after the user switched away cannot move an
//! excluded app's click into the app they returned to (#164). For the same reason the hit-test
//! itself only names a click's element when that element belongs to the click's app.
//! That callback must not call back into the driver (`unwatch_input`/`watch_input`): stop waits for
//! an in-flight callback, and std's mutex is not reentrant. A stop that times out keeps the watch
//! id, so a retry waits for the same callback instead of reporting success too early.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use driver::{
    AppRef, DriverError, InputEvent, InputEventCallback, MotionCallback, Result, WatchId,
};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GA_ROOT, GetAncestor, GetMessageW, GetWindowThreadProcessId, MSG,
    MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, SetWindowsHookExW,
    UnhookWindowsHookEx, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WindowFromPoint,
};

use crate::uia::Uia;
use crate::{process, screen};

const START_TIMEOUT: Duration = Duration::from_secs(5);
const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
/// Raw events waiting for the worker; past this, new ones are dropped rather than queued behind
/// slow UI Automation hit-tests.
const QUEUE: usize = 256;
/// Scroll bursts arrive at display rate; one note per this interval is enough (as on macOS).
const SCROLL_INTERVAL: Duration = Duration::from_millis(500);
/// The same interval in milliseconds, applied before the queue (see `Context::scroll_allowed`).
const SCROLL_MS: u64 = 500;
/// Pointer moves arrive at display rate; a wake-up per this interval is enough for a listener
/// that reads the cursor itself and keeps the hook callback cheap.
const MOTION_MS: u64 = 50;

/// What the hook thread hands to the worker. The point is in physical screen coordinates; the
/// window (as its raw handle, so the queue is `Send`) is the one under it when the event
/// happened, and `pid` is that window's owner, read next to the handle so the app survives the
/// window: a menu or a dialog button is torn down by the very click that hit it, and the worker
/// runs later (#164).
enum Raw {
    Click {
        at: SystemTime,
        point: POINT,
        pid: u32,
        window: isize,
    },
    Scroll {
        at: SystemTime,
        point: POINT,
        pid: u32,
        window: isize,
    },
}

struct Context {
    tx: SyncSender<Raw>,
    alive: Arc<AtomicBool>,
    /// Set by the hook thread before installing the hook, so a start timeout can still stop it.
    thread_id: AtomicU32,
    started: Instant,
    /// Monotonic milliseconds of the last scroll sent to the queue; `u64::MAX` before the first.
    last_scroll: AtomicU64,
}

impl Context {
    /// Coalesce scrolls here, not only in the worker: while a click's UI Automation hit-test is
    /// slow, a wheel burst could otherwise fill the queue and evict the next click.
    fn scroll_allowed(&self) -> bool {
        let now = self.started.elapsed().as_millis() as u64;
        let last = self.last_scroll.load(Ordering::Relaxed);
        if last != u64::MAX && now.saturating_sub(last) < SCROLL_MS {
            return false;
        }
        self.last_scroll.store(now, Ordering::Relaxed);
        true
    }
}

thread_local! {
    /// The hook callback runs on the thread that installed the hook, so this is its context.
    static HOOK: std::cell::RefCell<Option<Arc<Context>>> = const { std::cell::RefCell::new(None) };
    /// The motion hook thread's context. A separate thread owns it, so the click hook's queue is
    /// never in its path.
    static MOTION: std::cell::RefCell<Option<Arc<MotionContext>>> =
        const { std::cell::RefCell::new(None) };
}

/// What a motion hook thread needs to call its listener.
struct MotionContext {
    on_move: MotionCallback,
    alive: Arc<AtomicBool>,
    /// Set by the hook thread before installing the hook, so a start timeout can still stop it.
    thread_id: AtomicU32,
    started: Instant,
    /// Monotonic milliseconds of the last callback; `u64::MAX` before the first.
    last: AtomicU64,
    /// Held while the callback runs; `unwatch_motion` takes it so no callback can start after it
    /// returns.
    delivery: Arc<Mutex<()>>,
}

impl MotionContext {
    /// One wake-up per `MOTION_MS` is enough for a listener that reads the cursor itself.
    fn allowed(&self) -> bool {
        let now = self.started.elapsed().as_millis() as u64;
        let last = self.last.load(Ordering::Relaxed);
        if last != u64::MAX && now.saturating_sub(last) < MOTION_MS {
            return false;
        }
        self.last.store(now, Ordering::Relaxed);
        true
    }
}

/// Watches owned by this driver. The Recorder creates one; the map keeps the contract's
/// "unknown ids are ignored" and lets a test or a second caller watch without interference.
#[derive(Debug)]
pub(crate) struct Manager {
    watches: Mutex<HashMap<u32, Registration>>,
    /// Pointer-movement watches. Each runs its own hook thread; the Recorder never takes one,
    /// and the UI takes one for the lifetime of the companion loop.
    motions: Mutex<HashMap<u32, Registration>>,
    next_id: AtomicU32,
}

impl Default for Manager {
    fn default() -> Self {
        Self {
            watches: Mutex::new(HashMap::new()),
            motions: Mutex::new(HashMap::new()),
            next_id: AtomicU32::new(1),
        }
    }
}

struct Registration {
    thread_id: u32,
    alive: Arc<AtomicBool>,
    /// Held while a callback runs; `unwatch` takes it so no callback can start after it returns.
    delivery: Arc<Mutex<()>>,
    /// Signalled when the hook thread has unhooked and exited.
    released: Receiver<()>,
}

impl std::fmt::Debug for Registration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registration")
            .field("thread_id", &self.thread_id)
            .finish()
    }
}

impl Manager {
    pub(crate) fn watch(&self, on_event: InputEventCallback, uia: Arc<Uia>) -> Result<WatchId> {
        let raw = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::sync_channel::<Raw>(QUEUE);
        let alive = Arc::new(AtomicBool::new(true));
        let delivery = Arc::new(Mutex::new(()));
        let (worker_alive, worker_delivery) = (alive.clone(), delivery.clone());
        spawn(
            "tweakie-input-worker",
            move || run_worker(rx, on_event, uia, worker_alive, worker_delivery),
            "watch_input",
        )?;

        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (released_tx, released_rx) = mpsc::channel();
        let context = Arc::new(Context {
            tx,
            alive: alive.clone(),
            thread_id: AtomicU32::new(0),
            started: Instant::now(),
            last_scroll: AtomicU64::new(u64::MAX),
        });
        let hook_context = context.clone();
        spawn(
            "tweakie-input-hook",
            move || run_hook(hook_context, ready_tx, released_tx),
            "watch_input",
        )?;

        match ready_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(thread_id)) => {
                lock(&self.watches).insert(
                    raw,
                    Registration {
                        thread_id,
                        alive,
                        delivery,
                        released: released_rx,
                    },
                );
                Ok(WatchId(raw))
            }
            Ok(Err(error)) => {
                alive.store(false, Ordering::Release);
                Err(error)
            }
            Err(_) => {
                alive.store(false, Ordering::Release);
                let thread_id = context.thread_id.load(Ordering::Acquire);
                if thread_id != 0 {
                    // The thread started but did not report in time; stop its message loop too.
                    unsafe {
                        let _ = PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                    }
                }
                Err(DriverError::Os {
                    operation: "watch_input",
                    message: "timed out while starting the mouse hook".into(),
                })
            }
        }
    }

    /// Watches pointer movement. `on_move` is called at most once per `MOTION_MS` while the
    /// pointer moves; the hook thread's only job is that call, so it stays well inside the limit
    /// after which Windows removes a slow low-level hook.
    pub(crate) fn watch_motion(&self, on_move: MotionCallback) -> Result<WatchId> {
        let raw = self.next_id.fetch_add(1, Ordering::Relaxed);
        let alive = Arc::new(AtomicBool::new(true));
        let delivery = Arc::new(Mutex::new(()));
        let context = Arc::new(MotionContext {
            on_move,
            alive: alive.clone(),
            thread_id: AtomicU32::new(0),
            started: Instant::now(),
            last: AtomicU64::new(u64::MAX),
            delivery: delivery.clone(),
        });
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (released_tx, released_rx) = mpsc::channel();
        let hook_context = context.clone();
        spawn(
            "tweakie-motion-hook",
            move || run_motion_hook(hook_context, ready_tx, released_tx),
            "watch_motion",
        )?;

        match ready_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(thread_id)) => {
                lock(&self.motions).insert(
                    raw,
                    Registration {
                        thread_id,
                        alive,
                        delivery,
                        released: released_rx,
                    },
                );
                Ok(WatchId(raw))
            }
            Ok(Err(error)) => {
                alive.store(false, Ordering::Release);
                Err(error)
            }
            Err(_) => {
                alive.store(false, Ordering::Release);
                let thread_id = context.thread_id.load(Ordering::Acquire);
                if thread_id != 0 {
                    // SAFETY: the thread id belongs to the hook thread started above.
                    unsafe {
                        let _ = PostThreadMessageW(thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                    }
                }
                Err(DriverError::Os {
                    operation: "watch_motion",
                    message: "timed out while starting the motion hook".into(),
                })
            }
        }
    }

    pub(crate) fn unwatch(&self, id: WatchId) -> Result<()> {
        let Some(registration) = lock(&self.watches).remove(&id.0) else {
            return Ok(());
        };
        self.release(id, registration, false)
    }

    pub(crate) fn unwatch_motion(&self, id: WatchId) -> Result<()> {
        let Some(registration) = lock(&self.motions).remove(&id.0) else {
            return Ok(());
        };
        self.release(id, registration, true)
    }

    /// Stop a registration's hook thread. `motion` names the map a timed-out stop is put back
    /// into, so a retry waits for the same callback or release.
    fn release(&self, id: WatchId, registration: Registration, motion: bool) -> Result<()> {
        let operation = if motion {
            "unwatch_motion"
        } else {
            "unwatch_input"
        };
        registration.alive.store(false, Ordering::Release);
        // Stop the hook first, so no new event is queued while an in-flight callback finishes.
        let posted =
            unsafe { PostThreadMessageW(registration.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        // Wait for a callback already in flight, bounded: a callback that blocks or re-enters the
        // driver must not hang stop. `alive == false` prevents a new one from starting.
        if !wait_for_delivery(&registration.delivery, RELEASE_TIMEOUT) {
            // Keep the id so a retry waits for the same callback instead of returning Ok while
            // one is still running. The hook itself is already stopping.
            self.keep(motion, id, registration);
            return Err(DriverError::Os {
                operation,
                message: "a callback is still running".into(),
            });
        }
        if posted.is_err() {
            // The hook thread is already gone; Windows released its hook with the thread.
            return Ok(());
        }
        match registration.released.recv_timeout(RELEASE_TIMEOUT) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => Ok(()),
            Err(RecvTimeoutError::Timeout) => {
                // Same retry contract as a delivery timeout: keep the id so a retry waits for
                // this thread to report its release instead of returning Ok unobserved.
                self.keep(motion, id, registration);
                Err(DriverError::Os {
                    operation,
                    message: "timed out while releasing the mouse hook".into(),
                })
            }
        }
    }

    fn keep(&self, motion: bool, id: WatchId, registration: Registration) {
        let map = if motion { &self.motions } else { &self.watches };
        lock(map).insert(id.0, registration);
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        let watches = self
            .watches
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        // No caller is left to unwatch: stop every hook thread and let its worker's channel
        // close. No waiting here, so a driver drop cannot stall on a UI Automation call.
        for (_, registration) in watches.drain() {
            registration.alive.store(false, Ordering::Release);
            // SAFETY: the thread id belongs to a live hook thread; a failed post means it is
            // already gone, and Windows released its hook with it.
            unsafe {
                let _ = PostThreadMessageW(registration.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        let motions = self
            .motions
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        for (_, registration) in motions.drain() {
            registration.alive.store(false, Ordering::Release);
            // SAFETY: same contract as the click hook above.
            unsafe {
                let _ = PostThreadMessageW(registration.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Whether no callback holds `delivery`, waiting at most `timeout`. A callback that has already
/// started cannot be interrupted; stop fails rather than hanging forever on it.
fn wait_for_delivery(delivery: &Mutex<()>, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match delivery.try_lock() {
            Ok(guard) => {
                drop(guard);
                return true;
            }
            // A panicking callback poisons the gate; `catch_unwind` already contained it, and no
            // thread is in the callback any more.
            Err(std::sync::TryLockError::Poisoned(guard)) => {
                drop(guard);
                return true;
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10).min(left));
            }
        }
    }
}

fn spawn(name: &str, run: impl FnOnce() + Send + 'static, operation: &'static str) -> Result<()> {
    thread::Builder::new()
        .name(name.into())
        .spawn(run)
        .map(|_| ())
        .map_err(|error| DriverError::Os {
            operation,
            message: format!("could not start the {name} thread: {error}"),
        })
}

/// The hook thread: install the mouse hook, pump messages until `WM_QUIT`, then unhook.
fn run_hook(
    context: Arc<Context>,
    ready: SyncSender<std::result::Result<u32, DriverError>>,
    released: mpsc::Sender<()>,
) {
    HOOK.with(|slot| *slot.borrow_mut() = Some(context.clone()));
    // Force the thread's message queue now, so PostThreadMessageW can reach it once ready.
    let mut message = MSG::default();
    // SAFETY: a message peek on this thread's queue; `message` is a valid out-pointer.
    unsafe {
        let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
    }
    let thread_id = unsafe { GetCurrentThreadId() };
    context.thread_id.store(thread_id, Ordering::Release);
    // The start timed out before this thread reached here (and could not post WM_QUIT yet).
    if !context.alive.load(Ordering::Acquire) {
        HOOK.with(|slot| *slot.borrow_mut() = None);
        let _ = released.send(());
        return;
    }

    // SAFETY: a global low-level mouse hook; `hmod` must be None for WH_MOUSE_LL and the thread
    // id 0. The callback matches HOOKPROC and only touches this thread's `HOOK` slot.
    match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(hook_proc), None, 0) } {
        Ok(hook) => {
            if ready.send(Ok(thread_id)).is_ok() {
                loop {
                    // SAFETY: pumps this thread's queue; the hook callback runs from here.
                    let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
                    if result.0 <= 0 {
                        break;
                    }
                }
            }
            // Either the caller timed out (nobody will ever post WM_QUIT) or the loop ended:
            // unhook on this thread before leaving.
            // SAFETY: the hook was installed above on this thread and is unhooked once.
            unsafe {
                let _ = UnhookWindowsHookEx(hook);
            }
        }
        Err(error) => {
            let _ = ready.send(Err(DriverError::Os {
                operation: "watch_input",
                message: format!("SetWindowsHookExW failed: {error}"),
            }));
        }
    }

    HOOK.with(|slot| *slot.borrow_mut() = None);
    let _ = released.send(());
}

/// The motion hook thread: install a low-level mouse hook, pump messages until `WM_QUIT`, then
/// unhook. Only `WM_MOUSEMOVE` reaches the listener.
fn run_motion_hook(
    context: Arc<MotionContext>,
    ready: SyncSender<std::result::Result<u32, DriverError>>,
    released: mpsc::Sender<()>,
) {
    MOTION.with(|slot| *slot.borrow_mut() = Some(context.clone()));
    // Force the thread's message queue now, so PostThreadMessageW can reach it once ready.
    let mut message = MSG::default();
    // SAFETY: a message peek on this thread's queue; `message` is a valid out-pointer.
    unsafe {
        let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
    }
    let thread_id = unsafe { GetCurrentThreadId() };
    context.thread_id.store(thread_id, Ordering::Release);
    // The start timed out before this thread reached here (and could not post WM_QUIT yet).
    if !context.alive.load(Ordering::Acquire) {
        MOTION.with(|slot| *slot.borrow_mut() = None);
        let _ = released.send(());
        return;
    }

    // SAFETY: a global low-level mouse hook; `hmod` must be None for WH_MOUSE_LL and the thread
    // id 0. The callback matches HOOKPROC and only touches this thread's `MOTION` slot.
    match unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(motion_proc), None, 0) } {
        Ok(hook) => {
            if ready.send(Ok(thread_id)).is_ok() {
                loop {
                    // SAFETY: pumps this thread's queue; the hook callback runs from here.
                    let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
                    if result.0 <= 0 {
                        break;
                    }
                }
            }
            // Either the caller timed out (nobody will ever post WM_QUIT) or the loop ended:
            // unhook on this thread before leaving.
            // SAFETY: the hook was installed above on this thread and is unhooked once.
            unsafe {
                let _ = UnhookWindowsHookEx(hook);
            }
        }
        Err(error) => {
            let _ = ready.send(Err(DriverError::Os {
                operation: "watch_motion",
                message: format!("SetWindowsHookExW failed: {error}"),
            }));
        }
    }

    MOTION.with(|slot| *slot.borrow_mut() = None);
    let _ = released.send(());
}

/// Runs on the motion hook thread for every mouse event. Only movement gets past the check; a
/// move costs two comparisons plus, at most once per `MOTION_MS`, the listener call.
unsafe extern "system" fn motion_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && wparam.0 as u32 == WM_MOUSEMOVE {
        // A panic must not unwind across the Windows callback boundary.
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let Some(context) = MOTION.with(|slot| slot.borrow().clone()) else {
                return;
            };
            if !context.alive.load(Ordering::Acquire) || !context.allowed() {
                return;
            }
            // Gate on `delivery` so unwatch never returns while the callback runs.
            let _guard = context
                .delivery
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            (context.on_move)();
        }));
    }
    // SAFETY: passing the event on is required; a listen-only hook never changes it.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Runs on the hook thread for every mouse event. It must stay fast: a slow low-level hook is
/// silently removed by Windows.
unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let message = wparam.0 as u32;
    // The hook sees every mouse message, including thousands of moves a second; only clicks and
    // scrolls get past this check, so a move costs two comparisons and nothing else.
    if code >= 0 && (is_click(message) || is_scroll(message)) {
        // A panic must not unwind across the Windows callback boundary.
        let _ = catch_unwind(AssertUnwindSafe(|| forward(message, lparam)));
    }
    // SAFETY: passing the event on is required; a listen-only hook never changes it.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Only called for a click or scroll message.
fn forward(message: u32, lparam: LPARAM) {
    let Some(context) = HOOK.with(|slot| slot.borrow().clone()) else {
        return;
    };
    if !context.alive.load(Ordering::Acquire) || lparam.0 == 0 {
        return;
    }
    // SAFETY: for a click or scroll message a low-level mouse hook's lparam points to an
    // MSLLHOOKSTRUCT.
    let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
    let at = SystemTime::now();
    // A cheap user32 call, so the window is the one the event happened in even when the queue
    // and the hit-test delay reporting it (#164).
    // SAFETY: no borrowed state; an unhit point yields the desktop window.
    let window = unsafe { WindowFromPoint(info.pt) }.0 as isize;
    // Another cheap user32 call, so the app survives the window being closed by this very click.
    // SAFETY: `pid` is a valid out-pointer; a window that is gone leaves it 0.
    let mut pid = 0u32;
    // SAFETY: a handle that was just read; a closed window only fails the call.
    unsafe { GetWindowThreadProcessId(HWND(window as *mut _), Some(&mut pid)) };
    let _ = if is_click(message) {
        context.tx.try_send(Raw::Click {
            at,
            point: info.pt,
            pid,
            window,
        })
    } else if context.scroll_allowed() {
        context.tx.try_send(Raw::Scroll {
            at,
            point: info.pt,
            pid,
            window,
        })
    } else {
        Ok(())
    };
}

/// A button press; releases and double-click messages would duplicate it.
fn is_click(message: u32) -> bool {
    matches!(message, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN)
}

fn is_scroll(message: u32) -> bool {
    matches!(message, WM_MOUSEWHEEL | WM_MOUSEHWHEEL)
}

fn run_worker(
    rx: Receiver<Raw>,
    on_event: InputEventCallback,
    uia: Arc<Uia>,
    alive: Arc<AtomicBool>,
    delivery: Arc<Mutex<()>>,
) {
    let mut last_scroll: Option<Instant> = None;
    while let Ok(raw) = rx.recv() {
        if !alive.load(Ordering::Acquire) {
            break;
        }
        let event = match raw {
            Raw::Scroll {
                at,
                point,
                pid,
                window,
            } => {
                if last_scroll.is_some_and(|t| t.elapsed() < SCROLL_INTERVAL) {
                    continue;
                }
                let Some((display, _, _)) = screen::point_fractions(point) else {
                    continue;
                };
                last_scroll = Some(Instant::now());
                InputEvent::Scroll {
                    at,
                    display,
                    app: event_app(pid, window),
                }
            }
            Raw::Click {
                at,
                point,
                pid,
                window,
            } => {
                let Some((display, x, y)) = screen::point_fractions(point) else {
                    continue;
                };
                // The app comes from the raw hook-time handle: its owner is the window the pid
                // was read from, and `event_app` resolves the top level itself — rooting first
                // would make a helper-process content window (WebView2, CEF) disagree with the
                // hook-time pid and name the helper instead of the host app (#164).
                let app = event_app(pid, window);
                // The top level, so the hit-test can accept helper-process content inside the
                // clicked window.
                let window = root_window(window);
                // A failed hit-test puts no element in the event; the click itself still counts.
                // The element is accepted only from the app the click belonged to, or from
                // helper-process content inside its window: a window that moved under the point
                // since cannot name it (#164). The hit-test also needs the live window: with the
                // clicked one gone (a menu closes on the click), whatever sits under the point
                // now is not what was clicked, and a same-app element there would only mislabel
                // the click.
                let element = (window != 0)
                    .then(|| {
                        app.as_ref().and_then(|app| app.pid).and_then(|pid| {
                            uia.element_from_point(point, pid, window).ok().flatten()
                        })
                    })
                    .flatten();
                InputEvent::Click {
                    at,
                    display,
                    x,
                    y,
                    element,
                    app,
                }
            }
        };
        // The callback starts only under this gate and after the stop flag is checked there, so
        // `unwatch_input` can wait for an in-flight callback and guarantee none follows it.
        let gate = lock(&delivery);
        if !alive.load(Ordering::Acquire) {
            break;
        }
        let _ = catch_unwind(AssertUnwindSafe(|| on_event(event)));
        drop(gate);
    }
}

/// The app a click or scroll belonged to. The window first, when the hook-time pid still names
/// it — the pid was read from that very window, so a handle reused by another process since is
/// not the window the event happened in — and its top level resolves a UWP frame host to its
/// hosted app (the pid the hook read over the caption is the frame host's, not the app's).
/// Without a live window — a menu closes on the click — the pid still names the process; a frame
/// host without its window cannot name the app it hosts, so it stays `None`, which the Recorder
/// treats as excluded while a list exists (#164).
fn event_app(pid: u32, window: isize) -> Option<AppRef> {
    let app = |app_pid: u32, path: PathBuf| {
        Some(AppRef {
            name: process::display_name(&path),
            id: Some(path.to_string_lossy().into_owned()),
            pid: Some(app_pid),
        })
    };
    if window != 0 {
        // SAFETY: the raw handle was read from `WindowFromPoint` for this event; reading a window
        // that has since closed only fails, it does not touch freed memory.
        let window = HWND(window as *mut _);
        let mut owner = 0u32;
        // SAFETY: `owner` is a valid out-pointer.
        unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
        if owner == pid {
            // The top level, so a UWP app's frame host is found from any child under the point.
            // SAFETY: a live window handle; a closed one only fails the call.
            let (app_pid, path) = process::window_app(unsafe { GetAncestor(window, GA_ROOT) });
            if let Some(path) = path {
                return app(app_pid, path);
            }
        }
    }
    let path = process::exe_path(pid)?;
    if process::is_frame_host(&path) {
        return None;
    }
    app(pid, path)
}

/// The top-level window a hook-time handle belongs to. A null handle stays null.
fn root_window(window: isize) -> isize {
    // SAFETY: the raw handle was read from `WindowFromPoint` for this event; a window that has
    // since closed only fails the call.
    unsafe { GetAncestor(HWND(window as *mut _), GA_ROOT) }.0 as isize
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{WM_LBUTTONUP, WM_MOUSEMOVE, WM_XBUTTONDOWN};

    #[test]
    fn only_button_presses_are_clicks() {
        assert!(is_click(WM_LBUTTONDOWN));
        assert!(is_click(WM_RBUTTONDOWN));
        assert!(is_click(WM_MBUTTONDOWN));
        assert!(!is_click(WM_LBUTTONUP));
        assert!(!is_click(WM_XBUTTONDOWN));
        assert!(!is_click(WM_MOUSEMOVE));
    }

    #[test]
    fn scroll_bursts_are_coalesced_before_the_queue() {
        let (tx, _rx) = mpsc::sync_channel(1);
        let context = Context {
            tx,
            alive: Arc::new(AtomicBool::new(true)),
            thread_id: AtomicU32::new(0),
            started: Instant::now()
                .checked_sub(Duration::from_secs(1))
                .expect("a second ago"),
            last_scroll: AtomicU64::new(u64::MAX),
        };
        assert!(context.scroll_allowed(), "the first scroll is sent");
        assert!(!context.scroll_allowed(), "a burst is coalesced");
    }

    #[test]
    fn the_delivery_wait_is_bounded() {
        let gate = Mutex::new(());
        let held = gate.lock().unwrap();
        assert!(!wait_for_delivery(&gate, Duration::from_millis(20)));
        drop(held);
        assert!(wait_for_delivery(&gate, Duration::from_millis(20)));
    }

    #[test]
    fn only_wheel_messages_are_scrolls() {
        assert!(is_scroll(WM_MOUSEWHEEL));
        assert!(is_scroll(WM_MOUSEHWHEEL));
        assert!(!is_scroll(WM_LBUTTONDOWN));
        assert!(!is_scroll(WM_MOUSEMOVE));
    }
}
