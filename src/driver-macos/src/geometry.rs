//! A listen-only watch of workspace changes (NSWorkspace).
//!
//! `EVENT_OBJECT_LOCATIONCHANGE`'s macOS counterpart without extra permissions is the set of
//! notifications NSWorkspace posts: the active Space changed (a virtual-desktop switch), an app
//! was activated, hidden or unhidden. Those are the changes that move whole windows in or out of
//! the caller's view. They need no Accessibility permission — NSWorkspace posts on the main
//! thread, where the app's run loop lives.
//!
//! Activating Tweakie itself is filtered out: clicking the panel makes it frontmost, and the
//! caller's window list does not change.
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
    NSWorkspace, NSWorkspaceActiveSpaceDidChangeNotification,
    NSWorkspaceDidActivateApplicationNotification, NSWorkspaceDidHideApplicationNotification,
    NSWorkspaceDidUnhideApplicationNotification,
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
        // Activation has no skip-own-process flag: clicking Tweakie's own panel makes it the
        // frontmost app, and the callback would wake a read nothing changed. Ask who was
        // activated and stay quiet for ourselves, matching `WINEVENT_SKIPOWNPROCESS` on Windows.
        let activation = on_change.clone();
        let own_activation = RcBlock::new(move |_notification: NonNull<NSNotification>| {
            autoreleasepool(|_| {
                let activated = NSWorkspace::sharedWorkspace()
                    .frontmostApplication()
                    .and_then(|app| u32::try_from(app.processIdentifier()).ok());
                if activated != Some(std::process::id()) {
                    activation();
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
                    &own_activation,
                ),
                center.addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceDidHideApplicationNotification),
                    None,
                    None,
                    &block,
                ),
                center.addObserverForName_object_queue_usingBlock(
                    Some(NSWorkspaceDidUnhideApplicationNotification),
                    None,
                    None,
                    &block,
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
