//! The sensing seam (#305, #297 §6): one place owns the order the ask depends on — the Recorder
//! snapshot first, then the context packet, then the clip's attention facts.
//!
//! Callers depend on [`SensePort`], never on how the sensors are reached. [`LocalSense`] runs
//! them in this process today; S7's `ProbeSense` answers the same call from the resident Probe
//! over the loopback link, so the caller learns neither the process boundary nor the fallback.
//! The port adds no OS call of its own: driver reads stay in `protocols` and the recorder stays
//! a caller-supplied snapshot.

use std::io::{self, Read};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use contracts::{
    AttentionClip, CapturePolicySnapshot, ContextPacket, ContextPayload, FetchMediaRequest,
    FreezeRequest, FreezeResponse, ImagePart, Issue, IssueKind, ProbeMessage, TextBudget,
};
use driver::OsDriver;
use protocols::api::LiveHandle;

use crate::attention_packet::{ActivityLimits, attach_attention};
use crate::server::{MAX_MEDIA_CHUNK_BYTES, read_frame, write_frame};

/// What one look gave: the packet, the clip, and whether a policy refused it.
///
/// A refusal is not an empty look. The sensors' policy said no (paused, a stale revision, an
/// unreadable pause state), so the caller must not take a local look and must not read the
/// focused app's body either: those reads are exactly the sensing the refusal stopped (#297
/// §6). The note in `packet.capture_issues` says why.
#[derive(Debug, Default)]
pub struct Scene {
    pub packet: ContextPacket,
    pub clip: Option<AttentionClip>,
    pub refused: bool,
    /// The process/window the capture sampled (#418). The readers bind their read to it so they
    /// can keep reading the captured window after Tweakie's own panel takes focus.
    pub live: Option<LiveHandle>,
}

impl Scene {
    /// Split into the packet and clip, for callers that only ever see a local look.
    pub fn into_parts(self) -> (ContextPacket, Option<AttentionClip>) {
        (self.packet, self.clip)
    }
}

/// One look's sensors, behind one seam (#297 §6). Whichever side of a process boundary answers,
/// the order is the same: snapshot, capture, attach.
pub trait SensePort {
    /// Snapshot, capture and attach in the order the ask depends on. `snapshot` must run
    /// first — the recent-activity buffer is a copy of memory taken before the driver reads, so
    /// a capture that takes time cannot push an event out of the clip — and it runs once.
    /// `trace` is called before each step. A look a policy refused comes back with
    /// [`Scene::refused`] set and no clip; everything else is a look.
    fn capture_scene(
        &self,
        snapshot: &mut dyn FnMut() -> Option<AttentionClip>,
        trace: &mut dyn FnMut(&'static str),
    ) -> Scene;
}

/// The in-process sensors: today's implementation, behind [`SensePort`].
pub struct LocalSense<'a> {
    driver: &'a dyn OsDriver,
    limits: ActivityLimits,
    screenshot: bool,
    behind_own: bool,
}

impl<'a> LocalSense<'a> {
    pub fn new(driver: &'a dyn OsDriver) -> Self {
        Self {
            driver,
            limits: ActivityLimits::default(),
            screenshot: true,
            behind_own: false,
        }
    }

    /// The token budget for the ask timeline of recent activity.
    pub fn with_activity_budget(mut self, budget: TextBudget) -> Self {
        self.limits.tokens = budget;
        self
    }

