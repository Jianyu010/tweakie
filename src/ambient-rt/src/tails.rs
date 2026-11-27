//! Tails (ADR-0003): the grace after submit and the window the user goes back to.
//!
//! The Recorder owns capture; this module owns the timing the Runtime promises. A **return
//! tail** is recorded when focus leaves Tweakie inside the grace and sent with this ask. A
//! **post tail** is the first departure after a submit that stayed inside the grace, held for the
//! next turn. Every wait is cancellable and the tail itself stops when focus comes back.

use std::process;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use common::Cancel;
use contracts::{AttentionTail, TailKind};
use driver::{FocusEvents, OsDriver};
use recorder::api::Recorder;

/// How long the user has to leave Tweakie for a return tail.
pub const GRACE: Duration = Duration::from_millis(750);
/// How long a tail records after focus left.
pub const TAIL_LENGTH: Duration = Duration::from_millis(1_500);
/// How long a post-tail watcher waits for the first departure.
pub const WATCH_LIMIT: Duration = Duration::from_secs(600);
/// How often the Runtime checks focus during the grace and the first second of a post watch.
const POLL: Duration = Duration::from_millis(50);
/// After that, the post watcher backs off, but not so far that it misses a brief departure.
const SLOW_POLL: Duration = Duration::from_millis(150);
/// How long the post watcher keeps the fast poll before backing off.
const FAST_WINDOW: Duration = Duration::from_secs(2);
/// The longest a wait on the shared focus source goes without reading focus itself, so a missed
/// OS event still starts the tail.
const FOCUS_FALLBACK: Duration = Duration::from_secs(2);
/// How long a wait on the shared focus source sleeps before it looks at its cancel flag again:
/// the source's wait is not cancel-aware, so a cancel can otherwise go unnoticed for a fallback.
const CANCEL_CHECK: Duration = Duration::from_millis(100);

/// The Recorder operations tails need. The real [`Recorder`] implements it; tests use a fake.
pub trait TailSource: Send + Sync {
    fn is_recording(&self) -> bool;
    /// The recorder's shared focus source, when it is running: tails wait on its OS watch
    /// instead of polling. `None` falls back to polling `focused_app`.
    fn focus_events(&self) -> Option<FocusEvents>;
    fn tail(
        &self,
        kind: TailKind,
        left_at: SystemTime,
        length: Duration,
        cancel: Cancel,
    ) -> AttentionTail;
}

impl TailSource for Recorder {
    fn is_recording(&self) -> bool {
        Recorder::is_recording(self)
    }

    fn focus_events(&self) -> Option<FocusEvents> {
        Recorder::focus_events(self)
    }

    fn tail(
        &self,
        kind: TailKind,
        left_at: SystemTime,
        length: Duration,
        cancel: Cancel,
    ) -> AttentionTail {
        Recorder::tail(self, kind, left_at, length, cancel)
    }
}

/// The Runtime side of the tails. Cloneable; the app keeps one in its state.
#[derive(Clone)]
pub struct Tails {
    driver: Arc<dyn OsDriver>,
    recorder: Arc<dyn TailSource>,
}

impl Tails {
    pub fn new(driver: Arc<dyn OsDriver>, recorder: Arc<dyn TailSource>) -> Self {
        Self { driver, recorder }
    }

    /// The return tail for the ask being submitted: waits up to the grace for focus to leave
    /// Tweakie, then records the tail. `None` when recording is off, the user stayed, or nothing
    /// was captured. Blocks; call it on a blocking task.
    pub fn settle_return(&self, cancel: Cancel) -> Option<AttentionTail> {
        self.settle_return_with(GRACE, TAIL_LENGTH, POLL, cancel)
    }

    /// Arms the post-tail watcher for the next turn. The returned handle owns its own cancel
    /// token: dropping it (or calling [`PostTail::cancel`]) stops the watch, and
    /// [`PostTail::take`] removes a tail that has been captured. `None` when the watcher thread
    /// cannot start, so the caller can report the missing tail instead of assuming one is armed.
    pub fn start_post(&self) -> Option<PostTail> {
        self.start_post_with(WATCH_LIMIT, TAIL_LENGTH, POLL)
    }

