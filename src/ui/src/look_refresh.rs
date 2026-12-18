//! Look refresh when focus returns to the open panel (#605).
//!
//! The panel may stay open for a long time while the user works elsewhere. When focus comes back
//! to the panel, the look is recaptured from the app behind Tweakie's own window and the session
//! takes it as the new look, with a fresh reader read. Only the minimum interval from
//! `proactive.look-refresh-ms` guards against rapid focus toggling; there is no identity or
//! content comparison (ADR-0013).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ambient_rt::api::DesktopBinding;
use tauri::{AppHandle, Manager};

use probe::api::{LocalSense, SensePort};

use crate::{App, PANEL, attention_window, commands, lock, start_reader_job, wire_reader_job};

/// The minimum-interval state for the focus-return refresh. One per app.
pub struct LookRefresh {
    state: Mutex<RefreshState>,
}

#[derive(Default)]
struct RefreshState {
    /// Bumped whenever the conversation's look is replaced or ends, so a capture that started
    /// before that installs nothing.
    generation: u64,
    /// When the last refresh capture started, for the setting's minimum interval.
    last_capture: Option<Instant>,
    /// Whether a capture is running.
    capturing: bool,
    /// The token of the focus event waiting for the panel to settle, if any.
    settling: Option<u64>,
    /// Next settle token; never reused so a stale release cannot clear a newer wait.
    next_wait: u64,
    /// A focus event arrived while a wait was already settling; the wait extends for it.
    coalesced: bool,
}

/// A focus event that may refresh: the look generation at event time and its settle token.
#[derive(Clone, Copy)]
struct Pending {
    generation: u64,
    wait: u64,
}

impl LookRefresh {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(RefreshState::default()),
        }
    }

    /// A fresh look was installed (the panel opened): earlier captures are stale and the
    /// interval counts from now.
    pub fn new_look(&self) {
        let mut state = lock(&self.state);
        state.generation = state.generation.wrapping_add(1);
        state.capturing = false;
        state.last_capture = Some(Instant::now());
    }

    /// The look was just installed and the panel is about to take focus: the interval counts
    /// from here so the panel's own focus event falls inside the gap, even after a slow open.
    pub fn note_look_installed(&self) {
        lock(&self.state).last_capture = Some(Instant::now());
    }

    /// The conversation's look ended or is being submitted: an in-flight refresh must not
    /// install.
    pub fn discard(&self) {
        let mut state = lock(&self.state);
        state.generation = state.generation.wrapping_add(1);
        state.capturing = false;
    }

    /// Whether a focus event may start a refresh: none is running or already settling, and
    /// `interval` has passed since the last capture. Returns the generation at event time, which
    /// the capture must still match so a look replaced during the settle wait is not refreshed.
    fn eligible(&self, interval: Duration) -> Option<Pending> {
        let mut state = lock(&self.state);
        if state.capturing {
            return None;
        }
        if state.settling.is_some() {
            state.coalesced = true;
            return None;
        }
        if let Some(last) = state.last_capture
            && last.elapsed() < interval
        {
            return None;
        }
        let wait = state.next_wait;
        state.next_wait = state.next_wait.wrapping_add(1);
        state.settling = Some(wait);
        state.coalesced = false;
        Some(Pending {
            generation: state.generation,
            wait,
        })
    }

    /// Ends the wait for `wait`. Returns false while a focus event folded into the wait is still
    /// pending: the token stays and the notice is cleared so the caller waits a fresh window for
    /// it. Checking and releasing under one lock keeps a new event from falling between them.
    fn settle_or_extend(&self, wait: u64) -> bool {
        let mut state = lock(&self.state);
        if state.settling != Some(wait) {
            return true;
        }
        if state.coalesced {
            state.coalesced = false;
            return false;
        }
        state.settling = None;
        true
    }

    /// Ends the settle wait for `wait` if it is still the active one.
    fn settled(&self, wait: u64) {
        let mut state = lock(&self.state);
        if state.settling == Some(wait) {
            state.settling = None;
            state.coalesced = false;
        }
    }

    /// Reserves a refresh capture for `generation` when none is running, the generation is still
    /// current and `interval` has passed since the last capture.
    fn begin_capture(&self, generation: u64, interval: Duration) -> bool {
        let mut state = lock(&self.state);
        if state.capturing || state.generation != generation {
            return false;
        }
        if let Some(last) = state.last_capture
            && last.elapsed() < interval
        {
            return false;
        }
        state.capturing = true;
        state.last_capture = Some(Instant::now());
        true
    }

    fn finish_capture(&self, generation: u64) {
        let mut state = lock(&self.state);
        if state.generation == generation {
            state.capturing = false;
        }
    }

    pub fn is_current(&self, generation: u64) -> bool {
        lock(&self.state).generation == generation
    }
}