    /// The full recorder-text limits: timeline budget, text-ring span count and per-span budget.
    pub fn with_activity_limits(mut self, limits: ActivityLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Defer the screenshot to submit (#605): the packet records the display under the cursor
    /// but carries no pixels.
    pub fn without_screenshot(mut self) -> Self {
        self.screenshot = false;
        self
    }

    /// Read the app behind Tweakie's own frontmost window, without a screenshot (#605): the
    /// look refresh when focus returns to the open panel.
    pub fn behind_own(mut self) -> Self {
        self.behind_own = true;
        self.screenshot = false;
        self
    }
}

impl SensePort for LocalSense<'_> {
    fn capture_scene(
        &self,
        snapshot: &mut dyn FnMut() -> Option<AttentionClip>,
        trace: &mut dyn FnMut(&'static str),
    ) -> Scene {
        trace("snapshot");
        let clip = snapshot();
        let (mut packet, live) = if self.behind_own {
            protocols::api::capture_context_behind_own_traced(self.driver, trace)
        } else if self.screenshot {
            protocols::api::capture_context_with_binding_traced(self.driver, trace)
        } else {
            protocols::api::capture_context_deferred_with_binding_traced(self.driver, trace)
        };
        if let Some(clip) = &clip {
            trace("attach_attention");
            attach_attention(&mut packet, clip, self.limits);
        }
        Scene {
            packet,
            clip,
            refused: false,
            live,
        }
    }
}

/// [`SensePort::capture_scene`] with no tracing, kept as the plain entry.
pub fn capture_scene(
    driver: &dyn OsDriver,
    snapshot: impl FnOnce() -> Option<AttentionClip>,
) -> (ContextPacket, Option<AttentionClip>) {
    capture_scene_traced(driver, snapshot, &mut |_| {})
}

/// [`capture_scene`], reporting each step to `trace` *before* it runs. A native crash inside one
/// driver call cannot be reported as a note, so a caller that prints the step first leaves the
/// last line naming where a running process died (#149).
pub fn capture_scene_traced(
    driver: &dyn OsDriver,
    snapshot: impl FnOnce() -> Option<AttentionClip>,
    trace: &mut dyn FnMut(&'static str),
) -> (ContextPacket, Option<AttentionClip>) {
    let mut snapshot = Some(snapshot);
    LocalSense::new(driver)
        .capture_scene(&mut || snapshot.take().and_then(|taken| taken()), trace)
        .into_parts()
}

/// The hard limit on one freeze's round trip: well above the 150 ms p95 target, so a healthy
/// Probe never trips it, and a hung or crashed one degrades in bounded time.
pub const FREEZE_DEADLINE: Duration = Duration::from_millis(300);

/// How long the image bytes behind a successful look may take. Kept apart from the freeze: the
/// spec measures the freeze alone, and loopback bytes arrive in milliseconds.
const IMAGE_FETCH_TIMEOUT: Duration = Duration::from_secs(2);

/// The largest image the client reassembles from a Probe. A loopback screenshot is far below it;
/// anything larger is a broken or hostile peer, not a look.
const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;

/// Chunks one image may take: [`MAX_IMAGE_BYTES`] in maximum-size chunks, plus spare room. The
/// cap bounds a peer that answers without progress or without end.
const MAX_IMAGE_CHUNKS: usize = 32;

/// The resident-Probe implementation of [`SensePort`]: one authenticated `Freeze` with the
/// caller's policy, then the look rebuilt from the metadata it answers with (its image bytes come
/// over `FetchMedia`). A transport failure, timeout, refusal to sense or crash falls back to
/// [`LocalSense`]; a refusal the policy asked for (paused, stale revision) is returned, not
/// bypassed.
pub struct ProbeSense<'a> {
    address: SocketAddr,
    token: String,
    policy: CapturePolicySnapshot,
    deadline: Duration,
    image_timeout: Duration,
    next_request: AtomicU64,
    limits: ActivityLimits,
    screenshot: bool,
    fallback: LocalSense<'a>,
}

impl<'a> ProbeSense<'a> {
    pub fn new(
        address: SocketAddr,
        token: impl Into<String>,
        policy: CapturePolicySnapshot,
        driver: &'a dyn OsDriver,
    ) -> Self {
        Self {
            address,
            token: token.into(),
            policy,
            deadline: FREEZE_DEADLINE,
            image_timeout: IMAGE_FETCH_TIMEOUT,
            next_request: AtomicU64::new(0),
            limits: ActivityLimits::default(),
            screenshot: true,
            fallback: LocalSense::new(driver),
        }
    }

    /// The token budget for the ask timeline of recent activity, for both the Probe path and
    /// the local fallback.
    pub fn with_activity_budget(mut self, budget: TextBudget) -> Self {
        self.limits.tokens = budget;
        self.fallback = self.fallback.with_activity_budget(budget);
        self
    }

    /// The full recorder-text limits: timeline budget, text-ring span count and per-span budget.
    pub fn with_activity_limits(mut self, limits: ActivityLimits) -> Self {
        self.limits = limits;
        self.fallback = self.fallback.with_activity_limits(limits);
        self
    }

    /// Defer the screenshot to submit (#605), on the Probe path and the local fallback alike.
    pub fn without_screenshot(mut self) -> Self {
        self.screenshot = false;
        self.fallback = self.fallback.without_screenshot();
        self
    }

    /// The round-trip limit for tests and callers that need a different bound.
    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    /// The image round-trip limit, for tests that cannot wait the real one.
    #[cfg(test)]
    fn with_image_timeout(mut self, timeout: Duration) -> Self {
        self.image_timeout = timeout;
        self
    }

    fn freeze(&self, request_id: &str) -> io::Result<FreezeResponse> {
        // One absolute deadline covers the connect, the request and every read of the answer:
        // a Probe that accepts late or dribbles its bytes must not stretch the round trip.
        let deadline = Instant::now() + self.deadline;
        let framed = self.connect_at(deadline)?;
        locked(&framed).set_write_timeout(Some(remaining(deadline)?))?;
        write_frame(
            &framed,
            &ProbeMessage::Freeze(FreezeRequest {
                request_id: request_id.into(),
                token: self.token.clone(),
                policy: self.policy.clone(),
                screenshot: self.screenshot,
            }),
        )?;
        let mut stream = locked(&framed);
        let mut reader = DeadlineReader {
            stream: &mut stream,
            deadline,
        };
        loop {
            match read_frame(&mut reader)? {
                Some(ProbeMessage::Frozen(response)) if response.request_id == request_id => {
                    return Ok(*response);
                }
                Some(ProbeMessage::Frozen(_)) => continue,
                Some(other) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("the Probe answered a freeze with {other:?}"),
                    ));
                }
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the Probe closed the link before the look",
                    ));
                }
            }
        }
    }

    /// The bytes behind one `ImagePart`, reassembled from `MediaChunk` frames.
    fn fetch(&self, image: &ImagePart) -> io::Result<Vec<u8>> {
        // One absolute deadline covers the connect and every chunk: a Probe that dribbles its
        // chunks must not stretch the fetch to one timeout per read (F11).
        let deadline = Instant::now() + self.image_timeout;
        let framed = self.connect_at(deadline)?;
        let expected = image.media.size_bytes;
        if expected > MAX_IMAGE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the Probe announced a {expected}-byte image, past the client cap"),
            ));
        }
        // Capacity stays small on purpose: the announced size is peer-controlled, so the buffer
        // grows with bytes actually received instead of an allocation the peer picked.
        let mut bytes: Vec<u8> = Vec::new();
        let mut chunks = 0;
        loop {
            chunks += 1;
            if chunks > MAX_IMAGE_CHUNKS {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("the image took more than {MAX_IMAGE_CHUNKS} chunks"),
                ));
            }
            locked(&framed).set_write_timeout(Some(remaining(deadline)?))?;
            write_frame(
                &framed,
                &ProbeMessage::FetchMedia(FetchMediaRequest {
                    request_id: "look-image".into(),
                    media_id: image.media.id.clone(),
                    offset: bytes.len() as u64,
                    max_bytes: MAX_MEDIA_CHUNK_BYTES,
                    token: self.token.clone(),
                }),
            )?;
            let mut stream = locked(&framed);
            let mut reader = DeadlineReader {
                stream: &mut stream,
                deadline,
            };
            match read_frame(&mut reader)? {
                Some(ProbeMessage::MediaChunk(chunk)) if chunk.media_id == image.media.id => {
                    if let Some(issue) = chunk.issues.first() {
                        return Err(io::Error::other(issue.message.clone()));
                    }
                    if chunk.bytes.is_empty() && !chunk.eof {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "the Probe sent an empty chunk without finishing",
                        ));
                    }
                    bytes.extend_from_slice(&chunk.bytes);
                    if chunk.eof {
                        break;
                    }
                    if expected > 0 && bytes.len() as u64 > expected {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "the Probe sent more image bytes than it announced",
                        ));
                    }
                    if bytes.len() as u64 > MAX_IMAGE_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "the Probe sent more image bytes than the client accepts",
                        ));
                    }
                }
                Some(other) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("the Probe answered a fetch with {other:?}"),
                    ));
                }
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the Probe closed the link before the image",
                    ));
                }
            }
        }
        if expected > 0 && bytes.len() as u64 != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the Probe sent {} of {expected} image bytes", bytes.len()),
            ));
        }
        Ok(bytes)
    }

    fn connect_at(&self, deadline: Instant) -> io::Result<Arc<Mutex<TcpStream>>> {
        let left = remaining(deadline)?;
        let stream = TcpStream::connect_timeout(&self.address, left)?;
        stream.set_read_timeout(Some(left))?;
        stream.set_write_timeout(Some(left))?;
        let _ = stream.set_nodelay(true);
        Ok(Arc::new(Mutex::new(stream)))
    }

    fn request_id(&self) -> String {
        format!(
            "freeze-{}",
            self.next_request.fetch_add(1, Ordering::SeqCst)
        )
    }
}