    fn start_post_with(
        &self,
        limit: Duration,
        length: Duration,
        poll: Duration,
    ) -> Option<PostTail> {
        let cancel = Cancel::default();
        let slot = Arc::new(Mutex::new(None));
        let tails = self.clone();
        let stopped = cancel.clone();
        let thread_cancel = cancel.clone();
        let thread_slot = slot.clone();
        let spawned = thread::Builder::new()
            .name("tweakie-post-tail".into())
            .spawn(move || {
                if let Some(tail) = tails.post_with(limit, length, poll, thread_cancel)
                    && !stopped.is_cancelled()
                    && let Ok(mut slot) = thread_slot.lock()
                {
                    *slot = Some(tail);
                }
            });
        spawned.ok().map(|_| PostTail { cancel, slot })
    }

    fn settle_return_with(
        &self,
        grace: Duration,
        length: Duration,
        poll: Duration,
        cancel: Cancel,
    ) -> Option<AttentionTail> {
        if !self.recorder.is_recording() {
            return None;
        }
        let left_at = self.wait_for_leave(grace, poll, poll, grace, &cancel)?;
        useful(
            self.recorder
                .tail(TailKind::Return, left_at, length, cancel),
        )
    }

    fn post_with(
        &self,
        limit: Duration,
        length: Duration,
        poll: Duration,
        cancel: Cancel,
    ) -> Option<AttentionTail> {
        if !self.recorder.is_recording() {
            return None;
        }
        let left_at = self.wait_for_leave(limit, poll, SLOW_POLL, FAST_WINDOW, &cancel)?;
        let stopped = cancel.clone();
        let tail = useful(self.recorder.tail(TailKind::Post, left_at, length, cancel));
        if stopped.is_cancelled() { None } else { tail }
    }

    /// Waits for focus to leave Tweakie: on the recorder's shared OS watch, which reports the
    /// switch at once, or by polling `focused_app` when the recorder has no source (recording
    /// off is handled by the caller).
    fn wait_for_leave(
        &self,
        limit: Duration,
        poll: Duration,
        slow: Duration,
        fast_for: Duration,
        cancel: &Cancel,
    ) -> Option<SystemTime> {
        let own = process::id();
        match self.recorder.focus_events().filter(FocusEvents::is_watched) {
            Some(focus) => {
                wait_for_leave_events(&*self.driver, &focus, own, limit, FOCUS_FALLBACK, cancel)
            }
            // No source, or one the platform gave no watch: polling is the only way to see a
            // switch.
            None => wait_for_leave_with(
                || self.driver.focused_app().ok().and_then(|app| app.pid),
                own,
                limit,
                poll,
                slow,
                fast_for,
                cancel,
            ),
        }
    }
}

/// A post-tail watcher in flight. Cancelled on drop.
pub struct PostTail {
    cancel: Cancel,
    slot: Arc<Mutex<Option<AttentionTail>>>,
}

impl PostTail {
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// The tail, once focus has left and its 1.5 s have been recorded.
    pub fn take(&self) -> Option<AttentionTail> {
        self.slot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }
}

