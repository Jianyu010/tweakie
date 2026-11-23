//! A listen-only watch of app activation (NSWorkspace).
//!
//! `EVENT_SYSTEM_FOREGROUND`'s macOS counterpart for this driver is the source `focused_app`
//! already reads: `NSWorkspace`'s frontmost application. The watch registers for
//! `NSWorkspaceDidActivateApplicationNotification` and answers with the newly active app's pid.
//! It needs no Accessibility permission — NSWorkspace posts on the main thread, where the app's
//! run loop lives.
//!
//! App activation covers leaving Tweakie for another app, which is what the return and post
//! tails need. Switching between two windows of one app does not activate an app, so the
//! Recorder finds that change on its slow fallback read.

use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};

use block2::RcBlock;
use driver::{FocusCallback, Result, WatchId};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_app_kit::{NSWorkspace, NSWorkspaceDidActivateApplicationNotification};
use objc2_foundation::{NSNotification, NSObjectProtocol};

/// Observers by watch id. Each entry is the +1 raw pointer `Retained::into_raw` handed over, so
/// the token stays alive until `unwatch` takes it back. A raw pointer is not `Send`; it is kept
/// as its address and only turned back into a token on the calling thread.
struct Watchers {
    next: AtomicU32,
    tokens: HashMap<u32, usize>,
}

static WATCHERS: LazyLock<Mutex<Watchers>> = LazyLock::new(|| {
    Mutex::new(Watchers {
        next: AtomicU32::new(1),
        tokens: HashMap::new(),
    })
});

pub fn watch(on_change: FocusCallback) -> Result<WatchId> {
    autoreleasepool(|_| {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        let block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
            autoreleasepool(|_| {
                let pid = NSWorkspace::sharedWorkspace()
                    .frontmostApplication()
                    .and_then(|app| u32::try_from(app.processIdentifier()).ok());
                on_change(pid);
            });
        });
        // SAFETY: the name is a framework constant and the observer is for every app. The queue
        // is `None`, so the block runs on the thread that posts — NSWorkspace posts on the main
        // thread. Its captured callback is `Send + Sync`; the block itself is not movable across
        // threads, which holds because only the posting (main) thread runs it.
        let observer = unsafe {
            center.addObserverForName_object_queue_usingBlock(
                Some(NSWorkspaceDidActivateApplicationNotification),
                None,
                None,
                &block,
            )
        };
        let raw = Retained::into_raw(observer) as usize;
        let mut watchers = lock();
        let id = watchers.next.fetch_add(1, Ordering::Relaxed);
        watchers.tokens.insert(id, raw);
        Ok(WatchId(id))
    })
}

pub fn unwatch(id: WatchId) -> Result<()> {
    let Some(raw) = lock().tokens.remove(&id.0) else {
        return Ok(());
    };
    autoreleasepool(|_| {
        // SAFETY: `raw` is exactly the pointer `Retained::into_raw` produced in `watch`, and it
        // is taken out of the map once. The token is released when `observer` drops below.
        let Some(observer) =
            (unsafe { Retained::from_raw(raw as *mut ProtocolObject<dyn NSObjectProtocol>) })
        else {
            return;
        };
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        let object: &AnyObject = AsRef::<AnyObject>::as_ref(&*observer);
        // SAFETY: `object` is the observer token this call registered.
        unsafe {
            center.removeObserver(object);
        }
    });
    Ok(())
}

fn lock() -> MutexGuard<'static, Watchers> {
    WATCHERS.lock().unwrap_or_else(|error| error.into_inner())
}
