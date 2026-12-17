//! The facade: everything other crates may use from `recorder`.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use common::Cancel;
use contracts::{AttentionClip, AttentionTail, TailKind, TextBudget, TextSpan};
use driver::{FocusEvents, OsDriver};

pub use crate::frames::FramePolicy;
use crate::recording::Recording;
pub use crate::recording::{LookRing, RecorderConfig, SpanOutcome};

/// The rolling attention buffer (ADR-0003). Off until [`Recorder::start`]; memory only.
pub struct Recorder {
    recording: Recording,
}

impl Recorder {
    pub fn new(driver: Arc<dyn OsDriver>) -> Self {
        Self::with_config(driver, RecorderConfig::default())
    }

    pub fn with_config(driver: Arc<dyn OsDriver>, config: RecorderConfig) -> Self {
        Self {
            recording: Recording::new(driver, config),
        }
    }

    /// Starts recording in the background. Does nothing if it is already recording. What the
    /// driver cannot do (no click watch, no screen permission) shows up as issues in the
    /// snapshot; recording goes on with the rest.
    pub fn start(&self) {
        self.recording.start();
    }

    /// Stops recording and forgets everything it had.
    pub fn stop(&self) {
        self.recording.stop();
    }

    pub fn is_recording(&self) -> bool {
        self.recording.is_running()
    }

    /// The running session's focus source: one OS watch shared with the recording loop. A tail
    /// waits on it instead of polling `focused_app`; `None` when recording is off.
    pub fn focus_events(&self) -> Option<FocusEvents> {
        self.recording.focus()
    }

    /// Replaces the stable app ids whose pixels and text may reach model-bound context (#177,
    /// ADR-0003). Empty means no app is allowed; unidentified apps are always excluded. Any
    /// change clears the buffer, since it may hold content captured under the old allowances;
    /// so does a save with the same list when another writer changed the policy first.
    /// Recording continues around an excluded app: the driver leaves its pixels out, its focus
    /// event is generic, a tail has an unnamed `returned_to`, and its clicks and scrolls are
    /// dropped. The list is kept across [`Recorder::stop`] and [`Recorder::start`], and shared
    /// with the driver's on-demand capture.
    pub fn set_allowed_apps(&self, apps: Vec<String>) {
        self.recording.set_allowed_apps(apps);
    }

    /// Records one body the Probe read while a page stayed still (spec §2.2, #327). The Probe
    /// slices the body; the recorder stores it in memory only, deduplicates an unchanged target,
    /// and drops it under the ring's clearing policies. The outcome tells an entered body, the
    /// same body again, and a refusal (the ring was not accepting just then) apart.
    pub fn record_span(&self, span: TextSpan) -> SpanOutcome {
        self.recording.record_span(span)
    }

    /// Applies `text-span-keep` / `text-span-tokens` from the live rule table, without a restart:
    /// a smaller budget truncates the bodies already held, and the next clip carries the new
    /// count (spec §2.6). The app calls this at startup and after every rules save or reload.
    pub fn set_text_ring(&self, keep: usize, tokens: TextBudget) {
        self.recording.set_text_ring(keep, tokens);
    }

    /// Turns page-text memory on or off without a restart (`remember_text`, default on). Off
    /// also empties the ring at once: the next clip carries screens and events only.
    pub fn set_text_ring_enabled(&self, enabled: bool) {
        self.recording.set_text_ring_enabled(enabled);
    }

    /// Applies `text-span-settle-secs` from the live rule table, without a restart: the Probe's
    /// sampler reads the new value before its next wait, so a save changes how long a page must
    /// stay still before it is read. The app calls this at startup and after every rules save or
    /// reload.
    pub fn set_text_span_settle(&self, secs: u64) {
        self.recording.set_text_span_settle(secs);
    }

    /// Whether the Probe should read pages at all (`remember_text`). The sampler checks this
    /// before every read and stops reading at once when it turns off.
    pub fn text_ring_enabled(&self) -> bool {
        self.recording.text_ring_enabled()
    }

    /// Per-span body budget (`text-span-tokens`) in force. The sampler slices each read to it.
    pub fn text_span_tokens(&self) -> TextBudget {
        self.recording.text_span_tokens()
    }

    /// How long a page must stay still before it is read (`text-span-settle-secs`).
    pub fn text_span_settle_secs(&self) -> u64 {
        self.recording.text_span_settle_secs()
    }

    /// The newest focus, click or scroll in the event track, or `None` while it is empty. The
    /// sampler uses it to tell a still page from one that moved since its last read.
    pub fn last_activity_at(&self) -> Option<SystemTime> {
        self.recording.last_activity_at()
    }

    /// How many times the ring was emptied without new attention (conversation switch,
    /// `remember_text` either way). The sampler re-reads the page in front when this advances.
    pub fn text_ring_clears(&self) -> u64 {
        self.recording.text_ring_clears()
    }

    /// Applies the frame policy without a restart (spec §5.1, plan S5-3, #412): `Legacy` keeps
    /// ADR-0003's dense and sparse frame tracks; `Keyframes` keeps only the stable keyframes
    /// (spec §9 branch); `NoFrames` takes no rolling screenshots and keeps no tail frames. A
    /// switch empties the frames already buffered, so the next snapshot carries only what the new
    /// policy captures, while focus, clicks, scrolls and the text-span ring keep working. The
    /// switch is reversible: `Legacy` starts its dense track again from that moment. The default
    /// since #412 is `NoFrames`; `Keyframes` opts into visual memory, and `Legacy` is the
    /// one-line rollback until #332 removes it.
    pub fn set_frame_policy(&self, policy: FramePolicy) {
        self.recording.set_frame_policy(policy);
    }

    /// The frame policy in force.
    pub fn frame_policy(&self) -> FramePolicy {
        self.recording.frame_policy()
    }

    /// Applies the event-retention window derived from `look-every-secs`
    /// (`max(30 min, 1.5 × look-every-secs)`, spec §5.1): a longer judging interval grows the
    /// ring, a shorter one drops what it excludes. The app calls this at startup and after every
    /// rules save or reload.
    pub fn set_event_window(&self, window: Duration) {
        self.recording.set_event_window(window);
    }

    /// The lightweight ring view a periodic proactive check reads (spec §4.2, #403): the last
    /// `window` of events, the newest bodies, the ring's real coverage start and the pause state.
    /// It copies no frames and probes neither the OS nor a password field, so it can run every
    /// few seconds where [`Self::snapshot`] must not. `None` while recording is off.
    ///
    /// The coverage start is the newest of the retention cutoff, the last privacy clear, the last
    /// resume and the session start: a caller that assumed `now - window` would hide a pause or a
    /// clear inside the interval. A policy revision another writer published during the copy
    /// discards the view instead of returning it.
    pub fn look_ring(&self, window: Duration) -> Option<LookRing> {
        self.recording.look_ring(window)
    }

    /// Probes the capture pause right now (a locked screen, Secure Input or a failing probe) and
    /// reports whether capture is held. Callers that hand ring contents across a delay re-check
    /// it before sending or showing anything: the tick's cached state may be one tick behind and
    /// a pause landing during a blocking model call must silence the look. One OS query.
    pub fn capture_paused(&self) -> bool {
        self.recording.capture_paused()
    }

    /// Clears the text ring. The app calls this when the conversation switches: bodies do not
    /// carry across sessions (spec §2.2, D6).
    pub fn clear_spans(&self) {
        self.recording.clear_spans();
    }

    /// The last `window` of every tier (dense and sparse frames, oldest first; events), frozen
    /// now: the before part of an ask. Each tier keeps only its own extent within `window`. Call
    /// it before any Tweakie UI appears. When recording is off the clip is empty and says so in
    /// an issue.
    pub fn snapshot(&self, window: Duration) -> AttentionClip {
        self.recording.snapshot(window)
    }

