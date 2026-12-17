//! Samples still pages into the Recorder's text-span ring (spec §2.2, §5.1, #384).
//!
//! The ring has always had a writer API but no producer: `AttentionClip.spans` stayed empty, so
//! a "what did that page say?" question had only events and frames. This module is the producer.
//! It waits for the foreground window and the event ring to be quiet for `text-span-settle-secs`,
//! reads the page once through the same reader seam a capture uses, and hands the body to
//! [`SpanSink::record_span`].
//!
//! The Recorder is L2 and cannot depend on `protocols`, so the reading side lives here in the
//! Probe. Two hosts start it: the UI process over its own Recorder (local mode) and the Probe
//! daemon over the daemon's Recorder (daemon mode).
//!
//! Cost is per stillness, not per tick. A read happens only after a focus/click/scroll event has
//! been followed by the settle quiet period, and the same stillness is never read twice. The
//! loop wakes once a second to apply a settle or settings change; once a stillness is due it also
//! checks the pause state and the OS idle clock. Those are local reads, never a page read.

use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

use common::Cancel;
use contracts::{Budget, PrivacyPolicy, ReaderPart, TargetKey, TextBudget, TextSpan};
use driver::{FocusEvents, OsDriver};
use protocols::api::{ReaderRegistry, read_reader_context};
use recorder::api::{Recorder, SpanOutcome};

/// How often the loop wakes without a focus change. It only re-checks local switches, the pause
/// state and the settle clock; it never reads a page. A focus change wakes it sooner.
pub const SAMPLE_TICK: Duration = Duration::from_secs(1);

/// The time one context read and its readers may spend. A sample is not a user-facing capture:
/// it must finish quickly or yield to the next stillness rather than delay the Recorder.
const READ_BUDGET: Duration = Duration::from_secs(3);

/// What the sampler needs from the Recorder. Kept narrow so a test can drive the state machine
/// without starting the recording loop.
pub trait SpanSink: Send + Sync {
    fn is_recording(&self) -> bool;
    /// `remember_text`: off means no page may be read.
    fn text_ring_enabled(&self) -> bool;
    fn text_span_tokens(&self) -> TextBudget;
    fn text_span_settle_secs(&self) -> u64;
    /// The newest focus, click or scroll. A time newer than the last read means a new stillness.
    fn last_activity_at(&self) -> Option<SystemTime>;
    /// How many times the ring was emptied without new attention. A change means the page still
    /// in front was forgotten and has to be read again, even though no event arrived.
    fn text_ring_clears(&self) -> u64;
    /// What the ring did with the body. The ring deduplicates target and hash, so `Duplicate` is
    /// a handled stillness too; `Refused` means the ring was not accepting at that moment and the
    /// body was dropped, so the read has to be attempted again.
    fn record_span(&self, span: TextSpan) -> SpanOutcome;
    /// The running session's focus source, or `None` while recording is off.
    fn focus_events(&self) -> Option<FocusEvents>;
}

impl SpanSink for Recorder {
    fn is_recording(&self) -> bool {
        Recorder::is_recording(self)
    }

    fn text_ring_enabled(&self) -> bool {
        Recorder::text_ring_enabled(self)
    }

    fn text_span_tokens(&self) -> TextBudget {
        Recorder::text_span_tokens(self)
    }

    fn text_span_settle_secs(&self) -> u64 {
        Recorder::text_span_settle_secs(self)
    }

    fn last_activity_at(&self) -> Option<SystemTime> {
        Recorder::last_activity_at(self)
    }

    fn text_ring_clears(&self) -> u64 {
        Recorder::text_ring_clears(self)
    }

    fn record_span(&self, span: TextSpan) -> SpanOutcome {
        Recorder::record_span(self, span)
    }

    fn focus_events(&self) -> Option<FocusEvents> {
        Recorder::focus_events(self)
    }
}

/// What one check decided. `Recorded` and `Suppressed` both mean the read happened; the ring
/// refused the second because the same target and hash were already there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sampled {
    /// A body entered the ring.
    Recorded,
    /// The body was read, but the ring already held this target and hash.
    Suppressed,
    /// The body was read, but the Recorder refused it at that moment (a pause it saw first, a
    /// clear or a resume at or after the read). Nothing was stored; the stillness is not
    /// consumed, so the page is read again on the next tick.
    Refused,
    /// No new focus/click/scroll since the last read (or the last handled stillness).
    Duplicate,
    /// The foreground window and event ring have not been quiet long enough yet.
    Settling,
    /// The OS idle clock is younger than the settle interval (input arrived off the ring).
    Idle,
    /// Nothing has happened since recording started.
    NoActivity,
    /// Recording is off.
    NotRecording,
    /// `remember_text` is off.
    Disabled,
    /// A password field or the lock screen is active; the read fails closed.
    Paused,
    /// The frontmost app is excluded or could not be identified.
    Denied,
    /// Tweakie's own window is frontmost.
    OwnApp,
    /// The readers produced no body.
    NoBody,
    /// The capture policy changed while the page was being read; the body is dropped.
    PolicyChanged,
}

