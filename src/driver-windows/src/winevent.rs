//! Out-of-context WinEvent hook threads shared by the focus and geometry watches.
//!
//! Each watch owns one thread that installs a hook and pumps its messages; an out-of-context
//! hook reports through that thread's queue, so it is never in the path of a low-level input
//! hook and cannot delay input. The callback only hands the event and the window to the
//! caller's handler: naming the window (focus) or reading its geometry is the caller's job.
//!
//! The handler runs on the hook thread, so it must stay short and must not call back into the
//! driver (`unwatch_*` waits for that thread to exit). Events of child elements are dropped
//! before the handler: `id_object == OBJID_WINDOW` (0) and `id_child == CHILDID_SELF` (0) is a
//! change of a window itself, not of a menu or of a control inside one.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use driver::{DriverError, Result};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW, WM_QUIT,
};

const START_TIMEOUT: Duration = Duration::from_secs(5);
const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

/// Called with the event and the window it named, on the hook thread.
pub(crate) type Handler = Arc<dyn Fn(u32, HWND) + Send + Sync>;

/// Handlers by hook handle. A WinEventProc receives its own hook handle, which is the only way
/// to find the handler: `SetWinEventHook` has no context pointer.
static HANDLERS: std::sync::LazyLock<Mutex<HashMap<isize, Handler>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// A running hook thread. Dropping it does not stop the thread; call [`finish`](Self::finish) or
/// [`abandon`](Self::abandon) first.
pub(crate) struct Watch {
    thread_id: u32,
    /// Signalled when the hook thread has unhooked and exited.
    released: Receiver<()>,
}

impl std::fmt::Debug for Watch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watch")
            .field("thread_id", &self.thread_id)
            .finish()
    }
}

impl Watch {
    /// Post `WM_QUIT` and wait for the thread to unhook and exit.
    pub(crate) fn finish(self, operation: &'static str) -> Result<()> {
        // A failed post means the thread is already gone, and Windows released its hook with it.
        // SAFETY: the thread id belongs to the hook thread; a failed post means it is gone.
        if unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }.is_err() {
            return Ok(());
        }
        // Called from the hook's own callback, as when the last listener is dropped inside it:
        // the thread cannot pump this message until the callback returns, so waiting here would
        // stall it until the release timeout. It exits on its own once the callback is done.
        // SAFETY: `GetCurrentThreadId` is always safe and names the calling thread.
        if unsafe { GetCurrentThreadId() } == self.thread_id {
            return Ok(());
        }
        match self.released.recv_timeout(RELEASE_TIMEOUT) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => Ok(()),
            Err(RecvTimeoutError::Timeout) => Err(DriverError::Os {
                operation,
                message: "timed out while releasing the WinEvent hook".into(),
            }),
        }
    }

    /// Ask the thread to unhook and exit without waiting. Used when the driver itself drops: no
    /// caller is left to wait, and a drop must not stall. Windows releases a hook with its
    /// thread.
    pub(crate) fn abandon(&self) {
        // SAFETY: the thread id belongs to the hook thread; a failed post means it is gone.
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

/// Start one out-of-context hook for `event_min..=event_max` on its own message-loop thread.
/// `flags` must include `WINEVENT_OUTOFCONTEXT`.
pub(crate) fn start(
    operation: &'static str,
    thread_name: &'static str,
    event_min: u32,
    event_max: u32,
    flags: u32,
    handler: Handler,
) -> Result<Watch> {
    let thread_id = Arc::new(AtomicU32::new(0));
    // Set when the start times out: the thread may not have published its id (and queue) yet,
    // so the flag is the only way to stop it once it gets there.
    let aborted = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::sync_channel(1);
    let (released_tx, released_rx) = mpsc::channel();
    let hook_thread_id = thread_id.clone();
    let hook_aborted = aborted.clone();
    thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            run(
                handler,
                event_min,
                event_max,
                flags,
                hook_thread_id,
                hook_aborted,
                ready_tx,
                released_tx,
            );
        })
        .map_err(|error| DriverError::Os {
            operation,
            message: format!("could not start the WinEvent hook thread: {error}"),
        })?;

    match ready_rx.recv_timeout(START_TIMEOUT) {
        Ok(Ok(thread_id)) => Ok(Watch {
            thread_id,
            released: released_rx,
        }),
        Ok(Err(message)) => Err(DriverError::Os { operation, message }),
        Err(_) => {
            aborted.store(true, Ordering::Release);
            let id = thread_id.load(Ordering::Acquire);
            if id != 0 {
                // The thread started but did not report in time; stop its message loop too.
                // SAFETY: the id belongs to the hook thread started above.
                unsafe {
                    let _ = PostThreadMessageW(id, WM_QUIT, WPARAM(0), LPARAM(0));
                }
            }
            Err(DriverError::Os {
                operation,
                message: "timed out while starting the WinEvent hook".into(),
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    handler: Handler,
    event_min: u32,
    event_max: u32,
    flags: u32,
    thread_id: Arc<AtomicU32>,
    aborted: Arc<AtomicBool>,
    ready: SyncSender<std::result::Result<u32, String>>,
    released: mpsc::Sender<()>,
) {
    // SAFETY: called on the thread that will pump messages; ids belong to this process.
    let id = unsafe { GetCurrentThreadId() };
    // Create this thread's message queue before publishing the id: `WM_QUIT` posted to a thread
    // without one is lost, so every path that can post (a start timeout, `unwatch`, the
    // manager's drop) must only be able to find the id once the queue exists. `PM_NOREMOVE`
    // leaves the queue as it is.
    let mut message = MSG::default();
    // SAFETY: called on the thread that will pump messages.
    unsafe {
        let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
    }
    thread_id.store(id, Ordering::Release);
    // SAFETY: the hook is out of context, so Windows posts its events to this thread's message
    // loop; the callback matches `WinEventProc`.
    let hook = unsafe { SetWinEventHook(event_min, event_max, None, Some(hook_proc), 0, 0, flags) };
    if hook.0.is_null() {
        let _ = ready.send(Err("SetWinEventHook failed".into()));
        return;
    }
    lock(&HANDLERS).insert(key(hook), handler);
    let _ = ready.send(Ok(id));

    // The start timed out before the hook was ready (or the caller gave up): no one will ever
    // post WM_QUIT to this thread once the id is published, so leave here instead of pumping.
    if aborted.load(Ordering::Acquire) {
        lock(&HANDLERS).remove(&key(hook));
        // SAFETY: `hook` is the handle `SetWinEventHook` returned on this thread.
        unsafe {
            let _ = UnhookWinEvent(hook);
        }
        let _ = released.send(());
        return;
    }

    // SAFETY: a message loop on the thread that installed the out-of-context hook.
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {}

    lock(&HANDLERS).remove(&key(hook));
    // SAFETY: `hook` is the handle `SetWinEventHook` returned on this thread.
    unsafe {
        let _ = UnhookWinEvent(hook);
    }
    let _ = released.send(());
}

fn key(hook: HWINEVENTHOOK) -> isize {
    hook.0 as isize
}

unsafe extern "system" fn hook_proc(
    hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != 0 || id_child != 0 {
        return;
    }
    // The handler is cloned out before it runs: a handler that unwatches would otherwise
    // deadlock on the map lock it is held under.
    let Some(handler) = lock(&HANDLERS).get(&key(hook)).cloned() else {
        return;
    };
    handler(event, hwnd);
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}
