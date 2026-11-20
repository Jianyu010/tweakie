//! One OS focus watch, shared by everything that needs to know when the user changes apps.
//!
//! The Recorder reads focus every tick and the Runtime's tails poll it every 50 or 150 ms. Both
//! are OS queries at idle, and both only care about one thing: whether the frontmost app changed.
//! [`FocusEvents`] installs one [`OsDriver::watch_focus`], keeps the last change, and lets any
//! caller wait on it without asking the OS. A caller that needs the app's name, title or display
//! re-reads `focused_app` when a change arrives — one query per user action instead of one per
//! poll.
//!
//! The watch is advisory: a platform without one (or one whose events stop) leaves callers with
//! their own slow fallback read. [`FocusEvents::note`] publishes such a fallback reading, so a
//! missed OS event still reaches every caller through the same source.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use crate::{FocusCallback, OsDriver, WatchId};

/// One observed frontmost-app change. `pid` is the app that became frontmost, or `None` when the
/// platform could not name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Change {
    pub pid: Option<u32>,
    /// When the change was learned: the moment the platform reported it, or the start of a
    /// fallback read that found it. A fallback read says only that the change happened by then.
    pub at: SystemTime,
    pub observed: Observed,
}

/// How a change was learned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observed {
    /// The platform's own watch saw the switch happen.
    Event,
    /// A caller's fallback read found the result; the switch itself may be older than `at`.
    Poll,
}

/// The shared focus source. Cloneable; every clone sees the same changes.
#[derive(Clone)]
pub struct FocusEvents {
    inner: Arc<Inner>,
}

struct Inner {
    /// Bumped on every change, so a waiter can tell a wake from a timeout.
    generation: AtomicU64,
    latest: Mutex<Option<Change>>,
    cv: Condvar,
    /// Called after each change, so a caller's own tick sleep can end at once.
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
    closed: AtomicBool,
    /// The OS watch, removed when [`FocusEvents::close`] runs or the last clone drops.
    watch: Mutex<Option<(Arc<dyn OsDriver>, WatchId)>>,
}

impl FocusEvents {
    /// Starts one OS focus watch on `driver`. `waker`, when given, is called after every change;
    /// a failing watch leaves the source usable through [`Self::note`] and the caller's fallback.
    pub fn start(driver: Arc<dyn OsDriver>, waker: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        let inner = Arc::new(Inner {
            generation: AtomicU64::new(0),
            latest: Mutex::new(None),
            cv: Condvar::new(),
            waker,
            closed: AtomicBool::new(false),
            watch: Mutex::new(None),
        });
        let watch = {
            let weak = Arc::downgrade(&inner);
            let callback: FocusCallback = Arc::new(move |pid| {
                // A change delivered just as the last clone drops has no one left to tell.
                if let Some(inner) = weak.upgrade() {
                    inner.record(pid);
                }
            });
            driver.watch_focus(callback)
        };
        if let Ok(id) = watch {
            *lock(&inner.watch) = Some((driver, id));
        }
        Self { inner }
    }

    /// A source with no OS watch, for a caller that publishes readings itself (a fallback-only
    /// driver) and for tests.
    pub fn detached() -> Self {
        Self::start(Arc::new(crate::UnsupportedDriver), None)
    }

    /// The count of changes so far. A caller that caches its own reading compares this against
    /// the value it saw to know whether to re-read.
    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::SeqCst)
    }

    /// Whether the platform gave a watch. Without one a caller's fallback read is the only
    /// source, and one change cannot be dated more precisely than "before this read".
    pub fn is_watched(&self) -> bool {
        lock(&self.inner.watch).is_some()
    }

    /// The last change, or `None` before the first one.
    pub fn latest(&self) -> Option<Change> {
        *lock(&self.inner.latest)
    }

    /// When the platform's watch saw focus move to `pid`, if that is the latest change. `None`
    /// when the latest change is a fallback reading or names another app: then the switch can
    /// only be dated "by the read", not to the moment it happened.
    pub fn watched_at(&self, pid: Option<u32>) -> Option<SystemTime> {
        self.latest()
            .filter(|change| change.observed == Observed::Event && change.pid == pid)
            .map(|change| change.at)
    }

    /// Whether the source was closed (recording stopped) or its last clone is gone.
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    /// Publishes a focus reading taken by the caller's fallback poll; `read_started` is when the
    /// read began. An unchanged pid is not a change: it neither bumps the generation nor wakes a
    /// waiter. A change the watch recorded after the read began is newer than the reading and is
    /// kept, so a slow fallback read cannot overwrite an event with a stale answer.
    pub fn note(&self, pid: Option<u32>, read_started: SystemTime) {
        self.inner.publish(pid, read_started, true);
    }

    /// Waits until a change newer than `seen` is recorded, the source closes, or `timeout`
    /// passes. Returns the generation now current; a value still equal to `seen` means the wait
    /// timed out, so the caller can take its fallback reading.
    pub fn wait(&self, seen: u64, timeout: Duration) -> u64 {
        let deadline = std::time::Instant::now() + timeout;
        let mut latest = lock(&self.inner.latest);
        while !self.inner.closed.load(Ordering::SeqCst)
            && self.inner.generation.load(Ordering::SeqCst) == seen
        {
            let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
                break;
            };
            let (next, _) = self
                .inner
                .cv
                .wait_timeout(latest, remaining)
                .unwrap_or_else(|e| e.into_inner());
            latest = next;
        }
        drop(latest);
        self.generation()
    }

    /// Removes the OS watch and wakes every waiter. The source keeps its last change, so a
    /// caller can still read it; [`Self::is_closed`] now answers `true`.
    pub fn close(&self) {
        {
            // The flag changes under the lock `wait` parks with: a waiter that has just checked
            // it cannot miss this notification and sleep out its timeout.
            let _latest = lock(&self.inner.latest);
            self.inner.closed.store(true, Ordering::SeqCst);
            self.inner.cv.notify_all();
        }
        let watch = lock(&self.inner.watch).take();
        if let Some((driver, id)) = watch {
            let _ = driver.unwatch_focus(id);
        }
    }
}

