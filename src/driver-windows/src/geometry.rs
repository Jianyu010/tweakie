//! A listen-only watch of window geometry (`EVENT_OBJECT_LOCATIONCHANGE` / `SHOW` / `HIDE`).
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
//! Wakes are coalesced to one per [`COALESCE`] on the hook thread: a drag posts many location
//! changes per frame, and a re-read that often is wasted work. A caller keeps a slow fallback
//! read anyway, because the last event of a drag can fall inside a coalescing window and because
//! remote-desktop sessions and display changes can drop events.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use driver::{GeometryCallback, Result, WatchId};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_OBJECT_HIDE, EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_SHOW, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS,
};

use crate::winevent;

/// The shortest gap between two wakes while windows move.
const COALESCE: Duration = Duration::from_millis(50);

/// Geometry watches owned by this driver. The contract's "unknown ids are ignored" lives here,
/// so a second caller cannot disturb the first.
#[derive(Debug, Default)]
pub(crate) struct Manager {
    watches: Mutex<HashMap<u32, winevent::Watch>>,
    next_id: AtomicU32,
}

impl Manager {
    pub(crate) fn watch(&self, on_change: GeometryCallback) -> Result<WatchId> {
        // The hook thread delivers one event at a time, so a plain last-wake stamp is enough.
        let last = Arc::new(Mutex::new(None::<Instant>));
        let handler: winevent::Handler = Arc::new(move |event, _hwnd| {
            if !watched(event) {
                return;
            }
            let now = Instant::now();
            let mut last = lock(&last);
            if !due(*last, now) {
                return;
            }
            *last = Some(now);
            drop(last);
            on_change();
        });
        let raw = self.next_id.fetch_add(1, Ordering::Relaxed);
        // One hook covers SHOW through LOCATIONCHANGE; the handler keeps only the three events
        // that change geometry (the range also carries focus, selection and state changes).
        let watch = winevent::start(
            "watch_geometry",
            "tweakie-geometry-hook",
            EVENT_OBJECT_SHOW,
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

fn watched(event: u32) -> bool {
    matches!(
        event,
        EVENT_OBJECT_SHOW | EVENT_OBJECT_HIDE | EVENT_OBJECT_LOCATIONCHANGE
    )
}

/// Whether a wake at `now` may be delivered after one at `previous`.
fn due(previous: Option<Instant>, now: Instant) -> bool {
    previous.is_none_or(|previous| now.saturating_duration_since(previous) >= COALESCE)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drag_wakes_once_per_coalescing_window() {
        let start = Instant::now();
        assert!(due(None, start));
        assert!(!due(Some(start), start + COALESCE / 2));
        assert!(!due(
            Some(start),
            start + COALESCE - Duration::from_millis(1)
        ));
        assert!(due(Some(start), start + COALESCE));
    }

    #[test]
    fn only_geometry_events_wake() {
        assert!(watched(EVENT_OBJECT_SHOW));
        assert!(watched(EVENT_OBJECT_HIDE));
        assert!(watched(EVENT_OBJECT_LOCATIONCHANGE));
        assert!(!watched(0));
    }
}