fn locked(stream: &Arc<Mutex<TcpStream>>) -> std::sync::MutexGuard<'_, TcpStream> {
    stream.lock().unwrap_or_else(|error| error.into_inner())
}

/// What is left of one freeze's deadline, as an error once nothing is.
fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "the freeze deadline passed"))
}

/// Reads one answer under an absolute deadline: before every read the socket timeout drops to
/// what remains, so the connect, the header and the body cannot each spend the whole deadline.
struct DeadlineReader<'a> {
    stream: &'a mut TcpStream,
    deadline: Instant,
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream
            .set_read_timeout(Some(remaining(self.deadline)?))?;
        self.stream.read(buf)
    }
}

/// What one `Frozen` answer means for the caller.
enum Look {
    /// A real look: the payload, with or without an image.
    Frozen(Box<ContextPayload>),
    /// The Probe's policy said no (paused, a stale revision, or an unreadable pause state).
    /// The look is empty and the caller must not take a local one, which would bypass that
    /// decision.
    Refused(Issue),
    /// The Probe could not sense this time (unsupported, crashed, timed out): take it locally.
    Unavailable,
}

fn classify(response: FreezeResponse) -> Look {
    if looks_empty(&response.payload) {
        if let Some(issue) = response
            .issues
            .iter()
            .find(|issue| matches!(issue.kind, IssueKind::PermissionDenied | IssueKind::Expired))
        {
            return Look::Refused(issue.clone());
        }
        if response
            .issues
            .iter()
            .any(|issue| matches!(issue.kind, IssueKind::Unsupported | IssueKind::Failed))
        {
            return Look::Unavailable;
        }
    }
    Look::Frozen(Box::new(response.payload))
}

/// Whether a payload carries no look at all, which is how a refusal or a crashed service answers.
/// A genuine look in an unidentified app still names the problem in `capture_issues`, and one in
/// an allowed app carries its identity, so neither counts as empty. The top-level tail does not
/// count either: a freeze reply cannot carry this ask's return tail, and `look_from_payload`
/// deliberately ignores it (#406).
fn looks_empty(payload: &ContextPayload) -> bool {
    let sensors = &payload.sensors;
    sensors.app_name.is_none()
        && sensors.app_id.is_none()
        && sensors.window_title.is_none()
        && sensors.document_path.is_none()
        && sensors.url.is_none()
        && sensors.selected_text.is_none()
        && sensors.capture_issues.is_empty()
        && payload.recorder.events.is_empty()
        && payload.recorder.spans.is_empty()
        && payload.recorder.tail.is_none()
        && payload.reader.is_none()
        && payload.image.is_none()
}

impl SensePort for ProbeSense<'_> {
    fn capture_scene(
        &self,
        snapshot: &mut dyn FnMut() -> Option<AttentionClip>,
        trace: &mut dyn FnMut(&'static str),
    ) -> Scene {
        trace("probe_freeze");
        let response = match self.freeze(&self.request_id()) {
            Ok(response) => response,
            Err(_) => {
                trace("degrade_local");
                return self.fallback.capture_scene(snapshot, trace);
            }
        };
        // The Probe sampled the focus before the panel appeared; carry its binding so a reader
        // that runs after the panel is up can still read the captured window (#418).
        let live = response.live.clone().map(LiveHandle::from_target);
        let screenshot_display = response.screenshot_display;
        let payload = match classify(response) {
            Look::Frozen(payload) => *payload,
            Look::Refused(issue) => {
                let mut packet = ContextPacket::default();
                if !packet.capture_issues.contains(&issue.message) {
                    packet.capture_issues.push(issue.message);
                }
                return Scene {
                    packet,
                    clip: None,
                    refused: true,
                    live: None,
                };
            }
            Look::Unavailable => {
                trace("degrade_local");
                return self.fallback.capture_scene(snapshot, trace);
            }
        };
        let screenshot = match payload.image.as_ref() {
            Some(image) => {
                trace("probe_fetch_image");
                match self.fetch(image) {
                    Ok(bytes) => Some(bytes),
                    // The local path always gives the ask its screen. Without the bytes the
                    // look would be silently poorer, so take the local one instead.
                    Err(_) => {
                        trace("degrade_local");
                        return self.fallback.capture_scene(snapshot, trace);
                    }
                }
            }
            None => None,
        };
        let (mut packet, clip) = look_from_payload(&payload, screenshot, screenshot_display);
        attach_attention(&mut packet, &clip, self.limits);
        Scene {
            packet,
            clip: Some(clip),
            refused: false,
            live,
        }
    }
}