impl Drop for PostTail {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// A tail with no window, events or frames is not worth sending.
fn useful(tail: AttentionTail) -> Option<AttentionTail> {
    (tail.returned_to.is_some() || !tail.frames.is_empty() || !tail.events.is_empty())
        .then_some(tail)
}

/// Waits until `focus` reports a pid other than `own`, then returns when the switch happened:
/// the watch's own timestamp when it saw it, else the moment a fallback read found it. Waits on
/// the event with one fallback read every `fallback`, so a missed event still starts the tail.
/// `None` on cancel, after `limit`, or when the source closes (recording stopped). A pid the
/// driver cannot read (`None`) is not a departure: it would otherwise start a tail on a driver
/// that is simply failing.
fn wait_for_leave_events(
    driver: &dyn OsDriver,
    focus: &FocusEvents,
    own: u32,
    limit: Duration,
    fallback: Duration,
    cancel: &Cancel,
) -> Option<SystemTime> {
    // A cancel that beat the wait must not start a tail, even one the seed read below would
    // find: the caller has already lost interest.
    if cancel.is_cancelled() {
        return None;
    }
    let started = Instant::now();
    // Taken before the seed read: a change recorded while the read runs is newer than its answer
    // and must still be handled rather than counted as seen.
    let mut seen = focus.generation();
    // A departure before the wait began still counts: the user may have switched away while the
    // ask was being prepared. The watch dates it exactly; the read only dates it by now.
    let read_started = SystemTime::now();
    common::counters::os_query();
    match driver.focused_app() {
        Ok(app) if app.pid.is_some_and(|pid| pid != own) => {
            return (!cancel.is_cancelled())
                .then(|| focus.watched_at(app.pid).unwrap_or(read_started));
        }
        Ok(app) => focus.note(app.pid, read_started),
        // Unreadable focus is not a departure. The fallback below tries again.
        Err(_) => {}
    }
    // The next fallback read is due after the seed read. A wait shorter than `fallback` — the
    // return tail's grace — still gets a direct read: one at its midpoint, so a switch the watch
    // missed can start the tail before the wait ends instead of losing it. The event wait is
    // taken in short slices so a cancel set during it ends the tail at once instead of at the
    // fallback.
    let fallback = fallback.min(limit / 2);
    let mut next_fallback = Instant::now() + fallback;
    loop {
        common::counters::wakeup();
        if cancel.is_cancelled() {
            return None;
        }
        let left = limit.saturating_sub(started.elapsed());
        if left.is_zero() {
            if focus.is_closed() {
                return None;
            }
            // A departure the watch recorded before this check but that the loop has not consumed
            // yet is the same answer the event branch would give, and its own time wins.
            let generation = focus.generation();
            if generation != seen
                && let Some(change) = focus.latest()
                && change.pid.is_some_and(|pid| pid != own)
            {
                return Some(change.at);
            }
            // The fallback reads fit only the wait's first half when the limit is shorter than
            // the fallback (the return tail's grace): a switch in the second half whose watch
            // event was missed would end the wait with no tail. Read once more at the deadline,
            // as the polling did before the watch.
            let read_started = SystemTime::now();
            let departure = read_departure(driver, focus, own, generation, read_started);
            if focus.is_closed() || cancel.is_cancelled() {
                return None;
            }
            if departure.is_some() {
                return departure;
            }
            // A departure recorded while the read ran is the last thing this wait can see: the
            // read above left the change unconsumed rather than erasing it.
            if focus.generation() != generation
                && let Some(change) = focus.latest()
                && change.pid.is_some_and(|pid| pid != own)
            {
                return Some(change.at);
            }
            return None;
        }
        let until_fallback = next_fallback.saturating_duration_since(Instant::now());
        if !until_fallback.is_zero() {
            let generation = focus.wait(seen, until_fallback.min(CANCEL_CHECK).min(left));
            if focus.is_closed() || cancel.is_cancelled() {
                return None;
            }
            if generation != seen {
                seen = generation;
                // A change names the app that became frontmost. One it cannot name is not a
                // departure, and neither is a return to Tweakie: keep waiting for the next one.
                if let Some(change) = focus.latest()
                    && change.pid.is_some_and(|pid| pid != own)
                {
                    return Some(change.at);
                }
            }
            continue;
        }
        // No event for a whole fallback interval: read focus directly, so a switch the watch
        // missed still starts the tail. A change recorded during the read stays unseen, so the
        // loop handles it next instead of waiting the interval out. When the watch dated the
        // switch while this read ran, its time wins: the read only proves it happened by now.
        let reading = focus.generation();
        let read_started = SystemTime::now();
        next_fallback = Instant::now() + fallback;
        if let Some(left_at) = read_departure(driver, focus, own, reading, read_started) {
            if cancel.is_cancelled() {
                return None;
            }
            return Some(left_at);
        }
        seen = reading;
    }
}

/// One direct focus read. A departure from `own` returns the watch's own time for the switch
/// when the watch dated one during the read, else the moment the read began; a read that fails
/// or still shows Tweakie is not a departure.
///
/// The reading is published only when no change arrived while it ran: a poll that still shows
/// Tweakie must not erase a departure the watch recorded meanwhile (the caller consumes that
/// change next, and at the deadline this is the last chance to see it).
fn read_departure(
    driver: &dyn OsDriver,
    focus: &FocusEvents,
    own: u32,
    reading: u64,
    read_started: SystemTime,
) -> Option<SystemTime> {
    common::counters::os_query();
    match driver.focused_app() {
        Ok(app) => {
            let departed = app.pid.is_some_and(|pid| pid != own);
            if departed || focus.generation() == reading {
                focus.note(app.pid, read_started);
            }
            departed.then(|| focus.watched_at(app.pid).unwrap_or(read_started))
        }
        Err(_) => None,
    }
}

/// Waits until `focus` reports a pid other than `own`, then returns the moment it was seen.
/// Polls every `fast` for `fast_for`, then every `slow`, so a long post watch costs little.
/// `None` on cancel or after `limit`. A pid the driver cannot read (`None`) is not a departure:
/// it would otherwise start a tail on a driver that is simply failing.
fn wait_for_leave_with(
    mut focus: impl FnMut() -> Option<u32>,
    own: u32,
    limit: Duration,
    fast: Duration,
    slow: Duration,
    fast_for: Duration,
    cancel: &Cancel,
) -> Option<SystemTime> {
    let started = Instant::now();
    loop {
        common::counters::wakeup();
        if cancel.is_cancelled() {
            return None;
        }
        common::counters::os_query();
        if focus().is_some_and(|pid| pid != own) {
            return Some(SystemTime::now());
        }
        if started.elapsed() >= limit {
            return None;
        }
        let poll = if started.elapsed() < fast_for {
            fast
        } else {
            slow
        };
        let left = limit.saturating_sub(started.elapsed());
        thread::sleep(poll.min(left));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use contracts::{FocusTarget, Issue};
    use driver::*;

    use super::*;

    #[test]
    fn waits_for_a_departure_and_respects_cancel() {
        let own = 7;
        let mut pids = [Some(own), Some(own), Some(9)].into_iter();
        let cancel = Cancel::default();
        assert!(
            wait_for_leave_with(
                || pids.next().unwrap_or(Some(9)),
                own,
                Duration::from_secs(1),
                Duration::from_millis(1),
                Duration::from_millis(1),
                Duration::from_secs(1),
                &cancel
            )
            .is_some()
        );

        let cancel = Cancel::default();
        cancel.cancel();
        assert!(
            wait_for_leave_with(
                || Some(own),
                own,
                Duration::from_secs(1),
                Duration::from_millis(1),
                Duration::from_millis(1),
                Duration::from_secs(1),
                &cancel
            )
            .is_none(),
            "cancelled"
        );
    }

    #[test]
    fn an_unreadable_focus_is_not_a_departure() {
        let cancel = Cancel::default();
        assert!(
            wait_for_leave_with(
                || None,
                7,
                Duration::from_millis(30),
                Duration::from_millis(5),
                Duration::from_millis(5),
                Duration::from_millis(30),
                &cancel
            )
            .is_none()
        );
    }

    struct FakeFocus {
        pid: AtomicU32,
        app: String,
        /// The watch callbacks, so a test can deliver a switch the way the platform would.
        callbacks: Mutex<Vec<FocusCallback>>,
        /// Runs inside every `focused_app` read, before it answers: the read has already begun
        /// when it runs, as it has when a switch lands mid-read.
        during_read: Mutex<Option<Box<dyn Fn() + Send>>>,
    }

    impl FakeFocus {
        fn new(pid: u32) -> Self {
            Self {
                pid: AtomicU32::new(pid),
                app: "Xcode".into(),
                callbacks: Mutex::new(Vec::new()),
                during_read: Mutex::new(None),
            }
        }

        fn change(&self, pid: Option<u32>) {
            let callback = self
                .callbacks
                .lock()
                .unwrap()
                .first()
                .cloned()
                .expect("a focus watch");
            callback(pid);
        }
    }

    impl OsDriver for FakeFocus {
        fn platform(&self) -> Platform {
            Platform::Other
        }
        fn permissions(&self) -> Vec<PermissionStatus> {
            Vec::new()
        }
        fn request_permission(&self, _: Permission) -> Result<()> {
            Err(DriverError::unsupported(
                "request_permission",
                Platform::Other,
            ))
        }
        fn focused_app(&self) -> Result<FocusedApp> {
            let during = self.during_read.lock().unwrap();
            if let Some(during) = during.as_ref() {
                during();
            }
            drop(during);
            Ok(FocusedApp {
                name: Some(self.app.clone()),
                pid: Some(self.pid.load(Ordering::Relaxed)),
                ..Default::default()
            })
        }
        fn selected_text(&self, _: Option<&FocusedApp>) -> Result<Option<String>> {
            Ok(None)
        }
        fn browser_url(&self, _: &FocusedApp) -> Result<Option<String>> {
            Ok(None)
        }
        fn cursor(&self) -> Result<CursorPosition> {
            Err(DriverError::unsupported("cursor", Platform::Other))
        }
        fn screenshot(&self, _: &ScreenshotRequest) -> Result<Screenshot> {
            Err(DriverError::unsupported("screenshot", Platform::Other))
        }
        fn ui_tree(&self, _: &UiTreeRequest) -> Result<UiNode> {
            Err(DriverError::unsupported("ui_tree", Platform::Other))
        }
        fn perform(&self, _: &InputAction) -> Result<()> {
            Err(DriverError::unsupported("perform", Platform::Other))
        }
        fn register_hotkey(&self, _: HotKey, _: HotKeyCallback) -> Result<HotKeyId> {
            Err(DriverError::unsupported("register_hotkey", Platform::Other))
        }
        fn unregister_hotkey(&self, _: HotKeyId) -> Result<()> {
            Ok(())
        }
        fn secret_get(&self, _: &str) -> Result<Option<String>> {
            Ok(None)
        }
        fn secret_set(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn secret_delete(&self, _: &str) -> Result<()> {
            Ok(())
        }
        fn watch_focus(&self, on_change: FocusCallback) -> Result<WatchId> {
            self.callbacks.lock().unwrap().push(on_change);
            Ok(WatchId(1))
        }
        fn unwatch_focus(&self, _: WatchId) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn an_os_event_ends_the_leave_wait_at_the_switch() {
        let own = process::id();
        let driver = Arc::new(FakeFocus::new(own));
        let focus = FocusEvents::start(driver.clone(), None);
        let watcher = driver.clone();
        let switch = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            watcher.pid.store(own + 1, Ordering::Relaxed);
            watcher.change(Some(own + 1));
            SystemTime::now()
        });
        // The fallback is far beyond the limit: only the event can end this wait in time.
        let started = Instant::now();
        let left_at = wait_for_leave_events(
            &*driver,
            &focus,
            own,
            Duration::from_secs(5),
            Duration::from_secs(30),
            &Cancel::default(),
        )
        .expect("a departure");
        let switched_at = switch.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        // The watch's own time for the switch, not the moment this thread noticed.
        assert!(left_at <= switched_at);
        assert!(left_at >= switched_at - Duration::from_secs(1));
    }

    #[test]
    fn a_switch_the_watch_missed_is_caught_by_the_fallback_read() {
        let own = process::id();
        let driver = Arc::new(FakeFocus::new(own));
        // No watch: only the fallback read can notice the switch.
        let focus = FocusEvents::detached();
        let watcher = driver.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            watcher.pid.store(own + 1, Ordering::Relaxed);
        });
        let started = Instant::now();
        assert!(
            wait_for_leave_events(
                &*driver,
                &focus,
                own,
                Duration::from_secs(5),
                Duration::from_millis(30),
                &Cancel::default(),
            )
            .is_some()
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_switch_dated_by_the_watch_while_the_fallback_read_runs_keeps_its_time() {
        let own = process::id();
        let driver = Arc::new(FakeFocus::new(own));
        let focus = FocusEvents::start(driver.clone(), None);
        // The seed read answers "still here"; the fallback read is the one that races a switch.
        let reads = Arc::new(AtomicU32::new(0));
        let seen = reads.clone();
        let watcher = driver.clone();
        *driver.during_read.lock().unwrap() = Some(Box::new(move || {
            if seen.fetch_add(1, Ordering::Relaxed) == 0 {
                return;
            }
            watcher.pid.store(own + 1, Ordering::Relaxed);
            watcher.change(Some(own + 1));
        }));
        let left_at = wait_for_leave_events(
            &*driver,
            &focus,
            own,
            Duration::from_secs(5),
            Duration::from_millis(10),
            &Cancel::default(),
        )
        .expect("a departure");
        // The read proved the switch only by its end; the watch dated it when it happened.
        let dated = focus.latest().expect("the switch");
        assert_eq!(dated.observed, Observed::Event);
        assert_eq!(left_at, dated.at, "the watch's time wins over the read's");
    }

    #[test]
    fn a_return_tail_still_starts_when_the_watch_misses_the_switch() {
        // The return tail's whole wait is shorter than the usual fallback. A direct read inside
        // that wait still starts it, as the pre-watch polling did (F9).
        let own = process::id();
        let driver = Arc::new(FakeFocus::new(own));
        let focus = FocusEvents::start(driver.clone(), None);
        let watcher = driver.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            watcher.pid.store(own + 1, Ordering::Relaxed);
            // The watch never reports the switch.
        });
        let left_at = wait_for_leave_events(
            &*driver,
            &focus,
            own,
            Duration::from_millis(750),
            FOCUS_FALLBACK,
            &Cancel::default(),
        );
        assert!(left_at.is_some(), "a missed event still starts the tail");
    }