/// Holds a refresh's capture reservation until the refresh installs or abandons, so no second
/// capture can start while the first is still installing.
struct CaptureGuard<'a> {
    refresh: &'a LookRefresh,
    generation: u64,
}

/// Ends the settle wait when the focus task ends, installs, abandons or panics.
struct SettleGuard<'a> {
    refresh: &'a LookRefresh,
    wait: u64,
}

impl Drop for SettleGuard<'_> {
    fn drop(&mut self) {
        self.refresh.settled(self.wait);
    }
}

impl Drop for CaptureGuard<'_> {
    fn drop(&mut self) {
        self.refresh.finish_capture(self.generation);
    }
}

fn panel_open_and_focused(app: &AppHandle, state: &App) -> bool {
    // Drop the companion guard before the window call: Tauri dispatches window getters to the
    // main thread, and a command handler there may be waiting on the same mutex.
    let open = lock(&state.companion).is_chatbox_open();
    open && app
        .get_webview_window(PANEL)
        .and_then(|panel| panel.is_focused().ok())
        .unwrap_or(false)
}

fn idle_session(state: &App) -> bool {
    let session = lock(&state.session);
    !session.is_busy() && !session.is_read_only()
}

/// How long the focus check waits for the panel's own activation state to settle.
const FOCUS_SETTLE: Duration = Duration::from_millis(300);
const FOCUS_POLL: Duration = Duration::from_millis(15);

/// Whether the open panel is focused once its window has handled the activation. The foreground
/// event reaches the hook thread before the panel's window does, so the first read can still be
/// false. The settle token is released before every return so an event that lands at the
/// deadline starts its own wait instead of being dropped.
fn panel_focus_settled(app: &AppHandle, wait: u64) -> bool {
    let mut deadline = Instant::now() + FOCUS_SETTLE;
    loop {
        let state = app.state::<App>();
        let open = lock(&state.companion).is_chatbox_open();
        if !open {
            state.look_refresh.settled(wait);
            return false;
        }
        if app
            .get_webview_window(PANEL)
            .and_then(|panel| panel.is_focused().ok())
            .unwrap_or(false)
        {
            state.look_refresh.settled(wait);
            return true;
        }
        if Instant::now() >= deadline {
            // A focus event folded into this wait gets a full settle window of its own.
            if !state.look_refresh.settle_or_extend(wait) {
                deadline = Instant::now() + FOCUS_SETTLE;
                continue;
            }
            return app
                .get_webview_window(PANEL)
                .and_then(|panel| panel.is_focused().ok())
                .unwrap_or(false);
        }
        std::thread::sleep(FOCUS_POLL);
    }
}

/// Focus moved to one of Tweakie's own windows. Refreshes the look when that window is the open
/// panel, it is idle, and the setting's minimum interval has passed.
pub fn focus_returned(app: &AppHandle) {
    let state = app.state::<App>();
    let interval = Duration::from_millis(lock(&state.rules).proactive.look_refresh_ms);
    if interval.is_zero() {
        return;
    }
    if !lock(&state.companion).is_chatbox_open() || !idle_session(&state) {
        return;
    }
    let Some(pending) = state.look_refresh.eligible(interval) else {
        return;
    };
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        // The guard ends with the wait: a long capture must not hold new focus events off.
        let focused = {
            let state = handle.state::<App>();
            let _settling = SettleGuard {
                refresh: &state.look_refresh,
                wait: pending.wait,
            };
            let probe = handle.clone();
            tauri::async_runtime::spawn_blocking(move || panel_focus_settled(&probe, pending.wait))
                .await
                .unwrap_or(false)
        };
        if !focused {
            return;
        }
        let state = handle.state::<App>();
        if !idle_session(&state)
            || !state
                .look_refresh
                .begin_capture(pending.generation, interval)
        {
            return;
        }
        run_refresh(handle.clone(), pending.generation).await;
    });
}

