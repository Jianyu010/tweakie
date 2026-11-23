//! A listen-only watch of window geometry (move, resize, show, hide, close and z-order).
//!
//! One out-of-context WinEvent hook runs on its own thread with a message loop
//! ([`super::winevent`]). A caller that scores occlusion from `visible_windows` re-reads that
//! list on a wake instead of on a timer; the hook itself reads no window state.
//!
//! `WINEVENT_SKIPOWNPROCESS` keeps Tweakie's own windows out. The cat window moves on every
//! animation frame while it walks, so without it each step would wake the loop that draws it —
//! a busy loop that also changes nothing the caller reads (`visible_windows` never lists
//! Tweakie).
//!
//! Only top-level windows wake the caller: a child control's move, show or hide is not a change
//! of the window list the caller reads.
//!
//! Every change wakes the caller once, with no coalescing here: a throttle that dropped an event
//! inside its window would also drop the last event of a drag, and no move follows to replace it,
//! so the caller would keep a stale list until its fallback. A caller that pays per read throttles
//! its reads itself and keeps the change marked. The caller keeps a slow fallback anyway, because
//! remote-desktop sessions and display changes can drop events.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use driver::{GeometryCallback, Result, WatchId};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_REORDER,
    EVENT_OBJECT_SHOW, GA_ROOT, GetAncestor, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
};

use crate::winevent;

/// Geometry watches owned by this driver. The contract's "unknown ids are ignored" lives here,
/// so a second caller cannot disturb the first.
#[derive(Debug, Default)]
pub(crate) struct Manager {
    watches: Mutex<HashMap<u32, winevent::Watch>>,
    next_id: AtomicU32,
}

impl Manager {
    pub(crate) fn watch(&self, on_change: GeometryCallback) -> Result<WatchId> {
        let handler: winevent::Handler = Arc::new(move |event, hwnd| {
            // Only top-level windows appear in `visible_windows`; a child control's own move,
            // show or hide wakes nothing the caller reads. `winevent` already dropped element
            // events, but a child HWND's window-level events carry the same object ids.
            if watched(event) && top_level(hwnd) {
                on_change();
            }
        });
        let raw = self.next_id.fetch_add(1, Ordering::Relaxed);
        let watch = winevent::start(
            "watch_geometry",
            "tweakie-geometry-hook",
            EVENT_OBJECT_DESTROY,
            EVENT_OBJECT_LOCATIONCHANGE,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            handler,
        )?;
        lock(&self.watches).insert(raw, watch);
        Ok(WatchId(raw))
    }

    pub(crate) fn unwatch(&self, id: WatchId) -> Result<()> {
        let Some(watch) = lock(&self.watches).remove(&id.0) else {
            return Ok(());
        };
        watch.finish("unwatch_geometry")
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

/// Which events of the hook's range change what `visible_windows` would report. Focus, selection
/// and state changes arrive in the same range and are not geometry.
fn watched(event: u32) -> bool {
    matches!(
        event,
        EVENT_OBJECT_SHOW
            | EVENT_OBJECT_HIDE
            | EVENT_OBJECT_LOCATIONCHANGE
            | EVENT_OBJECT_DESTROY
            | EVENT_OBJECT_REORDER
    )
}

/// Whether the event names a top-level window, the only kind `visible_windows` lists. A window
/// already destroyed when its out-of-context event is delivered no longer answers `GetAncestor`;
/// a null root keeps the wake, because a destroyed window does change the list.
fn top_level(hwnd: HWND) -> bool {
    // SAFETY: `GetAncestor` only follows window links; a stale or missing handle yields null.
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    root.0.is_null() || root == hwnd
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_geometry_change_wakes_once() {
        for event in [
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_HIDE,
            EVENT_OBJECT_LOCATIONCHANGE,
            EVENT_OBJECT_DESTROY,
            EVENT_OBJECT_REORDER,
        ] {
            assert!(watched(event), "{event:#x} changes the window list");
        }
        assert!(!watched(0));
    }

    #[test]
    fn a_window_that_no_longer_answers_keeps_its_wake() {
        // A destroyed window is the most common stale handle: `GetAncestor` returns null for
        // it, and dropping that wake would lose the close until the fallback.
        assert!(top_level(HWND::default()));
    }
}