    /// The `length` after focus left Tweakie at `left_at`, returned once it has been recorded or
    /// `cancel` fires (or focus comes back to Tweakie); a cancelled tail keeps what was recorded
    /// before. `kind` says whether the Runtime sends it with this ask or keeps it for the next
    /// turn (ADR-0003). It blocks for up to `length`: the Runtime calls it on a blocking task
    /// (`spawn_blocking`), never on an async worker. When recording is off the tail is empty with
    /// an `Unsupported` issue.
    pub fn tail(
        &self,
        kind: TailKind,
        left_at: SystemTime,
        length: Duration,
        cancel: Cancel,
    ) -> AttentionTail {
        self.recording.tail(kind, left_at, length, cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::{AttentionEventKind, BodyAnchor, FrameTier, IssueKind, TargetKey};
    use driver::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
    use std::time::Instant;

    struct TestPolicy(CapturePolicy);

    impl Default for TestPolicy {
        fn default() -> Self {
            let policy = CapturePolicy::default();
            policy.set(vec!["com.apple.preview".into()]);
            Self(policy)
        }
    }

    /// A driver whose screen, focus and pause state the test changes.
    #[derive(Default)]
    struct FakeDriver {
        picture: AtomicU8,
        app: Mutex<String>,
        app_id: Mutex<Option<String>>,
        paused: Mutex<Option<PauseReason>>,
        policy: TestPolicy,
        /// The pause check fails, as on a driver that cannot read it.
        pause_fails: std::sync::atomic::AtomicBool,
        /// Publishes a foreign allowlist change on the Nth upcoming revision read (0 = off), so
        /// a test can land one between two reads of a single operation.
        revoke_in: std::sync::atomic::AtomicUsize,
        /// The focus check fails, as on a transient driver or permission error.
        focus_fails: std::sync::atomic::AtomicBool,
        /// The focused app has no name or id, as when a UWP app's hosted process cannot be
        /// resolved or an elevated app's image path cannot be read.
        nameless: std::sync::atomic::AtomicBool,
        /// Replaces the allowlist while the next screenshot is in flight.
        allow_during_capture: Mutex<Option<Vec<String>>>,
        /// The next capture happens while the user switches to this app.
        switch_during_capture: Mutex<Option<String>>,
        /// Every capture happens while the user switches to another app, so all frames are
        /// held off as focus moves.
        flip_focus_during_capture: std::sync::atomic::AtomicBool,
        /// Every capture shows a different picture, so no screen is ever stable.
        flip_picture_during_capture: std::sync::atomic::AtomicBool,
        /// The next capture happens while this pause begins.
        pause_during_capture: Mutex<Option<PauseReason>>,
        /// Every capture fails, as when the screen permission is off.
        screenshot_fails: std::sync::atomic::AtomicBool,
        captures: std::sync::atomic::AtomicUsize,
        /// Tweakie itself is frontmost.
        own_front: std::sync::atomic::AtomicBool,
        input: Mutex<Option<InputEventCallback>>,
        /// The display under the cursor and the displays the driver lists.
        cursor_display: AtomicU64,
        /// Where the cursor is on that display, as fractions; `None` is the middle.
        cursor_at: Mutex<Option<(f64, f64)>>,
        /// The display a capture actually returns; `0` follows the request. Lets a test make a
        /// capture fall back to another display, as when a monitor disappears.
        screenshot_display: AtomicU64,
        /// The focused window's display; `0` follows the cursor.
        window_display: AtomicU64,
        /// The driver cannot tell the focused window's display.
        window_display_unknown: std::sync::atomic::AtomicBool,
        displays: Mutex<Vec<u64>>,
        /// How many times focus was read, for the tests that count OS queries.
        focus_reads: std::sync::atomic::AtomicUsize,
        /// Offers a focus watch, as Windows and macOS do. Off by default, so the other tests
        /// keep the no-watch behaviour they were written against.
        focus_watch_enabled: std::sync::atomic::AtomicBool,
        focus_callbacks: Mutex<Vec<driver::FocusCallback>>,
    }

    impl FakeDriver {
        fn click(&self) {
            self.click_at(SystemTime::now());
        }

        fn click_at(&self, at: SystemTime) {
            self.click_on(DisplayId(1), at);
        }

        fn click_on(&self, display: DisplayId, at: SystemTime) {
            self.click_from(display, at, self.app_ref());
        }

        /// A click the driver attributes to `app`, as a driver that names the app when the input
        /// happens does, even when it is reported after the user switched elsewhere.
        fn click_from(&self, display: DisplayId, at: SystemTime, app: Option<AppRef>) {
            let cb = self.input.lock().unwrap().clone().expect("watching");
            cb(InputEvent::Click {
                at,
                display,
                x: 0.5,
                y: 0.25,
                element: Some("AXButton \"Next\"".into()),
                app,
            });
        }

        /// The app the driver would name for a click right now.
        fn app_ref(&self) -> Option<AppRef> {
            if self.nameless.load(Ordering::Relaxed) {
                return Some(AppRef {
                    pid: Some(1),
                    ..Default::default()
                });
            }
            Some(AppRef {
                id: Some(
                    self.app_id
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_else(|| "com.apple.preview".into()),
                ),
                name: Some(self.app.lock().unwrap().clone()),
                pid: Some(if self.own_front.load(Ordering::Relaxed) {
                    std::process::id()
                } else {
                    1
                }),
            })
        }

        fn set_displays(&self, displays: &[u64]) {
            *self.displays.lock().unwrap() = displays.to_vec();
        }

        fn cursor_display(&self) -> DisplayId {
            let display = self.cursor_display.load(Ordering::Relaxed);
            DisplayId(if display == 0 { 1 } else { display })
        }

        fn window_display(&self) -> DisplayId {
            let display = self.window_display.load(Ordering::Relaxed);
            if display == 0 {
                self.cursor_display()
            } else {
                DisplayId(display)
            }
        }

        fn switch_to(&self, name: &str, id: &str) {
            *self.app.lock().unwrap() = name.into();
            *self.app_id.lock().unwrap() = Some(id.into());
            self.nameless.store(false, Ordering::Relaxed);
            self.announce_focus();
        }

        /// Delivers a focus event, as the platform's watch does when the frontmost app changes.
        fn announce_focus(&self) {
            let pid = Some(if self.own_front.load(Ordering::Relaxed) {
                std::process::id()
            } else {
                1
            });
            let callbacks: Vec<driver::FocusCallback> =
                self.focus_callbacks.lock().unwrap().clone();
            for callback in callbacks {
                callback(pid);
            }
        }

        /// The frontmost app cannot be named or identified.
        fn switch_to_unidentified(&self) {
            self.nameless.store(true, Ordering::Relaxed);
        }
    }

    impl OsDriver for FakeDriver {
        fn platform(&self) -> Platform {
            Platform::Other
        }
        fn set_allowed_apps(&self, apps: Vec<String>) {
            self.policy.0.set(apps);
        }
        fn capture_policy(&self) -> CapturePolicy {
            self.policy.0.clone()
        }
        fn capture_policy_revision(&self) -> u64 {
            let left = self.revoke_in.load(Ordering::Relaxed);
            if left != 0 {
                self.revoke_in.store(left - 1, Ordering::Relaxed);
                if left == 1 {
                    self.policy.0.set(vec!["com.apple.mail".into()]);
                }
            }
            self.policy.0.revision()
        }
        fn permissions(&self) -> Vec<PermissionStatus> {
            vec![]
        }
        fn request_permission(&self, _: Permission) -> Result<()> {
            Ok(())
        }
        fn focused_app(&self) -> Result<FocusedApp> {
            self.focus_reads.fetch_add(1, Ordering::Relaxed);
            if self.focus_fails.load(Ordering::Relaxed) {
                return Err(DriverError::Os {
                    operation: "focused_app",
                    message: "no answer".into(),
                });
            }
            let nameless = self.nameless.load(Ordering::Relaxed);
            Ok(FocusedApp {
                name: (!nameless).then(|| self.app.lock().unwrap().clone()),
                id: if nameless {
                    None
                } else {
                    Some(
                        self.app_id
                            .lock()
                            .unwrap()
                            .clone()
                            .unwrap_or_else(|| "com.apple.preview".into()),
                    )
                },
                window_title: Some("Doc".into()),
                pid: Some(if self.own_front.load(Ordering::Relaxed) {
                    std::process::id()
                } else {
                    1
                }),
                display: (!self.window_display_unknown.load(Ordering::Relaxed))
                    .then(|| self.window_display()),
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
            let (x, y) = self.cursor_at.lock().unwrap().unwrap_or((0.5, 0.5));
            Ok(CursorPosition {
                display: self.cursor_display(),
                x,
                y,
            })
        }
        fn screenshot(&self, request: &ScreenshotRequest) -> Result<Screenshot> {
            assert!(
                !request.include_cursor,
                "the cursor is in the event track, not frames"
            );
            if self.screenshot_fails.load(Ordering::Relaxed) {
                return Err(DriverError::Os {
                    operation: "screenshot",
                    message: "no screen permission".into(),
                });
            }
            if let Some(apps) = self.allow_during_capture.lock().unwrap().take() {
                self.policy.0.set(apps);
            }
            if let Some(app) = self.switch_during_capture.lock().unwrap().take() {
                *self.app.lock().unwrap() = app;
            }
            if self.flip_focus_during_capture.load(Ordering::Relaxed) {
                let mut app = self.app.lock().unwrap();
                *app = if app.as_str() == "Preview" {
                    "Writer".into()
                } else {
                    "Preview".into()
                };
            }
            if self.flip_picture_during_capture.load(Ordering::Relaxed) {
                self.picture.fetch_add(1, Ordering::Relaxed);
            }
            if let Some(reason) = self.pause_during_capture.lock().unwrap().take() {
                *self.paused.lock().unwrap() = Some(reason);
            }
            self.captures.fetch_add(1, Ordering::Relaxed);
            let fallback = self.screenshot_display.load(Ordering::Relaxed);
            let display = if fallback == 0 {
                request.display.unwrap_or_else(|| self.cursor_display())
            } else {
                DisplayId(fallback)
            };
            let cursor_crop = request.cursor_crop.map(|crop| ScreenshotCrop {
                jpeg: vec![0xFF, 0xD8, 0xC0, crop.size.0 as u8],
                region: (crop.at.0, crop.at.1, 0.25, 0.25),
            });
            Ok(Screenshot {
                jpeg: vec![
                    0xFF,
                    0xD8,
                    self.picture.load(Ordering::Relaxed),
                    display.0 as u8,
                ],
                width: 1512,
                height: 982,
                display,
                cursor_crop,
            })
        }
        fn displays(&self) -> Result<Vec<DisplayId>> {
            let listed = self.displays.lock().unwrap();
            Ok(if listed.is_empty() {
                vec![self.cursor_display()]
            } else {
                listed.iter().map(|id| DisplayId(*id)).collect()
            })
        }
        fn ui_tree(&self, _: &UiTreeRequest) -> Result<UiNode> {
            Err(DriverError::unsupported("ui_tree", Platform::Other))
        }
        fn perform(&self, _: &InputAction) -> Result<()> {
            Ok(())
        }
        fn register_hotkey(&self, _: HotKey, _: HotKeyCallback) -> Result<HotKeyId> {
            Ok(HotKeyId(1))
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
        fn watch_input(&self, on_event: InputEventCallback) -> Result<WatchId> {
            *self.input.lock().unwrap() = Some(on_event);
            Ok(WatchId(1))
        }
        fn watch_focus(&self, on_change: driver::FocusCallback) -> Result<WatchId> {
            if !self.focus_watch_enabled.load(Ordering::Relaxed) {
                return Err(DriverError::unsupported("watch_focus", Platform::Other));
            }
            self.focus_callbacks.lock().unwrap().push(on_change);
            Ok(WatchId(2))
        }
        fn unwatch_focus(&self, _: WatchId) -> Result<()> {
            Ok(())
        }
        fn capture_pause(&self) -> Result<Option<PauseReason>> {
            if self.pause_fails.load(Ordering::Relaxed) {
                return Err(DriverError::Os {
                    operation: "capture_pause",
                    message: "no answer".into(),
                });
            }
            Ok(*self.paused.lock().unwrap())
        }
    }

    fn fast() -> RecorderConfig {
        RecorderConfig {
            tick: Duration::from_millis(5),
            frame_interval: Duration::from_millis(5),
            other_frame_interval: Duration::from_millis(10),
            keyframe_interval: Duration::from_millis(5),
            // Most tests here were written against the keyframe track; the default policy
            // (`NoFrames`) has its own tests.
            frame_policy: FramePolicy::Keyframes,
            ..Default::default()
        }
    }

    /// The ADR-0003 dense/sparse track, which the default no longer runs (plan S5-4): a test
    /// about that track opts in here.
    fn legacy() -> RecorderConfig {
        RecorderConfig {
            frame_policy: FramePolicy::Legacy,
            ..fast()
        }
    }

    /// Polls `check` until it holds or two seconds pass.
    fn eventually(mut check: impl FnMut() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(2) {
            if check() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    fn window() -> Duration {
        Duration::from_secs(600)
    }

    fn span(host: &str, body: &str, hash: u64) -> TextSpan {
        span_at(host, body, hash, SystemTime::now())
    }

    fn span_at(host: &str, body: &str, hash: u64, at: SystemTime) -> TextSpan {
        TextSpan {
            at,
            target: TargetKey {
                app_id: Some("com.apple.preview".into()),
                app_name: None,
                host: Some(host.into()),
                document: None,
            },
            text: body.into(),
            total_chars: body.chars().count(),
            anchor: BodyAnchor::Head,
            hash,
        }
    }

    #[test]
    fn off_by_default_and_says_so() {
        let r = Recorder::new(Arc::new(FakeDriver::default()));
        assert!(!r.is_recording());
        let clip = r.snapshot(window());
        assert!(clip.frames.is_empty() && clip.events.is_empty() && clip.spans.is_empty());
        assert_eq!(clip.issues[0].message, "recent activity is off");
    }

    #[test]
    fn an_empty_allowlist_leaves_no_app_name_or_input() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Mail", "com.apple.mail");
        let r = Recorder::with_config(driver.clone(), fast());
        r.set_allowed_apps(vec![]);
        r.start();
        assert!(eventually(|| {
            r.snapshot(window())
                .issues
                .iter()
                .any(|issue| issue.message.contains("excluded"))
        }));
        driver.click();
        let clip = r.snapshot(window());
        assert!(!clip.events.iter().any(|event| matches!(
            &event.kind,
            AttentionEventKind::FocusChanged { app: Some(_), .. }
                | AttentionEventKind::Click { .. }
        )));
    }

    #[test]
    fn a_policy_change_during_capture_drops_the_stale_frame() {
        let driver = Arc::new(FakeDriver::default());
        *driver.allow_during_capture.lock().unwrap() = Some(vec![]);
        let r = Recorder::with_config(
            driver.clone(),
            RecorderConfig {
                tick: Duration::from_secs(60),
                frame_interval: Duration::from_secs(60),
                ..legacy()
            },
        );
        r.start();
        assert!(eventually(|| driver.captures.load(Ordering::Relaxed) == 1));
        assert!(r.snapshot(window()).frames.is_empty());
        r.stop();
    }

    #[test]
    fn records_changed_frames_focus_and_clicks() {
        let driver = Arc::new(FakeDriver::default());
        *driver.app.lock().unwrap() = "Safari".into();
        let r = Recorder::with_config(driver.clone(), legacy());
        r.start();
        assert!(eventually(|| r.snapshot(window()).frames.len() == 1));

        // The same picture again and again stays one frame; a new picture is a second one.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(r.snapshot(window()).frames.len(), 1);
        driver.picture.store(1, Ordering::Relaxed);
        assert!(eventually(|| r.snapshot(window()).frames.len() == 2));

        *driver.app.lock().unwrap() = "Preview".into();
        driver.click();
        assert!(eventually(|| {
            let clip = r.snapshot(window());
            let focus = clip
                .events
                .iter()
                .filter(|e| matches!(e.kind, AttentionEventKind::FocusChanged { .. }))
                .count();
            let clicked = clip.events.iter().any(|e| {
                matches!(&e.kind, AttentionEventKind::Click { element: Some(el), .. } if el.contains("Next"))
            });
            focus == 2 && clicked
        }));
        let clip = r.snapshot(window());
        assert!(clip.hotkey_at.is_some());
        assert!(clip.issues.is_empty(), "{:?}", clip.issues);
    }

    #[test]
    fn a_pause_clears_the_buffer_and_records_nothing() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        *driver.paused.lock().unwrap() = Some(PauseReason::SecureInput);
        assert!(eventually(|| {
            let clip = r.snapshot(window());
            clip.frames.is_empty() && clip.events.is_empty() && !clip.issues.is_empty()
        }));
        driver.click();
        let clip = r.snapshot(window());
        assert!(clip.events.is_empty(), "input while paused is dropped");
        assert_eq!(clip.issues[0].kind, IssueKind::PermissionDenied);

        *driver.paused.lock().unwrap() = None;
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));
    }

    #[test]
    fn a_locked_screen_clears_the_buffer_and_records_nothing() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        *driver.paused.lock().unwrap() = Some(PauseReason::ScreenLocked);
        assert!(eventually(|| {
            let clip = r.snapshot(window());
            clip.frames.is_empty()
                && clip.events.is_empty()
                && clip
                    .issues
                    .iter()
                    .any(|i| i.message.contains("the screen is locked"))
        }));
        driver.click();
        assert!(
            r.snapshot(window()).events.is_empty(),
            "input while the screen is locked is dropped"
        );

        let unlocked_at = SystemTime::now();
        *driver.paused.lock().unwrap() = None;
        // Nothing from before the lock comes back after it: the buffer was cleared, not hidden.
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));
        assert!(
            r.snapshot(window()).frames[0].at >= unlocked_at,
            "the first frame is from after the unlock"
        );
    }

