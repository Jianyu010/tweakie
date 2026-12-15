//! The recording loop: one background thread that polls the driver for frames, focus and the
//! pause state, plus the driver's input watch for clicks and scrolls. Everything lands in one
//! in-memory buffer; nothing is written anywhere.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use common::Cancel;
use contracts::{
    AttentionClip, AttentionEvent, AttentionEventKind, AttentionTail, CursorCrop, FocusTarget,
    Frame, FrameTier, Issue, IssueKind, TailKind, TextBudget, TextSpan,
};
use driver::{
    CapturePolicy, CursorCropRequest, DisplayId, DriverError, FocusEvents, FocusedApp, InputEvent,
    OsDriver, PauseReason, ScreenshotRequest, WatchId,
};

use crate::events::EventTrack;
use crate::frames::{FramePolicy, Frames, screen_grid};
use crate::pause;
use crate::text_ring::{self, TextRing};

/// How often a tail checks whether focus came back to Tweakie or the caller cancelled.
const TAIL_POLL: Duration = Duration::from_millis(25);

/// How often the list of displays is re-read, so a monitor plugged in is picked up.
const DISPLAYS_REFRESH: Duration = Duration::from_secs(5);

/// The longest the loop goes without reading focus when the OS watch has said nothing: a missed
/// event, a platform without a watch, or an in-app window switch the activation watch does not
/// report. At rest this is the loop's only focus query.
const FOCUS_FALLBACK: Duration = Duration::from_secs(2);

/// How the Recorder samples. The defaults are ADR-0003's dense tier and event track.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RecorderConfig {
    /// How often focus and the pause state are polled.
    pub tick: Duration,
    /// The least time between two frames (2 fps).
    pub frame_interval: Duration,
    /// How long changed frames are kept.
    pub dense: Duration,
    /// How long frames tied to an event are kept once they leave the dense tier.
    pub sparse: Duration,
    /// How long events are kept.
    pub events: Duration,
    /// Long edge of a frame in pixels.
    pub max_dimension: u32,
    /// Least time between two frames of a display not under the cursor (ADR-0003: 2 s).
    pub other_frame_interval: Duration,
    /// Size in physical pixels of the full-resolution crop around the cursor on the display
    /// under it (ADR-0003); `None` records no crops.
    pub cursor_crop_size: Option<(u32, u32)>,
    /// Whether the text-span ring records bodies the Probe reads (spec §2.2). Off leaves only
    /// the event ring, so "what did the page before say?" is lost but nothing else changes.
    pub text_ring: bool,
    /// How many of the newest spans a snapshot carries (`text-span-keep`, default 6): enough to
    /// cover the pages read in one judging interval.
    pub text_span_keep: usize,
    /// Per-span body budget (`text-span-tokens`, default 400): what the ring stores of each
    /// read, in estimated tokens.
    pub text_span_tokens: TextBudget,
    /// How long a page must stay still before the Probe reads it (`text-span-settle-secs`,
    /// default 5). The Probe's sampler reads the live value through
    /// [`crate::api::Recorder::text_span_settle_secs`], so a rule save applies without a restart.
    pub text_span_settle_secs: u64,
    /// Which frame track the loop runs (spec §5.1). `NoFrames` (the default since #412) takes no
    /// rolling screenshots; `Keyframes` is opt-in visual memory that keeps only stable keyframes
    /// (spec §9); `Legacy` is ADR-0003's dense/sparse track, kept as the one-line rollback.
    pub frame_policy: FramePolicy,
    /// How often the `Keyframes` policy samples a screen for a stable keyframe (spec §9 keyframe
    /// branch). A sample is kept only when the next one shows the same picture, so a screen is
    /// a keyframe after it has been still for one interval. Unused under `NoFrames`/`Legacy`.
    pub keyframe_interval: Duration,
}

impl Default for RecorderConfig {
    fn default() -> Self {
        // The text-ring numbers and the event window belong to the `[proactive]` table (§2.6);
        // the app overrides them from the loaded `rules.toml` at startup. Taking the defaults
        // from the same table keeps one source instead of two copies that can drift.
        let proactive = rules::ProactiveRules::default();
        Self {
            tick: Duration::from_millis(250),
            frame_interval: Duration::from_millis(500),
            dense: Duration::from_secs(10),
            sparse: Duration::from_secs(180),
            // Events outlive a judging interval with room to spare (spec §5.1).
            events: Duration::from_secs(proactive.event_window_secs()),
            max_dimension: 1280,
            other_frame_interval: Duration::from_secs(2),
            cursor_crop_size: Some((800, 600)),
            text_ring: true,
            text_span_keep: proactive.text_span_keep,
            text_span_tokens: proactive.text_span_tokens,
            text_span_settle_secs: proactive.text_span_settle_secs,
            frame_policy: FramePolicy::default(),
            // One second is the scroll-settle window (frames.rs ties a run of scrolls 1 s after
            // its last event): a screen that stops changing becomes a keyframe right after.
            keyframe_interval: Duration::from_secs(1),
        }
    }
}

struct Buffer {
    frames: Frames,
    events: EventTrack,
    /// Bodies the Probe read while the page stayed still (spec §2.2). The Probe fills it; the
    /// recorder only stores and clears.
    spans: TextRing,
    /// The driver's capture-policy revision this buffer's contents belong to. A revision this
    /// Recorder did not publish itself (another in-process writer) clears the ring on the next
    /// read, so text from an app that is no longer allowed cannot be handed back.
    policy_revision: u64,
    paused: Option<PauseReason>,
    /// The driver cannot say when to pause: recording holds off, since it cannot keep the promise
    /// to stop for password fields and the lock screen.
    blind: bool,
    /// Tweakie itself is frontmost: input then is the user working in Tweakie, not elsewhere.
    own_front: bool,
    /// The driver could not name the frontmost app, so it cannot be checked against the deny
    /// list: recording holds off rather than capturing an app it cannot rule out.
    focus_unknown: bool,
    /// Shared with the driver: only these stable app ids may be captured.
    policy: CapturePolicy,
    /// Displays the driver listed at the last refresh; empty when it cannot list them.
    attached: Vec<u64>,
    /// While a tail runs, the returned window's display is captured at the main rate even when
    /// the cursor is on another display: the tail is shorter than the other-display cadence.
    /// Each entry is `(tail token, display, saw unchanged screen)`, so overlapping tails clear
    /// only their own, and a tail uses a pre-`left_at` frame only when its own capture confirmed
    /// the screen did not change.
    tail_displays: Vec<(u64, u64, bool)>,
    /// Input from before this moment is dropped: it is when recording started or last came back
    /// from a pause, from not knowing, or from Tweakie being in front. A click the driver reports
    /// late can then never land in a stretch that was not being recorded. Leaving an excluded app
    /// does not move it: an event names the app it belonged to (#164).
    active_since: SystemTime,
    /// When the buffer was last cleared. Frames and events stamped before it never leave the
    /// buffer even when the loop pushed them after the clear, since a focus read that began
    /// earlier may name an app that is now excluded. Unlike `active_since`, leaving an excluded
    /// app does not move it: the safe stretch from before the visit stays in the clip (#164).
    cleared_at: SystemTime,
    /// When the text ring was last cleared, whatever cleared it (pause, allowlist, revision,
    /// conversation switch, a new session). A body carries the time it was read, so a read that
    /// began before this moment never enters it: the Probe may deliver a span after the clear,
    /// and a body read in the old conversation or behind a password field must not come back.
    spans_cleared_at: SystemTime,
    /// Between `start` and `stop`. A callback the driver was already running when recording
    /// stopped checks it, so it cannot refill the buffer `stop` just cleared.
    recording: bool,
    /// The live frame policy (spec §5.1). The loop reads it each tick; any switch empties the
    /// frame track, so the next clip carries no earlier screens.
    frame_policy: FramePolicy,
    /// When the frame policy last changed: a capture that began earlier is not buffered under
    /// the new policy, whichever way the switch went.
    frame_policy_set_at: SystemTime,
    /// The latest note per kind of failure (frames, focus, input), replaced as it changes.
    notes: Vec<(&'static str, Issue)>,
}

impl Buffer {
    fn new(config: &RecorderConfig, policy: CapturePolicy, policy_revision: u64) -> Self {
        Self {
            frames: Frames::new(config.dense, config.sparse),
            events: EventTrack::new(config.events),
            spans: TextRing::new(config.text_span_tokens),
            policy_revision,
            paused: None,
            blind: false,
            own_front: false,
            focus_unknown: false,
            policy,
            attached: Vec::new(),
            tail_displays: Vec::new(),
            active_since: SystemTime::UNIX_EPOCH,
            cleared_at: SystemTime::UNIX_EPOCH,
            spans_cleared_at: SystemTime::UNIX_EPOCH,
            recording: false,
            frame_policy: config.frame_policy,
            frame_policy_set_at: SystemTime::UNIX_EPOCH,
            notes: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.frames.clear();
        self.events.clear();
        // The bodies are the most sensitive thing here: they go with the same events (pause,
        // allowlist, policy revision, a new recording session), never linger to be read later.
        self.spans.clear();
        self.cleared_at = SystemTime::now();
        self.spans_cleared_at = self.cleared_at;
    }

    /// Whether input may be recorded right now. An excluded app in front does not stop it: the
    /// callback checks the app each event carries and drops that app's own clicks and scrolls.
    fn listening(&self) -> bool {
        self.recording
            && self.paused.is_none()
            && !self.blind
            && !self.own_front
            && !self.focus_unknown
    }

    fn note(&mut self, key: &'static str, issue: Option<Issue>) {
        self.notes.retain(|(k, _)| *k != key);
        if let Some(issue) = issue {
            self.notes.push((key, issue));
        }
    }
}

pub(crate) struct Recording {
    driver: Arc<dyn OsDriver>,
    config: RecorderConfig,
    buffer: Arc<Mutex<Buffer>>,
    /// `text-span-keep` as Settings has it now; the constructor's copy can be stale once the
    /// loaded `rules.toml` differs from the built-in defaults.
    text_span_keep: AtomicUsize,
    /// `text-span-tokens` as Settings has it now, in estimated tokens. The ring itself is
    /// re-capped under the buffer lock; this copy lets the Probe slice its next read without
    /// taking that lock.
    text_span_tokens: AtomicUsize,
    /// `text-span-settle-secs` as Settings has it now. The constructor's copy can be stale once
    /// the loaded `rules.toml` differs from the built-in defaults.
    text_span_settle_secs: AtomicU64,
    /// Whether page text is remembered at all (`remember_text` in `settings.json`, default on).
    /// The Activity page flips this without a restart; off clears the ring at once.
    text_ring: AtomicBool,
    /// How many times the ring was emptied without clearing the event track (a conversation
    /// switch, `remember_text` off). The Probe's sampler compares it with its own copy: a read
    /// that happened before the clear must not count as handled for the page still in front.
    text_ring_clears: AtomicU64,
    state: Mutex<Option<Running>>,
    /// Hands each tail a token, so overlapping tails clear only their own capture entry.
    next_tail: AtomicU64,
}

struct Running {
    stop: Arc<Stop>,
    thread: JoinHandle<()>,
    watch: Option<WatchId>,
    /// The session's focus source, shared with the tails so both read one OS watch.
    focus: FocusEvents,
}

/// The recorder thread's stop signal: a flag the loop checks and a condvar that wakes the
/// loop out of its tick sleep instead of letting it step every 20 ms. Anything else the loop
/// waits for (a focus change) wakes it the same way.
struct Stop {
    stopped: AtomicBool,
    /// Bumped by [`Stop::wake`]; a waiter that sees it change returns before its deadline.
    wakes: AtomicU64,
    /// Guards the moment a wait starts against the moment `stop` sets the flag, so a stop is
    /// never lost between the flag check and the wait.
    signal: Mutex<()>,
    cv: Condvar,
    /// How many waiters are inside `wait_timeout` right now. Only a test reads it, so it can wait
    /// until the waiter has actually parked instead of sleeping a guessed interval and letting a
    /// stop that arrives early pass through the flag check instead of the notification.
    #[cfg(test)]
    parked: AtomicUsize,
}

impl Stop {
    fn new() -> Self {
        Self {
            stopped: AtomicBool::new(false),
            wakes: AtomicU64::new(0),
            signal: Mutex::new(()),
            cv: Condvar::new(),
            #[cfg(test)]
            parked: AtomicUsize::new(0),
        }
    }

