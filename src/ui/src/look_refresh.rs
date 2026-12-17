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

use crate::{App, PANEL, attention_window, commands, install_reader_job, lock};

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

    /// The conversation's look ended or is being submitted: an in-flight refresh must not
    /// install.
    pub fn discard(&self) {
        let mut state = lock(&self.state);
        state.generation = state.generation.wrapping_add(1);
        state.capturing = false;
    }

    /// Reserves a refresh capture when none is running and `interval` has passed since the last
    /// one. Returns the generation the capture must still match to install.
    pub fn begin_capture(&self, interval: Duration) -> Option<u64> {
        let mut state = lock(&self.state);
        if state.capturing {
            return None;
        }
        if let Some(last) = state.last_capture
            && last.elapsed() < interval
        {
            return None;
        }
        state.capturing = true;
        state.last_capture = Some(Instant::now());
        Some(state.generation)
    }

    pub fn finish_capture(&self, generation: u64) {
        let mut state = lock(&self.state);
        if state.generation == generation {
            state.capturing = false;
        }
    }

    pub fn is_current(&self, generation: u64) -> bool {
        lock(&self.state).generation == generation
    }
}

fn panel_open_and_focused(app: &AppHandle, state: &App) -> bool {
    lock(&state.companion).is_chatbox_open()
        && app
            .get_webview_window(PANEL)
            .and_then(|panel| panel.is_focused().ok())
            .unwrap_or(false)
}

fn idle_session(state: &App) -> bool {
    let session = lock(&state.session);
    !session.is_busy() && !session.is_read_only()
}

/// Focus moved to one of Tweakie's own windows. Refreshes the look when that window is the open
/// panel, it is idle, and the setting's minimum interval has passed.
pub fn focus_returned(app: &AppHandle) {
    let state = app.state::<App>();
    let interval = Duration::from_millis(lock(&state.rules).proactive.look_refresh_ms);
    if interval.is_zero() {
        return;
    }
    if !panel_open_and_focused(app, &state) || !idle_session(&state) {
        return;
    }
    let Some(generation) = state.look_refresh.begin_capture(interval) else {
        return;
    };
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        run_refresh(handle, generation).await;
    });
}

async fn run_refresh(handle: AppHandle, generation: u64) {
    let state = handle.state::<App>();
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
        let mut snapshot = || recorder.is_recording().then(|| recorder.snapshot(window));
        let scene = LocalSense::new(&*driver)
            .with_activity_limits(activity_limits)
            .behind_own()
            .capture_scene(&mut snapshot, &mut |_| {});
        let refused = scene.refused;
        let live = scene.live.clone();
        let (context, clip) = scene.into_parts();
        let (reader_context, reader_context_issues) = if refused {
            (protocols::api::ReaderContext::default(), Vec::new())
        } else if let Some(issue) = protocols::api::capture_pause_issue(&*driver) {
            (protocols::api::ReaderContext::default(), vec![issue])
        } else {
            (
                protocols::api::context_from_capture(&context, live),
                Vec::new(),
            )
        };
        (
            context,
            clip,
            reader_context,
            reader_context_issues,
            refused,
        )
    })
    .await;
    state.look_refresh.finish_capture(generation);
    let (mut context, clip, reader_context, reader_context_issues, refused) = match captured {
        Ok(captured) => captured,
        Err(error) => {
            eprintln!("tweakie: look refresh panicked: {error}");
            return;
        }
    };
    // A refused capture keeps the current look; a stale generation belongs to a conversation or
    // look that has ended.
    if refused || !state.look_refresh.is_current(generation) {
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
    // Same lock order as the open capture and the rule saves: `rules_save`, then `policy_change`.
    let save = lock(&state.rules_save);
    let change = lock(&state.policy_change);
    if state.driver.capture_policy_revision() != policy_revision
        || !state.look_refresh.is_current(generation)
        || !panel_open_and_focused(&handle, &state)
        || !idle_session(&state)
    {
        return;
    }
    let desktop = reader_context.live.as_ref().map(|live| DesktopBinding {
        app_id: live.app_id.clone(),
        pid: live.pid,
        window: live.window,
        started_at: live.process_started_at,
    });
    // Dropping the old job before the look is replaced keeps its completion from filling the
    // fresh payload with the old look's reader part.
    state.cancel_reader_job();
    {
        let mut session = lock(&state.session);
        if session.is_busy() || session.is_read_only() || !state.look_refresh.is_current(generation)
        {
            return;
        }
        session.replace_look(context, clip, payload);
        session.set_desktop_binding(desktop);
    }
    if !state.readers.is_empty() {
        let dialogue_body = lock(&state.rules).proactive.dialogue_body_tokens;
        install_reader_job(
            &handle,
            &state,
            reader_context,
            reader_context_issues,
            dialogue_body,
        );
    }
    drop(change);
    drop(save);
    commands::emit_panel(&handle);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_interval_guard_refuses_captures_inside_the_gap() {
        let refresh = LookRefresh::new();
        let gap = Duration::from_secs(60);
        let first = refresh
            .begin_capture(gap)
            .expect("the first capture starts");
        assert!(
            refresh.begin_capture(gap).is_none(),
            "a capture already running refuses another"
        );
        refresh.finish_capture(first);
        assert!(
            refresh.begin_capture(gap).is_none(),
            "the gap counts from the capture's start"
        );
    }

    #[test]
    fn a_zero_interval_allows_a_capture_after_one_finishes() {
        let refresh = LookRefresh::new();
        let first = refresh.begin_capture(Duration::ZERO).expect("first");
        refresh.finish_capture(first);
        let second = refresh.begin_capture(Duration::ZERO).expect("second");
        assert_eq!(first, second);
    }

    #[test]
    fn opening_a_look_holds_the_gap_from_the_open() {
        let refresh = LookRefresh::new();
        refresh.new_look();
        assert!(refresh.begin_capture(Duration::from_millis(500)).is_none());
    }

    #[test]
    fn a_new_look_or_discard_invalidates_an_in_flight_capture() {
        let refresh = LookRefresh::new();
        let stale = refresh.begin_capture(Duration::ZERO).unwrap();
        refresh.discard();
        assert!(!refresh.is_current(stale));
        let fresh = refresh.begin_capture(Duration::ZERO).unwrap();
        refresh.finish_capture(stale);
        assert!(
            refresh.begin_capture(Duration::ZERO).is_none(),
            "a stale finish does not release the fresh capture"
        );
        refresh.finish_capture(fresh);
        let last = refresh.begin_capture(Duration::ZERO).unwrap();
        refresh.finish_capture(last);

        let stale = refresh.begin_capture(Duration::ZERO).unwrap();
        refresh.new_look();
        assert!(!refresh.is_current(stale));
    }
}
