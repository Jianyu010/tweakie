//! A listen-only watch of the foreground window (`EVENT_SYSTEM_FOREGROUND`).
//!
//! One out-of-context WinEvent hook runs on its own thread with a message loop; the callback only
//! names the window's owner and hands the pid to the listener. The OS posts the event to that
//! thread, so the hook is never in the path of a low-level input hook and cannot delay input.
//!
//! Every foreground-window change is reported, including a switch between two windows of one app:
//! a caller that keeps a window title needs to see that change too. A caller must not call back
//! into the driver from the callback (`unwatch_focus` waits for the hook thread to exit).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use driver::{DriverError, FocusCallback, Result, WatchId};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_SYSTEM_FOREGROUND, GetMessageW, GetWindowThreadProcessId, MSG, PM_NOREMOVE, PeekMessageW,
    PostThreadMessageW, WINEVENT_OUTOFCONTEXT, WM_QUIT,
};

const START_TIMEOUT: Duration = Duration::from_secs(5);
const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

/// Callbacks by hook handle. A WinEventProc receives its own hook handle, which is the only way
/// to find the callback: `SetWinEventHook` has no context pointer.
static CALLBACKS: std::sync::LazyLock<Mutex<HashMap<isize, FocusCallback>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Focus watches owned by this driver. The contract's "unknown ids are ignored" lives here, so a
/// second caller cannot disturb the first.
#[derive(Debug, Default)]
pub(crate) struct Manager {
    watches: Mutex<HashMap<u32, Registration>>,
    next_id: AtomicU32,
}

struct Registration {
    thread_id: u32,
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
    pub(crate) fn watch(&self, on_change: FocusCallback) -> Result<WatchId> {
        let raw = self.next_id.fetch_add(1, Ordering::Relaxed);
        let thread_id = Arc::new(AtomicU32::new(0));
        // Set when the start times out: the thread may not have published its id (and queue) yet,
        // so the flag is the only way to stop it once it gets there.
        let aborted = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (released_tx, released_rx) = mpsc::channel();
        let hook_thread_id = thread_id.clone();
        let hook_aborted = aborted.clone();
        thread::Builder::new()
            .name("tweakie-focus-hook".into())
            .spawn(move || {
                run_hook(
                    on_change,
                    hook_thread_id,
                    hook_aborted,
                    ready_tx,
                    released_tx,
                );
            })
            .map_err(|error| DriverError::Os {
                operation: "watch_focus",
                message: format!("could not start the focus hook thread: {error}"),
            })?;

        match ready_rx.recv_timeout(START_TIMEOUT) {
            Ok(Ok(id)) => {
                lock(&self.watches).insert(
                    raw,
                    Registration {
                        thread_id: id,
                        released: released_rx,
                    },
                );
                Ok(WatchId(raw))
            }
            Ok(Err(message)) => Err(DriverError::Os {
                operation: "watch_focus",
                message,
            }),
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
                    operation: "watch_focus",
                    message: "timed out while starting the focus hook".into(),
                })
            }
        }
    }

    pub(crate) fn unwatch(&self, id: WatchId) -> Result<()> {
        let Some(registration) = lock(&self.watches).remove(&id.0) else {
            return Ok(());
        };
        // SAFETY: the thread id belongs to the hook thread; a failed post means it is already
        // gone, and Windows released its hook with it.
        let posted =
            unsafe { PostThreadMessageW(registration.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if posted.is_err() {
            return Ok(());
        }
        // Called from the hook's own callback, as when the last focus listener is dropped inside
        // it: the thread cannot pump this message until the callback returns, so waiting here
        // would stall it until the release timeout. It exits on its own once the callback is done.
        // SAFETY: `GetCurrentThreadId` is always safe and names the calling thread.
        if unsafe { GetCurrentThreadId() } == registration.thread_id {
            return Ok(());
        }
        match registration.released.recv_timeout(RELEASE_TIMEOUT) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => Ok(()),
            Err(RecvTimeoutError::Timeout) => Err(DriverError::Os {
                operation: "unwatch_focus",
                message: "timed out while releasing the focus hook".into(),
            }),
        }
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        let watches = self
            .watches
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        // No caller is left to unwatch: stop every hook thread. No waiting here, so a driver
        // drop cannot stall; Windows releases a hook with its thread.
        for (_, registration) in watches.drain() {
            // SAFETY: the thread id belongs to a live hook thread; a failed post means it is
            // already gone.
            unsafe {
                let _ = PostThreadMessageW(registration.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
    }
}

fn run_hook(
    on_change: FocusCallback,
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
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(hook_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        )
    };
    if hook.0.is_null() {
        let _ = ready.send(Err("SetWinEventHook failed".into()));
        return;
    }
    lock(&CALLBACKS).insert(key(hook), on_change);
    let _ = ready.send(Ok(id));

    // The start timed out before the hook was ready (or the caller gave up): no one will ever
    // post WM_QUIT to this thread once the id is published, so leave here instead of pumping.
    if aborted.load(Ordering::Acquire) {
        lock(&CALLBACKS).remove(&key(hook));
        // SAFETY: `hook` is the handle `SetWinEventHook` returned on this thread.
        unsafe {
            let _ = UnhookWinEvent(hook);
        }
        let _ = released.send(());
        return;
    }

    // SAFETY: a message loop on the thread that installed the out-of-context hook.
    while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {}

    lock(&CALLBACKS).remove(&key(hook));
    // SAFETY: `hook` is the handle `SetWinEventHook` returned on this thread.
    unsafe {
        let _ = UnhookWinEvent(hook);
    }
    let _ = released.send(());
}

fn key(hook: HWINEVENTHOOK) -> isize {
    hook.0 as isize
}

/// `idobject == OBJID_WINDOW` (0) and `idchild == CHILDID_SELF` (0) is a change of the window
/// itself, not of a menu or a child; the foreground event is the only one this hook asks for.
unsafe extern "system" fn hook_proc(
    hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if event != EVENT_SYSTEM_FOREGROUND || id_object != 0 || id_child != 0 {
        return;
    }
    // The callback is cloned out before it runs: a callback that unwatches would otherwise
    // deadlock on the map lock it is held under.
    let Some(callback) = lock(&CALLBACKS).get(&key(hook)).cloned() else {
        return;
    };
    let pid = if hwnd.is_invalid() {
        None
    } else {
        let mut pid = 0u32;
        // SAFETY: `hwnd` is the window the event named.
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        (pid != 0).then_some(pid)
    };
    callback(pid);
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}