    fn stop(&self) {
        // Take the lock so a waiter that just checked the flag cannot slip into a wait after
        // the notification (it holds the same lock until `wait_timeout` releases it).
        let _guard = self.signal.lock().unwrap_or_else(|e| e.into_inner());
        self.stopped.store(true, Ordering::Relaxed);
        self.cv.notify_all();
    }

    /// Ends the current tick sleep early, for work that arrived from an OS event. The loop
    /// returns to its top and handles it; the tick's deadline is not extended.
    fn wake(&self) {
        let _guard = self.signal.lock().unwrap_or_else(|e| e.into_inner());
        self.wakes.fetch_add(1, Ordering::Relaxed);
        self.cv.notify_all();
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    /// Blocks until `deadline`, a stop, or a wake, whichever comes first.
    fn wait_until(&self, deadline: Instant) {
        let mut guard = self.signal.lock().unwrap_or_else(|e| e.into_inner());
        let seen = self.wakes.load(Ordering::Relaxed);
        while !self.is_stopped() && self.wakes.load(Ordering::Relaxed) == seen {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            #[cfg(test)]
            self.parked.fetch_add(1, Ordering::SeqCst);
            let (next, _timeout) = self
                .cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner());
            #[cfg(test)]
            self.parked.fetch_sub(1, Ordering::SeqCst);
            guard = next;
        }
    }
}

fn lock(m: &Mutex<Buffer>) -> MutexGuard<'_, Buffer> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Removes this tail's capture entry from the buffer when the tail ends, by any path (a normal
/// return, an early one, or a panic).
struct TailCapture {
    buffer: Arc<Mutex<Buffer>>,
    token: u64,
}

impl Drop for TailCapture {
    fn drop(&mut self) {
        lock(&self.buffer)
            .tail_displays
            .retain(|(token, _, _)| *token != self.token);
    }
}

/// Whether a frame captured at `capture_started` may enter the buffer: Tweakie is not in front,
/// focus is known, and no pause is in effect right now. The pause is checked again here, not only
/// in the loop: a snapshot or tail on another thread can find a pause that began during the
/// capture, clear the buffer and set `paused`, and this frame must not refill it. An excluded
/// app does not hold a frame back: the driver already left its pixels out.
fn may_buffer(b: &Buffer, capture_started: SystemTime, policy_revision: u64) -> bool {
    !b.own_front
        && !b.focus_unknown
        && b.paused.is_none()
        && !b.blind
        && capture_started >= b.active_since
        // A capture that began before the frame policy last changed must not refill the track
        // the switch just emptied, under either policy.
        && capture_started >= b.frame_policy_set_at
        && policy_revision == b.policy.revision()
}

/// Stores a captured frame under the live policy: the dense track for `Legacy`, the stable
/// keyframe ring for `Keyframes`, nothing for `NoFrames`. `policy` is the one the frame was
/// shaped by (`tier`, and whether a cursor crop was requested); a switch since then makes it the
/// wrong kind for the live track, so it is dropped rather than mixed in. `grid` is the frame's
/// coarse luma grid when the caller already decoded it (off the buffer lock). The caller has
/// already checked [`may_buffer`].
fn buffer_frame(
    b: &mut Buffer,
    frame: Frame,
    display: u64,
    policy: FramePolicy,
    grid: Option<Vec<u8>>,
) {
    if b.frame_policy != policy {
        return;
    }
    match b.frame_policy {
        FramePolicy::Legacy => {
            if !b.frames.push(frame) {
                // The display's screen did not change: a tail may safely use its newest stored
                // frame.
                note_unchanged_screen(b, display);
            }
        }
        FramePolicy::Keyframes => {
            // A keyframe is compared on the screen alone (spec §9 keyframe branch): no crop, and
            // the tier says which track holds it.
            let frame = Frame {
                tier: FrameTier::Keyframe,
                cursor_crop: None,
                ..frame
            };
            // Only a screen that stayed still since the previous sample is kept.
            b.frames.sample_keyframe(frame, grid);
        }
        // An in-flight capture from before a switch to `NoFrames`: never store it.
        FramePolicy::NoFrames => return,
    }
    b.note("frames", None);
}

/// Clears the buffer when another in-process writer published a capture-policy revision this
/// buffer has not seen: its frames and bodies may belong to an app that is no longer allowed.
/// Call with the buffer lock held, as this Recorder's writers publish under it (the lock order is
/// buffer-then-driver), so the cached revision never moves without the clear. Returns the
/// revision the buffer is now on, so a reader can check it again after copying (#328 F3): a
/// writer outside this Recorder does not take our lock, and a change landing mid-copy must not
/// let the copied frames or bodies escape.
fn sync_policy(b: &mut Buffer, driver: &dyn OsDriver, now: SystemTime) -> u64 {
    let revision = driver.capture_policy_revision();
    if b.policy_revision != revision {
        b.clear();
        b.policy_revision = revision;
        b.active_since = now;
    }
    revision
}

/// Whether this tail captured `display` during the tail and found its screen unchanged.
fn tail_saw_unchanged(b: &Buffer, tail: Option<&TailCapture>, display: u64) -> bool {
    tail.is_some_and(|tail| {
        b.tail_displays
            .iter()
            .any(|(token, id, unchanged)| *token == tail.token && *id == display && *unchanged)
    })
}

/// What [`Recording::record_span`] did with a body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanOutcome {
    /// The body entered the ring.
    Entered,
    /// The ring already held this target and body: the entry was refreshed, not duplicated.
    Duplicate,
    /// The ring was not accepting just then (a pause it saw first, a clear or a resume at or
    /// after the read, or `remember_text` off). Nothing was stored. The caller may read again;
    /// this is how the Probe tells a refused body apart from a handled stillness.
    Refused,
}

/// Notes that this display was captured during a tail and its screen was unchanged, so its
/// newest stored frame is still what is on screen.
fn note_unchanged_screen(b: &mut Buffer, display: u64) {
    for (_, id, unchanged) in &mut b.tail_displays {
        if *id == display {
            *unchanged = true;
        }
    }
}

/// The lightweight ring view a periodic proactive check reads: the interval's events and bodies,
/// the ring's real coverage start, and whether recording is paused. Frames are never copied and
/// the driver is not probed, so a check every few seconds stays cheap.
#[derive(Debug, Clone)]
pub struct LookRing {
    pub events: Vec<AttentionEvent>,
    pub spans: Vec<TextSpan>,
    /// The oldest instant the ring's contents can be trusted for: the retention cutoff, the last
    /// clear, the last resume, or the start of this recording session, whichever is newest.
    pub since: SystemTime,
    /// Paused, locked, blind, frontmost-unknown or Tweakie in front. The recorder loop refreshes
    /// this on its tick; the view is at most one tick behind.
    pub paused: bool,
    /// The capture policy revision the copied contents were valid for. A caller that hands the
    /// view to another thread re-reads the live revision before using it: a revocation landing
    /// after the copy must void the interval, not be sent from it.
    pub policy_revision: u64,
}

impl Recording {
    pub(crate) fn new(driver: Arc<dyn OsDriver>, config: RecorderConfig) -> Self {
        Self {
            buffer: Arc::new(Mutex::new(Buffer::new(
                &config,
                driver.capture_policy(),
                driver.capture_policy_revision(),
            ))),
            driver,
            text_span_keep: AtomicUsize::new(config.text_span_keep),
            text_span_tokens: AtomicUsize::new(config.text_span_tokens.tokens()),
            text_span_settle_secs: AtomicU64::new(config.text_span_settle_secs),
            text_ring: AtomicBool::new(config.text_ring),
            text_ring_clears: AtomicU64::new(0),
            config,
            state: Mutex::new(None),
            next_tail: AtomicU64::new(0),
        }
    }