async fn run_refresh(handle: AppHandle, generation: u64) {
    let state = handle.state::<App>();
    let _guard = CaptureGuard {
        refresh: &state.look_refresh,
        generation,
    };
    let policy_revision = state.driver.capture_policy_revision();
    let driver = state.driver.clone();
    let recorder = Arc::clone(&state.recorder);
    let window = attention_window(&lock(&state.rules));
    let activity_limits = {
        let proactive = &lock(&state.rules).proactive;
        probe::api::ActivityLimits {
            tokens: proactive.recent_activity_tokens,
            spans: proactive.text_span_send,
            span_tokens: proactive.text_span_tokens,
        }
    };
    let captured = tauri::async_runtime::spawn_blocking(move || {
        // A capture pause keeps the current look, as does a behind-own read with no usable app
        // window (#605 review F4).
        if protocols::api::capture_pause_issue(&*driver).is_some() {
            return None;
        }
        let mut snapshot = || recorder.is_recording().then(|| recorder.snapshot(window));
        let scene = LocalSense::new(&*driver)
            .with_activity_limits(activity_limits)
            .behind_own()
            .capture_scene(&mut snapshot, &mut |_| {});
        let refused = scene.refused;
        let live = scene.live.clone();
        let (context, clip) = scene.into_parts();
        if refused || context.app_id.is_none() {
            return None;
        }
        let reader_context = protocols::api::context_from_capture(&context, live);
        Some((context, clip, reader_context))
    })
    .await;
    let Some((mut context, clip, reader_context)) = (match captured {
        Ok(captured) => captured,
        Err(error) => {
            eprintln!("tweakie: look refresh panicked: {error}");
            None
        }
    }) else {
        return;
    };
    // A stale generation belongs to a conversation or look that has ended.
    if !state.look_refresh.is_current(generation) {
        return;
    }
    // The refreshed look carries no image: like the open capture, the screenshot is taken at
    // submit when the ask sends one (#605).
    context.earlier_frames.clear();
    if let Some(tail) = context.post_tail.as_mut() {
        tail.frames.clear();
    }
    if let Some(tail) = context.return_tail.as_mut() {
        tail.frames.clear();
    }
    let clip = clip.unwrap_or_default();
    let payload = probe::api::assemble_payload(&context, &clip, None, None);
    // Focus is checked before taking any lock: the window getter must not run under a mutex.
    if !panel_open_and_focused(&handle, &state) || !idle_session(&state) {
        return;
    }
    // Same lock order as the open capture and the rule saves: `rules_save`, then `policy_change`.
    let save = lock(&state.rules_save);
    let change = lock(&state.policy_change);
    if state.driver.capture_policy_revision() != policy_revision
        || !state.look_refresh.is_current(generation)
    {
        return;
    }
    let dialogue_body = lock(&state.rules).proactive.dialogue_body_tokens;
    let desktop = reader_context.live.as_ref().map(|live| DesktopBinding {
        app_id: live.app_id.clone(),
        pid: live.pid,
        window: live.window,
        started_at: live.process_started_at,
    });
    // `reader_job` then `session`, the completion tasks' order. The slot stays locked across the
    // swap so a submit sees either the old look or the new job, never the gap between (F2).
    let mut slot = lock(&state.reader_job);
    let mut session = lock(&state.session);
    if session.is_busy() || session.is_read_only() || !state.look_refresh.is_current(generation) {
        return;
    }
    // Dropping the old job before the look is replaced keeps its completion from filling the
    // fresh payload with the old look's reader part.
    if let Some(old) = slot.take() {
        old.cancel();
    }
    session.replace_look(context, clip, payload);
    session.set_desktop_binding(desktop);
    let job = if state.readers.is_empty() {
        None
    } else {
        let job = start_reader_job(&state, reader_context, Vec::new(), dialogue_body);
        *slot = Some(Arc::clone(&job));
        Some(job)
    };
    drop(session);
    drop(slot);
    drop(change);
    drop(save);
    if let Some(job) = job {
        wire_reader_job(&handle, job);
    }
    commands::emit_panel(&handle);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An eligible event for a capture whose settle wait already ended.
    fn event(refresh: &LookRefresh, interval: Duration) -> Pending {
        let pending = refresh.eligible(interval).expect("an event may wait");
        refresh.settled(pending.wait);
        pending
    }

    #[test]
    fn the_interval_guard_refuses_captures_inside_the_gap() {
        let refresh = LookRefresh::new();
        let gap = Duration::from_secs(60);
        let first = refresh.eligible(gap).expect("the first event may capture");
        assert!(
            refresh.eligible(gap).is_none(),
            "an event while one is settling does not start another"
        );
        refresh.settled(first.wait);
        assert!(
            refresh.begin_capture(first.generation, gap),
            "the first capture starts"
        );
        assert!(
            !refresh.begin_capture(first.generation, gap),
            "a capture already running refuses another"
        );
        refresh.finish_capture(first.generation);
        assert!(
            refresh.eligible(gap).is_none(),
            "the gap counts from the capture's start"
        );
    }

    #[test]
    fn a_zero_interval_allows_a_capture_after_one_finishes() {
        let refresh = LookRefresh::new();
        let first = event(&refresh, Duration::ZERO);
        assert!(refresh.begin_capture(first.generation, Duration::ZERO));
        refresh.finish_capture(first.generation);
        let second = event(&refresh, Duration::ZERO);
        assert_eq!(first.generation, second.generation);
        assert!(refresh.begin_capture(second.generation, Duration::ZERO));
    }

    #[test]
    fn opening_a_look_holds_the_gap_from_the_open() {
        let refresh = LookRefresh::new();
        refresh.new_look();
        assert!(refresh.eligible(Duration::from_millis(500)).is_none());
    }

    #[test]
    fn installing_the_look_restarts_the_gap() {
        let refresh = LookRefresh::new();
        let pending = event(&refresh, Duration::ZERO);
        assert!(refresh.begin_capture(pending.generation, Duration::from_millis(500)));
        refresh.finish_capture(pending.generation);
        refresh.note_look_installed();
        assert!(refresh.eligible(Duration::from_millis(500)).is_none());
    }

    #[test]
    fn a_new_look_or_discard_invalidates_an_in_flight_capture() {
        let refresh = LookRefresh::new();
        let stale = event(&refresh, Duration::ZERO).generation;
        assert!(refresh.begin_capture(stale, Duration::ZERO));
        refresh.discard();
        assert!(!refresh.is_current(stale));
        let fresh = event(&refresh, Duration::ZERO).generation;
        assert_ne!(stale, fresh);
        assert!(refresh.begin_capture(fresh, Duration::ZERO));
        refresh.finish_capture(stale);
        assert!(
            refresh.eligible(Duration::ZERO).is_none(),
            "a stale finish does not release the fresh capture"
        );
        refresh.finish_capture(fresh);
        let last = event(&refresh, Duration::ZERO).generation;
        assert!(refresh.begin_capture(last, Duration::ZERO));
        refresh.finish_capture(last);

        let stale = refresh.eligible(Duration::ZERO).unwrap();
        refresh.new_look();
        refresh.settled(stale.wait);
        assert!(!refresh.is_current(stale.generation));
        assert!(
            !refresh.begin_capture(stale.generation, Duration::ZERO),
            "a look installed during the wait is not refreshed by the old event"
        );
    }

    #[test]
    fn a_look_that_changes_during_the_settle_wait_refuses_the_event() {
        let refresh = LookRefresh::new();
        let pending = refresh.eligible(Duration::ZERO).expect("the event waits");
        refresh.discard();
        refresh.settled(pending.wait);
        assert!(!refresh.begin_capture(pending.generation, Duration::ZERO));
    }

    #[test]
    fn a_stale_release_does_not_clear_a_newer_wait() {
        let refresh = LookRefresh::new();
        let first = refresh.eligible(Duration::ZERO).expect("first wait");
        refresh.settled(first.wait);
        let second = refresh.eligible(Duration::ZERO).expect("second wait");
        refresh.settled(first.wait);
        assert!(
            refresh.eligible(Duration::ZERO).is_none(),
            "releasing the old wait leaves the newer one in place"
        );
        refresh.settled(second.wait);
        assert!(refresh.eligible(Duration::ZERO).is_some());
    }

    #[test]
    fn a_focus_event_during_a_wait_extends_it_once() {
        let refresh = LookRefresh::new();
        let wait = refresh.eligible(Duration::ZERO).expect("first wait");
        assert!(refresh.eligible(Duration::ZERO).is_none());
        assert!(
            !refresh.settle_or_extend(wait.wait),
            "the wait extends for the folded event"
        );
        assert!(
            refresh.settle_or_extend(wait.wait),
            "the next deadline ends the wait without a new event"
        );
        let next = refresh.eligible(Duration::ZERO).expect("a fresh wait");
        assert!(
            refresh.settle_or_extend(next.wait),
            "a new wait starts without a stale notice"
        );
    }
}