    #[test]
    fn a_return_tail_still_starts_when_the_watch_misses_a_late_switch() {
        // The read at the grace's midpoint sees Tweakie; the switch lands in its second half and
        // the watch never reports it. The deadline read must still find it (F9).
        let own = process::id();
        let driver = Arc::new(FakeFocus::new(own));
        let focus = FocusEvents::start(driver.clone(), None);
        let reads = Arc::new(AtomicU32::new(0));
        let seen = reads.clone();
        let watcher = driver.clone();
        *driver.during_read.lock().unwrap() = Some(Box::new(move || {
            // The seed and midpoint reads answer "still here"; the deadline read finds the
            // switch.
            if seen.fetch_add(1, Ordering::Relaxed) == 2 {
                watcher.pid.store(own + 1, Ordering::Relaxed);
            }
        }));
        let left_at = wait_for_leave_events(
            &*driver,
            &focus,
            own,
            GRACE,
            FOCUS_FALLBACK,
            &Cancel::default(),
        );
        assert!(left_at.is_some(), "the deadline read still starts the tail");
        assert_eq!(
            reads.load(Ordering::Relaxed),
            3,
            "seed, midpoint and deadline reads"
        );
    }

    #[test]
    fn a_departure_the_watch_recorded_at_the_deadline_still_starts_the_tail() {
        // The seed read answers "still here", but the watch reported a departure while it ran
        // and the wait reaches its deadline without consuming it (F13). The recorded event must
        // win over the direct read, and must not be erased by it.
        let own = process::id();
        let driver = Arc::new(FakeFocus::new(own));
        let focus = FocusEvents::start(driver.clone(), None);
        let reads = Arc::new(AtomicU32::new(0));
        let seen = reads.clone();
        let watcher = driver.clone();
        *driver.during_read.lock().unwrap() = Some(Box::new(move || {
            if seen.fetch_add(1, Ordering::Relaxed) == 0 {
                watcher.change(Some(own + 1));
            }
        }));
        let left_at = wait_for_leave_events(
            &*driver,
            &focus,
            own,
            Duration::ZERO,
            FOCUS_FALLBACK,
            &Cancel::default(),
        );
        assert!(
            left_at.is_some(),
            "the recorded departure still starts the tail"
        );
        assert_eq!(
            focus.latest().expect("the switch").observed,
            Observed::Event,
            "the direct read did not overwrite the watch's event"
        );
    }