    pub(crate) fn is_running(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    /// The running session's focus source, so a tail waits on the same OS watch the loop reads.
    /// `None` when recording is off; a source returned just before a stop answers `is_closed`.
    pub(crate) fn focus(&self) -> Option<FocusEvents> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|running| running.focus.clone())
    }

    /// Records one body the Probe read while a page stayed still (spec §2.2). The caller slices
    /// it; the ring caps it as a guard. A pause that began since the loop's last tick, or a
    /// policy revision another writer published, clears the ring before anything is stored.
    /// A span read before the ring was last cleared, or before recording last resumed, is
    /// refused even though it arrives after the clear: the Probe may deliver it late, and a body
    /// from the old conversation or from behind a password field must not come back.
    pub(crate) fn record_span(&self, span: TextSpan) -> SpanOutcome {
        if !self.text_ring.load(Ordering::Relaxed) {
            return SpanOutcome::Refused;
        }
        // The loop may be up to one tick behind a pause (a password field, the lock screen), and
        // a body read just before it must not land in the ring. `check_pause` clears the ring
        // when the pause begins.
        let now = SystemTime::now();
        if check_pause(&*self.driver, &self.buffer, now) {
            return SpanOutcome::Refused;
        }
        let mut b = lock(&self.buffer);
        // Another writer may have changed the allowlist without going through this Recorder: the
        // ring may hold text from an app that is no longer allowed.
        sync_policy(&mut b, &*self.driver, now);
        if !b.listening() {
            return SpanOutcome::Refused;
        }
        // A read stamped exactly at the clear or resume moment is dropped too: on a coarse clock
        // it may be the read the clear was meant to stop. A backward wall-clock step between the
        // read and the clear cannot be told apart by time alone; the clear still empties the ring.
        if span.at <= b.spans_cleared_at || span.at <= b.active_since {
            return SpanOutcome::Refused;
        }
        if b.spans.record(span) {
            SpanOutcome::Entered
        } else {
            SpanOutcome::Duplicate
        }
    }

    /// Applies `text-span-keep` / `text-span-tokens` from the live rule table: a smaller budget
    /// truncates the bodies already held, and the next snapshot carries the new count. The ring
    /// is memory only, so this needs no restart (spec §2.6).
    pub(crate) fn set_text_ring(&self, keep: usize, tokens: TextBudget) {
        self.text_span_keep.store(keep, Ordering::Relaxed);
        self.text_span_tokens
            .store(tokens.tokens(), Ordering::Relaxed);
        let mut b = lock(&self.buffer);
        b.spans.set_max_tokens(tokens);
    }

    /// Applies `text-span-settle-secs` from the live rule table. The Probe's sampler reads it
    /// before every wait; a save therefore changes how long the next page must stay still
    /// without restarting the sampler.
    pub(crate) fn set_text_span_settle(&self, secs: u64) {
        self.text_span_settle_secs.store(secs, Ordering::Relaxed);
    }

    pub(crate) fn text_ring_enabled(&self) -> bool {
        self.text_ring.load(Ordering::Relaxed)
    }

    pub(crate) fn text_span_tokens(&self) -> TextBudget {
        TextBudget::from_tokens(self.text_span_tokens.load(Ordering::Relaxed))
    }

    pub(crate) fn text_span_settle_secs(&self) -> u64 {
        self.text_span_settle_secs.load(Ordering::Relaxed)
    }

    /// The newest event's time, across focus, clicks and scrolls. `None` before the first event
    /// or after a clear. The Probe's sampler treats a time newer than its last read as a new
    /// stillness that has to settle again.
    pub(crate) fn last_activity_at(&self) -> Option<SystemTime> {
        lock(&self.buffer).events.last_at()
    }

    /// Turns page-text memory on or off at once (`remember_text`). Turning it off also empties
    /// the ring: a switch that says no must not hand back what it already holds, even once.
    pub(crate) fn set_text_ring_enabled(&self, enabled: bool) {
        if self.text_ring.swap(enabled, Ordering::Relaxed) == enabled {
            return;
        }
        if !enabled {
            let mut b = lock(&self.buffer);
            b.spans.clear();
            b.spans_cleared_at = SystemTime::now();
        }
        // A switch either way is a new start: the sampler must not treat the page still in
        // front as already read from before it.
        self.text_ring_clears.fetch_add(1, Ordering::Relaxed);
    }

    /// How many times the ring was emptied without a new attention event. A reader compares it
    /// with its own copy; a change means the page it handled before must be read again.
    pub(crate) fn text_ring_clears(&self) -> u64 {
        self.text_ring_clears.load(Ordering::Relaxed)
    }

    /// Applies the frame policy without a restart (spec §5.1, plan S5-3). A switch empties the
    /// frame track in the same step, so the next snapshot carries only what the new policy
    /// captures: `Legacy` starts its dense track from that moment, `Keyframes` starts sampling
    /// stable keyframes, and `NoFrames` takes no rolling screenshots. None of them brings back
    /// what the others dropped.
    pub(crate) fn set_frame_policy(&self, policy: FramePolicy) {
        let mut b = lock(&self.buffer);
        if b.frame_policy == policy {
            return;
        }
        b.frame_policy = policy;
        b.frame_policy_set_at = SystemTime::now();
        // The tracks are not comparable across policies (dense frames versus keyframes), and a
        // switch is the moment the caller asked for the other one: start empty either way.
        b.frames.clear();
        // A `frames` issue describes captures of the old track, and the new policy's own
        // captures may never run (a `frames` note needs a capture to clear it): drop it here,
        // and any failure the new policy hits sets it again.
        b.note("frames", None);
    }

    /// The frame policy in force, for callers that report or test the switch.
    pub(crate) fn frame_policy(&self) -> FramePolicy {
        lock(&self.buffer).frame_policy
    }

    /// Applies the derived event-retention window (`max(30 min, 1.5 × look-every-secs)`): a
    /// longer judging interval must grow the ring, a shorter one must drop what it excludes.
    pub(crate) fn set_event_window(&self, window: Duration) {
        let now = SystemTime::now();
        let mut b = lock(&self.buffer);
        b.events.set_keep(window, now);
    }

    /// Clears the text ring. The app calls this when the conversation switches: the ring answers
    /// "what did the page before say?" within one look, not across sessions (spec §2.2, D6).
    pub(crate) fn clear_spans(&self) {
        let mut b = lock(&self.buffer);
        b.spans.clear();
        b.spans_cleared_at = SystemTime::now();
        self.text_ring_clears.fetch_add(1, Ordering::Relaxed);
    }