    #[test]
    fn an_excluded_app_records_safe_frames_but_leaves_no_name() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Mail", "com.apple.mail");
        let r = Recorder::with_config(driver.clone(), fast());
        r.set_allowed_apps(vec![" COM.APPLE.MAIL ".into()]);
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        driver.switch_to("Bank", "com.bank.app");
        // Recording goes on: the driver leaves the app's pixels out, so the rest is useful.
        assert!(eventually(|| {
            let clip = r.snapshot(window());
            !clip.frames.is_empty()
                && clip
                    .events
                    .iter()
                    .any(|e| matches!(e.kind, AttentionEventKind::FocusChanged { app: None, .. }))
        }));
        assert!(
            !r.snapshot(window()).events.iter().any(|e| matches!(
                &e.kind,
                AttentionEventKind::FocusChanged { app: Some(app), .. } if app == "Bank"
            )),
            "the excluded app is never named"
        );
        assert!(
            r.snapshot(window())
                .issues
                .iter()
                .any(|i| i.message.contains("excluded")),
            "the clip says why the name is missing"
        );
        driver.click();
        assert!(
            !r.snapshot(window())
                .events
                .iter()
                .any(|e| matches!(e.kind, AttentionEventKind::Click { .. })),
            "input while an excluded app is in front is dropped"
        );