    #[test]
    fn a_reading_that_still_shows_tweakie_does_not_erase_a_recorded_departure() {
        let own = process::id();
        let driver = Arc::new(FakeFocus::new(own));
        let focus = FocusEvents::start(driver.clone(), None);
        focus.note(Some(own), SystemTime::now());
        let reading = focus.generation();
        driver.change(Some(own + 1));
        // The read starts after the event, so a plain note would be dated later and overwrite it.
        thread::sleep(Duration::from_millis(2));
        let read_started = SystemTime::now();
        assert!(read_departure(&*driver, &focus, own, reading, read_started).is_none());
        assert_eq!(
            focus.latest().expect("the switch").observed,
            Observed::Event,
            "a poll that still shows Tweakie must not erase the departure"
        );
    }

    #[test]
    fn a_cancel_that_beat_the_wait_does_not_start_a_tail() {
        let own = process::id();
        let driver = Arc::new(FakeFocus::new(own + 1));
        let focus = FocusEvents::start(driver.clone(), None);
        let cancel = Cancel::default();
        cancel.cancel();
        assert!(
            wait_for_leave_events(
                &*driver,
                &focus,
                own,
                Duration::from_secs(5),
                Duration::from_secs(2),
                &cancel,
            )
            .is_none(),
            "focus is away, but the caller cancelled"
        );
    }