    /// The newest `keep` ring entries, oldest first. Tests that care about the ring itself read it
    /// through here; a snapshot carries the same bodies in its clip, under the pause hold.
    #[cfg(test)]
    pub(crate) fn spans(&self, keep: usize) -> Vec<TextSpan> {
        text_ring::recent(lock(&self.buffer).spans.spans(), keep)
    }

    /// The lightweight ring view a periodic proactive check reads: the interval's events and
    /// bodies, the ring's real coverage start, and whether recording is paused. Frames are never
    /// copied and the driver is not probed, so a check every few seconds stays cheap.
    pub(crate) fn look_ring(&self, window: Duration) -> Option<LookRing> {
        if !self.is_running() {
            return None;
        }
        let now = SystemTime::now();
        let cutoff = now.checked_sub(window).unwrap_or(SystemTime::UNIX_EPOCH);
        let mut b = lock(&self.buffer);
        // The loop keeps the pause state current on its tick (at most one tick behind) and has
        // already cleared on any policy it applied. A revision another writer published is still
        // caught here; only events and bodies are copied, so the window is tiny.
        let revision = sync_policy(&mut b, &*self.driver, now);
        let since = cutoff.max(b.cleared_at).max(b.active_since).max(
            now.checked_sub(b.events.keep())
                .unwrap_or(SystemTime::UNIX_EPOCH),
        );
        let events = b.events.since(since);
        let spans = text_ring::recent(b.spans.spans(), self.text_span_keep.load(Ordering::Relaxed));
        if self.driver.capture_policy_revision() != revision {
            sync_policy(&mut b, &*self.driver, now);
            return None;
        }
        Some(LookRing {
            events,
            spans,
            since,
            paused: !b.listening(),
            policy_revision: revision,
        })
    }

    /// The driver's pause probe right now: a locked screen, Secure Input or a failing probe holds
    /// capture. A caller that is about to send a prompt or show a bubble after a delay asks this
    /// again, because the tick's cached `look_ring().paused` can be one tick behind and a pause
    /// landing during a blocking call must not let the look speak. The frontmost app is a
    /// separate question; this is only the pause state. One OS query, counted in `check_pause`.
    pub(crate) fn capture_paused(&self) -> bool {
        // A stopped recorder reads as held: there is no live capture to speak from.
        !self.is_running() || check_pause(&*self.driver, &self.buffer, SystemTime::now())
    }

    pub(crate) fn set_allowed_apps(&self, apps: Vec<String>) {
        common::counters::os_query();
        let front = self.driver.focused_app();
        let now = SystemTime::now();
        let mut b = lock(&self.buffer);
        // Hold the buffer lock across publication and clearing. A snapshot therefore returns
        // either the old buffer before the change or the cleared buffer after it, never a mixture.
        self.driver.set_allowed_apps(apps);
        // Clear whenever the buffer is not on the driver's current revision, whether this save
        // advanced it or a writer outside this Recorder did. The cached revision must never move
        // without a clear: a no-op save after a foreign change would otherwise hide that change
        // and keep bodies read under the old policy.
        sync_policy(&mut b, &*self.driver, now);
        match front {
            Ok(app) => {
                update_access(&mut b, &app, now);
                b.note("focus", None);
            }
            Err(error) => mark_focus_unknown(&mut b, &error),
        }
    }

    /// Starts the loop if it is not running.
    pub(crate) fn start(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.is_some() {
            return;
        }
        let stop = Arc::new(Stop::new());
        // One OS focus watch for the session, shared with the tails. A change also ends the
        // loop's tick sleep, so the read happens right after the switch.
        let focus = FocusEvents::start(
            self.driver.clone(),
            Some(Arc::new({
                let stop = stop.clone();
                move || stop.wake()
            })),
        );
        {
            // Whatever a late callback slipped in since the last stop is not this session's.
            let mut b = lock(&self.buffer);
            let now = SystemTime::now();
            b.clear();
            // A tail from an earlier session may still be waiting; its capture entry is stale.
            b.tail_displays.clear();
            b.recording = true;
            b.active_since = now;
            b.policy_revision = self.driver.capture_policy_revision();
            // An excluded app already in front is known before the first tick. Focus it cannot
            // read holds recording off instead of guessing. The reading is published so a tail
            // armed before the first tick starts from it.
            let read_started = SystemTime::now();
            common::counters::os_query();
            match self.driver.focused_app() {
                Ok(app) => {
                    update_access(&mut b, &app, now);
                    b.note("focus", None);
                    focus.note(app.pid, read_started);
                }
                Err(error) => mark_focus_unknown(&mut b, &error),
            }
        }
        let buffer = self.buffer.clone();
        let own = std::process::id();
        let watch = self.driver.watch_input(Arc::new(move |event| {
            let (at, kind, app) = match event {
                InputEvent::Click {
                    at,
                    display,
                    x,
                    y,
                    element,
                    app,
                } => (
                    at,
                    AttentionEventKind::Click {
                        display: display.0,
                        x,
                        y,
                        element,
                    },
                    app,
                ),
                InputEvent::Scroll { at, display, app } => {
                    (at, AttentionEventKind::Scroll { display: display.0 }, app)
                }
            };
            let mut b = lock(&buffer);
            if !b.listening() || at < b.active_since {
                return;
            }
            // The driver names the app the input belonged to as it happened. Re-reading focus
            // here would be too late: an excluded app visited between two polls, or a click
            // reported after the user switched back, would then be judged by the app they
            // returned to and its element text would land in that stretch (#164).
            match app {
                Some(app) if app.pid == Some(own) => return,
                Some(app) => {
                    if b.policy.is_excluded_ref(&app) {
                        return;
                    }
                }
                // Input without a stable app identity is never allowed.
                None => return,
            }
            b.events.push(at, kind);
        }));
        let watch = match watch {
            Ok(id) => {
                lock(&self.buffer).note("input", None);
                Some(id)
            }
            Err(e) => {
                lock(&self.buffer).note("input", Some(driver_issue("clicks", &e)));
                None
            }
        };
        let thread = {
            let (driver, buffer, stop, focus, config) = (
                self.driver.clone(),
                self.buffer.clone(),
                stop.clone(),
                focus.clone(),
                self.config,
            );
            std::thread::Builder::new()
                .name("recorder".into())
                .spawn(move || run(&*driver, &buffer, &stop, &focus, &config))
                .expect("spawn the recorder thread")
        };
        *state = Some(Running {
            stop,
            thread,
            watch,
            focus,
        });
    }

    /// Stops the loop and forgets everything recorded.
    pub(crate) fn stop(&self) {
        // Held to the end, as `start` holds it, so a start and a stop never interleave.
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // First, so input reported from here on is dropped even before the watch is removed.
        lock(&self.buffer).recording = false;
        if let Some(r) = state.take() {
            r.stop.stop();
            if let Some(id) = r.watch {
                let _ = self.driver.unwatch_input(id);
            }
            let _ = r.thread.join();
            // After the loop is gone, so nothing on this side waits on a source being removed.
            r.focus.close();
        }
        let mut b = lock(&self.buffer);
        b.clear();
        b.tail_displays.clear();
        b.paused = None;
        b.blind = false;
        b.notes.clear();
        drop(b);
        drop(state);
    }

    pub(crate) fn snapshot(&self, window: Duration) -> AttentionClip {
        if !self.is_running() {
            return AttentionClip {
                issues: vec![Issue::new(IssueKind::Unsupported, "recent activity is off")],
                ..Default::default()
            };
        }
        let now = SystemTime::now();
        let cutoff = now.checked_sub(window).unwrap_or(SystemTime::UNIX_EPOCH);
        // Asked again here, not taken from the loop's last tick: a pause that began since then
        // (or while the loop was blocked in a capture) clears the buffer before anything leaves.
        // An excluded app in front does not empty the clip: its pixels are already left out and
        // its name and input never entered the buffer (#164).
        let hold = check_pause(&*self.driver, &self.buffer, now);
        let mut b = lock(&self.buffer);
        // The clip is a read of the ring too: a revision another writer published since the last
        // entry may have revoked the app those bodies came from, so clear before handing any out.
        let revision = sync_policy(&mut b, &*self.driver, now);
        // Nothing stamped before the last clear leaves, even when the loop pushed it after the
        // clear: a focus read that began earlier may name an app that is now excluded.
        let cutoff = cutoff.max(b.cleared_at);
        let mut issues: Vec<Issue> = b.notes.iter().map(|(_, i)| i.clone()).collect();
        if let Some(reason) = b.paused {
            issues.push(pause::issue(reason));
        }
        if hold {
            return AttentionClip {
                hotkey_at: Some(now),
                issues,
                ..Default::default()
            };
        }
        let frames = b.frames.since(cutoff);
        let events = b.events.since(cutoff);
        // The ring is already the last few bodies and is cleared by its own policies, so it
        // needs no cutoff: the newest `text-span-keep` are what the clip carries.
        let spans = text_ring::recent(b.spans.spans(), self.text_span_keep.load(Ordering::Relaxed));
        let displays = b.attached.clone();
        // A writer outside this Recorder can publish a revision between the check above and these
        // copies. The revision only moves forward, so re-reading it after the copies tells whether
        // one landed in the window; such a clip is dropped rather than handed to the model.
        if self.driver.capture_policy_revision() != revision {
            // Move the buffer onto the new revision in the same step. Clearing without updating
            // the cached revision would make the next read clear a second time, discarding frames
            // the loop legitimately captured under the new list in between (F5).
            sync_policy(&mut b, &*self.driver, now);
            return AttentionClip {
                hotkey_at: Some(now),
                issues,
                ..Default::default()
            };
        }
        AttentionClip {
            hotkey_at: Some(now),
            submitted_at: None,
            frames,
            events,
            spans,
            displays,
            tail: None,
            issues,
        }
    }