        driver.switch_to("Mail", "com.apple.mail");
        assert!(eventually(|| {
            !r.snapshot(window())
                .issues
                .iter()
                .any(|i| i.message.contains("excluded"))
        }));
    }

    #[test]
    fn returning_from_an_excluded_app_keeps_the_safe_stretch_before_it() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Mail", "com.apple.mail");
        let r = Recorder::with_config(driver.clone(), legacy());
        r.set_allowed_apps(vec!["com.apple.mail".into()]);
        r.start();
        // A frame and a named focus event from the allowed app.
        assert!(eventually(|| {
            let clip = r.snapshot(window());
            !clip.frames.is_empty()
                && clip.events.iter().any(|e| {
                    matches!(&e.kind,
                        AttentionEventKind::FocusChanged { app: Some(app), .. } if app == "Mail")
                })
        }));
        let before_visit = SystemTime::now();

        driver.switch_to("Bank", "com.bank.app");
        // Recording goes on inside the excluded app; a changed picture shows a frame from the
        // visit is in the buffer too.
        driver.picture.store(1, Ordering::Relaxed);
        assert!(eventually(|| {
            let clip = r.snapshot(window());
            clip.frames.len() >= 2
                && clip
                    .events
                    .iter()
                    .any(|e| matches!(&e.kind, AttentionEventKind::FocusChanged { app: None, .. }))
        }));

        driver.switch_to("Mail", "com.apple.mail");
        assert!(eventually(|| {
            r.snapshot(window()).events.iter().any(|e| {
                e.at > before_visit
                    && matches!(&e.kind,
                        AttentionEventKind::FocusChanged { app: Some(app), .. } if app == "Mail")
            })
        }));

        // Coming back does not throw the safe stretch away: those frames and events never showed
        // the excluded app, and the clip inside the visit still had them (#164).
        let clip = r.snapshot(window());
        assert!(
            clip.frames.iter().any(|f| f.at < before_visit),
            "the screen from before the visit is still in the clip"
        );
        assert!(
            clip.events.iter().any(|e| e.at < before_visit
                && matches!(&e.kind,
                    AttentionEventKind::FocusChanged { app: Some(app), .. } if app == "Mail")),
            "the focus event from before the visit is still in the clip"
        );
    }

    #[test]
    fn a_windows_executable_path_grants_access_case_insensitively() {
        // Windows has no bundle id: the executable path is the stable allowance key.
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Bank", r"C:\Program Files\Bank\bank.exe");
        let r = Recorder::with_config(driver.clone(), fast());
        r.set_allowed_apps(vec![r"c:\program files\BANK\Bank.exe".into()]);
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));
        driver.click();
        let clip = r.snapshot(window());
        assert!(
            clip.events
                .iter()
                .any(|e| matches!(e.kind, AttentionEventKind::Click { .. })),
            "the allowed executable's click is kept"
        );
        assert!(
            clip.events.iter().any(|e| matches!(
                &e.kind,
                AttentionEventKind::FocusChanged { app: Some(app), .. } if app == "Bank"
            )),
            "the allowed executable can be named"
        );
        r.stop();
    }

    #[test]
    fn an_unidentifiable_app_always_fails_closed() {
        // Windows can report a window's process but not its app (an unresolved UWP host, or an
        // elevated process whose image path cannot be read). It leaves no name or input (#177).
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Mail", "com.apple.mail");
        let r = Recorder::with_config(driver.clone(), fast());
        r.set_allowed_apps(vec!["com.apple.mail".into()]);
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        let entered_at = SystemTime::now();
        driver.switch_to_unidentified();
        assert!(eventually(|| {
            r.snapshot(window())
                .issues
                .iter()
                .any(|i| i.message.contains("cannot be identified"))
        }));
        driver.click();
        let clip = r.snapshot(window());
        assert!(
            !clip.events.iter().any(|event| event.at >= entered_at
                && matches!(
                    &event.kind,
                    AttentionEventKind::FocusChanged { app: Some(_), .. }
                        | AttentionEventKind::Click { .. }
                )),
            "an app that cannot be ruled out is never named and leaves no input"
        );
        assert!(
            !clip.frames.is_empty(),
            "the rest of the screen is still recorded"
        );
        r.stop();
    }

    #[test]
    fn revoking_the_frontmost_app_clears_at_once() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Bank", "com.bank.app");
        let r = Recorder::with_config(driver.clone(), fast());
        r.set_allowed_apps(vec!["com.bank.app".into()]);
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        let cleared_at = SystemTime::now();
        r.set_allowed_apps(vec!["com.apple.mail".into()]);
        let clip = r.snapshot(window());
        assert!(
            clip.frames.iter().all(|frame| frame.at >= cleared_at),
            "a frame from before the policy change survived"
        );
        assert!(
            clip.events.iter().all(|event| event.at >= cleared_at),
            "an event from before the policy change survived"
        );
        // Recording resumes with only the safe rest of the screen.
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));
        assert!(
            r.snapshot(window())
                .issues
                .iter()
                .any(|i| i.message.contains("excluded"))
        );
    }

    #[test]
    fn a_tail_into_an_excluded_app_keeps_safe_frames_without_naming_it() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Mail", "com.apple.mail");
        let r = Recorder::with_config(driver.clone(), legacy());
        r.set_allowed_apps(vec!["com.apple.mail".into()]);
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        driver.switch_to("Bank", "com.bank.app");
        let tail = r.tail(
            TailKind::Return,
            SystemTime::now(),
            Duration::from_millis(200),
            Cancel::default(),
        );
        let returned = tail.returned_to.expect("the return is still reported");
        assert_eq!(returned.app, None, "an excluded app is never named");
        assert_eq!(returned.window_title, None);
        assert!(!tail.frames.is_empty(), "its safe frames are kept");
        assert!(!tail.events.iter().any(|e| matches!(
            &e.kind,
            AttentionEventKind::FocusChanged { app: Some(app), .. } if app == "Bank"
        )));
    }

    #[test]
    fn revoking_access_scrubs_data_from_that_app() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Bank", "com.bank.app");
        let r = Recorder::with_config(driver.clone(), fast());
        r.set_allowed_apps(vec!["com.bank.app".into()]);
        r.start();
        assert!(eventually(|| {
            let clip = r.snapshot(window());
            !clip.frames.is_empty()
                && clip.events.iter().any(|e| {
                    matches!(
                        &e.kind,
                        AttentionEventKind::FocusChanged { app: Some(app), .. } if app == "Bank"
                    )
                })
        }));

        // Bank is no longer in front when its allowance is revoked: its old frames and events
        // must still go.
        driver.switch_to("Mail", "com.apple.mail");
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));
        let cleared_at = SystemTime::now();
        r.set_allowed_apps(vec!["com.apple.mail".into()]);
        let clip = r.snapshot(window());
        // The loop may already have captured Mail again; what must not survive is anything from
        // before the list change.
        assert!(
            clip.frames.iter().all(|f| f.at >= cleared_at),
            "no frame from before the list change survives"
        );
        assert!(
            !clip.events.iter().any(|e| {
                matches!(
                    &e.kind,
                    AttentionEventKind::FocusChanged { app: Some(app), .. } if app == "Bank"
                )
            }),
            "no Bank title survives"
        );
    }

    #[test]
    fn a_tail_does_not_name_an_app_excluded_while_it_was_recording() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Mail", "com.apple.mail");
        let r = Arc::new(Recorder::with_config(driver.clone(), fast()));
        r.set_allowed_apps(vec!["com.apple.mail".into(), "com.bank.app".into()]);
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        driver.switch_to("Bank", "com.bank.app");
        let changer = r.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            changer.set_allowed_apps(vec!["com.apple.mail".into()]);
        });
        let tail = r.tail(
            TailKind::Return,
            SystemTime::now(),
            Duration::from_millis(200),
            Cancel::default(),
        );
        assert!(
            tail.returned_to.is_some(),
            "the return itself is still reported"
        );
        assert_eq!(
            tail.returned_to
                .as_ref()
                .and_then(|target| target.app.clone()),
            None,
            "the newly excluded app is not named"
        );
        assert!(!tail.events.iter().any(|e| matches!(
            &e.kind,
            AttentionEventKind::FocusChanged { app: Some(app), .. } if app == "Bank"
        )));
        assert!(
            !tail.issues.iter().any(|i| i.message.contains("Bank")),
            "no note names the excluded app"
        );
    }

    #[test]
    fn an_unreadable_focus_holds_recording_off() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Mail", "com.apple.mail");
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        driver.focus_fails.store(true, Ordering::Relaxed);
        assert!(eventually(|| {
            let clip = r.snapshot(window());
            clip.frames.is_empty()
                && clip.events.is_empty()
                && clip.issues.iter().any(|i| i.message.contains("focus"))
        }));
        driver.click();
        assert!(
            r.snapshot(window()).events.is_empty(),
            "input is dropped too"
        );

        driver.focus_fails.store(false, Ordering::Relaxed);
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));
    }

    #[test]
    fn an_idle_recording_loop_does_not_query_focus() {
        let driver = Arc::new(FakeDriver::default());
        driver.focus_watch_enabled.store(true, Ordering::Relaxed);
        // No frame is due after the first: a capture re-reads focus once when it ends, but the
        // loop itself must not ask again. The fallback is two seconds away.
        let r = Recorder::with_config(
            driver.clone(),
            RecorderConfig {
                frame_interval: Duration::from_secs(30),
                ..legacy()
            },
        );
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));
        // The loop ticks every 5 ms. Nothing may be asked in between.
        let reads = driver.focus_reads.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(
            driver.focus_reads.load(Ordering::Relaxed),
            reads,
            "a loop with a focus watch reads it only when it changes"
        );
    }

    #[test]
    fn a_focus_event_is_read_at_once() {
        let driver = Arc::new(FakeDriver::default());
        driver.focus_watch_enabled.store(true, Ordering::Relaxed);
        let r = Recorder::with_config(driver.clone(), fast());
        r.set_allowed_apps(vec!["com.apple.mail".into()]);
        r.start();
        assert!(eventually(|| !r.snapshot(window()).events.is_empty()));

        // No switch since the last read, so only the watch's event can drive this one well
        // before the two-second fallback.
        driver.switch_to("Mail", "com.apple.mail");
        let switched = Instant::now();
        assert!(eventually(|| {
            r.snapshot(window()).events.iter().any(|e| {
                matches!(&e.kind, AttentionEventKind::FocusChanged { app: Some(app), .. }
                    if app == "Mail")
            })
        }));
        assert!(switched.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_failed_focus_read_after_a_capture_drops_the_frame() {
        let driver = FakeDriver::default();
        driver.switch_to("Mail", "com.apple.mail");
        let before: crate::recording::Front = (Some(1), Some("Mail".into()), Some("Doc".into()));
        assert!(!crate::recording::moved(&driver, Some(&before)));

        driver.focus_fails.store(true, Ordering::Relaxed);
        assert!(
            crate::recording::moved(&driver, Some(&before)),
            "an unreadable focus cannot rule out a denied app"
        );
    }

    #[test]
    fn a_click_in_a_denied_app_between_polls_is_dropped() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Mail", "com.apple.mail");
        // The loop sleeps for ten seconds after its first frame, so it never sees the visit.
        let r = Recorder::with_config(
            driver.clone(),
            RecorderConfig {
                tick: Duration::from_secs(10),
                frame_interval: Duration::from_secs(10),
                ..legacy()
            },
        );
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));
        r.set_allowed_apps(vec!["com.apple.mail".into()]);

        driver.switch_to("Bank", "com.bank.app");
        driver.click_at(SystemTime::now() + Duration::from_millis(5));
        driver.switch_to("Mail", "com.apple.mail");
        let clip = r.snapshot(window());
        assert!(
            !clip
                .events
                .iter()
                .any(|e| matches!(e.kind, AttentionEventKind::Click { .. })),
            "a click in a denied app leaves no event"
        );
    }

    #[test]
    fn a_click_from_a_visit_no_poll_saw_is_dropped_after_the_return() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Mail", "com.apple.mail");
        // The loop sleeps for ten seconds after its first frame, so it never sees the visit to
        // the excluded app at all: only the app the driver names on the event can tell.
        let mut config = legacy();
        config.tick = Duration::from_secs(10);
        config.frame_interval = Duration::from_secs(10);
        let r = Recorder::with_config(driver.clone(), config);
        r.set_allowed_apps(vec!["com.apple.mail".into()]);
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        let during_visit = SystemTime::now();
        driver.switch_to("Bank", "com.bank.app");
        // The click was made inside the excluded app; its element lookup made it report late,
        // after the user had already switched back.
        driver.switch_to("Mail", "com.apple.mail");
        driver.click_from(
            DisplayId(1),
            during_visit,
            Some(AppRef {
                id: Some("com.bank.app".into()),
                name: Some("Bank".into()),
                pid: Some(1),
            }),
        );

        let clip = r.snapshot(window());
        assert!(
            !clip
                .events
                .iter()
                .any(|e| matches!(e.kind, AttentionEventKind::Click { .. })),
            "a click from the excluded app leaves no event"
        );
    }

    #[test]
    fn an_allowed_apps_click_is_kept_while_an_excluded_app_is_in_front() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Bank", "com.bank.app");
        let r = Recorder::with_config(driver.clone(), fast());
        r.set_allowed_apps(vec!["com.apple.mail".into()]);
        r.start();
        // The user clicks another allowed window while the excluded app stays frontmost: the
        // window under the pointer is what the click belonged to.
        driver.click_from(
            DisplayId(1),
            SystemTime::now(),
            Some(AppRef {
                id: Some("com.apple.mail".into()),
                name: Some("Mail".into()),
                pid: Some(1),
            }),
        );
        assert!(
            eventually(|| r
                .snapshot(window())
                .events
                .iter()
                .any(|e| matches!(e.kind, AttentionEventKind::Click { .. }))),
            "an allowed app's click is kept"
        );
    }

    #[test]
    fn a_snapshot_asks_about_a_pause_itself() {
        // The loop ticks rarely: only the snapshot's own check can see the pause in time.
        let driver = Arc::new(FakeDriver::default());
        let config = RecorderConfig {
            tick: Duration::from_secs(60),
            ..legacy()
        };
        let r = Recorder::with_config(driver.clone(), config);
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));
        driver.click();

        *driver.paused.lock().unwrap() = Some(PauseReason::ScreenLocked);
        let clip = r.snapshot(window());
        assert!(clip.frames.is_empty() && clip.events.is_empty());
        assert_eq!(clip.issues[0].kind, IssueKind::PermissionDenied);

        // Cleared, not only hidden: nothing from before the pause comes back after it.
        *driver.paused.lock().unwrap() = None;
        let clip = r.snapshot(window());
        assert!(clip.frames.is_empty() && clip.events.is_empty());
    }

    #[test]
    fn a_frame_taken_as_a_pause_begins_is_dropped() {
        let driver = Arc::new(FakeDriver::default());
        *driver.pause_during_capture.lock().unwrap() = Some(PauseReason::SecureInput);
        let config = RecorderConfig {
            tick: Duration::from_secs(60),
            ..legacy()
        };
        let r = Recorder::with_config(driver.clone(), config);
        r.start();
        assert!(eventually(|| driver.captures.load(Ordering::Relaxed) == 1));
        std::thread::sleep(Duration::from_millis(50));

        // The pause is over before the ask, and the loop has not ticked since.
        *driver.paused.lock().unwrap() = None;
        assert!(r.snapshot(window()).frames.is_empty());
    }

    #[test]
    fn a_click_just_before_tweakie_is_seen_in_front_is_dropped() {
        let driver = Arc::new(FakeDriver::default());
        let config = RecorderConfig {
            tick: Duration::from_millis(200),
            ..fast()
        };
        let r = Recorder::with_config(driver.clone(), config);
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        // The panel opens and is clicked before the next poll sees Tweakie in front.
        driver.own_front.store(true, Ordering::Relaxed);
        driver.click();
        assert!(eventually(|| {
            !r.snapshot(window())
                .events
                .iter()
                .any(|e| matches!(e.kind, AttentionEventKind::Click { .. }))
        }));
    }

    fn sparse(r: &Recorder) -> usize {
        r.snapshot(window())
            .frames
            .iter()
            .filter(|f| f.tier == FrameTier::Sparse)
            .count()
    }

    #[test]
    fn the_screen_before_a_switch_outlives_the_dense_tier_until_a_pause() {
        let driver = Arc::new(FakeDriver::default());
        *driver.app.lock().unwrap() = "Preview".into();
        let config = RecorderConfig {
            dense: Duration::from_millis(30),
            ..legacy()
        };
        let r = Recorder::with_config(driver.clone(), config);
        r.start();
        assert!(eventually(|| r.snapshot(window()).frames.len() == 1));

        // The user switches to TextEdit and stays: Preview's frame is no longer the newest, and
        // it is tied to the switch, so it moves to the sparse tier instead of going.
        *driver.app.lock().unwrap() = "TextEdit".into();
        driver.picture.store(1, Ordering::Relaxed);
        assert!(eventually(|| sparse(&r) == 1));
        std::thread::sleep(Duration::from_millis(100));
        let clip = r.snapshot(window());
        assert_eq!(clip.frames.len(), 2, "{:?}", clip.frames);
        assert_eq!(
            (clip.frames[0].tier, clip.frames[0].jpeg[2]),
            (FrameTier::Sparse, 0)
        );
        assert_eq!(clip.frames[1].tier, FrameTier::Dense, "oldest first");

        // A pause clears the sparse tier with the rest.
        *driver.paused.lock().unwrap() = Some(PauseReason::ScreenLocked);
        assert!(eventually(|| r.snapshot(window()).frames.is_empty()));
        *driver.paused.lock().unwrap() = None;
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));
        assert_eq!(sparse(&r), 0, "nothing from before the pause comes back");

        // So does a pause check that fails.
        *driver.app.lock().unwrap() = "Preview".into();
        driver.picture.store(2, Ordering::Relaxed);
        assert!(eventually(|| sparse(&r) == 1));
        driver.pause_fails.store(true, Ordering::Relaxed);
        assert!(eventually(|| r.snapshot(window()).frames.is_empty()));
    }

    #[test]
    fn a_pause_check_that_fails_records_nothing() {
        let driver = Arc::new(FakeDriver::default());
        driver.pause_fails.store(true, Ordering::Relaxed);
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert!(eventually(|| r
            .snapshot(window())
            .issues
            .iter()
            .any(|i| i.message.contains("not recording"))));
        driver.click();
        std::thread::sleep(Duration::from_millis(50));
        let clip = r.snapshot(window());
        assert!(
            clip.frames.is_empty() && clip.events.is_empty(),
            "fails closed"
        );
    }

    #[test]
    fn a_frame_taken_while_focus_moves_is_dropped() {
        let driver = Arc::new(FakeDriver::default());
        *driver.app.lock().unwrap() = "Safari".into();
        let r = Recorder::with_config(driver.clone(), legacy());
        r.start();
        assert!(eventually(|| r.snapshot(window()).frames.len() == 1));
        driver.picture.store(1, Ordering::Relaxed);
        *driver.switch_during_capture.lock().unwrap() = Some("Xcode".into());
        // The capture that saw the switch is dropped; the next one, in Xcode, is kept.
        assert!(eventually(|| r.snapshot(window()).frames.len() == 2));
        let clip = r.snapshot(window());
        let switched = clip
            .events
            .iter()
            .find(|e| matches!(&e.kind, AttentionEventKind::FocusChanged { app: Some(a), .. } if a == "Xcode"))
            .expect("the switch")
            .at;
        assert!(
            clip.frames[1].at >= switched,
            "no frame of Xcode before the switch to it"
        );
    }

    #[test]
    fn a_frame_taken_across_a_late_focus_event_is_dropped() {
        let driver = Arc::new(FakeDriver::default());
        driver.focus_watch_enabled.store(true, Ordering::Relaxed);
        *driver.app.lock().unwrap() = "Safari".into();
        // Slow enough that no second Safari frame can be taken between the first one and the
        // switch, so the frame count below is exact rather than a race with the loop.
        let r = Recorder::with_config(
            driver.clone(),
            RecorderConfig {
                frame_interval: Duration::from_millis(500),
                ..legacy()
            },
        );
        r.start();
        assert!(eventually(|| r.snapshot(window()).frames.len() == 1));
        driver.picture.store(1, Ordering::Relaxed);
        // The capture sees the switch, but the watch's event for it is still in flight, as a
        // hook thread scheduled late delivers it: only a read taken after the capture can tell
        // that this frame is of the new window.
        *driver.switch_during_capture.lock().unwrap() = Some("Xcode".into());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            r.snapshot(window()).frames.len(),
            1,
            "the frame that raced the switch is dropped"
        );
        // The re-read that found the switch also forces the next tick to read focus, even if the
        // event never arrives: frames are kept again instead of being dropped until the 2 s
        // fallback (F10).
        assert!(eventually(|| r.snapshot(window()).frames.len() == 2));
    }

    #[test]
    fn clicks_and_focus_carry_their_display() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Safari", "com.apple.Safari");
        driver.cursor_display.store(2, Ordering::Relaxed);
        let r = Recorder::with_config(driver.clone(), fast());
        r.set_allowed_apps(vec!["com.apple.safari".into()]);
        r.start();
        assert!(eventually(|| {
            r.snapshot(window()).events.iter().any(|e| {
                matches!(
                    e.kind,
                    AttentionEventKind::FocusChanged {
                        display: Some(2),
                        ..
                    }
                )
            })
        }));
        driver.click_on(DisplayId(2), SystemTime::now());
        assert!(eventually(|| {
            r.snapshot(window())
                .events
                .iter()
                .any(|e| matches!(e.kind, AttentionEventKind::Click { display: 2, .. }))
        }));
        r.stop();
    }

    #[test]
    fn a_focus_change_uses_the_window_display_not_the_cursor() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Safari", "com.apple.Safari");
        // The pointer rests on display 1 while the focused window is on display 2.
        driver.cursor_display.store(1, Ordering::Relaxed);
        driver.window_display.store(2, Ordering::Relaxed);
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert!(eventually(|| {
            r.snapshot(window()).events.iter().any(|e| {
                matches!(
                    e.kind,
                    AttentionEventKind::FocusChanged {
                        display: Some(2),
                        ..
                    }
                )
            })
        }));
        r.stop();
    }

    #[test]
    fn a_tail_keeps_only_the_returned_windows_display() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Preview", "com.apple.Preview");
        driver.set_displays(&[1, 2]);
        driver.cursor_display.store(2, Ordering::Relaxed);
        let r = Recorder::with_config(driver.clone(), legacy());
        r.start();
        assert!(eventually(|| {
            let clip = r.snapshot(window());
            clip.frames.iter().any(|f| f.display == 1) && clip.frames.iter().any(|f| f.display == 2)
        }));

        // A changed picture makes the recorder keep a frame during the tail.
        driver.picture.store(1, Ordering::Relaxed);
        let tail = r.tail(
            TailKind::Return,
            SystemTime::now(),
            Duration::from_secs(1),
            Cancel::default(),
        );
        assert!(!tail.frames.is_empty());
        assert!(
            tail.frames.iter().all(|f| f.display == 2),
            "the tail is the returned window's display, not the other monitor: {:?}",
            tail.frames.iter().map(|f| f.display).collect::<Vec<_>>()
        );
        r.stop();
    }

    #[test]
    fn a_tail_captures_the_returned_display_even_when_the_cursor_is_elsewhere() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Preview", "com.apple.Preview");
        driver.set_displays(&[1, 2]);
        // The pointer stays on display 1; only the returned window is on display 2.
        driver.cursor_display.store(1, Ordering::Relaxed);
        driver.window_display.store(2, Ordering::Relaxed);
        let config = RecorderConfig {
            tick: Duration::from_millis(5),
            frame_interval: Duration::from_millis(20),
            // Longer than the tail: without the tail capture, display 2 is not sampled in time.
            other_frame_interval: Duration::from_secs(10),
            ..legacy()
        };
        let r = Recorder::with_config(driver.clone(), config);
        r.start();
        assert!(eventually(|| {
            let clip = r.snapshot(window());
            clip.frames.iter().any(|f| f.display == 1) && clip.frames.iter().any(|f| f.display == 2)
        }));

        driver.picture.store(1, Ordering::Relaxed);
        let left_at = SystemTime::now();
        let tail = r.tail(
            TailKind::Return,
            left_at,
            Duration::from_millis(500),
            Cancel::default(),
        );
        assert!(tail.returned_to.is_some(), "the window is still named");
        assert!(
            tail.frames
                .iter()
                .any(|f| f.display == 2 && f.at >= left_at),
            "the returned display is captured during the tail: {:?}",
            tail.frames
                .iter()
                .map(|f| (f.display, f.at))
                .collect::<Vec<_>>()
        );
        assert!(
            tail.frames.iter().all(|f| f.display == 2),
            "no other monitor's screen: {:?}",
            tail.frames.iter().map(|f| f.display).collect::<Vec<_>>()
        );
        r.stop();
    }

    #[test]
    fn a_tail_keeps_the_returned_displays_screen_when_it_did_not_change() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Preview", "com.apple.Preview");
        driver.set_displays(&[1, 2]);
        driver.cursor_display.store(1, Ordering::Relaxed);
        driver.window_display.store(2, Ordering::Relaxed);
        let config = RecorderConfig {
            tick: Duration::from_millis(5),
            frame_interval: Duration::from_millis(20),
            other_frame_interval: Duration::from_secs(10),
            ..legacy()
        };
        let r = Recorder::with_config(driver.clone(), config);
        r.start();
        assert!(eventually(|| {
            r.snapshot(window()).frames.iter().any(|f| f.display == 2)
        }));

        // The returned display does not change during the tail: its byte-identical capture is
        // dropped, so the tail keeps the display's newest stored frame, which is its content.
        let left_at = SystemTime::now();
        let tail = r.tail(
            TailKind::Return,
            left_at,
            Duration::from_millis(300),
            Cancel::default(),
        );
        assert!(tail.returned_to.is_some(), "the window is still named");
        assert!(
            tail.frames.iter().any(|f| f.display == 2),
            "the unchanged returned display still has a screen: {:?}",
            tail.frames
                .iter()
                .map(|f| (f.display, f.at))
                .collect::<Vec<_>>()
        );
        assert!(
            tail.frames.iter().all(|f| f.display == 2),
            "no other monitor's screen: {:?}",
            tail.frames.iter().map(|f| f.display).collect::<Vec<_>>()
        );
        assert!(
            tail.frames.iter().all(|f| f.at < left_at),
            "the unchanged screen is the display's newest stored frame: {:?}",
            tail.frames
                .iter()
                .map(|f| (f.display, f.at))
                .collect::<Vec<_>>()
        );
        r.stop();
    }

    #[test]
    fn a_tail_does_not_attach_a_stale_screen_when_it_could_not_capture() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Preview", "com.apple.Preview");
        driver.set_displays(&[1, 2]);
        driver.cursor_display.store(1, Ordering::Relaxed);
        driver.window_display.store(2, Ordering::Relaxed);
        let config = RecorderConfig {
            tick: Duration::from_millis(5),
            frame_interval: Duration::from_millis(20),
            other_frame_interval: Duration::from_secs(10),
            ..legacy()
        };
        let r = Recorder::with_config(driver.clone(), config);
        r.start();
        assert!(eventually(|| {
            let clip = r.snapshot(window());
            clip.frames.iter().any(|f| f.display == 1) && clip.frames.iter().any(|f| f.display == 2)
        }));

        // Focus changes on every capture, so every frame during the tail is held off: no
        // capture ever confirms what the returned display currently shows.
        driver
            .flip_focus_during_capture
            .store(true, Ordering::Relaxed);
        let tail = r.tail(
            TailKind::Return,
            SystemTime::now(),
            Duration::from_millis(300),
            Cancel::default(),
        );
        assert!(
            tail.frames.is_empty(),
            "a pre-left frame is not the returned window's screen without a capture: {:?}",
            tail.frames
                .iter()
                .map(|f| (f.display, f.at))
                .collect::<Vec<_>>()
        );
        r.stop();
    }

    #[test]
    fn a_tail_with_an_unknown_display_keeps_a_single_displays_screen() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Preview", "com.apple.Preview");
        driver.window_display_unknown.store(true, Ordering::Relaxed);
        let r = Recorder::with_config(driver.clone(), legacy());
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        driver.picture.store(1, Ordering::Relaxed);
        let tail = r.tail(
            TailKind::Return,
            SystemTime::now(),
            Duration::from_secs(1),
            Cancel::default(),
        );
        assert!(tail.returned_to.is_some(), "the window is still named");
        assert!(
            !tail.frames.is_empty(),
            "with one display there is no other monitor to confuse"
        );
        r.stop();
    }

    #[test]
    fn a_tail_keeps_an_unchanged_screen_when_the_display_is_unknown() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Preview", "com.apple.Preview");
        driver.window_display_unknown.store(true, Ordering::Relaxed);
        let r = Recorder::with_config(driver.clone(), legacy());
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        // The only display's screen does not change during the tail: the capture is identical
        // and dropped, so the tail keeps its newest stored frame.
        let left_at = SystemTime::now();
        let tail = r.tail(
            TailKind::Return,
            left_at,
            Duration::from_millis(300),
            Cancel::default(),
        );
        assert!(tail.returned_to.is_some(), "the window is still named");
        assert!(
            tail.frames.iter().any(|f| f.display == 1),
            "the only display's screen is attached: {:?}",
            tail.frames
                .iter()
                .map(|f| (f.display, f.at))
                .collect::<Vec<_>>()
        );
        assert!(
            tail.frames.iter().all(|f| f.at < left_at),
            "the unchanged screen is the display's newest stored frame: {:?}",
            tail.frames
                .iter()
                .map(|f| (f.display, f.at))
                .collect::<Vec<_>>()
        );
        r.stop();
    }

    #[test]
    fn a_tail_with_an_unknown_display_on_two_displays_attaches_no_screen() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Preview", "com.apple.Preview");
        driver.set_displays(&[1, 2]);
        driver.window_display_unknown.store(true, Ordering::Relaxed);
        let r = Recorder::with_config(driver.clone(), legacy());
        r.start();
        assert!(eventually(|| {
            let clip = r.snapshot(window());
            clip.frames.iter().any(|f| f.display == 1) && clip.frames.iter().any(|f| f.display == 2)
        }));

        driver.picture.store(1, Ordering::Relaxed);
        let tail = r.tail(
            TailKind::Return,
            SystemTime::now(),
            Duration::from_secs(1),
            Cancel::default(),
        );
        assert!(tail.returned_to.is_some(), "the window is still named");
        assert!(
            tail.frames.is_empty(),
            "no other monitor's screen is attached when the display is unknown"
        );
        r.stop();
    }

    #[test]
    fn only_the_cursor_display_gets_a_cursor_crop() {
        let driver = Arc::new(FakeDriver::default());
        driver.set_displays(&[1, 2]);
        driver.cursor_display.store(2, Ordering::Relaxed);
        let r = Recorder::with_config(driver.clone(), legacy());
        r.start();
        assert!(eventually(|| {
            let clip = r.snapshot(window());
            clip.frames.iter().any(|f| f.display == 2) && clip.frames.iter().any(|f| f.display == 1)
        }));
        let clip = r.snapshot(window());
        assert!(
            clip.frames
                .iter()
                .all(|f| (f.width, f.height) == (1512, 982)),
            "every stored frame records the capture's real size (#404): {:?}",
            clip.frames
                .iter()
                .map(|f| (f.display, f.width, f.height))
                .collect::<Vec<_>>()
        );
        assert!(
            clip.frames
                .iter()
                .filter(|f| f.display == 2)
                .all(|f| f.cursor_crop.is_some()),
            "the display under the cursor carries a crop: {:?}",
            clip.frames
                .iter()
                .map(|f| (f.display, f.cursor_crop.is_some()))
                .collect::<Vec<_>>()
        );
        assert!(
            clip.frames
                .iter()
                .filter(|f| f.display == 1)
                .all(|f| f.cursor_crop.is_none()),
            "other displays carry no crop"
        );
        let crop = clip
            .frames
            .iter()
            .find(|f| f.display == 2)
            .and_then(|f| f.cursor_crop.as_ref())
            .expect("a crop");
        assert_eq!(crop.region, (0.5, 0.5, 0.25, 0.25));
        assert!(crop.jpeg.starts_with(&[0xFF, 0xD8]));
        r.stop();
    }

    #[test]
    fn a_moved_cursor_updates_the_crop_of_an_unchanged_screen() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), legacy());
        r.start();
        assert!(eventually(|| {
            r.snapshot(window())
                .frames
                .iter()
                .any(|f| f.cursor_crop.as_ref().is_some_and(|c| c.region.0 == 0.5))
        }));

        // The pointer moves but the screen does not: no new frame, a new crop on the newest one.
        *driver.cursor_at.lock().unwrap() = Some((0.2, 0.8));
        assert!(
            eventually(|| {
                r.snapshot(window()).frames.last().is_some_and(|f| {
                    f.cursor_crop
                        .as_ref()
                        .is_some_and(|c| c.region == (0.2, 0.8, 0.25, 0.25))
                })
            }),
            "the stored frame's crop follows the cursor: {:?}",
            r.snapshot(window())
                .frames
                .iter()
                .map(|f| (f.display, f.cursor_crop.as_ref().map(|c| c.region)))
                .collect::<Vec<_>>()
        );
        r.stop();
    }

    #[test]
    fn cursor_crops_can_be_turned_off() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(
            driver,
            RecorderConfig {
                cursor_crop_size: None,
                ..legacy()
            },
        );
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));
        assert!(
            r.snapshot(window())
                .frames
                .iter()
                .all(|f| f.cursor_crop.is_none())
        );
        r.stop();
    }

    #[test]
    fn a_crop_is_dropped_when_the_capture_falls_back_to_another_display() {
        let driver = Arc::new(FakeDriver::default());
        driver.cursor_display.store(2, Ordering::Relaxed);
        driver.screenshot_display.store(1, Ordering::Relaxed);
        let r = Recorder::with_config(driver.clone(), legacy());
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));
        let clip = r.snapshot(window());
        assert!(
            clip.frames
                .iter()
                .all(|f| f.display == 1 && f.cursor_crop.is_none()),
            "the crop describes the cursor's display, not the one it fell back to"
        );
        r.stop();
    }

    #[test]
    fn other_displays_are_recorded_too() {
        let driver = Arc::new(FakeDriver::default());
        driver.set_displays(&[1, 2]);
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert!(eventually(|| {
            let clip = r.snapshot(window());
            clip.frames.iter().any(|f| f.display == 1) && clip.frames.iter().any(|f| f.display == 2)
        }));
        r.stop();
    }

    #[test]
    fn other_displays_obey_the_pause() {
        let driver = Arc::new(FakeDriver::default());
        driver.set_displays(&[1, 2]);
        *driver.paused.lock().unwrap() = Some(PauseReason::ScreenLocked);
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            r.snapshot(window()).frames.is_empty(),
            "no display is captured while the screen is locked"
        );

        *driver.paused.lock().unwrap() = None;
        assert!(eventually(|| {
            let clip = r.snapshot(window());
            clip.frames.iter().any(|f| f.display == 1) && clip.frames.iter().any(|f| f.display == 2)
        }));
        r.stop();
    }

    #[test]
    fn clicks_keep_the_time_they_happened() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert!(eventually(|| driver.input.lock().unwrap().is_some()));
        // Reported late (after a slow element lookup), but made after recording started.
        let when = SystemTime::now();
        std::thread::sleep(Duration::from_millis(30));
        driver.click_at(when);
        let clip = r.snapshot(window());
        let click = clip
            .events
            .iter()
            .find(|e| matches!(e.kind, AttentionEventKind::Click { .. }))
            .expect("the click");
        assert_eq!(click.at, when);
    }

    #[test]
    fn a_late_click_from_a_pause_is_dropped() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert!(eventually(|| driver.input.lock().unwrap().is_some()));
        *driver.paused.lock().unwrap() = Some(PauseReason::SecureInput);
        assert!(eventually(|| !r.snapshot(window()).issues.is_empty()));
        let during_pause = SystemTime::now();
        std::thread::sleep(Duration::from_millis(20));
        *driver.paused.lock().unwrap() = None;
        assert!(eventually(|| r.snapshot(window()).issues.is_empty()));
        // The driver reports a click from the pause only now, after recording came back.
        driver.click_at(during_pause);
        driver.click();
        let clicks = r
            .snapshot(window())
            .events
            .iter()
            .filter(|e| matches!(e.kind, AttentionEventKind::Click { .. }))
            .count();
        assert_eq!(clicks, 1, "only the click made after the pause");
    }

    #[test]
    fn a_callback_after_stop_does_not_refill_the_buffer() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert!(eventually(|| driver.input.lock().unwrap().is_some()));
        r.stop();
        // The driver was already delivering this click when recording stopped.
        driver.click();
        r.start();
        let clicks = r
            .snapshot(window())
            .events
            .iter()
            .filter(|e| matches!(e.kind, AttentionEventKind::Click { .. }))
            .count();
        assert_eq!(clicks, 0, "nothing from before the restart");
        r.stop();
    }

    #[test]
    fn stop_forgets_everything() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver, fast());
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));
        r.stop();
        assert!(!r.is_recording());
        r.start();
        // Right after a restart nothing from before is there.
        let clip = r.snapshot(Duration::ZERO);
        assert!(clip.events.is_empty() || clip.frames.len() <= 1);
        r.stop();
    }

    #[test]
    fn missing_driver_pieces_become_issues() {
        // The unsupported driver has no input watch and no pause check: the recorder says so,
        // and without a pause check it records nothing.
        let r = Recorder::with_config(Arc::new(UnsupportedDriver), fast());
        r.start();
        assert!(eventually(|| r.snapshot(window()).issues.len() >= 2));
        let clip = r.snapshot(window());
        assert!(clip.issues.iter().any(|i| i.message.contains("clicks")));
        assert!(
            clip.issues
                .iter()
                .any(|i| i.message.contains("not recording"))
        );
        assert!(clip.frames.is_empty() && clip.events.is_empty());
    }

    #[test]
    fn a_tail_while_off_is_empty_with_a_note() {
        let r = Recorder::new(Arc::new(FakeDriver::default()));
        let tail = r.tail(
            TailKind::Return,
            SystemTime::now(),
            Duration::from_millis(1500),
            Cancel::default(),
        );
        assert!(tail.frames.is_empty() && tail.events.is_empty() && tail.returned_to.is_none());
        assert_eq!(tail.issues[0].message, "recent activity is off");
        assert_eq!(tail.issues[0].kind, IssueKind::Unsupported);
    }

    #[test]
    fn tweakie_windows_leave_no_frame_or_event() {
        let driver = Arc::new(FakeDriver::default());
        driver.own_front.store(true, Ordering::Relaxed);
        let r = Recorder::with_config(driver.clone(), legacy());
        r.start();
        std::thread::sleep(Duration::from_millis(50));
        driver.click();
        let clip = r.snapshot(window());
        assert!(
            clip.frames.is_empty(),
            "the panel's own frames never enter the buffer"
        );
        assert!(
            clip.events.is_empty(),
            "no click or focus event names Tweakie's own window"
        );
        r.stop();
    }

    #[test]
    fn a_tail_while_tweakie_stays_in_front_is_empty() {
        let driver = Arc::new(FakeDriver::default());
        driver.own_front.store(true, Ordering::Relaxed);
        let r = Recorder::with_config(driver.clone(), legacy());
        r.start();
        let tail = r.tail(
            TailKind::Return,
            SystemTime::now(),
            Duration::from_millis(50),
            Cancel::default(),
        );
        assert!(tail.returned_to.is_none(), "Tweakie is never the window");
        assert!(tail.frames.is_empty() && tail.events.is_empty());
        assert!(
            tail.issues.iter().any(|i| i.kind == IssueKind::Cancelled),
            "the tail says focus stayed in Tweakie: {:?}",
            tail.issues
        );
        r.stop();
    }

    #[test]
    fn a_tail_keeps_only_what_happened_after_focus_left() {
        let driver = Arc::new(FakeDriver::default());
        *driver.app.lock().unwrap() = "Preview".into();
        let r = Recorder::with_config(driver.clone(), legacy());
        r.start();
        assert!(eventually(|| r.snapshot(window()).frames.len() == 1));

        let left_at = SystemTime::now();
        *driver.app.lock().unwrap() = "Xcode".into();
        driver.picture.store(2, Ordering::Relaxed);
        let tail = r.tail(
            TailKind::Return,
            left_at,
            Duration::from_secs(1),
            Cancel::default(),
        );

        assert_eq!(tail.kind, TailKind::Return);
        assert_eq!(
            tail.returned_to.as_ref().and_then(|f| f.app.as_deref()),
            Some("Xcode"),
            "the window the user went back to"
        );
        assert!(!tail.frames.is_empty(), "frames of the returning window");
        assert!(
            tail.frames.iter().all(|f| f.at >= left_at),
            "no frame from before the switch"
        );
        assert!(eventually(|| {
            r.snapshot(window()).events.iter().any(|e| {
                matches!(
                    &e.kind,
                    AttentionEventKind::FocusChanged { app: Some(app), .. } if app == "Xcode"
                )
            })
        }));
        r.stop();
    }

    #[test]
    fn a_tail_frame_carries_the_cursor_crop() {
        let driver = Arc::new(FakeDriver::default());
        driver.switch_to("Preview", "com.apple.Preview");
        let r = Recorder::with_config(driver.clone(), legacy());
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        driver.picture.store(1, Ordering::Relaxed);
        let tail = r.tail(
            TailKind::Return,
            SystemTime::now(),
            Duration::from_millis(300),
            Cancel::default(),
        );
        assert!(!tail.frames.is_empty(), "the tail has a screen");
        assert!(
            tail.frames.iter().all(|f| f.cursor_crop.is_some()),
            "the returned display is under the cursor: {:?}",
            tail.frames
                .iter()
                .map(|f| f.cursor_crop.is_some())
                .collect::<Vec<_>>()
        );
        r.stop();
    }

    #[test]
    fn a_tail_stops_when_focus_comes_back_to_tweakie() {
        let driver = Arc::new(FakeDriver::default());
        *driver.app.lock().unwrap() = "Preview".into();
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert!(eventually(|| r.snapshot(window()).frames.len() == 1));

        let back = driver.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            back.own_front.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let tail = r.tail(
            TailKind::Return,
            SystemTime::now(),
            Duration::from_secs(1),
            Cancel::default(),
        );
        assert!(
            started.elapsed() < Duration::from_millis(700),
            "the tail stopped early: {:?}",
            started.elapsed()
        );
        assert!(tail.returned_to.is_some(), "focus had left when it started");
        r.stop();
    }

    #[test]
    fn a_cancelled_tail_stops_early() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        let cancel = Cancel::default();
        let token = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(40));
            token.cancel();
        });
        let started = Instant::now();
        let _ = r.tail(
            TailKind::Post,
            SystemTime::now(),
            Duration::from_secs(1),
            cancel,
        );
        assert!(
            started.elapsed() < Duration::from_millis(700),
            "the tail stopped early: {:?}",
            started.elapsed()
        );
        r.stop();
    }

    #[test]
    fn a_tail_records_nothing_while_paused_or_locked() {
        for reason in [PauseReason::SecureInput, PauseReason::ScreenLocked] {
            let driver = Arc::new(FakeDriver::default());
            *driver.paused.lock().unwrap() = Some(reason);
            let r = Recorder::with_config(driver.clone(), legacy());
            r.start();
            let tail = r.tail(
                TailKind::Return,
                SystemTime::now(),
                Duration::from_millis(50),
                Cancel::default(),
            );
            assert!(
                tail.frames.is_empty() && tail.events.is_empty(),
                "{reason:?}"
            );
            assert!(
                tail.returned_to.is_none(),
                "{reason:?}: a pause also clears the sensitive window name"
            );
            assert!(
                tail.issues.iter().any(|i| i.message.contains("paused")),
                "{reason:?}: the pause is reported: {:?}",
                tail.issues
            );
            r.stop();
        }
    }

    #[test]
    fn a_body_is_recorded_once_until_the_conversation_switches() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert_eq!(
            r.record_span(span("example.com", "first", 1)),
            SpanOutcome::Entered
        );
        assert_eq!(
            r.record_span(span("example.com", "first", 1)),
            SpanOutcome::Duplicate,
            "an unchanged page stays one entry"
        );
        assert_eq!(
            r.record_span(span("example.com", "second", 2)),
            SpanOutcome::Entered
        );
        assert_eq!(r.recording.spans(10).len(), 2);

        r.clear_spans();
        assert!(
            r.recording.spans(10).is_empty(),
            "a conversation switch leaves no history"
        );
        r.stop();
    }

    #[test]
    fn a_snapshot_carries_the_newest_bodies_oldest_first() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(
            driver.clone(),
            RecorderConfig {
                text_span_keep: 2,
                ..fast()
            },
        );
        r.start();
        assert_eq!(
            r.record_span(span("first.example", "page one", 1)),
            SpanOutcome::Entered
        );
        assert_eq!(
            r.record_span(span("second.example", "page two", 2)),
            SpanOutcome::Entered
        );
        assert_eq!(
            r.record_span(span("third.example", "page three", 3)),
            SpanOutcome::Entered
        );

        let texts: Vec<_> = r
            .snapshot(window())
            .spans
            .iter()
            .map(|span| span.text.clone())
            .collect();
        assert_eq!(
            texts,
            ["page two", "page three"],
            "the clip carries the newest text-span-keep bodies, oldest first"
        );
        r.stop();
    }

    #[test]
    fn a_rule_save_reapplies_the_text_caps_without_a_restart() {
        let r = Recorder::with_config(Arc::new(FakeDriver::default()), fast());
        r.start();
        for index in 0..3 {
            assert_eq!(
                r.record_span(span("example.com", &format!("page {index}"), index as u64)),
                SpanOutcome::Entered
            );
        }
        r.set_text_ring(2, TextBudget::from_tokens(1));
        let clip = r.snapshot(window());
        assert_eq!(
            clip.spans.len(),
            2,
            "the next clip carries the new text-span-keep"
        );
        assert!(
            clip.spans.iter().all(|span| span.text.chars().count() <= 4),
            "a smaller budget truncates the bodies already held: {:?}",
            clip.spans
                .iter()
                .map(|span| span.text.clone())
                .collect::<Vec<_>>()
        );
        r.stop();
    }

    #[test]
    fn the_sampler_reads_the_live_caps_and_the_settle_interval() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver, fast());
        r.start();
        assert!(r.text_ring_enabled());
        r.set_text_ring(3, TextBudget::from_tokens(120));
        r.set_text_span_settle(9);
        assert_eq!(r.text_span_tokens().tokens(), 120);
        assert_eq!(r.text_span_settle_secs(), 9);
        r.set_text_ring_enabled(false);
        assert!(!r.text_ring_enabled());
        assert!(
            eventually(|| r.last_activity_at().is_some()),
            "the sampler needs the event ring's newest moment"
        );
        r.stop();
    }

    #[test]
    fn the_text_memory_switch_also_empties_what_it_held() {
        let r = Recorder::with_config(Arc::new(FakeDriver::default()), fast());
        r.start();
        assert_eq!(
            r.record_span(span("example.com", "before", 1)),
            SpanOutcome::Entered
        );
        r.set_text_ring_enabled(false);
        assert!(
            r.recording.spans(10).is_empty(),
            "a switch that says no must not hand back what it already holds"
        );
        assert_eq!(
            r.record_span(span("example.com", "while off", 2)),
            SpanOutcome::Refused
        );
        r.set_text_ring_enabled(true);
        assert_eq!(
            r.record_span(span("example.com", "after", 3)),
            SpanOutcome::Entered
        );
        assert_eq!(r.recording.spans(10)[0].text, "after");
        // The sampler must re-read the page in front after a clear with no new event.
        let clears = r.text_ring_clears();
        assert!(clears >= 2, "each switch is a new start");
        r.set_text_ring_enabled(true);
        assert_eq!(
            r.text_ring_clears(),
            clears,
            "an unchanged switch is not a new start"
        );
        r.clear_spans();
        assert_eq!(r.text_ring_clears(), clears + 1);
        r.stop();
    }

    /// A recorder under the `Keyframes` policy, already allowed and recording.
    fn keyframes_policy_recorder(driver: &Arc<FakeDriver>) -> Recorder {
        let r = Recorder::with_config(
            driver.clone(),
            RecorderConfig {
                frame_policy: FramePolicy::Keyframes,
                ..fast()
            },
        );
        r.set_allowed_apps(vec!["com.apple.preview".into()]);
        r.start();
        r
    }

    #[test]
    fn the_keyframes_policy_keeps_a_stable_screen_as_a_keyframe_and_still_records_events_and_bodies()
     {
        let driver = Arc::new(FakeDriver::default());
        let r = keyframes_policy_recorder(&driver);
        driver.click();
        assert!(eventually(|| !r.snapshot(window()).events.is_empty()));
        assert!(
            eventually(|| !r.snapshot(window()).frames.is_empty()),
            "a screen that stops changing becomes a keyframe"
        );
        let clip = r.snapshot(window());
        assert!(
            clip.frames.iter().all(|f| f.tier == FrameTier::Keyframe),
            "{:?}",
            clip.frames.iter().map(|f| f.tier).collect::<Vec<_>>()
        );
        assert!(
            clip.frames.iter().all(|f| f.cursor_crop.is_none()),
            "a keyframe is compared on the screen alone and carries no crop"
        );
        assert_eq!(
            r.record_span(span("example.com", "body", 1)),
            SpanOutcome::Entered,
            "the text ring is unaffected by the frame policy"
        );
        assert_eq!(r.snapshot(window()).spans.len(), 1);
        r.stop();
    }

    #[test]
    fn a_screen_that_changes_on_every_sample_is_never_a_keyframe() {
        let driver = Arc::new(FakeDriver::default());
        driver
            .flip_picture_during_capture
            .store(true, Ordering::Relaxed);
        let r = keyframes_policy_recorder(&driver);
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            r.snapshot(window()).frames.is_empty(),
            "a scrolling or animating screen must not evict the last stable one"
        );
        driver
            .flip_picture_during_capture
            .store(false, Ordering::Relaxed);
        assert!(
            eventually(|| !r.snapshot(window()).frames.is_empty()),
            "once it stops changing it is kept"
        );
        r.stop();
    }

    #[test]
    fn the_keyframe_ring_keeps_only_the_newest_four_stable_screens() {
        let driver = Arc::new(FakeDriver::default());
        let r = keyframes_policy_recorder(&driver);
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));
        for picture in 1..=6u8 {
            driver.picture.store(picture, Ordering::Relaxed);
            assert!(
                eventually(|| {
                    r.snapshot(window())
                        .frames
                        .iter()
                        .any(|f| f.jpeg[2] == picture)
                }),
                "picture {picture} becomes a stable keyframe before the next change"
            );
        }
        let clip = r.snapshot(window());
        let shown: Vec<u8> = clip.frames.iter().map(|frame| frame.jpeg[2]).collect();
        assert_eq!(
            shown,
            vec![3, 4, 5, 6],
            "four newest stable screens stay, oldest first: {shown:?}"
        );
        r.stop();
    }

    #[test]
    fn the_default_policy_takes_no_rolling_screenshots_but_keeps_events_and_bodies() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(
            driver.clone(),
            RecorderConfig {
                tick: Duration::from_millis(5),
                // A capture would be due on nearly every tick if the policy asked for one,
                // including on the keyframe interval `NoFrames` shares with `Keyframes` here.
                frame_interval: Duration::from_millis(5),
                other_frame_interval: Duration::from_millis(5),
                keyframe_interval: Duration::from_millis(5),
                ..Default::default()
            },
        );
        r.set_allowed_apps(vec!["com.apple.preview".into()]);
        r.start();
        assert_eq!(
            r.frame_policy(),
            FramePolicy::NoFrames,
            "the default takes no rolling screenshots (#412)"
        );

        driver.click();
        assert!(eventually(|| !r.snapshot(window()).events.is_empty()));
        assert_eq!(
            r.record_span(span("example.com", "body", 1)),
            SpanOutcome::Entered,
            "the text ring is unaffected by the frame policy"
        );
        // Several ticks have run: the event arrived and the ring accepted a body.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            driver.captures.load(Ordering::Relaxed),
            0,
            "the recorder never called the driver's screenshot"
        );
        let clip = r.snapshot(window());
        assert!(clip.frames.is_empty());
        assert_eq!(clip.spans.len(), 1);
        assert!(!clip.events.is_empty());
        r.stop();
    }

    #[test]
    fn the_frame_free_policies_return_tails_without_frames() {
        for policy in [FramePolicy::NoFrames, FramePolicy::Keyframes] {
            let driver = Arc::new(FakeDriver::default());
            let r = Recorder::with_config(
                driver.clone(),
                RecorderConfig {
                    frame_policy: policy,
                    ..fast()
                },
            );
            r.set_allowed_apps(vec!["com.apple.preview".into()]);
            r.start();
            assert!(eventually(|| !r.snapshot(window()).events.is_empty()));
            std::thread::sleep(Duration::from_millis(30));
            let tail = r.tail(
                TailKind::Return,
                SystemTime::now(),
                Duration::from_millis(100),
                Cancel::default(),
            );
            assert!(
                tail.frames.is_empty(),
                "{policy:?} tails carry events and bodies, not frames"
            );
            r.stop();
        }
    }

    #[test]
    fn the_frame_policy_switch_is_reversible_and_drops_the_other_tracks_frames() {
        let driver = Arc::new(FakeDriver::default());
        let r = keyframes_policy_recorder(&driver);
        assert_eq!(r.frame_policy(), FramePolicy::Keyframes);
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        let switched = SystemTime::now();
        r.set_frame_policy(FramePolicy::Legacy);
        assert_eq!(r.frame_policy(), FramePolicy::Legacy);
        // The loop runs concurrently: a capture that starts after the switch may already be in
        // the snapshot. What must hold is that nothing from before the switch survived.
        assert!(
            r.snapshot(window()).frames.iter().all(|f| f.at >= switched),
            "the switch starts the dense track from no earlier frames"
        );
        assert!(
            eventually(|| {
                r.snapshot(window())
                    .frames
                    .iter()
                    .any(|f| f.tier == FrameTier::Dense)
            }),
            "Legacy starts capturing frames again"
        );

        // `NoFrames` drops the dense track and takes no screenshot at all.
        let switched_off = SystemTime::now();
        r.set_frame_policy(FramePolicy::NoFrames);
        assert_eq!(r.frame_policy(), FramePolicy::NoFrames);
        assert!(
            r.snapshot(window())
                .frames
                .iter()
                .all(|f| f.at >= switched_off),
            "switching to NoFrames drops the dense frames it held"
        );
        // Let a capture that started before the switch finish and count itself.
        std::thread::sleep(Duration::from_millis(20));
        let captures = driver.captures.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            driver.captures.load(Ordering::Relaxed),
            captures,
            "NoFrames takes no rolling screenshots"
        );
        assert!(r.snapshot(window()).frames.is_empty());

        let switched_back = SystemTime::now();
        r.set_frame_policy(FramePolicy::Keyframes);
        assert_eq!(r.frame_policy(), FramePolicy::Keyframes);
        assert!(
            r.snapshot(window())
                .frames
                .iter()
                .all(|f| f.at >= switched_back),
            "switching back to Keyframes drops the dense frames it held"
        );
        assert!(
            eventually(|| {
                r.snapshot(window())
                    .frames
                    .iter()
                    .any(|f| f.tier == FrameTier::Keyframe)
            }),
            "Keyframes samples stable keyframes again"
        );
        r.stop();
    }

    #[test]
    fn switching_to_keyframes_clears_a_frames_issue_from_the_old_track() {
        let driver = Arc::new(FakeDriver::default());
        driver.screenshot_fails.store(true, Ordering::Relaxed);
        let r = Recorder::with_config(driver.clone(), legacy());
        r.start();
        assert!(
            eventually(|| r
                .snapshot(window())
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Failed && issue.message.contains("frames"))),
            "a failing capture is reported"
        );

        // The switch drops the note at once, before the new track's own captures can speak.
        driver.screenshot_fails.store(false, Ordering::Relaxed);
        r.set_frame_policy(FramePolicy::Keyframes);
        assert!(
            eventually(|| !r
                .snapshot(window())
                .issues
                .iter()
                .any(|issue| issue.message.contains("frames"))),
            "a frame failure of the old track does not carry over to the new one"
        );
        r.stop();
    }

    #[test]
    fn a_shorter_event_window_drops_older_events_at_once() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert!(eventually(|| !r.snapshot(window()).events.is_empty()));
        r.set_event_window(Duration::ZERO);
        assert!(
            r.snapshot(window()).events.is_empty(),
            "events older than the new window must not outlive its promise"
        );
        r.stop();
    }

    #[test]
    fn the_look_ring_reports_its_real_coverage() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        assert!(r.look_ring(window()).is_none(), "recording off has no ring");
        r.start();
        let started = SystemTime::now();
        let ring = r.look_ring(window()).expect("recording");
        assert_eq!(
            ring.policy_revision,
            driver.capture_policy_revision(),
            "the view carries the revision its contents were valid for"
        );
        let promised = started - fast().events;
        assert!(
            ring.since <= started && ring.since >= promised - Duration::from_secs(5),
            "the ring promises its whole window: {:?} vs {promised:?}",
            ring.since
        );
        assert!(!ring.paused, "a fresh recording is not paused");
        // A shorter window must move the coverage with it, not leave the old extent.
        let before = SystemTime::now();
        r.set_event_window(Duration::from_secs(60));
        let ring = r.look_ring(window()).expect("recording");
        assert!(
            ring.since >= before - Duration::from_secs(60) - Duration::from_secs(1),
            "a 60 s window cannot promise more: {:?} vs {before:?}",
            ring.since
        );
        r.stop();
        assert!(r.look_ring(window()).is_none(), "stopping forgets the ring");
    }

    #[test]
    fn a_pause_probe_sees_a_pause_the_last_tick_missed() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        assert!(r.capture_paused(), "a stopped recorder holds capture");
        r.start();
        assert!(!r.capture_paused());
        *driver.paused.lock().unwrap() = Some(PauseReason::ScreenLocked);
        assert!(r.capture_paused(), "a lock with no tick since still holds");
        *driver.paused.lock().unwrap() = None;
        assert!(!r.capture_paused());
        driver.pause_fails.store(true, Ordering::Relaxed);
        assert!(
            r.capture_paused(),
            "a failing probe holds rather than guesses"
        );
        r.stop();
    }

    #[test]
    fn a_clip_carries_no_body_until_one_is_read() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert!(r.snapshot(window()).spans.is_empty());
        assert_eq!(
            r.record_span(span("example.com", "first", 1)),
            SpanOutcome::Entered
        );
        assert_eq!(r.snapshot(window()).spans.len(), 1);
        r.stop();
    }

    #[test]
    fn a_body_is_not_recorded_while_the_recorder_is_stopped() {
        let r = Recorder::with_config(Arc::new(FakeDriver::default()), fast());
        assert_eq!(
            r.record_span(span("example.com", "first", 1)),
            SpanOutcome::Refused
        );
        assert!(r.recording.spans(10).is_empty());
    }

    #[test]
    fn a_pause_clears_the_ring_before_a_body_can_enter() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert_eq!(
            r.record_span(span("example.com", "first", 1)),
            SpanOutcome::Entered
        );

        *driver.paused.lock().unwrap() = Some(PauseReason::SecureInput);
        assert_eq!(
            r.record_span(span("example.com", "typed into a password field", 2)),
            SpanOutcome::Refused,
            "the read just before a pause does not land in the ring"
        );
        assert!(r.recording.spans(10).is_empty());
        r.stop();
    }

    #[test]
    fn a_policy_change_clears_the_ring() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert_eq!(
            r.record_span(span("example.com", "first", 1)),
            SpanOutcome::Entered
        );

        r.set_allowed_apps(vec!["com.apple.mail".into()]);
        assert!(
            r.recording.spans(10).is_empty(),
            "text from an app that is no longer allowed must not be handed back"
        );
        r.stop();
    }

    #[test]
    fn a_revision_published_elsewhere_clears_the_ring_before_a_body_can_enter() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert_eq!(
            r.record_span(span("example.com", "before", 1)),
            SpanOutcome::Entered
        );

        // Another in-process writer replaces the allowlist without going through this Recorder.
        driver.set_allowed_apps(vec!["com.apple.mail".into()]);
        // A body read before the change was noticed is dropped, not stored under the new policy.
        assert_eq!(
            r.record_span(span("example.com", "read before the change was seen", 2)),
            SpanOutcome::Refused
        );
        assert!(
            r.recording.spans(10).is_empty(),
            "text from an app that may no longer be allowed must not be handed back"
        );
        // A body read after the change is the ring's next entry.
        assert_eq!(
            r.record_span(span("example.com", "after", 3)),
            SpanOutcome::Entered
        );
        let spans = r.recording.spans(10);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].text, "after");
        r.stop();
    }

    #[test]
    fn a_revision_published_elsewhere_clears_the_clip_before_a_snapshot_hands_it_back() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert_eq!(
            r.record_span(span("example.com", "read under the old allowlist", 1)),
            SpanOutcome::Entered
        );
        assert_eq!(r.snapshot(window()).spans.len(), 1);

        // Another writer revokes access without going through this Recorder. The next read of the
        // ring -- including the clip the model sees -- must not hand the body back.
        driver.set_allowed_apps(vec!["com.apple.mail".into()]);
        let clip = r.snapshot(window());
        assert!(
            clip.spans.is_empty(),
            "bodies from an app that may no longer be allowed must not reach the clip"
        );
        r.stop();
    }

    #[test]
    fn a_revision_change_mid_snapshot_is_absorbed_once() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(
            driver.clone(),
            RecorderConfig {
                // No further capture after the first, so only the snapshot reads the revision.
                frame_interval: Duration::from_secs(60),
                ..legacy()
            },
        );
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        // The snapshot's first read (sync_policy) sees the old list; the second (the re-check
        // after the copies) publishes the new one, so this clip is voided.
        driver.revoke_in.store(2, Ordering::Relaxed);
        let clip = r.snapshot(window());
        assert!(
            clip.frames.is_empty() && clip.spans.is_empty(),
            "a copy made across a policy change is dropped"
        );

        // The voided clip moved the buffer onto the new revision in the same step. A stale cache
        // would clear again on this read and refuse a body read after the change (F5).
        assert_eq!(
            r.record_span(span("example.com", "after the change", 1)),
            SpanOutcome::Entered,
            "a body read after the change is accepted at once"
        );
        r.stop();
    }

    #[test]
    fn a_revision_published_elsewhere_clears_the_tail_before_it_hands_anything_back() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), legacy());
        r.start();
        assert!(eventually(|| !r.snapshot(window()).frames.is_empty()));

        // Another writer revokes access without going through this Recorder: the frames and
        // events buffered under the old allowlist must not leave in a tail either.
        driver.set_allowed_apps(vec!["com.apple.mail".into()]);
        let tail = r.tail(
            TailKind::Post,
            SystemTime::now() - Duration::from_secs(1),
            Duration::from_millis(60),
            Cancel::default(),
        );
        assert!(
            tail.frames.is_empty() && tail.events.is_empty(),
            "buffered content from before a foreign policy change must not leave in a tail"
        );
        r.stop();
    }

    #[test]
    fn a_noop_allowlist_save_does_not_hide_a_foreign_revision_change() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert_eq!(
            r.record_span(span("example.com", "before", 1)),
            SpanOutcome::Entered
        );

        // Another writer changes the driver's policy; this Recorder has not seen it yet.
        driver.set_allowed_apps(vec!["com.apple.mail".into()]);
        // The app saves the same list again through this Recorder. That save publishes nothing
        // new, but it must not quietly adopt the foreign revision without clearing.
        r.set_allowed_apps(vec!["com.apple.mail".into()]);
        assert!(
            r.recording.spans(10).is_empty(),
            "a save that changes nothing here still clears a revision it had not seen"
        );
        r.stop();
    }

    #[test]
    fn a_body_read_before_the_conversation_switched_never_enters() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert_eq!(
            r.record_span(span("example.com", "previous conversation", 1)),
            SpanOutcome::Entered
        );

        r.clear_spans();
        // The Probe may deliver a read that began before the switch: it must not re-enter.
        assert_eq!(
            r.record_span(span_at(
                "example.com",
                "read before the switch",
                2,
                SystemTime::now() - Duration::from_secs(1)
            )),
            SpanOutcome::Refused
        );
        assert!(r.recording.spans(10).is_empty());
        assert_eq!(
            r.record_span(span("example.com", "after the switch", 3)),
            SpanOutcome::Entered
        );
        assert_eq!(r.recording.spans(10).len(), 1);
        r.stop();
    }

    #[test]
    fn a_body_read_before_a_pause_ended_never_enters() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(driver.clone(), fast());
        r.start();
        assert_eq!(
            r.record_span(span("example.com", "before the pause", 1)),
            SpanOutcome::Entered
        );

        *driver.paused.lock().unwrap() = Some(PauseReason::SecureInput);
        assert!(eventually(|| {
            r.snapshot(window())
                .issues
                .iter()
                .any(|issue| issue.message.contains("paused"))
        }));
        *driver.paused.lock().unwrap() = None;
        // Recording resumes when the loop sees the unpause; a body read during the pause arrives
        // with an earlier time and is refused even though the ring is listening again.
        assert!(eventually(|| r.record_span(span(
            "example.com",
            "after the pause",
            2
        )) == SpanOutcome::Entered));
        assert_eq!(
            r.record_span(span_at(
                "example.com",
                "read during the pause",
                3,
                SystemTime::now() - Duration::from_secs(30)
            )),
            SpanOutcome::Refused
        );
        let texts: Vec<_> = r
            .recording
            .spans(10)
            .iter()
            .map(|span| span.text.clone())
            .collect();
        assert_eq!(texts, ["after the pause"]);
        r.stop();
    }

    #[test]
    fn the_ring_off_records_no_body() {
        let driver = Arc::new(FakeDriver::default());
        let r = Recorder::with_config(
            driver.clone(),
            RecorderConfig {
                text_ring: false,
                ..fast()
            },
        );
        r.start();
        assert_eq!(
            r.record_span(span("example.com", "first", 1)),
            SpanOutcome::Refused
        );
        assert!(r.recording.spans(10).is_empty());
        r.stop();
    }
}
