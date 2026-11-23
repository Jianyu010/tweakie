//! A listen-only watch of workspace changes (NSWorkspace).
//!
//! `EVENT_OBJECT_LOCATIONCHANGE`'s macOS counterpart without extra permissions is the set of
//! notifications NSWorkspace posts: the active Space changed (a virtual-desktop switch), an app
//! was activated, hidden or unhidden. Those are the changes that move whole windows in or out of
//! the caller's view. They need no Accessibility permission — NSWorkspace posts on the main
//! thread, where the app's run loop lives.
//!
//! Notifications that name Tweakie itself are filtered out, including its own activation (clicking
//! the panel makes it frontmost) and its own hide or unhide: the caller's window list does not
//! change.
//!
//! Moving a window inside one Space posts nothing this driver can hear without an AX observer
//! per app, so the caller's fallback read covers it, as [`super::focus`] leaves a window switch
//! inside one app to its fallback.

use std::collections::HashMap;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};

use block2::RcBlock;
use driver::{GeometryCallback, Result, WatchId};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2_app_kit::{
    NSRunningApplication, NSWorkspace, NSWorkspaceActiveSpaceDidChangeNotification,
    NSWorkspaceApplicationKey, NSWorkspaceDidActivateApplicationNotification,
    NSWorkspaceDidHideApplicationNotification, NSWorkspaceDidUnhideApplicationNotification,
};
use objc2_foundation::{NSNotification, NSObjectProtocol};

/// Observers by watch id. Each entry is the +1 raw pointer `Retained::into_raw` handed over, so
/// the tokens stay alive until `unwatch` takes them back. A raw pointer is not `Send`; it is kept
/// as its address and only turned back into a token on the calling thread.
struct Watchers {
    next: AtomicU32,
    tokens: HashMap<u32, Vec<usize>>,
}

static WATCHERS: LazyLock<Mutex<Watchers>> = LazyLock::new(|| {
    Mutex::new(Watchers {
        next: AtomicU32::new(1),
        tokens: HashMap::new(),
    })
});

pub fn watch(on_change: GeometryCallback) -> Result<WatchId> {
    autoreleasepool(|_| {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        let plain = on_change.clone();
        let block = RcBlock::new(move |_notification: NonNull<NSNotification>| {
            autoreleasepool(|_| plain());
        });
        // Neither activation nor hide/unhide has a skip-own-process flag: clicking Tweakie's
        // panel makes it frontmost and hiding it hides Tweakie, and either would wake a read
        // nothing changed. Ask the notification which app it is about and stay quiet for
        // ourselves, matching `WINEVENT_SKIPOWNPROCESS` on Windows.
        let filtered = on_change.clone();
        let own_filtered = RcBlock::new(move |notification: NonNull<NSNotification>| {
            autoreleasepool(|_| {
                // SAFETY: NSWorkspace passes the notification for the duration of the call.
                let notification = unsafe { notification.as_ref() };
                if !own_app(notification) {
                    filtered();
                }
            });
        });
        // SAFETY: the names are framework constants and every observer is for all apps. The
        // queue is `None`, so each block runs on the thread that posts — NSWorkspace posts on
        // the main thread. Its captured callback is `Send + Sync`; the block itself is not
        // movable across threads, which holds because only the posting (main) thread runs it.
        let raw = unsafe {
            [
                center.addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceActiveSpaceDidChangeNotification),
                    None,
                    None,
                    &block,
                ),
                center.addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceDidActivateApplicationNotification),
                    None,
                    None,
                    &own_filtered,
                ),
                center.addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceDidHideApplicationNotification),
                    None,
                    None,
                    &own_filtered,
                ),
                center.addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceDidUnhideApplicationNotification),
                    None,
                    None,
                    &own_filtered,
                ),
            ]
        }
        .map(|observer| Retained::into_raw(observer) as usize)
        .into_iter()
        .collect::<Vec<_>>();
        let mut watchers = lock();
        let id = watchers.next.fetch_add(1, Ordering::Relaxed);
        watchers.tokens.insert(id, raw);
        Ok(WatchId(id))
    })
}

/// The `NSRunningApplication` a value names, if it is one.
fn app_pid(value: &AnyObject) -> Option<u32> {
    value
        .downcast_ref::<NSRunningApplication>()
        .and_then(|app| u32::try_from(app.processIdentifier()).ok())
}

/// Whether the notification is about Tweakie itself. The app notifications (`didActivate`,
/// `didHide`, `didUnhide`) carry the app either as the notification object or under
/// `NSWorkspaceApplicationKey` in `userInfo`; both carriers are checked, so the filter holds
/// whichever the framework fills in. Asking the notification, not `frontmostApplication`,
/// matters because a queued notification can name an app that is no longer frontmost when the
/// block runs. Space changes name no app and are never ours.
fn own_app(notification: &NSNotification) -> bool {
    let own = std::process::id();
    if let Some(pid) = notification.object().and_then(|object| app_pid(&object)) {
        return pid == own;
    }
    notification
        .userInfo()
        .and_then(|info| {
            // SAFETY: `NSWorkspaceApplicationKey` is an immutable framework constant.
            let key = unsafe { NSWorkspaceApplicationKey };
            info.objectForKey(AsRef::<AnyObject>::as_ref(key))
        })
        .and_then(|app| app_pid(&app))
        .is_some_and(|pid| pid == own)
}

pub fn unwatch(id: WatchId) -> Result<()> {
    let Some(raw) = lock().tokens.remove(&id.0) else {
        return Ok(());
    };
    autoreleasepool(|_| {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        for raw in raw {
            // SAFETY: `raw` is exactly a pointer `Retained::into_raw` produced in `watch`, and it
            // is taken out of the map once. The token is released when `observer` drops below.
            let Some(observer) =
                (unsafe { Retained::from_raw(raw as *mut ProtocolObject<dyn NSObjectProtocol>) })
            else {
                continue;
            };
            let object: &AnyObject = AsRef::<AnyObject>::as_ref(&*observer);
            // SAFETY: `object` is the observer token this watch registered.
            unsafe {
                center.removeObserver(object);
            }
        }
    });
    Ok(())
}

fn lock() -> MutexGuard<'static, Watchers> {
    WATCHERS.lock().unwrap_or_else(|error| error.into_inner())
}