    #[test]
    fn a_cancel_ends_the_event_wait_before_its_fallback() {
        let own = process::id();
        let driver = Arc::new(FakeFocus::new(own));
        let focus = FocusEvents::start(driver.clone(), None);
        let cancel = Cancel::default();
        let canceller = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            canceller.cancel();
        });
        let started = Instant::now();
        assert!(
            wait_for_leave_events(
                &*driver,
                &focus,
                own,
                Duration::from_secs(5),
                Duration::from_secs(30),
                &cancel,
            )
            .is_none()
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "the cancel wakes the wait, not the fallback"
        );
    }

    #[test]
    fn a_return_to_tweakie_is_not_a_departure() {
        let own = process::id();
        let driver = Arc::new(FakeFocus::new(own));
        let focus = FocusEvents::start(driver.clone(), None);
        let watcher = driver.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            watcher.change(Some(own));
        });
        assert!(
            wait_for_leave_events(
                &*driver,
                &focus,
                own,
                Duration::from_millis(80),
                Duration::from_secs(30),
                &Cancel::default(),
            )
            .is_none()
        );
    }

    #[test]
    fn a_closed_source_ends_the_leave_wait() {
        let own = process::id();
        let driver = Arc::new(FakeFocus::new(own));
        let focus = FocusEvents::start(driver.clone(), None);
        let closed = focus.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            closed.close();
        });
        let started = Instant::now();
        assert!(
            wait_for_leave_events(
                &*driver,
                &focus,
                own,
                Duration::from_secs(30),
                Duration::from_secs(30),
                &Cancel::default(),
            )
            .is_none()
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    struct FakeTails {
        recording: bool,
        calls: Mutex<Vec<TailKind>>,
    }

    impl TailSource for FakeTails {
        fn is_recording(&self) -> bool {
            self.recording
        }

        fn focus_events(&self) -> Option<FocusEvents> {
            None
        }

        fn tail(
            &self,
            kind: TailKind,
            left_at: SystemTime,
            _: Duration,
            _: Cancel,
        ) -> AttentionTail {
            self.calls.lock().unwrap().push(kind);
            AttentionTail {
                kind,
                left_at,
                returned_to: Some(FocusTarget {
                    app: Some("Xcode".into()),
                    window_title: Some("main.rs".into()),
                    element: None,
                }),
                frames: Vec::new(),
                events: Vec::new(),
                issues: Vec::<Issue>::new(),
            }
        }
    }

    struct Fixture {
        driver: Arc<FakeFocus>,
        tails: Arc<FakeTails>,
        tails_api: Tails,
        own: u32,
    }

    fn fixture(recording: bool) -> Fixture {
        let own = process::id();
        let driver = Arc::new(FakeFocus::new(own));
        let source = Arc::new(FakeTails {
            recording,
            calls: Mutex::new(Vec::new()),
        });
        let tails = Tails::new(driver.clone(), source.clone());
        Fixture {
            driver,
            tails: source,
            tails_api: tails,
            own,
        }
    }

    #[test]
    fn no_return_tail_when_recording_is_off() {
        let f = fixture(false);
        assert!(f.tails_api.settle_return(Cancel::default()).is_none());
        assert!(f.tails.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_departure_inside_the_grace_yields_a_return_tail() {
        let f = fixture(true);
        let driver = f.driver.clone();
        let own = f.own;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            driver.pid.store(own + 1, Ordering::Relaxed);
        });
        let tail = f
            .tails_api
            .settle_return_with(
                Duration::from_millis(500),
                Duration::from_millis(10),
                Duration::from_millis(5),
                Cancel::default(),
            )
            .expect("a tail");
        assert_eq!(tail.kind, TailKind::Return);
        assert_eq!(f.tails.calls.lock().unwrap().as_slice(), [TailKind::Return]);
    }

    #[test]
    fn staying_in_tweakie_yields_no_tail() {
        let f = fixture(true);
        assert!(
            f.tails_api
                .settle_return_with(
                    Duration::from_millis(60),
                    Duration::from_millis(10),
                    Duration::from_millis(5),
                    Cancel::default()
                )
                .is_none()
        );
        assert!(f.tails.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_post_tail_is_kept_for_the_next_turn() {
        let f = fixture(true);
        let driver = f.driver.clone();
        let own = f.own;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            driver.pid.store(own + 1, Ordering::Relaxed);
        });
        let post = f
            .tails_api
            .start_post_with(
                Duration::from_millis(500),
                Duration::from_millis(10),
                Duration::from_millis(5),
            )
            .expect("the post watcher starts");
        let start = Instant::now();
        let mut got = None;
        while got.is_none() && start.elapsed() < Duration::from_secs(1) {
            got = post.take();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(got.expect("a post tail").kind, TailKind::Post);
        // `take` consumed it; a second call has nothing.
        assert!(post.take().is_none());
    }

    struct SlowTail;

    impl TailSource for SlowTail {
        fn is_recording(&self) -> bool {
            true
        }

        fn focus_events(&self) -> Option<FocusEvents> {
            None
        }

        fn tail(
            &self,
            kind: TailKind,
            left_at: SystemTime,
            _: Duration,
            _: Cancel,
        ) -> AttentionTail {
            std::thread::sleep(Duration::from_millis(50));
            AttentionTail {
                kind,
                left_at,
                returned_to: Some(FocusTarget {
                    app: Some("Xcode".into()),
                    window_title: None,
                    element: None,
                }),
                frames: Vec::new(),
                events: Vec::new(),
                issues: Vec::new(),
            }
        }
    }

    #[test]
    fn a_cancelled_post_watcher_keeps_nothing() {
        let driver = Arc::new(FakeFocus::new(process::id() + 1));
        let tails = Tails::new(driver, Arc::new(SlowTail));
        let cancel = Cancel::default();
        let token = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(10));
            token.cancel();
        });
        assert!(
            tails
                .post_with(
                    Duration::from_secs(1),
                    Duration::from_millis(10),
                    Duration::from_millis(5),
                    cancel
                )
                .is_none(),
            "a tail recorded after cancel is dropped"
        );
    }

    #[test]
    fn wait_does_not_run_past_the_limit() {
        let cancel = Cancel::default();
        let started = Instant::now();
        assert!(
            wait_for_leave_with(
                || Some(7),
                7,
                Duration::from_millis(40),
                Duration::from_millis(5),
                Duration::from_millis(5),
                Duration::from_millis(40),
                &cancel
            )
            .is_none()
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