/// What the sampler has already handled. `handled` names the newest event whose stillness has
/// been read or refused, so the same stillness is not read again and a quiet page is not polled.
/// `ring_clears` is the recorder's clear counter at that time: a clear forgets the page without
/// adding an event, so it also forgets the gate.
#[derive(Debug, Default)]
pub struct SampleGate {
    handled: Option<SystemTime>,
    ring_clears: u64,
}

/// Reads still pages and feeds them to a [`SpanSink`].
pub struct TextSampler {
    driver: Arc<dyn OsDriver>,
    readers: Arc<ReaderRegistry>,
    sink: Arc<dyn SpanSink>,
    policy: PrivacyPolicy,
}

impl TextSampler {
    /// The policy is the default-deny one a capture uses: the driver's allowlist and its own
    /// exclusion checks stay authoritative, and a pause is always honoured.
    pub fn new(
        driver: Arc<dyn OsDriver>,
        readers: Arc<ReaderRegistry>,
        sink: Arc<dyn SpanSink>,
    ) -> Self {
        Self {
            driver,
            readers,
            sink,
            policy: PrivacyPolicy::default(),
        }
    }

    /// Run until `cancel` fires or the Recorder stops. The returned handle detaches on drop;
    /// call [`TextSamplerHandle::stop`] when the host wants the thread joined.
    pub fn spawn(self, cancel: Cancel) -> TextSamplerHandle {
        let stop = cancel.clone();
        let thread = thread::Builder::new()
            .name("text-sampler".into())
            .spawn(move || self.run(cancel))
            .expect("a sampler thread");
        TextSamplerHandle {
            cancel: stop,
            thread: Some(thread),
        }
    }

    fn run(self, cancel: Cancel) {
        let mut gate = SampleGate::default();
        loop {
            if cancel.is_cancelled() {
                return;
            }
            let Some(events) = self.sink.focus_events() else {
                // Recording is off. Nothing may be read; wait for it to start.
                gate = SampleGate::default();
                thread::sleep(SAMPLE_TICK);
                continue;
            };
            let mut seen = events.generation();
            while !cancel.is_cancelled() && !events.is_closed() {
                self.sample_once(&mut gate);
                // A focus change wakes this at once; otherwise the tick re-checks the settle
                // clock and the switches.
                seen = events.wait(seen, SAMPLE_TICK);
            }
            // The session's ring is cleared on stop; a new session starts from no stillness.
            gate = SampleGate::default();
        }
    }

    /// One check, at the current time.
    pub fn sample_once(&self, gate: &mut SampleGate) -> Sampled {
        self.sample_at(gate, SystemTime::now())
    }

