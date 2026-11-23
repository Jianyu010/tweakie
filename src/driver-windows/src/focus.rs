//! A listen-only watch of the foreground window (`EVENT_SYSTEM_FOREGROUND`).
//!
//! One out-of-context WinEvent hook runs on its own thread with a message loop
//! ([`super::winevent`]); the callback only names the window's owner and hands the pid to the
//! listener.
//!
//! Every foreground-window change is reported, including a switch between two windows of one app:
//! a caller that keeps a window title needs to see that change too. A caller must not call back
//! into the driver from the callback (`unwatch_focus` waits for the hook thread to exit).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use driver::{FocusCallback, Result, WatchId};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_SYSTEM_FOREGROUND, GetWindowThreadProcessId, WINEVENT_OUTOFCONTEXT,
};

use crate::winevent;

/// Focus watches owned by this driver. The contract's "unknown ids are ignored" lives here, so a
/// second caller cannot disturb the first.
#[derive(Debug, Default)]
pub(crate) struct Manager {
    watches: Mutex<HashMap<u32, winevent::Watch>>,
    next_id: AtomicU32,
}

impl Manager {
    pub(crate) fn watch(&self, on_change: FocusCallback) -> Result<WatchId> {
        let raw = self.next_id.fetch_add(1, Ordering::Relaxed);
        let handler: winevent::Handler = Arc::new(move |event, hwnd| {
            if event != EVENT_SYSTEM_FOREGROUND {
                return;
            }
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
            on_change(pid);
        });
        let watch = winevent::start(
            "watch_focus",
            "tweakie-focus-hook",
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            WINEVENT_OUTOFCONTEXT,
            handler,
        )?;
        lock(&self.watches).insert(raw, watch);
        Ok(WatchId(raw))
    }

    pub(crate) fn unwatch(&self, id: WatchId) -> Result<()> {
        let Some(watch) = lock(&self.watches).remove(&id.0) else {
            return Ok(());
        };
        watch.finish("unwatch_focus")
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        let watches = self
            .watches
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        // No caller is left to unwatch: stop every hook thread without waiting, so a driver
        // drop cannot stall.
        for (_, watch) in watches.drain() {
            watch.abandon();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}