impl Inner {
    fn record(&self, pid: Option<u32>) {
        self.publish(pid, SystemTime::now(), false);
    }

    /// Records a change and wakes waiters; `only_on_change` skips a reading that repeats the
    /// last pid, so a fallback poll of an unchanged app costs nothing, and a reading dated before
    /// the latest change, event or reading — two callers reading at once can finish out of
    /// order, and the older answer must not win. The check and the store share the lock with
    /// `wait`, so a change cannot slip between them.
    fn publish(&self, pid: Option<u32>, at: SystemTime, only_on_change: bool) {
        {
            let mut latest = lock(&self.latest);
            if only_on_change && latest.is_some_and(|change| change.pid == pid) {
                return;
            }
            let observed = if only_on_change {
                Observed::Poll
            } else {
                Observed::Event
            };
            if let Some(change) = *latest
                && only_on_change
                && change.at > at
            {
                return;
            }
            *latest = Some(Change { pid, at, observed });
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
        self.cv.notify_all();
        if let Some(waker) = &self.waker {
            waker();
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let watch = self
            .watch
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some((driver, id)) = watch {
            let _ = driver.unwatch_focus(id);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    use super::*;
    use crate::{DriverError, Platform};

    /// A driver whose focus watch only records the callback, so a test can deliver changes.
    #[derive(Default)]
    struct FakeWatch {
        callbacks: Mutex<Vec<FocusCallback>>,
        unwatched: Mutex<Vec<WatchId>>,
    }

    impl OsDriver for FakeWatch {
        fn platform(&self) -> Platform {
            Platform::Other
        }
        fn permissions(&self) -> Vec<crate::PermissionStatus> {
            Vec::new()
        }
        fn request_permission(&self, _: crate::Permission) -> crate::Result<()> {
            Err(DriverError::unsupported(
                "request_permission",
                Platform::Other,
            ))
        }
        fn focused_app(&self) -> crate::Result<crate::FocusedApp> {
            Err(DriverError::unsupported("focused_app", Platform::Other))
        }
        fn selected_text(&self, _: Option<&crate::FocusedApp>) -> crate::Result<Option<String>> {
            Ok(None)
        }
        fn browser_url(&self, _: &crate::FocusedApp) -> crate::Result<Option<String>> {
            Ok(None)
        }
        fn cursor(&self) -> crate::Result<crate::CursorPosition> {
            Err(DriverError::unsupported("cursor", Platform::Other))
        }
        fn screenshot(&self, _: &crate::ScreenshotRequest) -> crate::Result<crate::Screenshot> {
            Err(DriverError::unsupported("screenshot", Platform::Other))
        }
        fn ui_tree(&self, _: &crate::UiTreeRequest) -> crate::Result<crate::UiNode> {
            Err(DriverError::unsupported("ui_tree", Platform::Other))
        }
        fn perform(&self, _: &crate::InputAction) -> crate::Result<()> {
            Err(DriverError::unsupported("perform", Platform::Other))
        }
        fn register_hotkey(
            &self,
            _: crate::HotKey,
            _: crate::HotKeyCallback,
        ) -> crate::Result<crate::HotKeyId> {
            Err(DriverError::unsupported("register_hotkey", Platform::Other))
        }
        fn unregister_hotkey(&self, _: crate::HotKeyId) -> crate::Result<()> {
            Ok(())
        }
        fn secret_get(&self, _: &str) -> crate::Result<Option<String>> {
            Ok(None)
        }
        fn secret_set(&self, _: &str, _: &str) -> crate::Result<()> {
            Ok(())
        }
        fn secret_delete(&self, _: &str) -> crate::Result<()> {
            Ok(())
        }
        fn watch_focus(&self, on_change: FocusCallback) -> crate::Result<WatchId> {
            lock(&self.callbacks).push(on_change);
            Ok(WatchId(1))
        }
        fn unwatch_focus(&self, id: WatchId) -> crate::Result<()> {
            lock(&self.unwatched).push(id);
            Ok(())
        }
    }

    impl FakeWatch {
        fn change(&self, pid: Option<u32>) {
            let callback = lock(&self.callbacks).first().cloned().expect("a watch");
            callback(pid);
        }
    }

    #[test]
    fn an_os_change_reaches_every_waiter_and_readers() {
        let driver = Arc::new(FakeWatch::default());
        let focus = FocusEvents::start(driver.clone(), None);
        assert_eq!(focus.latest(), None);
        assert_eq!(focus.generation(), 0);

        driver.change(Some(7));
        assert_eq!(focus.latest().unwrap().pid, Some(7));
        assert_eq!(focus.generation(), 1);

        let seen = focus.generation();
        let waiting = {
            let focus = focus.clone();
            thread::spawn(move || focus.wait(seen, Duration::from_secs(5)))
        };
        thread::sleep(Duration::from_millis(20));
        driver.change(Some(9));
        assert_eq!(waiting.join().unwrap(), 2);
        assert_eq!(focus.latest().unwrap().pid, Some(9));
    }

    #[test]
    fn a_wait_that_times_out_reports_the_generation_unchanged() {
        let focus = FocusEvents::detached();
        let started = Instant::now();
        assert_eq!(focus.wait(0, Duration::from_millis(20)), 0);
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_fallback_note_publishes_only_a_change() {
        let focus = FocusEvents::detached();
        focus.note(Some(7), SystemTime::now());
        assert_eq!(focus.generation(), 1);
        focus.note(Some(7), SystemTime::now());
        assert_eq!(focus.generation(), 1, "an unchanged reading is no change");
        focus.note(Some(9), SystemTime::now());
        assert_eq!(focus.generation(), 2);
        let change = focus.latest().unwrap();
        assert_eq!(change.observed, Observed::Poll);
        assert!(SystemTime::now().duration_since(change.at).unwrap() < Duration::from_secs(5));
    }

    #[test]
    fn a_slower_fallback_read_does_not_overwrite_a_newer_reading() {
        let focus = FocusEvents::detached();
        let early = SystemTime::UNIX_EPOCH + Duration::from_secs(10);
        let late = early + Duration::from_secs(1);
        focus.note(Some(7), early);
        focus.note(Some(9), late);
        // Two callers read at once and finish out of order: the older answer comes second.
        focus.note(Some(11), early);
        assert_eq!(focus.latest().unwrap().pid, Some(9));
        assert_eq!(focus.generation(), 2, "the stale reading is no change");
    }

    #[test]
    fn a_slow_fallback_read_does_not_overwrite_a_newer_event() {
        let driver = Arc::new(FakeWatch::default());
        let focus = FocusEvents::start(driver.clone(), None);
        focus.note(Some(7), SystemTime::now());
        let read_started = SystemTime::now();

        // The watch reports a switch while the caller's read of the old app is still running.
        driver.change(Some(9));
        let event = focus.latest().unwrap();
        let event_at = event.at;

        focus.note(Some(7), read_started);
        let latest = focus.latest().unwrap();
        assert_eq!(latest.pid, Some(9), "the event is newer than the reading");
        assert_eq!(latest.observed, Observed::Event);
        assert_eq!(latest.at, event_at);
    }

    #[test]
    fn closing_removes_the_os_watch_and_wakes_waiters() {
        let driver = Arc::new(FakeWatch::default());
        let focus = FocusEvents::start(driver.clone(), None);
        let (tx, rx) = mpsc::channel();
        let waiting = {
            let focus = focus.clone();
            thread::spawn(move || {
                let generation = focus.wait(0, Duration::from_secs(30));
                tx.send(generation).unwrap();
            })
        };
        thread::sleep(Duration::from_millis(20));
        focus.close();
        rx.recv_timeout(Duration::from_secs(2))
            .expect("the close woke it");
        waiting.join().unwrap();
        assert_eq!(lock(&driver.unwatched).as_slice(), [WatchId(1)]);
        assert!(focus.is_closed());
        assert_eq!(
            focus.wait(focus.generation(), Duration::from_secs(30)),
            focus.generation(),
            "a closed source returns at once"
        );
    }

    #[test]
    fn the_watch_is_removed_when_the_last_clone_drops() {
        let driver = Arc::new(FakeWatch::default());
        let focus = FocusEvents::start(driver.clone(), None);
        let clone = focus.clone();
        drop(focus);
        assert!(
            lock(&driver.unwatched).is_empty(),
            "the clone still holds it"
        );
        drop(clone);
        assert_eq!(lock(&driver.unwatched).as_slice(), [WatchId(1)]);
    }

    #[test]
    fn a_driver_without_a_focus_watch_still_publishes_notes() {
        let focus = FocusEvents::start(Arc::new(crate::UnsupportedDriver), None);
        assert!(!focus.is_watched());
        focus.note(Some(3), SystemTime::now());
        assert_eq!(focus.latest().unwrap().pid, Some(3));
    }
}