    /// One check at `now`. Public so a test can place the clock without sleeping.
    pub fn sample_at(&self, gate: &mut SampleGate, now: SystemTime) -> Sampled {
        if !self.sink.is_recording() {
            return Sampled::NotRecording;
        }
        if !self.sink.text_ring_enabled() {
            return Sampled::Disabled;
        }
        // A cleared ring no longer holds what the gate believed was read (conversation switch,
        // `remember_text` off and on): the page in front has to be read again.
        let clears = self.sink.text_ring_clears();
        if clears != gate.ring_clears {
            gate.ring_clears = clears;
            gate.handled = None;
        }
        let Some(last_event) = self.sink.last_activity_at() else {
            return Sampled::NoActivity;
        };
        // The same stillness was already read or refused. Do not read the page again just
        // because time passed: only new attention makes a new sample.
        if gate.handled.is_some_and(|handled| last_event <= handled) {
            return Sampled::Duplicate;
        }
        let settle = Duration::from_secs(self.sink.text_span_settle_secs().max(1));
        let quiet = now.duration_since(last_event).unwrap_or_default();
        if quiet < settle {
            return Sampled::Settling;
        }
        // The OS idle clock catches input that never reached the event ring (a platform whose
        // watch missed it). An unavailable clock is not a reason to read forever: the event
        // ring's silence still has to hold.
        if let Ok(Some(idle)) = self.driver.idle_time()
            && idle < settle
        {
            return Sampled::Idle;
        }
        match self.driver.capture_pause() {
            Ok(None) => {}
            // An unreadable pause state fails closed, exactly as the reader context read does.
            Ok(Some(_)) | Err(_) => return Sampled::Paused,
        }
        let app = match self.driver.focused_app() {
            Ok(app) => app,
            Err(_) => return Sampled::Denied,
        };
        if app.pid == Some(std::process::id()) {
            // Do not consume this stillness. The Recorder does not record a focus event while
            // Tweakie's own window is in front, so closing the panel and returning to the same
            // page produces no new event; marking it handled would hide that page forever.
            return Sampled::OwnApp;
        }
        if self.driver.is_excluded(&app) {
            gate.handled = Some(last_event);
            return Sampled::Denied;
        }
        let revision = self.driver.capture_policy_revision();
        let tokens = self.sink.text_span_tokens().tokens().max(1);

        let budget = Budget {
            time: Some(READ_BUDGET),
            ..Budget::default()
        };
        let cancel = Cancel::default();
        let (context, _issues) = read_reader_context(&*self.driver, &self.policy, budget, &cancel);
        if !context.has_source() {
            gate.handled = Some(last_event);
            return Sampled::Denied;
        }
        let capture = self.readers.capture(
            &context,
            budget,
            &cancel,
            false,
            Some(TextBudget::from_tokens(tokens)),
        );
        // The structured part is the same body the reader sliced for its own budget, cut to the
        // ring's `text-span-tokens` in the anchor's direction (`slice_body` already ran); no
        // second head-first cut is applied here.
        let Some(part) = capture.first_body_part() else {
            gate.handled = Some(last_event);
            return Sampled::NoBody;
        };
        // The policy may have changed while the readers ran (an allowlist edit, a pause). A
        // body read under the old policy must not reach the ring.
        if self.driver.capture_policy_revision() != revision {
            return Sampled::PolicyChanged;
        }
        if !matches!(self.driver.capture_pause(), Ok(None)) {
            return Sampled::Paused;
        }
        if !self.sink.is_recording() || !self.sink.text_ring_enabled() {
            gate.handled = Some(last_event);
            return Sampled::Disabled;
        }

        let text = part.body.clone();
        let app_name = context
            .app
            .as_ref()
            .and_then(|app| app.name.as_deref())
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let span = TextSpan {
            at: now,
            target: target_of(context.app_id(), app_name, part),
            hash: hash_text(&text),
            text,
            total_chars: part.total_chars,
            anchor: part.anchor,
        };
        match self.sink.record_span(span) {
            SpanOutcome::Entered => {
                gate.handled = Some(last_event);
                Sampled::Recorded
            }
            SpanOutcome::Duplicate => {
                gate.handled = Some(last_event);
                Sampled::Suppressed
            }
            // The Recorder was not accepting at that moment and dropped the body. Leaving the
            // stillness unhandled makes the next tick read the page again, instead of losing it
            // until the user does something else.
            SpanOutcome::Refused => Sampled::Refused,
        }
    }
}

/// The app plus a web host or a document path (spec §2.2 `TargetKey`). A URL's host keeps the
/// same site together across pages; a document's path keeps two files apart. The app display
/// name rides along for a model-facing label; `app_id` stays the identity key.
fn target_of(app_id: Option<&str>, app_name: Option<&str>, part: &ReaderPart) -> TargetKey {
    let (kind, value) = &part.locator;
    let (host, document) = match kind.as_str() {
        // A URL without a host (`file:`, `about:`, a malformed string) is not a web site: leave
        // both labels empty rather than putting the whole locator, query and all, into one.
        "url" if !value.is_empty() => (common::url_host(value).map(str::to_owned), None),
        "file" | "unsaved" if !value.is_empty() => (None, Some(value.clone())),
        _ => (None, None),
    };
    TargetKey {
        app_id: app_id.map(str::to_owned),
        app_name: app_name.map(str::to_owned),
        host,
        document,
    }
}

/// FNV-1a over the stored text, then the length, so a truncation cannot alias a shorter body.
/// The recorder only needs an in-memory identity for dedupe; this is not a security boundary.
fn hash_text(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^= text.len() as u64;
    hash.wrapping_mul(0x0000_0100_0000_01b3)
}

/// A running sampler. Dropping it cancels the loop; `stop` also waits for it to leave the read.
pub struct TextSamplerHandle {
    cancel: Cancel,
    thread: Option<JoinHandle<()>>,
}