    /// The `length` after focus left Tweakie at `left_at` (ADR-0003). Blocks for at most
    /// `length`, stops early when focus comes back or `cancel` fires, and returns what was
    /// recorded up to that point. Frames from before `left_at` are never included.
    pub(crate) fn tail(
        &self,
        kind: TailKind,
        left_at: SystemTime,
        length: Duration,
        cancel: Cancel,
    ) -> AttentionTail {
        if !self.is_running() {
            return AttentionTail {
                kind,
                left_at,
                returned_to: None,
                frames: Vec::new(),
                events: Vec::new(),
                issues: vec![Issue::new(IssueKind::Unsupported, "recent activity is off")],
            };
        }

        // A pause active when the tail starts must keep the focused app out too: it may clear
        // before the tail ends, and the window read during the pause must never resurface as
        // `returned_to`.
        let paused_at_start = check_pause(&*self.driver, &self.buffer, SystemTime::now());
        if paused_at_start {
            let b = lock(&self.buffer);
            let mut issues: Vec<Issue> = b.notes.iter().map(|(_, issue)| issue.clone()).collect();
            if let Some(reason) = b.paused {
                issues.push(pause::issue(reason));
            }
            return AttentionTail {
                kind,
                left_at,
                returned_to: None,
                frames: Vec::new(),
                events: Vec::new(),
                issues,
            };
        }

        let own = std::process::id();
        let mut issues = Vec::new();
        common::counters::os_query();
        let returned = match self.driver.focused_app() {
            // Focus did not leave, or came back before the tail started: nothing to keep.
            Ok(app) if app.pid == Some(own) => {
                return AttentionTail {
                    kind,
                    left_at,
                    returned_to: None,
                    frames: Vec::new(),
                    events: Vec::new(),
                    issues: vec![Issue::new(IssueKind::Cancelled, "focus stayed in Tweakie")],
                };
            }
            Ok(app) => Some(app),
            Err(error) => {
                issues.push(driver_issue("focus", &error));
                None
            }
        };
        // An excluded app is never named. Its return is still reported, so the tail counts as
        // useful for the safe frames it carries (#164).
        let policy = lock(&self.buffer).policy.clone();
        let mut returned_to = returned.as_ref().and_then(|app| {
            if policy.is_excluded(app) {
                Some(unnamed_target())
            } else {
                focus_target(app.clone())
            }
        });
        // The loop captures this display at the main rate while the tail runs, even when the
        // pointer stayed on another display: a short tail would otherwise miss its only screen.
        // The guard removes only this tail's entry when it ends, so overlapping tails keep theirs.
        // A `NoFrames`/`Keyframes` tail carries no frames, so no display is held at the main rate
        // for it.
        let tail_capture = if lock(&self.buffer).frame_policy.records_frames() {
            returned
                .as_ref()
                .and_then(|app| app.display)
                .map(|display| display.0)
                .or_else(|| {
                    // The window's display is unknown: with one attached display there is only
                    // one screen it can be, and the tail may still use it if its capture
                    // confirms it.
                    let b = lock(&self.buffer);
                    (b.attached.len() == 1).then(|| b.attached[0])
                })
                .map(|display| {
                    let token = self.next_tail.fetch_add(1, Ordering::Relaxed);
                    lock(&self.buffer)
                        .tail_displays
                        .push((token, display, false));
                    TailCapture {
                        buffer: self.buffer.clone(),
                        token,
                    }
                })
        } else {
            None
        };

        // The Recorder loop keeps capturing; this only waits for the tail to be long enough.
        let started = Instant::now();
        while started.elapsed() < length {
            common::counters::wakeup();
            if cancel.is_cancelled() {
                break;
            }
            {
                // The recorder loop clears the buffer when it notices a pause; stop reading focus
                // while it holds, rather than polling behind it.
                let b = lock(&self.buffer);
                if b.paused.is_some() || b.blind || b.focus_unknown {
                    break;
                }
            }
            common::counters::os_query();
            if self
                .driver
                .focused_app()
                .is_ok_and(|app| app.pid == Some(own))
            {
                break;
            }
            let left = length.saturating_sub(started.elapsed());
            std::thread::sleep(TAIL_POLL.min(left));
        }

        if !self.is_running() {
            issues.push(Issue::new(IssueKind::Unsupported, "recent activity is off"));
            return AttentionTail {
                kind,
                left_at,
                returned_to: None,
                frames: Vec::new(),
                events: Vec::new(),
                issues,
            };
        }

        let now = SystemTime::now();
        // Asked again here, so a pause that began during the tail clears the buffer before any
        // of it leaves; a tail obeys the same privacy rules as the buffer.
        let hold = check_pause(&*self.driver, &self.buffer, now);
        let mut b = lock(&self.buffer);
        // The tail is another read of the buffer: a revision another writer published during it
        // may have revoked the app whose frames and events are about to leave.
        let revision = sync_policy(&mut b, &*self.driver, now);
        // The same cutoff as a snapshot: a late push stamped before the last clear stays out.
        let from = left_at.max(b.cleared_at);
        issues.extend(b.notes.iter().map(|(_, issue)| issue.clone()));
        if let Some(reason) = b.paused {
            issues.push(pause::issue(reason));
        }
        // The list may have changed while the tail ran: whatever it now excludes is left out,
        // starting with the returned app's name.
        if returned
            .as_ref()
            .is_some_and(|app| b.policy.is_excluded(app))
        {
            returned_to = Some(unnamed_target());
        }
        if hold {
            // A pause clears the tail completely: frames, events and the window name.
            return AttentionTail {
                kind,
                left_at,
                returned_to: None,
                frames: Vec::new(),
                events: Vec::new(),
                issues,
            };
        }
        // The tail is one window. Keep only frames of the returned window's display captured
        // after `left_at`; a pre-switch frame may show another window on a display that simply
        // was not re-sampled during a short tail. If the display is unknown, attach no screen
        // rather than another monitor's image under this label. `NoFrames` and `Keyframes` keep
        // no frame track, so their tails are events and text only.
        let frames: Vec<Frame> = if !b.frame_policy.records_frames() {
            Vec::new()
        } else {
            match returned.as_ref().and_then(|app| app.display) {
                Some(display) => {
                    let all: Vec<Frame> = b
                        .frames
                        .since(from)
                        .into_iter()
                        .filter(|frame| frame.display == display.0)
                        .collect();
                    let after: Vec<Frame> = all
                        .iter()
                        .filter(|frame| frame.at >= left_at)
                        .cloned()
                        .collect();
                    if after.is_empty() {
                        // An unchanged screen after `left_at` is not stored again (the capture is
                        // byte-identical), so the display's newest frame is what is on screen now --
                        // but only when this tail actually captured it and saw it unchanged. If
                        // every capture was held off (focus kept moving), the stored frame may be
                        // stale and must not be attached under this label.
                        if tail_saw_unchanged(&b, tail_capture.as_ref(), display.0) {
                            all.into_iter().last().into_iter().collect()
                        } else {
                            Vec::new()
                        }
                    } else {
                        after
                    }
                }
                None => {
                    // With one attached display there is no other monitor to confuse. With more
                    // than one, the returned display is unknown: attach nothing.
                    let all: Vec<Frame> = b
                        .frames
                        .since(from)
                        .into_iter()
                        .filter(|frame| frame.at >= left_at)
                        .collect();
                    let mut ids: Vec<u64> = all.iter().map(|frame| frame.display).collect();
                    ids.sort_unstable();
                    ids.dedup();
                    let single = if b.attached.len() == 1 {
                        Some(b.attached[0])
                    } else if b.attached.is_empty() && ids.len() == 1 {
                        Some(ids[0])
                    } else {
                        None
                    };
                    match single {
                        // An unchanged screen is not stored again. As on the known-display path,
                        // use the only display's newest frame when this tail's capture confirmed
                        // the screen did not change.
                        Some(display)
                            if all.is_empty()
                                && tail_saw_unchanged(&b, tail_capture.as_ref(), display) =>
                        {
                            b.frames
                                .since(from)
                                .into_iter()
                                .rfind(|frame| frame.display == display)
                                .into_iter()
                                .collect()
                        }
                        Some(_) if ids.len() == 1 => all,
                        _ => Vec::new(),
                    }
                }
            }
        };
        let events = b.events.since(from);
        // As in a snapshot: a revision published mid-copy voids the tail, never partially, and
        // the buffer moves onto the new revision so nothing clears a second time (F5).
        if self.driver.capture_policy_revision() != revision {
            sync_policy(&mut b, &*self.driver, now);
            return AttentionTail {
                kind,
                left_at,
                returned_to: None,
                frames: Vec::new(),
                events: Vec::new(),
                issues,
            };
        }
        AttentionTail {
            kind,
            left_at,
            returned_to,
            frames,
            events,
            issues,
        }
    }
}

/// The window the user went back to, when the driver can name it.
fn focus_target(app: driver::FocusedApp) -> Option<FocusTarget> {
    (app.name.is_some() || app.window_title.is_some()).then_some(FocusTarget {
        app: app.name,
        window_title: app.window_title,
        element: None,
    })
}

/// A return to an app that must not be named: the timeline keeps the moment, not the app.
fn unnamed_target() -> FocusTarget {
    FocusTarget {
        app: None,
        window_title: None,
        element: None,
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run(
    driver: &dyn OsDriver,
    buffer: &Mutex<Buffer>,
    stop: &Stop,
    focus: &FocusEvents,
    config: &RecorderConfig,
) {
    let own_pid = std::process::id();
    let mut last_frame: Option<Instant> = None;
    // The last read that saw another app in front: input after it may already be on Tweakie
    // when the switch itself cannot be dated.
    let mut last_other = SystemTime::now();
    // Whether the hub's OS watch carries changes. Another app in front is then found through the
    // hub rather than by a per-tick read; every capture still re-reads focus once, so a switch
    // whose event is still in flight when the frame comes back still drops it.
    let watched = focus.is_watched();
    // The hub's generation at the last full read, and when that read finished. `None` until
    // the first read, after a pause and after an error: each of those reads again at once.
    let mut seen_focus = focus.generation();
    let mut last_focus_read: Option<Instant> = None;
    // The last full read's fingerprint, for the no-watch re-read after a capture.
    let mut front: Option<Front> = None;
    // Displays the driver knows about, and when each non-cursor display was last captured.
    let mut displays: Vec<DisplayId> = Vec::new();
    let mut displays_at: Option<Instant> = None;
    let mut scan_displays = true;
    let mut next_other: HashMap<u64, Instant> = HashMap::new();
    // The display the cursor was on at the last main capture; kept across ticks so sparse
    // thinning still prefers it when this tick did not capture the main display.
    let mut main_display: Option<u64> = None;
    while !stop.is_stopped() {
        common::counters::wakeup();
        let started = Instant::now();
        let now = SystemTime::now();

        // Pause first: nothing is read while a password field or the lock screen is up.
        if check_pause(driver, buffer, now) {
            last_frame = None;
            // The buffer was scrubbed: the first tick after the pause reads focus again.
            last_focus_read = None;
            sleep_rest(started, config.tick, stop);
            continue;
        }

        // Focus is read when the OS watch reports a change, every `FOCUS_FALLBACK` at most, and
        // on the first tick. Any other tick reuses the last read: on a platform with a watch,
        // the loop's only focus query at rest is the two-second fallback. A driver without one
        // keeps the old read-every-tick cost, since nothing else would notice a switch.
        if !watched
            || last_focus_read.is_none_or(|at| at.elapsed() >= FOCUS_FALLBACK)
            || focus.generation() != seen_focus
        {
            // Taken before the read: a change recorded while it runs is newer than its answer,
            // so the next tick reads again instead of treating that change as seen.
            let reading = focus.generation();
            let read_started = SystemTime::now();
            common::counters::os_query();
            match driver.focused_app() {
                Ok(app) => {
                    let own = app.pid == Some(own_pid);
                    front = Some((app.pid, app.name.clone(), app.window_title.clone()));
                    // The window's display, not the cursor's: a keyboard switch moves no pointer.
                    let display = app.display.map(|display| display.0);
                    let mut b = lock(buffer);
                    let was = b.listening();
                    // Input since the last read was judged with the old answer: once Tweakie is
                    // found in front, it may have been clicks on Tweakie's own panel. The
                    // watch's own timestamp is when focus moved, so input before it stays with
                    // the app it was typed in; a fallback read can only fall back to the last
                    // read that saw another app.
                    if own && !b.own_front {
                        b.events
                            .drop_input_after(focus.watched_at(app.pid).unwrap_or(last_other));
                    }
                    if !own {
                        last_other = now;
                    }
                    b.own_front = own;
                    let excluded = update_access(&mut b, &app, now);
                    if !was && b.listening() {
                        b.active_since = now;
                    }
                    b.note("focus", None);
                    // An excluded app is never named: a generic focus event keeps the timeline
                    // without its app or window title (#164). A focus seen before the last clear
                    // (start, pause, list change) is not recorded: it may belong to an app that
                    // is now excluded, and the loop can reach this line after the buffer was
                    // scrubbed.
                    if !own && now >= b.active_since {
                        let (name, title) = if excluded {
                            (None, None)
                        } else {
                            (app.name, app.window_title)
                        };
                        b.events.focus(now, name, title, display);
                    }
                    // Published while the buffer lock is held, as before: a tail that wakes on it
                    // reads the same policy answer this read used.
                    focus.note(app.pid, read_started);
                    seen_focus = reading;
                    last_focus_read = Some(Instant::now());
                }
                Err(e) => {
                    let mut b = lock(buffer);
                    mark_focus_unknown(&mut b, &e);
                    front = None;
                    // Retried on the next tick, as the driver may recover at once.
                    last_focus_read = None;
                    seen_focus = reading;
                }
            }
        }

        // An unreadable focus holds off: the app cannot be checked against the excluded list.
        // An excluded app in front does not: its pixels are left out by the driver and its name
        // and input by the code above, so the rest of the screen is still worth recording.
        {
            let b = lock(buffer);
            if b.focus_unknown {
                drop(b);
                last_frame = None;
                sleep_rest(started, config.tick, stop);
                continue;
            }
        }

        // Re-read the display list now and then, so a monitor plugged in is picked up. A driver
        // that cannot list displays just records the one under the cursor.
        if scan_displays && displays_at.is_none_or(|t| t.elapsed() >= DISPLAYS_REFRESH) {
            match driver.displays() {
                Ok(list) => {
                    if !list.is_empty() {
                        let ids: Vec<u64> = list.iter().map(|display| display.0).collect();
                        let mut b = lock(buffer);
                        b.frames.retain_displays(&ids);
                        b.attached = ids;
                    }
                    displays = list;
                    displays_at = Some(Instant::now());
                    next_other.retain(|id, _| displays.iter().any(|display| display.0 == *id));
                }
                Err(DriverError::Unsupported { .. }) => {
                    scan_displays = false;
                    displays.clear();
                    next_other.clear();
                }
                Err(_) => displays_at = Some(Instant::now()),
            }
        }

        // `Legacy` captures at the frame interval; `Keyframes` samples slowly for a stable
        // keyframe (spec §9 keyframe branch); `NoFrames` skips every screenshot here. The event
        // watch and the text ring keep running either way, and a capture already in flight when
        // the policy switches is stopped by `may_buffer`.
        let frame_policy = lock(buffer).frame_policy;
        let frame_interval = if frame_policy.records_frames() {
            config.frame_interval
        } else {
            config.keyframe_interval
        };
        // `NoFrames` reaches neither branch: the screenshot block is skipped entirely.
        if frame_policy.captures_frames()
            && last_frame.is_none_or(|t| t.elapsed() >= frame_interval)
        {
            last_frame = Some(Instant::now());
            // The crop is around the cursor, so its center is read now; if that fails the frame
            // is still taken, without a crop. A keyframe is compared on the screen alone, so it
            // carries no crop.
            let cursor = if frame_policy.records_frames() {
                config.cursor_crop_size.and_then(|_| driver.cursor().ok())
            } else {
                None
            };
            let cursor_crop =
                config
                    .cursor_crop_size
                    .zip(cursor)
                    .map(|(size, at)| CursorCropRequest {
                        at: (at.x, at.y),
                        size,
                    });
            let request = ScreenshotRequest {
                display: None,
                max_dimension: config.max_dimension,
                include_cursor: false,
                cursor_crop,
            };
            let capture_started = SystemTime::now();
            let policy_revision = driver.capture_policy_revision();
            let focus_generation = focus.generation();
            // Set when the main capture found a focus move, policy change or pause: the screens
            // of other displays are not worth taking this tick either.
            let mut hold_off = false;
            match driver.screenshot(&request) {
                Ok(_) if driver.capture_policy_revision() != policy_revision => hold_off = true,
                // A frame taken while focus moved may show the next window: dropped, so it is
                // never picked as the screen before that switch.
                Ok(_) if focus_moved(driver, focus, watched, front.as_ref(), focus_generation) => {
                    hold_off = true;
                    // The re-read may have found a switch the watch has not reported: read again
                    // on the next tick, or every later frame would be compared against this
                    // stale fingerprint until the two-second fallback.
                    last_focus_read = None;
                }
                // A pause that began during the capture: the frame may show the password field
                // or the lock screen, so it is dropped with everything else.
                Ok(_) if check_pause(driver, buffer, SystemTime::now()) => {
                    last_frame = None;
                    hold_off = true;
                }
                Ok(shot) => {
                    main_display = Some(shot.display.0);
                    let shot_display = shot.display.0;
                    // Only the display under the cursor carries a crop (ADR-0003). If the
                    // driver fell back to another display (the cursor display went away
                    // mid-capture), the crop does not describe this screen: drop it.
                    let cursor_crop = shot
                        .cursor_crop
                        .filter(|_| cursor.is_some_and(|cursor| cursor.display == shot.display))
                        .map(|crop| CursorCrop {
                            jpeg: crop.jpeg,
                            region: crop.region,
                        });
                    let frame = Frame {
                        // Stamped once the capture is done: it shows the screen up to then.
                        at: SystemTime::now(),
                        display: shot_display,
                        tier: if frame_policy.records_frames() {
                            FrameTier::Dense
                        } else {
                            FrameTier::Keyframe
                        },
                        // The size of the bytes actually stored, after the driver's scaling, so
                        // an item built from this frame is priced from what the model receives
                        // (#404).
                        width: shot.width,
                        height: shot.height,
                        jpeg: shot.jpeg,
                        cursor_crop,
                    };
                    // A settled screen change is the one comparison that reads pixels. Decode its
                    // grid before taking the buffer lock, so a snapshot or tail never waits on a
                    // JPEG decode.
                    let grid = if frame_policy.records_frames() {
                        None
                    } else if lock(buffer)
                        .frames
                        .sample_settles(shot_display, &frame.jpeg)
                    {
                        screen_grid(&frame.jpeg)
                    } else {
                        None
                    };
                    let mut b = lock(buffer);
                    // A frame taken while Tweakie is in front is its own panel (or what the panel
                    // covers). Never buffer it: a tail could otherwise ship it as the window the
                    // user returned to, which the privacy rule excludes. A denied app, or one
                    // the focus read cannot rule out, is dropped the same way when that changed
                    // during the capture.
                    if may_buffer(&b, capture_started, policy_revision) {
                        buffer_frame(&mut b, frame, shot_display, frame_policy, grid);
                    }
                }
                Err(e) => {
                    // A failure of a capture shaped by the old policy says nothing about the new
                    // one (`may_buffer` would not have kept its frame either): never let it
                    // re-add the issue the switch just dropped. The switch may land between the
                    // policy read and `capture_started`, so compare the live policy itself: a
                    // `NoFrames` track never clears a note with its own captures.
                    let mut b = lock(buffer);
                    if b.frame_policy == frame_policy && capture_started >= b.frame_policy_set_at {
                        b.note("frames", Some(driver_issue("frames", &e)));
                    }
                }
            }

            // The policy can switch while this tick runs: the interval, crop and tier above
            // belong to the old one, and `may_buffer` would only drop the frames after the
            // driver had already taken them. Take no display this tick; the next one starts
            // under the new policy.
            if lock(buffer).frame_policy != frame_policy {
                hold_off = true;
            }

            // Other displays get a frame at most once every `other_frame_interval` (ADR-0003:
            // 2 s). The display under the cursor is the main one and is captured above. When the
            // main capture was held off, so are they: a paused or just-moved screen is not
            // materialized on any display. A display a running tail waits for is captured at
            // the main rate instead: the tail is shorter than the other-display cadence.
            let tail_displays = lock(buffer).tail_displays.clone();
            // Other displays keep ADR-0003's lower cadence under both policies: sampling them
            // for keyframes must not raise their screenshot and encode load above `Legacy`'s.
            let other_interval = config.other_frame_interval;
            if let Some(main) = main_display
                && !hold_off
            {
                for display in &displays {
                    // The policy can flip while this loop runs: stop before the next capture
                    // rather than take a screen on the old cadence and tier. The next tick
                    // plans under the new policy (and still samples displays under `Text`).
                    if lock(buffer).frame_policy != frame_policy {
                        break;
                    }
                    let tailed = tail_displays.iter().any(|(_, id, _)| *id == display.0);
                    if display.0 == main
                        || (!tailed
                            && next_other
                                .get(&display.0)
                                .is_some_and(|last| last.elapsed() < other_interval))
                    {
                        continue;
                    }
                    next_other.insert(display.0, Instant::now());
                    let request = ScreenshotRequest {
                        display: Some(*display),
                        max_dimension: config.max_dimension,
                        include_cursor: false,
                        cursor_crop: None,
                    };
                    let capture_started = SystemTime::now();
                    let policy_revision = driver.capture_policy_revision();
                    let focus_generation = focus.generation();
                    match driver.screenshot(&request) {
                        Ok(_) if driver.capture_policy_revision() != policy_revision => {}
                        Ok(_)
                            if focus_moved(
                                driver,
                                focus,
                                watched,
                                front.as_ref(),
                                focus_generation,
                            ) =>
                        {
                            last_focus_read = None;
                        }
                        Ok(_) if check_pause(driver, buffer, SystemTime::now()) => {
                            last_frame = None;
                            break;
                        }
                        Ok(shot) => {
                            let shot_display = shot.display.0;
                            let frame = Frame {
                                at: SystemTime::now(),
                                display: shot_display,
                                tier: if frame_policy.records_frames() {
                                    FrameTier::Dense
                                } else {
                                    FrameTier::Keyframe
                                },
                                width: shot.width,
                                height: shot.height,
                                jpeg: shot.jpeg,
                                // Other displays never carry a crop (ADR-0003).
                                cursor_crop: None,
                            };
                            // The same off-lock decode as the main display above.
                            let grid = if frame_policy.records_frames() {
                                None
                            } else if lock(buffer)
                                .frames
                                .sample_settles(shot_display, &frame.jpeg)
                            {
                                screen_grid(&frame.jpeg)
                            } else {
                                None
                            };
                            let mut b = lock(buffer);
                            if may_buffer(&b, capture_started, policy_revision) {
                                buffer_frame(&mut b, frame, shot_display, frame_policy, grid);
                            }
                        }
                        Err(e) => {
                            // As above: a capture the new policy no longer wants must not
                            // re-add the issue the switch dropped.
                            let mut b = lock(buffer);
                            if b.frame_policy == frame_policy
                                && capture_started >= b.frame_policy_set_at
                            {
                                b.note("frames", Some(driver_issue("frames", &e)));
                            }
                        }
                    }
                }
            }
        }

        {
            let mut b = lock(buffer);
            b.events.prune(now);
            let moments = b.events.moments(now);
            b.frames.prune(now, &moments, main_display);
        }
        sleep_rest(started, config.tick, stop);
    }
}

/// Records whether the frontmost app is excluded. Going in or out keeps the buffer: the driver
/// already left unauthorized pixels out of the frames, and each input event names the app it
/// belonged to. Returns the new answer.
fn update_access(b: &mut Buffer, app: &FocusedApp, now: SystemTime) -> bool {
    let denied = b.policy.is_excluded(app);
    let was_unknown = b.focus_unknown;
    b.focus_unknown = false;
    // Input from while focus was unreadable cannot be tied to an app; it stays out.
    if !denied && was_unknown {
        b.active_since = now;
    }
    b.note("access", denied.then(pause::excluded));
    denied
}

/// Focus could not be read: hold off and scrub what is buffered, since no allow decision is
/// possible without a stable identity.
fn mark_focus_unknown(b: &mut Buffer, error: &DriverError) {
    if !b.focus_unknown {
        b.focus_unknown = true;
        b.clear();
    }
    b.note("focus", Some(driver_issue("focus", error)));
}

/// Asks the driver whether to pause and records the answer; true while recording must hold off.
/// Going into a pause clears the buffer. A driver that cannot tell fails closed: nothing is
/// recorded at all.
fn check_pause(driver: &dyn OsDriver, buffer: &Mutex<Buffer>, now: SystemTime) -> bool {
    // The privacy probe is the one periodic OS query the budget keeps (§2.7②, §7); every pause
    // check is a driver call, so it is counted here rather than at each caller.
    common::counters::os_query();
    let pause = driver.capture_pause();
    let hold = !matches!(pause, Ok(None));
    let mut b = lock(buffer);
    if hold && b.paused.is_none() && !b.blind {
        b.clear();
    }
    let was = b.listening();
    b.paused = pause.as_ref().ok().copied().flatten();
    b.blind = pause.is_err();
    if !was && b.listening() {
        b.active_since = now;
    }
    let note = pause.as_ref().err().map(pause::unavailable);
    b.note("pause", note);
    hold
}

pub(crate) type Front = (Option<u32>, Option<String>, Option<String>);

/// Whether the frontmost window changed since `before` (the pid, app and title read before a
/// capture).
pub(crate) fn moved(driver: &dyn OsDriver, before: Option<&Front>) -> bool {
    // This is the most frequent focus read: once per frame that is about to be kept, to tie it
    // to the window it shows. It is a driver call, so it is part of the OS-query budget.
    common::counters::os_query();
    match (driver.focused_app(), before) {
        (Ok(app), Some((pid, name, title))) => {
            app.pid != *pid || app.name != *name || app.window_title != *title
        }
        // A focus read that fails cannot tie the frame to the window before the capture: drop
        // it, since it may show a denied app that the next poll no longer sees.
        (Err(_), Some(_)) => true,
        _ => false,
    }
}

/// Whether focus moved since `generation` was taken, just before a capture. A change the watch
/// has already reported answers at once. Otherwise the driver is asked once more, after the
/// frame is taken: the switch may have landed after this tick's focus read and the event for it
/// may still be in flight, and only a read taken after the capture can show that it is not the
/// window the frame belongs to. That read rides the capture cadence (one per frame), not the
/// tick's.
fn focus_moved(
    driver: &dyn OsDriver,
    focus: &FocusEvents,
    watched: bool,
    front: Option<&Front>,
    generation: u64,
) -> bool {
    if watched && focus.generation() != generation {
        return true;
    }
    moved(driver, front)
}

/// Blocks out the rest of the tick; a stop wakes it at once instead of after another step.
fn sleep_rest(started: Instant, tick: Duration, stop: &Stop) {
    stop.wait_until(started + tick);
}

fn driver_issue(what: &str, error: &DriverError) -> Issue {
    let kind = match error {
        DriverError::PermissionDenied(_) => IssueKind::PermissionDenied,
        DriverError::Unsupported { .. } => IssueKind::Unsupported,
        _ => IssueKind::Failed,
    };
    Issue::new(kind, format!("recent activity, {what}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_settings_cover_a_judging_interval() {
        let config = RecorderConfig::default();
        assert!(
            config.events >= Duration::from_secs(1_800),
            "events must outlive a 900 s judging interval with room to spare: {:?}",
            config.events
        );
        assert!(config.text_ring, "the text ring is on by default");
        // The text-ring numbers and the event window are the `[proactive]` table's, not a second
        // copy: whatever that table defaults to is what the recorder starts with (revised #338).
        let proactive = rules::ProactiveRules::default();
        assert_eq!(config.text_span_keep, proactive.text_span_keep);
        assert_eq!(config.text_span_tokens, proactive.text_span_tokens);
        assert_eq!(
            config.text_span_settle_secs,
            proactive.text_span_settle_secs
        );
        assert_eq!(
            config.events,
            Duration::from_secs(proactive.event_window_secs())
        );
        assert_eq!(config.text_span_keep, 6, "enough for one judging interval");
        assert_eq!(config.text_span_tokens.tokens(), 400);
        assert_eq!(config.text_span_settle_secs, 5);
        assert_eq!(
            config.frame_policy,
            FramePolicy::NoFrames,
            "#412 stops rolling screenshots by default: events and the text ring carry the history"
        );
        // Visual memory is opt-in (`Keyframes`) and the old track is the rollback (`Legacy`).
        assert_eq!(FramePolicy::default(), FramePolicy::NoFrames);
        assert!(!FramePolicy::default().captures_frames());
    }

    #[test]
    fn a_frame_from_before_a_pause_never_enters_the_buffer() {
        let mut b = Buffer::new(
            &RecorderConfig::default(),
            CapturePolicy::default(),
            CapturePolicy::default().revision(),
        );
        let started = SystemTime::now();
        b.active_since = started - Duration::from_secs(1);
        let revision = b.policy.revision();
        assert!(may_buffer(&b, started, revision));

        // A snapshot or tail on another thread found the lock screen after the capture began:
        // this frame must not refill the buffer its check just cleared.
        b.paused = Some(PauseReason::ScreenLocked);
        assert!(
            !may_buffer(&b, started, revision),
            "a pause found during the capture wins"
        );
        assert!(b.frames.since(SystemTime::UNIX_EPOCH).is_empty());

        // The same for a driver that cannot say when to pause.
        b.paused = None;
        b.blind = true;
        assert!(
            !may_buffer(&b, started, revision),
            "an unknown pause state holds off"
        );
    }

    #[test]
    fn a_frame_shaped_for_the_other_policy_never_enters_the_track() {
        let mut b = Buffer::new(
            &RecorderConfig::default(),
            CapturePolicy::default(),
            CapturePolicy::default().revision(),
        );
        let dense = Frame {
            at: SystemTime::now(),
            display: 1,
            tier: FrameTier::Dense,
            width: 1512,
            height: 982,
            jpeg: vec![0xFF, 0xD8, 1],
            cursor_crop: Some(CursorCrop {
                jpeg: vec![0xFF, 0xD8, 9],
                region: (0.0, 0.0, 0.25, 0.25),
            }),
        };
        // The policy switched between shaping this frame and taking the lock: it carries the
        // old policy's tier and crop, so it is dropped rather than mixed into the new track.
        b.frame_policy = FramePolicy::Keyframes;
        buffer_frame(&mut b, dense.clone(), 1, FramePolicy::Legacy, None);
        assert!(b.frames.since(SystemTime::UNIX_EPOCH).is_empty());

        b.frame_policy = FramePolicy::Legacy;
        let keyframe = Frame {
            tier: FrameTier::Keyframe,
            ..dense.clone()
        };
        buffer_frame(&mut b, keyframe, 1, FramePolicy::Keyframes, None);
        assert!(b.frames.since(SystemTime::UNIX_EPOCH).is_empty());

        // `NoFrames` keeps nothing, even from a frame shaped under it.
        b.frame_policy = FramePolicy::NoFrames;
        buffer_frame(&mut b, dense.clone(), 1, FramePolicy::NoFrames, None);
        assert!(b.frames.since(SystemTime::UNIX_EPOCH).is_empty());

        // Under the matching policy the frame lands, and a keyframe keeps no cursor crop.
        b.frame_policy = FramePolicy::Keyframes;
        buffer_frame(&mut b, dense.clone(), 1, FramePolicy::Keyframes, None);
        buffer_frame(&mut b, dense, 1, FramePolicy::Keyframes, None);
        let shown = b.frames.since(SystemTime::UNIX_EPOCH);
        assert_eq!(shown.len(), 1, "two identical samples make one keyframe");
        assert_eq!(shown[0].tier, FrameTier::Keyframe);
        assert!(
            shown[0].cursor_crop.is_none(),
            "a keyframe is compared on the screen alone"
        );
    }

    #[test]
    fn a_tick_wait_ends_at_its_deadline() {
        let stop = Stop::new();
        let started = Instant::now();
        sleep_rest(started, Duration::from_millis(30), &stop);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(30),
            "the tick sleep ended early: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_secs(1), "slept {elapsed:?}");
        assert!(!stop.is_stopped());
    }

    /// Spins until the waiter is inside `wait_timeout`, so the stop that follows is delivered by
    /// the notification rather than read from the flag on the first check.
    fn wait_until_parked(stop: &Stop) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while stop.parked.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "the waiter never parked");
            std::thread::yield_now();
        }
    }

    /// Spins until the parked waiter has left `wait_timeout`. Nothing but the notification can
    /// bring it back before its far deadline, so this observes the wake itself rather than a
    /// wall-clock bound that also covers thread scheduling and `join`.
    fn wait_until_unparked(stop: &Stop) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while stop.parked.load(Ordering::SeqCst) != 0 {
            assert!(
                Instant::now() < deadline,
                "the stop did not wake the waiting tick"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_stop_wakes_a_waiting_tick() {
        let stop = Arc::new(Stop::new());
        let waiting = {
            let stop = stop.clone();
            // Far longer than the test can run, so only the stop can end it in time.
            std::thread::spawn(move || stop.wait_until(Instant::now() + Duration::from_secs(30)))
        };
        wait_until_parked(&stop);
        stop.stop();
        wait_until_unparked(&stop);
        waiting.join().unwrap();
    }

    #[test]
    fn waiting_after_a_stop_returns_at_once() {
        let stop = Stop::new();
        stop.stop();
        let started = Instant::now();
        stop.wait_until(started + Duration::from_secs(30));
        assert!(started.elapsed() < Duration::from_millis(50));
    }
}