/// Rebuild the in-process shapes from what the Probe answered: focus and notes into the packet,
/// the event and text rings into a clip. Frames are absent by design — the payload is
/// metadata-only (spec §6), and by the time senses live in the Probe the frame track is gone.
fn look_from_payload(
    payload: &ContextPayload,
    screenshot: Option<Vec<u8>>,
    screenshot_display: Option<u64>,
) -> (ContextPacket, AttentionClip) {
    let sensors = &payload.sensors;
    let mut packet = ContextPacket {
        captured_at: sensors.captured_at,
        app_name: sensors.app_name.clone(),
        app_id: sensors.app_id.clone(),
        window_title: sensors.window_title.clone(),
        document_path: sensors.document_path.clone(),
        url: sensors.url.clone(),
        selected_text: sensors.selected_text.clone(),
        cursor_in_screenshot: sensors.cursor,
        screenshot_jpeg: screenshot,
        screenshot_width: 0,
        screenshot_height: 0,
        screenshot_display,
        idle_ms: sensors.idle_ms,
        recent_activity: None,
        earlier_frames: Vec::new(),
        // A freeze reply is taken before the user submits, so it can never carry this ask's
        // return tail; the request fills that from the session once the tail settles. Do not map
        // the payload's top-level tail: a reply from the older assembler put the previous post
        // tail there, and relabelling it as the return tail would invent a look the user never
        // took (#406 F1). Only the recorder's own post tail crosses back.
        return_tail: None,
        post_tail: payload.recorder.tail.clone(),
        capture_issues: sensors.capture_issues.clone(),
    };
    if let Some(image) = &payload.image {
        packet.screenshot_width = image.width;
        packet.screenshot_height = image.height;
        packet.screenshot_display = Some(image.display);
        // The image part is the authority on its own cursor; the sensors copy is the fallback.
        packet.cursor_in_screenshot = image.cursor.or(packet.cursor_in_screenshot);
    }
    let clip = AttentionClip {
        hotkey_at: None,
        submitted_at: None,
        frames: Vec::new(),
        events: payload.recorder.events.clone(),
        spans: payload.recorder.spans.clone(),
        displays: Vec::new(),
        tail: None,
        issues: Vec::new(),
    };
    (packet, clip)
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant, SystemTime};

    use common::Cancel;
    use contracts::{
        AttentionEvent, AttentionEventKind, AttentionTail, Capabilities, GetCapabilitiesRequest,
        ImageConsent, ImageReason, ImageRegion, LeaseId, MediaId, MediaKind, MediaLocation,
        MediaRef, ObservationId, ObserveRequest, ObserveResponse, RecorderPart, TailKind,
    };
    use driver::{
        CursorPosition, DisplayId, DriverError, FocusedApp, HotKey, HotKeyCallback, HotKeyId,
        InputAction, Permission, PermissionStatus, Platform, Result, Screenshot, ScreenshotRequest,
        UiNode, UiTreeRequest, WindowId,
    };
    use rules::DebounceRules;

    use crate::connector::HighCost;
    use crate::ports::MediaRead;
    use crate::server::{ProbeDaemon, ProbeService};

    use super::*;

    /// Records the order the shared capture steps run in.
    struct FakeDriver {
        order: Arc<Mutex<Vec<&'static str>>>,
        focus_reads: AtomicUsize,
    }

    impl FakeDriver {
        fn new(order: Arc<Mutex<Vec<&'static str>>>) -> Self {
            Self {
                order,
                focus_reads: AtomicUsize::new(0),
            }
        }

        fn note(&self, step: &'static str) {
            self.order.lock().unwrap().push(step);
        }
    }

    impl OsDriver for FakeDriver {
        fn platform(&self) -> Platform {
            Platform::Windows
        }
        fn permissions(&self) -> Vec<PermissionStatus> {
            vec![]
        }
        fn request_permission(&self, _: Permission) -> Result<()> {
            Ok(())
        }
        fn focused_app(&self) -> Result<FocusedApp> {
            self.focus_reads.fetch_add(1, Ordering::SeqCst);
            self.note("capture");
            Ok(FocusedApp {
                // No stable id: the default policy excludes every app, so the capture stays
                // deterministic and the attention facts are the only thing asserted.
                name: None,
                id: None,
                pid: None,
                window_title: None,
                document_path: None,
                display: None,
                window: None,
            })
        }
        fn selected_text(&self, _: Option<&FocusedApp>) -> Result<Option<String>> {
            Ok(None)
        }
        fn browser_url(&self, _: &FocusedApp) -> Result<Option<String>> {
            Ok(None)
        }
        fn cursor(&self) -> Result<CursorPosition> {
            Ok(CursorPosition {
                display: DisplayId(1),
                x: 0.0,
                y: 0.0,
            })
        }
        fn screenshot(&self, _: &ScreenshotRequest) -> Result<Screenshot> {
            Err(DriverError::unsupported("screenshot", Platform::Windows))
        }
        fn ui_tree(&self, _: &UiTreeRequest) -> Result<UiNode> {
            Err(DriverError::unsupported("ui_tree", Platform::Windows))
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
    }

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 + secs)
    }

    fn clip() -> AttentionClip {
        AttentionClip {
            hotkey_at: Some(at(10)),
            events: vec![AttentionEvent {
                at: at(8),
                kind: AttentionEventKind::FocusChanged {
                    display: None,
                    display_since: Some(at(8)),
                    app: Some("Xcode".into()),
                    window_title: Some("main.rs".into()),
                },
            }],
            ..Default::default()
        }
    }

    #[test]
    fn the_snapshot_is_taken_before_the_capture_reads() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(Arc::clone(&order));
        let taken = order.clone();
        let (_, returned) = capture_scene(&driver, || {
            taken.lock().unwrap().push("snapshot");
            Some(clip())
        });
        assert_eq!(
            order.lock().unwrap().as_slice(),
            ["snapshot", "capture"],
            "the clip is a copy of memory taken before the driver reads"
        );
        assert!(returned.is_some());
    }

    #[test]
    fn the_traced_entry_reports_the_snapshot_step_first() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order.clone());
        let mut steps = Vec::new();
        let (_, returned) = capture_scene_traced(
            &driver,
            || {
                order.lock().unwrap().push("snapshot");
                Some(clip())
            },
            &mut |step| steps.push(step),
        );
        assert_eq!(
            steps.first().copied(),
            Some("snapshot"),
            "a crash inside the snapshot names that step, not the one before it (#149): {steps:?}"
        );
        assert!(steps.contains(&"attach_attention"), "{steps:?}");
        assert!(returned.is_some());
    }

    #[test]
    fn the_returned_packet_carries_the_clips_attention_facts() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order);
        let (packet, clip) = capture_scene(&driver, || Some(clip()));
        assert!(clip.is_some());
        assert_eq!(
            packet.recent_activity.as_deref(),
            Some("2.0 s ago: switched to Xcode — \"main.rs\"")
        );
    }

    #[test]
    fn no_clip_leaves_the_attention_fields_empty() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order);
        let (packet, clip) = capture_scene(&driver, || None);
        assert!(clip.is_none());
        assert_eq!(packet.recent_activity, None);
        assert!(packet.earlier_frames.is_empty());
    }

    #[test]
    fn the_local_sense_port_takes_the_same_steps_as_the_free_entry() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order.clone());
        let taken = order.clone();
        let mut steps = Vec::new();
        let (packet, clip) = LocalSense::new(&driver)
            .capture_scene(
                &mut || {
                    taken.lock().unwrap().push("snapshot");
                    Some(clip())
                },
                &mut |step| steps.push(step),
            )
            .into_parts();
        assert_eq!(
            order.lock().unwrap().as_slice(),
            ["snapshot", "capture"],
            "the port owns the same order as the free entry"
        );
        assert_eq!(steps.first().copied(), Some("snapshot"));
        assert!(steps.contains(&"attach_attention"), "{steps:?}");
        assert_eq!(
            packet.recent_activity.as_deref(),
            Some("2.0 s ago: switched to Xcode — \"main.rs\"")
        );
        assert!(clip.is_some());
    }

    #[test]
    fn a_look_runs_the_snapshot_exactly_once() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order);
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&runs);
        LocalSense::new(&driver)
            .capture_scene(
                &mut || {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Some(clip())
                },
                &mut |_| {},
            )
            .into_parts();
        assert_eq!(runs.load(Ordering::SeqCst), 1, "one copy per look");
    }

    /// A daemon service that answers `Freeze` with a test closure (or with the trait default,
    /// which cannot sense) and serves the image bytes of media `shot` when one is configured.
    struct SensingService {
        freeze: Option<Box<FreezeFn>>,
        image: Option<Vec<u8>>,
    }

    type FreezeFn = dyn Fn(&FreezeRequest, SystemTime) -> FreezeResponse + Send + Sync;

    impl SensingService {
        fn new(
            freeze: impl Fn(&FreezeRequest, SystemTime) -> FreezeResponse + Send + Sync + 'static,
        ) -> Self {
            Self {
                freeze: Some(Box::new(freeze)),
                image: None,
            }
        }

        fn unsensing() -> Self {
            Self {
                freeze: None,
                image: None,
            }
        }

        fn with_image(mut self, bytes: &[u8]) -> Self {
            self.image = Some(bytes.to_vec());
            self
        }
    }

    impl ProbeService for SensingService {
        fn capabilities(&self, request: &GetCapabilitiesRequest) -> Capabilities {
            Capabilities {
                request_id: request.request_id.clone(),
                protocol_version: contracts::PROTOCOL_VERSION,
                captures: vec![],
                max_video_duration_secs: 0,
                max_screenshot_age_mins: 0,
                media_fetch: self.image.is_some(),
                max_media_chunk_bytes: MAX_MEDIA_CHUNK_BYTES,
                freeze: self.freeze.is_some(),
                issues: vec![],
            }
        }

        fn capture(
            &self,
            _: &ObserveRequest,
            _: &ObservationId,
            _: &Cancel,
            _: HighCost,
        ) -> ObserveResponse {
            panic!("a freeze must not run a capture")
        }

        fn freeze(&self, request: &FreezeRequest, now: SystemTime) -> FreezeResponse {
            match &self.freeze {
                Some(freeze) => freeze(request, now),
                None => FreezeResponse {
                    request_id: request.request_id.clone(),
                    payload: ContextPayload::default(),
                    screen: None,
                    issues: vec![Issue::new(
                        IssueKind::Unsupported,
                        "this Probe cannot freeze the senses",
                    )],
                    live: None,
                    screenshot_display: None,
                },
            }
        }

        fn supports_freeze(&self) -> bool {
            self.freeze.is_some()
        }

        fn read_media(
            &self,
            id: &MediaId,
            offset: u64,
            max_bytes: usize,
            _now: SystemTime,
        ) -> (Option<MediaRead>, Vec<Issue>) {
            let Some(bytes) = self.image.as_ref().filter(|_| id == "shot") else {
                return (
                    None,
                    vec![Issue::new(IssueKind::Expired, format!("no media {id}"))],
                );
            };
            let start = usize::try_from(offset)
                .unwrap_or(usize::MAX)
                .min(bytes.len());
            let end = start.saturating_add(max_bytes).min(bytes.len());
            (
                Some(MediaRead {
                    bytes: bytes[start..end].to_vec(),
                    total_len: bytes.len() as u64,
                }),
                vec![],
            )
        }

        fn lease_media(
            &self,
            id: &MediaId,
            _now: SystemTime,
            _ttl: Duration,
        ) -> (Option<LeaseId>, Vec<Issue>) {
            if self.image.is_some() && id == "shot" {
                (Some(LeaseId("lease-1".into())), vec![])
            } else {
                (
                    None,
                    vec![Issue::new(IssueKind::Expired, format!("no media {id}"))],
                )
            }
        }

        fn release_media(&self, _: &LeaseId) -> Vec<Issue> {
            vec![]
        }
    }

    fn start_sensing(service: SensingService) -> SocketAddr {
        let daemon = Arc::new(
            ProbeDaemon::new(service, DebounceRules::default())
                .with_freeze("secret")
                .with_media_fetch("secret", MAX_MEDIA_CHUNK_BYTES),
        );
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || daemon.run(listener));
        addr
    }

    /// A free port nothing listens on, for the transport-failure case.
    fn closed_port() -> SocketAddr {
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
    }

    fn frozen(request: &FreezeRequest, payload: ContextPayload) -> FreezeResponse {
        FreezeResponse {
            request_id: request.request_id.clone(),
            payload,
            screen: None,
            issues: vec![],
            live: None,
            screenshot_display: None,
        }
    }

    /// A payload with a named app and a selected text, optionally with the `shot` image.
    fn payload(with_image: bool) -> ContextPayload {
        let mut payload = ContextPayload::default();
        payload.sensors.captured_at = at(50);
        payload.sensors.app_name = Some("Editor".into());
        payload.sensors.app_id = Some("com.example.editor".into());
        payload.sensors.window_title = Some("main.rs".into());
        payload.sensors.selected_text = Some("fn main() {}".into());
        payload.recorder.events = clip().events;
        if with_image {
            payload.image = Some(ImagePart {
                media: MediaRef {
                    id: "shot".into(),
                    kind: MediaKind::Screenshot,
                    location: MediaLocation::Memory,
                    ttl: None,
                    size_bytes: 3,
                    created_at: at(50),
                    issues: vec![],
                },
                width: 800,
                height: 600,
                display: 2,
                region: ImageRegion::FullDisplay,
                cursor: Some((0.5, 0.25)),
                reason: ImageReason::TextTooShort,
                consent: ImageConsent::Fallback,
            });
        }
        payload
    }

    /// #406: only the recorder's post tail crosses back. A freeze reply predates submission, so
    /// a top-level tail in it must not become this ask's return tail — including a reply from the
    /// older assembler that copied the post tail into both fields (F1).
    #[test]
    fn a_freeze_reply_cannot_invent_a_return_tail() {
        let post = AttentionTail {
            kind: TailKind::Post,
            left_at: at(4),
            returned_to: None,
            frames: Vec::new(),
            events: Vec::new(),
            issues: Vec::new(),
        };
        let returned = AttentionTail {
            kind: TailKind::Return,
            left_at: at(8),
            ..post.clone()
        };
        let payload = ContextPayload {
            recorder: RecorderPart {
                tail: Some(post.clone()),
                ..RecorderPart::default()
            },
            tail: Some(returned.clone()),
            ..ContextPayload::default()
        };

        let (packet, clip) = look_from_payload(&payload, None, None);
        assert_eq!(packet.post_tail, Some(post));
        assert!(
            packet.return_tail.is_none(),
            "a freeze reply cannot carry the return tail, even if an old payload put one there"
        );
        assert!(
            clip.tail.is_none(),
            "the clip's tail is a hunt input, never rebuilt from the payload"
        );
    }

    /// #406 F4: since the top-level tail is never rebuilt from a freeze reply, it must not make
    /// an otherwise empty reply look like a real look either.
    #[test]
    fn a_reply_whose_only_tail_is_the_ignored_top_level_one_is_empty() {
        let tail = AttentionTail {
            kind: TailKind::Return,
            left_at: at(8),
            returned_to: None,
            frames: Vec::new(),
            events: Vec::new(),
            issues: Vec::new(),
        };
        let only_top = ContextPayload {
            tail: Some(tail.clone()),
            ..ContextPayload::default()
        };
        assert!(looks_empty(&only_top));

        // The recorder's post tail is content: it is rebuilt into the packet.
        let only_recorder = ContextPayload {
            recorder: RecorderPart {
                tail: Some(tail.clone()),
                ..RecorderPart::default()
            },
            ..ContextPayload::default()
        };
        assert!(!looks_empty(&only_recorder));

        let refused = classify(FreezeResponse {
            request_id: "r".into(),
            payload: only_top,
            screen: None,
            issues: vec![Issue::new(IssueKind::PermissionDenied, "paused")],
            live: None,
            screenshot_display: None,
        });
        assert!(
            matches!(refused, Look::Refused(_)),
            "a tail a freeze reply cannot carry must not bypass the refusal"
        );
    }

    #[test]
    fn a_probe_look_is_rebuilt_from_the_frozen_payload() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order.clone());
        let policy = CapturePolicySnapshot {
            allow: vec!["com.example.editor".into()],
            revision: 7,
            respect_pause: true,
        };
        let expected = policy.clone();
        let addr = start_sensing(
            SensingService::new(move |request, _| {
                assert_eq!(request.token, "secret");
                assert_eq!(request.policy, expected, "the caller's policy travels");
                frozen(request, payload(true))
            })
            .with_image(b"jpe"),
        );
        let sense = ProbeSense::new(addr, "secret", policy, &driver);
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&runs);
        let mut steps = Vec::new();
        let (packet, frozen_clip) = sense
            .capture_scene(
                &mut || {
                    counted.fetch_add(1, Ordering::SeqCst);
                    Some(clip())
                },
                &mut |step| steps.push(step),
            )
            .into_parts();

        assert_eq!(packet.app_name.as_deref(), Some("Editor"));
        assert_eq!(packet.app_id.as_deref(), Some("com.example.editor"));
        assert_eq!(packet.window_title.as_deref(), Some("main.rs"));
        assert_eq!(packet.selected_text.as_deref(), Some("fn main() {}"));
        assert_eq!(packet.captured_at, at(50));
        assert_eq!(packet.screenshot_jpeg.as_deref(), Some(&b"jpe"[..]));
        assert_eq!(packet.screenshot_width, 800);
        assert_eq!(packet.screenshot_height, 600);
        assert_eq!(packet.screenshot_display, Some(2));
        assert_eq!(packet.cursor_in_screenshot, Some((0.5, 0.25)));
        assert!(
            packet.recent_activity.is_some(),
            "the recorder part reaches the attention facts"
        );
        let frozen_clip = frozen_clip.expect("a frozen look is still a look");
        assert_eq!(frozen_clip.events.len(), 1);
        assert_eq!(runs.load(Ordering::SeqCst), 0, "no local snapshot");
        assert!(
            order.lock().unwrap().is_empty(),
            "no local capture: {order:?}"
        );
        assert!(!steps.contains(&"degrade_local"), "{steps:?}");
        assert_eq!(
            steps,
            ["probe_freeze", "probe_fetch_image"],
            "the look took the Probe path all the way"
        );
    }

    #[test]
    fn a_probe_that_is_not_there_degrades_to_the_local_sensors() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order.clone());
        let sense = ProbeSense::new(
            closed_port(),
            "secret",
            CapturePolicySnapshot::default(),
            &driver,
        );
        let taken = order.clone();
        let mut steps = Vec::new();
        let (packet, looked) = sense
            .capture_scene(
                &mut || {
                    taken.lock().unwrap().push("snapshot");
                    Some(clip())
                },
                &mut |s| steps.push(s),
            )
            .into_parts();

        assert!(steps.contains(&"degrade_local"), "{steps:?}");
        assert!(
            packet.recent_activity.is_some(),
            "the local look is returned"
        );
        assert!(looked.is_some());
        assert_eq!(
            order.lock().unwrap().as_slice(),
            ["snapshot", "capture"],
            "the local sensors took the look"
        );
    }

    #[test]
    fn a_hung_probe_degrades_within_the_deadline() {
        let driver = FakeDriver::new(Arc::new(Mutex::new(Vec::new())));
        let addr = start_sensing(SensingService::new(|request, _| {
            std::thread::sleep(Duration::from_millis(500));
            frozen(request, payload(false))
        }));
        let sense = ProbeSense::new(addr, "secret", CapturePolicySnapshot::default(), &driver)
            .with_deadline(Duration::from_millis(60));
        let started = Instant::now();
        let mut steps = Vec::new();
        let (packet, _) = sense
            .capture_scene(&mut || Some(clip()), &mut |s| steps.push(s))
            .into_parts();

        assert!(
            started.elapsed() < Duration::from_millis(400),
            "a hung freeze is bounded by the deadline, not the service: {:?}",
            started.elapsed()
        );
        assert!(steps.contains(&"degrade_local"), "{steps:?}");
        assert!(packet.recent_activity.is_some());
    }

    #[test]
    fn a_dribbling_probe_does_not_stretch_the_deadline() {
        use std::io::Write;
        let driver = FakeDriver::new(Arc::new(Mutex::new(Vec::new())));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            // A real 4-byte header announcing a 200-byte body, then the body one byte every
            // 20 ms: each read alone fits a fresh 80 ms timeout, but the frame takes four
            // seconds, and the body would never be dribbled under a zero-length header (F12).
            let mut head = [0u8; 4];
            head.copy_from_slice(&200u32.to_be_bytes());
            if stream.write_all(&head).is_err() {
                return;
            }
            for _ in 0..200 {
                if stream.write_all(b"\0").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let sense = ProbeSense::new(addr, "secret", CapturePolicySnapshot::default(), &driver)
            .with_deadline(Duration::from_millis(80));
        let started = Instant::now();
        let mut steps = Vec::new();
        let (packet, _) = sense
            .capture_scene(&mut || Some(clip()), &mut |s| steps.push(s))
            .into_parts();

        assert!(
            started.elapsed() < Duration::from_millis(600),
            "a dribbling answer is cut at the absolute deadline: {:?}",
            started.elapsed()
        );
        assert!(steps.contains(&"degrade_local"), "{steps:?}");
        assert!(packet.recent_activity.is_some());
    }

    #[test]
    fn a_dribbling_image_fetch_is_cut_at_its_deadline() {
        use std::io::Write;
        let driver = FakeDriver::new(Arc::new(Mutex::new(Vec::new())));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let (dribbling, observed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = stream.try_clone().unwrap();
            let writer = Arc::new(Mutex::new(stream));
            let Ok(Some(ProbeMessage::Freeze(request))) = read_frame(&mut reader) else {
                return;
            };
            let response = frozen(&request, payload(true));
            if write_frame(&writer, &ProbeMessage::Frozen(Box::new(response))).is_err() {
                return;
            }
            // The fetch opens a new connection, like the client: close the freeze link and take
            // the fetch's own connection before dribbling on it (F13).
            drop(writer);
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut reader = stream.try_clone().unwrap();
            match read_frame(&mut reader) {
                Ok(Some(ProbeMessage::FetchMedia(_))) => {}
                _ => return,
            }
            // Same dribble as the freeze test, now on the image: a valid header announcing a
            // 200-byte body, then one body byte every 20 ms.
            let mut head = [0u8; 4];
            head.copy_from_slice(&200u32.to_be_bytes());
            if stream.write_all(&head).is_err() {
                return;
            }
            let _ = dribbling.send(());
            for _ in 0..200 {
                if stream.write_all(b"\0").is_err() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let sense = ProbeSense::new(addr, "secret", CapturePolicySnapshot::default(), &driver)
            .with_image_timeout(Duration::from_millis(80));
        let started = Instant::now();
        let mut steps = Vec::new();
        let (packet, looked) = sense
            .capture_scene(&mut || Some(clip()), &mut |s| steps.push(s))
            .into_parts();

        assert!(
            observed.recv_timeout(Duration::from_millis(200)).is_ok(),
            "the fetch opened its own connection and the server dribbled on it"
        );
        assert!(
            started.elapsed() < Duration::from_millis(600),
            "a dribbling image is cut at the fetch deadline: {:?}",
            started.elapsed()
        );
        assert!(steps.contains(&"probe_fetch_image"), "{steps:?}");
        assert!(steps.contains(&"degrade_local"), "{steps:?}");
        assert!(looked.is_some());
        assert!(packet.recent_activity.is_some());
    }

    #[test]
    fn a_probe_that_cannot_sense_degrades() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order.clone());
        let sense = ProbeSense::new(
            start_sensing(SensingService::unsensing()),
            "secret",
            CapturePolicySnapshot::default(),
            &driver,
        );
        let taken = order.clone();
        let mut steps = Vec::new();
        let (packet, looked) = sense
            .capture_scene(
                &mut || {
                    taken.lock().unwrap().push("snapshot");
                    Some(clip())
                },
                &mut |s| steps.push(s),
            )
            .into_parts();

        assert!(steps.contains(&"degrade_local"), "{steps:?}");
        assert!(looked.is_some());
        assert_eq!(order.lock().unwrap().as_slice(), ["snapshot", "capture"]);
        assert!(packet.recent_activity.is_some());
    }

    #[test]
    fn a_panicking_probe_degrades_and_keeps_serving() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order.clone());
        let sense = ProbeSense::new(
            start_sensing(SensingService::new(|_, _| panic!("the sensors blew up"))),
            "secret",
            CapturePolicySnapshot::default(),
            &driver,
        );
        let taken = order.clone();
        let mut steps = Vec::new();
        let (packet, looked) = sense
            .capture_scene(
                &mut || {
                    taken.lock().unwrap().push("snapshot");
                    Some(clip())
                },
                &mut |s| steps.push(s),
            )
            .into_parts();

        assert!(steps.contains(&"degrade_local"), "{steps:?}");
        assert!(looked.is_some());
        assert_eq!(order.lock().unwrap().as_slice(), ["snapshot", "capture"]);
        assert!(packet.recent_activity.is_some());
    }

    #[test]
    fn an_impossibly_large_image_degrades_without_buffering_it() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order.clone());
        let sense = ProbeSense::new(
            start_sensing(
                SensingService::new(|request, _| {
                    let mut response = frozen(request, payload(true));
                    let image = response.payload.image.as_mut().expect("the fixture image");
                    image.media.size_bytes = u64::MAX;
                    response
                })
                .with_image(&[0xFF, 0xD8, 0xFF]),
            ),
            "secret",
            CapturePolicySnapshot::default(),
            &driver,
        );
        let taken = order.clone();
        let mut steps = Vec::new();
        let (packet, looked) = sense
            .capture_scene(
                &mut || {
                    taken.lock().unwrap().push("snapshot");
                    Some(clip())
                },
                &mut |s| steps.push(s),
            )
            .into_parts();

        assert!(steps.contains(&"degrade_local"), "{steps:?}");
        assert!(looked.is_some());
        assert_eq!(
            order.lock().unwrap().as_slice(),
            ["snapshot", "capture"],
            "the local sensors took the look instead"
        );
        assert_eq!(packet.app_name, None, "the probe look was not used");
    }

    #[test]
    fn a_paused_refusal_is_not_bypassed_locally() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order.clone());
        let sense = ProbeSense::new(
            start_sensing(SensingService::new(|request, _| FreezeResponse {
                request_id: request.request_id.clone(),
                payload: ContextPayload::default(),
                screen: None,
                issues: vec![Issue::new(
                    IssueKind::PermissionDenied,
                    "capture is paused while Secure Input is active",
                )],
                live: None,
                screenshot_display: None,
            })),
            "secret",
            CapturePolicySnapshot::default(),
            &driver,
        );
        let scene = sense.capture_scene(
            &mut || panic!("a refusal must not take a local look"),
            &mut |_| {},
        );
        assert!(
            scene.refused,
            "a refusal is reported as one, so the caller skips its body reads too"
        );
        let (packet, looked) = scene.into_parts();

        assert!(looked.is_none());
        assert!(packet.app_name.is_none());
        assert!(packet.screenshot_jpeg.is_none());
        assert_eq!(
            packet.capture_issues,
            ["capture is paused while Secure Input is active"]
        );
        assert_eq!(
            driver.focus_reads.load(Ordering::SeqCst),
            0,
            "the local driver was never read"
        );
    }

    #[test]
    fn a_stale_revision_refusal_is_not_bypassed_locally() {
        let driver = FakeDriver::new(Arc::new(Mutex::new(Vec::new())));
        let sense = ProbeSense::new(
            start_sensing(SensingService::new(|request, _| FreezeResponse {
                request_id: request.request_id.clone(),
                payload: ContextPayload::default(),
                screen: None,
                issues: vec![Issue::new(
                    IssueKind::Expired,
                    "the capture policy revision is stale",
                )],
                live: None,
                screenshot_display: None,
            })),
            "secret",
            CapturePolicySnapshot {
                allow: vec![],
                revision: 3,
                respect_pause: true,
            },
            &driver,
        );
        let scene = sense.capture_scene(&mut || Some(clip()), &mut |_| {});
        assert!(
            scene.refused,
            "a stale policy is a refusal, not an empty look"
        );
        let (packet, looked) = scene.into_parts();

        assert!(looked.is_none());
        assert_eq!(
            packet.capture_issues,
            ["the capture policy revision is stale"]
        );
        assert_eq!(driver.focus_reads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_probes_binding_reaches_the_scene() {
        // #418: the Probe sampled the focus before the panel appeared. Its binding must survive
        // the round trip so the readers can bind their read to the same window.
        let driver = FakeDriver::new(Arc::new(Mutex::new(Vec::new())));
        let sense = ProbeSense::new(
            start_sensing(SensingService::new(|request, _| FreezeResponse {
                live: Some(contracts::LiveTarget {
                    app_id: Some("app.example".into()),
                    pid: 77,
                    window: Some(9),
                    process_started_at: Some(5),
                }),
                ..frozen(request, payload(false))
            })),
            "secret",
            CapturePolicySnapshot::default(),
            &driver,
        );
        let scene = sense.capture_scene(&mut || Some(clip()), &mut |_| {});
        let live = scene.live.as_ref().expect("the Probe's binding");
        assert_eq!(live.app_id.as_deref(), Some("app.example"));
        assert_eq!(live.pid, 77);
        assert_eq!(live.window, Some(WindowId(9)));
        assert_eq!(live.process_started_at, Some(5));
    }

    #[test]
    fn a_lost_image_degrades_to_the_local_look() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let driver = FakeDriver::new(order.clone());
        // The freeze names an image the service cannot serve: the bytes expired in between.
        let sense = ProbeSense::new(
            start_sensing(SensingService::new(|request, _| {
                frozen(request, payload(true))
            })),
            "secret",
            CapturePolicySnapshot::default(),
            &driver,
        );
        let taken = order.clone();
        let mut steps = Vec::new();
        let (packet, looked) = sense
            .capture_scene(
                &mut || {
                    taken.lock().unwrap().push("snapshot");
                    Some(clip())
                },
                &mut |s| steps.push(s),
            )
            .into_parts();

        assert!(steps.contains(&"probe_fetch_image"), "{steps:?}");
        assert!(steps.contains(&"degrade_local"), "{steps:?}");
        assert!(looked.is_some());
        assert_eq!(
            order.lock().unwrap().as_slice(),
            ["snapshot", "capture"],
            "the local sensors took the look instead"
        );
        assert_eq!(packet.app_name, None, "the probe look was not used");
        assert!(packet.recent_activity.is_some());
    }
}