impl TextSamplerHandle {
    /// Cancel and wait for the thread. A read in flight finishes within [`READ_BUDGET`].
    pub fn stop(mut self) {
        self.cancel.cancel();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for TextSamplerHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    use contracts::{SideEffect, Tier, ToolManifest};
    use driver::{
        CursorPosition, DisplayId, DriverError, FocusCallback, FocusedApp, GeometryCallback,
        HotKey, HotKeyCallback, HotKeyId, InputAction, InputEventCallback, MotionCallback,
        PauseReason, Permission, PermissionStatus, Platform, Screenshot, ScreenshotRequest, UiNode,
        UiTreeRequest, WatchId,
    };
    use protocols::api::{
        Reader, ReaderContext, ReaderFailure, ReaderKind, ReaderLocator, ReaderReport,
    };

    use super::*;

    const APP_ID: &str = "chrome.exe";

    /// A sink that behaves like the ring: it keeps the spans and refuses a target+hash it
    /// already holds, so the sampler's dedupe contract can be observed end to end.
    #[derive(Default)]
    struct FakeSink {
        recording: AtomicBool,
        enabled: AtomicBool,
        chars: AtomicUsize,
        settle: AtomicU64,
        clears: AtomicU64,
        /// Model the Recorder not accepting just then (a pause it saw first, a clear or a
        /// resume at the same moment): the body is dropped and may be read again.
        refuse: AtomicBool,
        last_event: Mutex<Option<SystemTime>>,
        spans: Mutex<Vec<TextSpan>>,
    }

    impl FakeSink {
        fn new() -> Self {
            Self {
                recording: AtomicBool::new(true),
                enabled: AtomicBool::new(true),
                chars: AtomicUsize::new(400),
                settle: AtomicU64::new(5),
                ..Self::default()
            }
        }

        fn spans(&self) -> Vec<TextSpan> {
            self.spans.lock().unwrap().clone()
        }

        fn event(&self, at: SystemTime) {
            *self.last_event.lock().unwrap() = Some(at);
        }

        /// Model `clear_spans` / a `remember_text` switch: the ring is empty but no event came.
        fn cleared(&self) {
            self.spans.lock().unwrap().clear();
            self.clears.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl SpanSink for FakeSink {
        fn is_recording(&self) -> bool {
            self.recording.load(Ordering::Relaxed)
        }
        fn text_ring_enabled(&self) -> bool {
            self.enabled.load(Ordering::Relaxed)
        }
        fn text_span_tokens(&self) -> TextBudget {
            TextBudget::from_tokens(self.chars.load(Ordering::Relaxed))
        }
        fn text_span_settle_secs(&self) -> u64 {
            self.settle.load(Ordering::Relaxed)
        }
        fn last_activity_at(&self) -> Option<SystemTime> {
            *self.last_event.lock().unwrap()
        }
        fn text_ring_clears(&self) -> u64 {
            self.clears.load(Ordering::Relaxed)
        }
        fn record_span(&self, span: TextSpan) -> SpanOutcome {
            if self.refuse.load(Ordering::Relaxed) {
                return SpanOutcome::Refused;
            }
            let mut spans = self.spans.lock().unwrap();
            if spans.iter().any(|kept| {
                kept.target.app_id == span.target.app_id
                    && kept.target.host == span.target.host
                    && kept.target.document == span.target.document
                    && kept.hash == span.hash
            }) {
                return SpanOutcome::Duplicate;
            }
            spans.push(span);
            SpanOutcome::Entered
        }
        fn focus_events(&self) -> Option<FocusEvents> {
            None
        }
    }

    struct FakeDriver {
        app: FocusedApp,
        idle: Duration,
        pause: Option<PauseReason>,
        excluded: bool,
        /// Whether the focused window belongs to this process (Tweakie's own panel).
        own: AtomicBool,
        revision: Arc<AtomicU64>,
    }

    impl Default for FakeDriver {
        fn default() -> Self {
            Self {
                app: FocusedApp {
                    name: Some("Chrome".into()),
                    id: Some(APP_ID.into()),
                    pid: Some(42),
                    window_title: Some("Paper".into()),
                    document_path: None,
                    display: Some(DisplayId(1)),
                    window: None,
                },
                idle: Duration::from_secs(600),
                pause: None,
                excluded: false,
                own: AtomicBool::new(false),
                revision: Arc::new(AtomicU64::new(1)),
            }
        }
    }

    impl OsDriver for FakeDriver {
        fn platform(&self) -> Platform {
            Platform::Windows
        }
        fn permissions(&self) -> Vec<PermissionStatus> {
            Vec::new()
        }
        fn request_permission(&self, _: Permission) -> driver::Result<()> {
            Ok(())
        }
        fn focused_app(&self) -> driver::Result<FocusedApp> {
            let mut app = self.app.clone();
            if self.own.load(Ordering::Relaxed) {
                app.pid = Some(std::process::id());
            }
            Ok(app)
        }
        fn selected_text(&self, _: Option<&FocusedApp>) -> driver::Result<Option<String>> {
            Ok(None)
        }
        fn browser_url(&self, _: &FocusedApp) -> driver::Result<Option<String>> {
            Ok(Some("https://example.test/paper".into()))
        }
        fn cursor(&self) -> driver::Result<CursorPosition> {
            Ok(CursorPosition {
                display: DisplayId(1),
                x: 0.0,
                y: 0.0,
            })
        }
        fn idle_time(&self) -> driver::Result<Option<Duration>> {
            Ok(Some(self.idle))
        }
        fn screenshot(&self, _: &ScreenshotRequest) -> driver::Result<Screenshot> {
            Err(DriverError::unsupported("screenshot", Platform::Windows))
        }
        fn ui_tree(&self, _: &UiTreeRequest) -> driver::Result<UiNode> {
            Err(DriverError::unsupported("ui_tree", Platform::Windows))
        }
        fn perform(&self, _: &InputAction) -> driver::Result<()> {
            Ok(())
        }
        fn register_hotkey(&self, _: HotKey, _: HotKeyCallback) -> driver::Result<HotKeyId> {
            Ok(HotKeyId(1))
        }
        fn unregister_hotkey(&self, _: HotKeyId) -> driver::Result<()> {
            Ok(())
        }
        fn secret_get(&self, _: &str) -> driver::Result<Option<String>> {
            Ok(None)
        }
        fn secret_set(&self, _: &str, _: &str) -> driver::Result<()> {
            Ok(())
        }
        fn secret_delete(&self, _: &str) -> driver::Result<()> {
            Ok(())
        }
        fn watch_focus(&self, _: FocusCallback) -> driver::Result<WatchId> {
            Err(DriverError::unsupported("watch_focus", Platform::Windows))
        }
        fn watch_input(&self, _: InputEventCallback) -> driver::Result<WatchId> {
            Err(DriverError::unsupported("watch_input", Platform::Windows))
        }
        fn watch_motion(&self, _: MotionCallback) -> driver::Result<WatchId> {
            Err(DriverError::unsupported("watch_motion", Platform::Windows))
        }
        fn watch_geometry(&self, _: GeometryCallback) -> driver::Result<WatchId> {
            Err(DriverError::unsupported(
                "watch_geometry",
                Platform::Windows,
            ))
        }
        fn is_excluded(&self, _: &FocusedApp) -> bool {
            self.excluded
        }
        fn capture_policy_revision(&self) -> u64 {
            self.revision.load(Ordering::SeqCst)
        }
        fn capture_pause(&self) -> driver::Result<Option<PauseReason>> {
            Ok(self.pause)
        }
    }

    /// One reader that returns a fixed body, enough for the real registry and `first_body`.
    struct PageReader {
        body: String,
        /// Bumped inside the read, to model an allowlist edit landing between the context read
        /// and the reader's body.
        bump: Option<Arc<AtomicU64>>,
    }

    impl Reader for PageReader {
        fn manifest(&self) -> ToolManifest {
            ToolManifest {
                name: ReaderKind::WebPage.tool().into(),
                description: "a web page".into(),
                input_schema: serde_json::json!({}),
                tier: Tier::Text,
                side_effect: SideEffect::ReadsUserState,
            }
        }
        fn kind(&self) -> ReaderKind {
            ReaderKind::WebPage
        }
        fn read(
            &self,
            _: &ReaderContext,
            _: Budget,
            _: &Cancel,
        ) -> Result<ReaderReport, ReaderFailure> {
            if let Some(revision) = &self.bump {
                revision.fetch_add(1, Ordering::SeqCst);
            }
            Ok(ReaderReport::new(
                ReaderKind::WebPage,
                ReaderLocator::url("https://example.test/paper"),
            )
            .content_window(self.body.as_str(), 4_000))
        }
    }

    fn sampler(
        driver: FakeDriver,
        body: &str,
        sink: Arc<FakeSink>,
    ) -> (TextSampler, Arc<FakeDriver>) {
        let driver = Arc::new(driver);
        let readers = Arc::new(ReaderRegistry::new(vec![Arc::new(PageReader {
            body: body.into(),
            bump: None,
        })]));
        let sampler = TextSampler::new(driver.clone(), readers, sink);
        (sampler, driver)
    }

    fn t(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn a_still_page_is_read_once() {
        let sink = Arc::new(FakeSink::new());
        sink.event(t(10));
        let (sampler, _driver) =
            sampler(FakeDriver::default(), "the paper's abstract", sink.clone());
        let mut gate = SampleGate::default();

        assert_eq!(sampler.sample_at(&mut gate, t(16)), Sampled::Recorded);
        let spans = sink.spans();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].text, "the paper's abstract");
        assert_eq!(spans[0].at, t(16));
        assert_eq!(
            spans[0].target,
            TargetKey {
                app_id: Some(APP_ID.into()),
                app_name: Some("Chrome".into()),
                host: Some("example.test".into()),
                document: None,
            }
        );

        assert_eq!(sampler.sample_at(&mut gate, t(60)), Sampled::Duplicate);
        assert_eq!(sink.spans().len(), 1, "a quiet page is never re-read");
    }

    #[test]
    fn a_page_has_to_be_still_for_the_settle_interval() {
        let sink = Arc::new(FakeSink::new());
        sink.event(t(10));
        let (sampler, _driver) = sampler(FakeDriver::default(), "abstract", sink.clone());
        let mut gate = SampleGate::default();

        assert_eq!(sampler.sample_at(&mut gate, t(13)), Sampled::Settling);
        assert_eq!(sink.spans().len(), 0);
        assert_eq!(sampler.sample_at(&mut gate, t(16)), Sampled::Recorded);

        // The setting is read live: a longer settle holds the next page back. The page text is
        // unchanged, so the read that follows is suppressed by the ring's dedupe.
        sink.settle.store(20, Ordering::Relaxed);
        sink.event(t(20));
        assert_eq!(sampler.sample_at(&mut gate, t(35)), Sampled::Settling);
        assert_eq!(sampler.sample_at(&mut gate, t(41)), Sampled::Suppressed);
    }

    #[test]
    fn the_os_idle_clock_also_has_to_settle() {
        let sink = Arc::new(FakeSink::new());
        sink.event(t(10));
        let driver = FakeDriver {
            idle: Duration::from_secs(1),
            ..FakeDriver::default()
        };
        let (sampler, _driver) = sampler(driver, "abstract", sink.clone());
        let mut gate = SampleGate::default();
        assert_eq!(sampler.sample_at(&mut gate, t(20)), Sampled::Idle);
        assert_eq!(sink.spans().len(), 0);
    }

    #[test]
    fn new_activity_on_the_same_page_does_not_duplicate_the_span() {
        let sink = Arc::new(FakeSink::new());
        sink.event(t(10));
        let (sampler, _driver) = sampler(FakeDriver::default(), "abstract", sink.clone());
        let mut gate = SampleGate::default();
        assert_eq!(sampler.sample_at(&mut gate, t(16)), Sampled::Recorded);

        // A click at 20 starts a new stillness; the page text did not change.
        sink.event(t(20));
        assert_eq!(sampler.sample_at(&mut gate, t(26)), Sampled::Suppressed);
        assert_eq!(sink.spans().len(), 1);
    }

    #[test]
    fn a_changed_body_enters_as_a_new_span() {
        let sink = Arc::new(FakeSink::new());
        sink.event(t(10));
        let (first, _driver) = sampler(FakeDriver::default(), "page one", sink.clone());
        let mut gate = SampleGate::default();
        assert_eq!(first.sample_at(&mut gate, t(16)), Sampled::Recorded);

        // The user scrolls: a new stillness, and the reader now sees different text.
        sink.event(t(20));
        let (second, _driver) = sampler(FakeDriver::default(), "page two", sink.clone());
        assert_eq!(second.sample_at(&mut gate, t(26)), Sampled::Recorded);
        assert_eq!(sink.spans().len(), 2);
    }

    #[test]
    fn a_body_is_cut_to_the_live_token_setting() {
        let sink = Arc::new(FakeSink::new());
        // One estimated token is four Latin characters.
        sink.chars.store(1, Ordering::Relaxed);
        sink.event(t(10));
        let (sampler, _driver) = sampler(FakeDriver::default(), "abcdef", sink.clone());
        let mut gate = SampleGate::default();
        assert_eq!(sampler.sample_at(&mut gate, t(16)), Sampled::Recorded);
        let spans = sink.spans();
        assert_eq!(spans[0].text, "abcd");
        assert_eq!(spans[0].total_chars, 6, "the source length is kept");
    }

    #[test]
    fn a_pause_fails_closed() {
        let sink = Arc::new(FakeSink::new());
        sink.event(t(10));
        let driver = FakeDriver {
            pause: Some(PauseReason::SecureInput),
            ..FakeDriver::default()
        };
        let (sampler, _driver) = sampler(driver, "abstract", sink.clone());
        let mut gate = SampleGate::default();
        assert_eq!(sampler.sample_at(&mut gate, t(20)), Sampled::Paused);
        assert!(sink.spans().is_empty());
    }

    #[test]
    fn a_denied_app_is_not_read() {
        let sink = Arc::new(FakeSink::new());
        sink.event(t(10));
        let driver = FakeDriver {
            excluded: true,
            ..FakeDriver::default()
        };
        let (sampler, _driver) = sampler(driver, "abstract", sink.clone());
        let mut gate = SampleGate::default();
        assert_eq!(sampler.sample_at(&mut gate, t(20)), Sampled::Denied);
        assert!(sink.spans().is_empty());
    }

    #[test]
    fn tweakies_own_window_is_not_read_and_does_not_use_up_the_stillness() {
        let sink = Arc::new(FakeSink::new());
        sink.event(t(10));
        let driver = FakeDriver {
            own: AtomicBool::new(true),
            ..FakeDriver::default()
        };
        let (sampler, driver) = sampler(driver, "abstract", sink.clone());
        let mut gate = SampleGate::default();
        assert_eq!(sampler.sample_at(&mut gate, t(20)), Sampled::OwnApp);
        assert!(sink.spans().is_empty());

        // The panel closes and the same page is in front again without a focus event: the
        // stillness was not consumed, so the page is read now.
        driver.own.store(false, Ordering::Relaxed);
        assert_eq!(sampler.sample_at(&mut gate, t(21)), Sampled::Recorded);
        assert_eq!(sink.spans().len(), 1);
    }

    #[test]
    fn a_refused_record_is_read_again() {
        let sink = Arc::new(FakeSink::new());
        sink.event(t(10));
        let (sampler, _driver) = sampler(FakeDriver::default(), "abstract", sink.clone());
        let mut gate = SampleGate::default();

        // Returning from Tweakie's own panel: the Recorder wakes on the same focus event and is
        // not taking bodies yet (it resumes a moment later than the read). A refusal is not a
        // handled stillness, so the page is read again instead of being lost.
        sink.refuse.store(true, Ordering::Relaxed);
        assert_eq!(sampler.sample_at(&mut gate, t(16)), Sampled::Refused);
        assert!(sink.spans().is_empty());

        sink.refuse.store(false, Ordering::Relaxed);
        assert_eq!(sampler.sample_at(&mut gate, t(17)), Sampled::Recorded);
        assert_eq!(sink.spans().len(), 1);
    }

    #[test]
    fn a_cleared_ring_allows_the_page_in_front_to_be_read_again() {
        let sink = Arc::new(FakeSink::new());
        sink.event(t(10));
        let (sampler, _driver) = sampler(FakeDriver::default(), "abstract", sink.clone());
        let mut gate = SampleGate::default();
        assert_eq!(sampler.sample_at(&mut gate, t(16)), Sampled::Recorded);
        assert_eq!(sampler.sample_at(&mut gate, t(20)), Sampled::Duplicate);

        // A conversation switch empties the ring but leaves the event track: no new attention.
        sink.cleared();
        assert_eq!(sampler.sample_at(&mut gate, t(21)), Sampled::Recorded);
    }

    #[test]
    fn a_url_without_a_host_has_no_target_label() {
        let part = ReaderPart {
            tool: "web_page_reader".into(),
            locator: ("url".into(), "file:///Users/me/notes.html".into()),
            position: Vec::new(),
            attention: Vec::new(),
            freshness: contracts::Freshness::Saved,
            body: "text".into(),
            total_chars: 4,
            truncated: false,
            anchor: contracts::BodyAnchor::Head,
        };
        assert_eq!(
            target_of(Some(APP_ID), None, &part),
            TargetKey {
                app_id: Some(APP_ID.into()),
                app_name: None,
                host: None,
                document: None,
            }
        );
    }

    #[test]
    fn a_policy_change_during_the_read_drops_the_span() {
        let sink = Arc::new(FakeSink::new());
        sink.event(t(10));
        let driver = FakeDriver::default();
        let revision = driver.revision.clone();
        let driver = Arc::new(driver);
        let readers = Arc::new(ReaderRegistry::new(vec![Arc::new(PageReader {
            body: "abstract".into(),
            bump: Some(revision),
        })]));
        let sampler = TextSampler::new(driver, readers, sink.clone());
        let mut gate = SampleGate::default();
        assert_eq!(sampler.sample_at(&mut gate, t(20)), Sampled::PolicyChanged);
        assert!(sink.spans().is_empty());
    }

    #[test]
    fn remember_text_off_never_reads() {
        let sink = Arc::new(FakeSink::new());
        sink.enabled.store(false, Ordering::Relaxed);
        sink.event(t(10));
        let (sampler, _driver) = sampler(FakeDriver::default(), "abstract", sink.clone());
        let mut gate = SampleGate::default();
        assert_eq!(sampler.sample_at(&mut gate, t(20)), Sampled::Disabled);
        assert!(sink.spans().is_empty());
    }

    #[test]
    fn no_body_is_a_handled_stillness() {
        let sink = Arc::new(FakeSink::new());
        sink.event(t(10));
        let (sampler, _driver) = sampler(FakeDriver::default(), "   ", sink.clone());
        let mut gate = SampleGate::default();
        assert_eq!(sampler.sample_at(&mut gate, t(20)), Sampled::NoBody);
        assert_eq!(sampler.sample_at(&mut gate, t(30)), Sampled::Duplicate);
        assert!(sink.spans().is_empty());
    }

    #[test]
    fn a_file_target_keeps_its_path() {
        let part = ReaderPart {
            tool: "document_reader".into(),
            locator: ("file".into(), "C:\\docs\\paper.pdf".into()),
            position: Vec::new(),
            attention: Vec::new(),
            freshness: contracts::Freshness::Saved,
            body: "text".into(),
            total_chars: 4,
            truncated: false,
            anchor: contracts::BodyAnchor::Head,
        };
        assert_eq!(
            target_of(Some(APP_ID), None, &part),
            TargetKey {
                app_id: Some(APP_ID.into()),
                app_name: None,
                host: None,
                document: Some("C:\\docs\\paper.pdf".into()),
            }
        );
    }

    #[test]
    fn an_app_name_is_recorded_beside_the_id_when_the_driver_gives_one() {
        let part = ReaderPart {
            tool: "webpage_reader".into(),
            locator: ("url".into(), "https://example.test/paper".into()),
            position: Vec::new(),
            attention: Vec::new(),
            freshness: contracts::Freshness::Live,
            body: "text".into(),
            total_chars: 4,
            truncated: false,
            anchor: contracts::BodyAnchor::Head,
        };
        assert_eq!(
            target_of(Some(APP_ID), Some("Chrome"), &part),
            TargetKey {
                app_id: Some(APP_ID.into()),
                app_name: Some("Chrome".into()),
                host: Some("example.test".into()),
                document: None,
            }
        );
    }

    /// A screen-text reader whose window came from the end of the document.
    struct TailReader {
        body: String,
    }

    impl Reader for TailReader {
        fn manifest(&self) -> ToolManifest {
            ToolManifest {
                name: ReaderKind::ScreenText.tool().into(),
                description: "live screen text".into(),
                input_schema: serde_json::json!({}),
                tier: Tier::Text,
                side_effect: SideEffect::ReadsUserState,
            }
        }
        fn kind(&self) -> ReaderKind {
            ReaderKind::ScreenText
        }
        fn read(
            &self,
            _: &ReaderContext,
            _: Budget,
            _: &Cancel,
        ) -> Result<ReaderReport, ReaderFailure> {
            Ok(
                ReaderReport::new(ReaderKind::ScreenText, ReaderLocator::none())
                    .content_window(self.body.as_str(), 4_000)
                    .content_from_end(true),
            )
        }
    }

    #[test]
    fn a_tail_body_is_cut_from_the_end_not_restarted_at_the_head() {
        let sink = Arc::new(FakeSink::new());
        // One estimated token is four Latin characters.
        sink.chars.store(1, Ordering::Relaxed);
        sink.event(t(10));
        let driver = Arc::new(FakeDriver::default());
        let readers = Arc::new(ReaderRegistry::new(vec![Arc::new(TailReader {
            body: "abcdef".into(),
        })]));
        let sampler = TextSampler::new(driver, readers, sink.clone());
        let mut gate = SampleGate::default();
        assert_eq!(sampler.sample_at(&mut gate, t(16)), Sampled::Recorded);
        let spans = sink.spans();
        assert_eq!(spans[0].anchor, contracts::BodyAnchor::Tail);
        assert_eq!(spans[0].text, "cdef", "the newest text, not the page head");
        assert_eq!(spans[0].total_chars, 6, "the source length is kept");
    }
}
