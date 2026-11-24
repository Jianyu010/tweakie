//! The Probe's loopback IPC (#194): speaks the `contracts::ProbeMessage` schema over
//! `127.0.0.1` TCP as length-prefixed serde_json frames (4-byte big-endian length, UTF-8 JSON).
//! One thread per connection and one per request, so a panic or hang inside one capture never
//! takes the accept loop or the other connections down — the daemon keeps serving. Everything
//! request-shaped is answered; heartbeats are one-way liveness and get no frame.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::time::{Duration, SystemTime};

use common::Cancel;
use contracts::{
    Capabilities, ContextPayload, FetchMediaRequest, FreezeRequest, FreezeResponse,
    GetCapabilitiesRequest, Issue, IssueKind, LeaseId, MediaChunk, MediaId, ObservationEvent,
    ObservationId, ObserveRequest, ObserveResponse, PrivacyPolicy, ProbeMessage, ProbeSessionId,
    ProbeTrigger, SubscribeRequest,
};
use rules::DebounceRules;

use crate::connector::{Connector, Decision, HighCost};
use crate::ports::MediaRead;
use crate::readers::reader_block;

/// A fetch response that carries no bytes and ends the transfer, with the reason.
fn chunk_without_bytes(request: &FetchMediaRequest, issue: Issue) -> ProbeMessage {
    ProbeMessage::MediaChunk(MediaChunk {
        request_id: request.request_id.clone(),
        media_id: request.media_id.clone(),
        offset: request.offset,
        bytes: Vec::new(),
        total_len: 0,
        eof: true,
        issues: vec![issue],
    })
}

/// A fetch response that carries no bytes and ends the transfer, keeping the store's issue kinds:
/// a wrong-range request is a `Failed`, not an expired item.
fn chunk_with_issues(request: &FetchMediaRequest, issues: Vec<Issue>) -> ProbeMessage {
    ProbeMessage::MediaChunk(MediaChunk {
        request_id: request.request_id.clone(),
        media_id: request.media_id.clone(),
        offset: request.offset,
        bytes: Vec::new(),
        total_len: 0,
        eof: true,
        issues,
    })
}

/// An unknown or expired item is always `Expired`, even when the store reported a plainer
/// failure; the caller cannot distinguish "never existed" from "already reclaimed". A backend
/// that cannot serve fetch at all keeps its `Unsupported`/`PermissionDenied` diagnosis instead of
/// looking like a normal TTL loss.
fn expired_chunk(request: &FetchMediaRequest, issues: Vec<Issue>) -> ProbeMessage {
    let issues = if issues.is_empty() {
        vec![Issue::new(
            IssueKind::Expired,
            format!("ephemeral media {} is no longer held", request.media_id),
        )]
    } else {
        issues
            .into_iter()
            .map(|issue| match issue.kind {
                IssueKind::Expired | IssueKind::Failed => Issue {
                    kind: IssueKind::Expired,
                    ..issue
                },
                _ => issue,
            })
            .collect()
    };
    chunk_with_issues(request, issues)
}

/// The answer a Probe that cannot sense gives: the look was not taken, and nothing was read.
fn unsupported_freeze(request: &FreezeRequest) -> FreezeResponse {
    FreezeResponse {
        request_id: request.request_id.clone(),
        payload: ContextPayload::default(),
        screen: None,
        issues: vec![Issue::new(
            IssueKind::Unsupported,
            "this Probe cannot freeze the senses",
        )],
    }
}

/// Compare the per-launch token without an early exit on the first differing byte.
fn tokens_match(expected: &str, presented: &str) -> bool {
    let expected = expected.as_bytes();
    let presented = presented.as_bytes();
    expected.len() == presented.len()
        && expected
            .iter()
            .zip(presented)
            .fold(0u8, |different, (a, b)| different | (a ^ b))
            == 0
}

/// Frames longer than this are a bug or an attack on the loopback link; the connection is dropped.
const MAX_FRAME_BYTES: u32 = 32 * 1024 * 1024;

/// The largest raw media chunk a fetch response carries. Base64 inflates it by a third, still
/// far below [`MAX_FRAME_BYTES`].
pub const MAX_MEDIA_CHUNK_BYTES: u32 = 4 * 1024 * 1024;

/// How long a fetched item stays protected from eviction when a reader abandons it mid-fetch.
const MEDIA_LEASE_TTL: Duration = Duration::from_secs(300);

/// At most this many observations stay replayable in the log; the oldest are evicted and a
/// subscriber resuming behind the retained range is told its cursor was lost.
const LOG_CAP: usize = 1024;

/// What a Probe process provides; the daemon owns admission, ordering and liveness around it.
/// The implementor runs one capture and must honour `cancel` and the request's deadline.
pub trait ProbeService: Send + Sync + 'static {
    fn capabilities(&self, request: &GetCapabilitiesRequest) -> Capabilities;

    /// Run the capture for a request the Connector admitted. `observation_id` is the dedup key
    /// to stamp on the event; `cancel` trips when a matching `Cancel` message arrives;
    /// `high_cost` is the lease verdict at admission — a paused lease must not run video or
    /// OCR. The daemon drops the result and reports why when the deadline passes while this
    /// runs.
    fn capture(
        &self,
        request: &ObserveRequest,
        observation_id: &ObservationId,
        cancel: &Cancel,
        high_cost: HighCost,
    ) -> ObserveResponse;

    /// Takes one frozen look (spec §6) after the daemon authenticated the request. The service
    /// applies `request.policy` before reading any pixel or body text and refuses a stale
    /// revision. The default cannot sense and reports `Unsupported`.
    fn freeze(&self, request: &FreezeRequest, _now: SystemTime) -> FreezeResponse {
        unsupported_freeze(request)
    }

    /// Whether this service serves `Freeze`. The daemon advertises the capability only when this
    /// is true and a launch token is configured, so a client never sends a freeze this process
    /// would answer with `Unsupported`.
    fn supports_freeze(&self) -> bool {
        false
    }

    /// Reads up to `max_bytes` of an ephemeral item at `offset`. The default service cannot read
    /// back what it stored and reports `Unsupported`.
    fn read_media(
        &self,
        id: &MediaId,
        offset: u64,
        max_bytes: usize,
        now: SystemTime,
    ) -> (Option<MediaRead>, Vec<Issue>) {
        let _ = (id, offset, max_bytes, now);
        (
            None,
            vec![Issue::new(
                IssueKind::Unsupported,
                "this Probe cannot read ephemeral media back",
            )],
        )
    }

    /// Takes the lease a fetch holds while it reads an item. The default refuses.
    fn lease_media(
        &self,
        id: &MediaId,
        now: SystemTime,
        ttl: Duration,
    ) -> (Option<LeaseId>, Vec<Issue>) {
        let _ = (id, now, ttl);
        (
            None,
            vec![Issue::new(
                IssueKind::Unsupported,
                "this Probe cannot lease ephemeral media for fetching",
            )],
        )
    }

    /// Releases a fetch lease; a service that cannot lease has nothing to release.
    fn release_media(&self, lease: &LeaseId) -> Vec<Issue> {
        let _ = lease;
        Vec::new()
    }
}

/// Completed observations in cursor order; a reconnecting subscriber replays from here.
/// Bounded to the last [`LOG_CAP`] events; `dropped_before` is the first cursor still retained.
#[derive(Default)]
struct EventLog {
    events: Vec<ObservationEvent>,
    next_cursor: u64,
    dropped_before: u64,
}

impl EventLog {
    /// Assign the next stream cursor and remember the event, evicting the oldest past the cap.
    fn publish(&mut self, mut event: ObservationEvent) -> ObservationEvent {
        event.cursor = self.next_cursor;
        self.next_cursor += 1;
        self.events.push(event.clone());
        while self.events.len() > LOG_CAP {
            let evicted = self.events.remove(0);
            self.dropped_before = evicted.cursor + 1;
        }
        event
    }

    /// What a (re)subscriber with this cursor and filter has not seen yet, and whether its
    /// cursor fell behind the retained range (the first replayed event then carries the note).
    /// `cursor + 1` saturates so a hostile `u64::MAX` replays nothing instead of panicking.
    fn replay(
        &self,
        resume_cursor: Option<u64>,
        session: &ProbeSessionId,
        triggers: &[ProbeTrigger],
    ) -> (Vec<ObservationEvent>, bool) {
        let after = resume_cursor
            .map_or(0, |cursor| cursor.saturating_add(1))
            .max(self.dropped_before);
        let lost =
            resume_cursor.is_some_and(|cursor| cursor.saturating_add(1) < self.dropped_before);
        let mut missed: Vec<ObservationEvent> = self
            .events
            .iter()
            .filter(|event| event.cursor >= after && matches_filter(event, session, triggers))
            .cloned()
            .collect();
        if lost && let Some(first) = missed.first_mut() {
            first.issues.push(Issue::new(
                IssueKind::Expired,
                format!(
                    "events before cursor {} were evicted from the log; replay starts at cursor {}",
                    self.dropped_before.saturating_sub(1),
                    self.dropped_before
                ),
            ));
        }
        (missed, lost)
    }

    /// The last cursor the log has assigned, or `None` while the log is empty. `None` is
    /// distinct from cursor 0: with an empty log nothing has been delivered or replayed yet,
    /// so the first published event (cursor 0) must not be dropped as a duplicate.
    fn high_water(&self) -> Option<u64> {
        self.next_cursor.checked_sub(1)
    }
}

/// One live subscription: events for one session and trigger set, pumped to its connection.
/// The channel is bounded: a subscriber that stops reading is unregistered (its client can
/// resubscribe from its last cursor) instead of growing the daemon's memory without limit.
const SUBSCRIPTION_QUEUE: usize = 1024;

struct Subscription {
    id: u64,
    owner: u64,
    session: ProbeSessionId,
    triggers: Vec<ProbeTrigger>,
    policy: PrivacyPolicy,
    sender: mpsc::SyncSender<ObservationEvent>,
}

fn matches_filter(
    event: &ObservationEvent,
    session: &ProbeSessionId,
    triggers: &[ProbeTrigger],
) -> bool {
    event.session_id == *session && (triggers.is_empty() || triggers.contains(&event.trigger))
}

/// Narrow one event to what the subscriber's own policy permits: the producing Observe already
/// applied its policy, but a subscriber may deny more (apps) or ask for less (URLs, selection).
fn sanitize_event(mut event: ObservationEvent, policy: &PrivacyPolicy) -> ObservationEvent {
    // A subscriber may deny more apps than the producer did. Reader content is opaque, so the
    // block's `app.id` line is the only identity to match; without it the item is left alone.
    event
        .bundle
        .evidence
        .retain(|item| !reader_evidence_is_denied(item, policy));
    for item in &mut event.bundle.evidence {
        let contracts::EvidenceContent::Text(text) = &mut item.content else {
            continue;
        };
        if let Some((metadata, body)) = reader_block(text) {
            // A reader block is metadata plus an opaque content window. Filtering it line by
            // line would corrupt the body (page text can contain "url: " or "---"), so only the
            // block's own fields are narrowed and the body is copied untouched.
            let (metadata, withheld_locator) = sanitize_reader_metadata(metadata, policy);
            *text = format!("{metadata}---\n{body}");
            if withheld_locator {
                item.provenance.source = None;
            }
            continue;
        }
        let denied = &policy.denied_apps;
        let keep: Vec<&str> = text
            .lines()
            .filter(|line| {
                if let Some(app) = line.strip_prefix("focus: ")
                    && denied.iter().any(|denied| app.starts_with(denied.as_str()))
                {
                    return false;
                }
                if line.starts_with("url: ") && !policy.include_urls {
                    return false;
                }
                if line.starts_with("selection changed") && !policy.include_selection {
                    return false;
                }
                true
            })
            .collect();
        *text = keep.join("\n");
    }
    event
}

/// Whether the subscriber's own `denied_apps` list names the app whose content a reader block
/// carries. The whole evidence item is then dropped, content window included.
fn reader_evidence_is_denied(item: &contracts::Evidence, policy: &PrivacyPolicy) -> bool {
    let contracts::EvidenceContent::Text(text) = &item.content else {
        return false;
    };
    let Some((metadata, _)) = reader_block(text) else {
        return false;
    };
    let app = metadata
        .lines()
        .find_map(|line| line.strip_prefix("app.id: "))
        .map(str::trim)
        .filter(|app| !app.is_empty());
    app.is_some_and(|app| {
        policy.denied_apps.iter().any(|denied| {
            let denied = denied.trim();
            !denied.is_empty() && app.eq_ignore_ascii_case(denied)
        })
    })
}

/// Drop the locator value of a URL reader and the selection field when the subscriber's policy
/// asks for neither. Returns the narrowed block and whether a URL locator was withheld, so
/// `provenance.source` (which repeats the locator) is cleared too.
fn sanitize_reader_metadata(metadata: &str, policy: &PrivacyPolicy) -> (String, bool) {
    let withholds_url =
        !policy.include_urls && metadata.lines().any(|line| line == "locator.type: url");
    let mut kept = String::with_capacity(metadata.len());
    for line in metadata.lines() {
        if withholds_url && line.starts_with("locator.value:") {
            continue;
        }
        if !policy.include_selection && line.starts_with("attention.selection:") {
            continue;
        }
        kept.push_str(line);
        kept.push('\n');
    }
    (kept, withholds_url)
}

/// The Probe over loopback TCP. `S` is the capture implementation the process injects; the
/// daemon adds the protocol, the Connector's lifecycle gates and the subscription stream.
pub struct ProbeDaemon<S: ProbeService> {
    service: Arc<S>,
    connector: Mutex<Connector>,
    log: Mutex<EventLog>,
    subscriptions: Mutex<Vec<Subscription>>,
    next_subscription: Mutex<u64>,
    next_connection: AtomicU64,
    /// Events buffered per live subscription before the subscriber is treated as stuck and
    /// unregistered; small in tests.
    subscription_queue: usize,
    /// Fetch support is off until the launcher supplies a token; without it the daemon neither
    /// advertises nor serves fetch, so an older or unconfigured peer never sees the path.
    media_fetch: Option<MediaFetch>,
    /// The per-launch bearer for `Freeze`. Absent means every freeze is refused.
    freeze_token: Option<String>,
}

struct MediaFetch {
    token: String,
    max_chunk_bytes: u32,
}

/// Per-connection fetch leases. Dropping the guard releases whatever a fetch still held when the
/// peer hung up, so an abandoned reader cannot pin memory until the lease TTL expires.
struct MediaLeases<'a, S: ProbeService> {
    service: &'a S,
    leases: HashMap<MediaId, LeaseId>,
}

impl<S: ProbeService> Drop for MediaLeases<'_, S> {
    fn drop(&mut self) {
        for lease in self.leases.values() {
            let _ = self.service.release_media(lease);
        }
    }
}

impl<S: ProbeService> ProbeDaemon<S> {
    pub fn new(service: S, debounce: DebounceRules) -> Self {
        Self {
            service: Arc::new(service),
            connector: Mutex::new(Connector::new(debounce)),
            log: Mutex::new(EventLog::default()),
            subscriptions: Mutex::new(Vec::new()),
            next_subscription: Mutex::new(0),
            next_connection: AtomicU64::new(0),
            subscription_queue: SUBSCRIPTION_QUEUE,
            media_fetch: None,
            freeze_token: None,
        }
    }

    /// Enables the `Freeze` guard with a per-launch bearer. An unauthenticated request must never
    /// be accepted; without a token here every freeze is refused. The capability is advertised
    /// only when the service also senses.
    pub fn with_freeze(mut self, token: impl Into<String>) -> Self {
        let token = token.into();
        if !token.is_empty() {
            self.freeze_token = Some(token);
        }
        self
    }

    /// Enables `FetchMedia` with a per-launch bearer token. The launcher generates the token and
    /// delivers it out of band (an environment variable, not argv, so it does not appear in the
    /// process list); the daemon never logs it. `max_chunk_bytes` is capped at
    /// [`MAX_MEDIA_CHUNK_BYTES`], and zero means that cap rather than a one-byte chunk.
    pub fn with_media_fetch(mut self, token: impl Into<String>, max_chunk_bytes: u32) -> Self {
        let token = token.into();
        if !token.is_empty() {
            let max_chunk_bytes = if max_chunk_bytes == 0 {
                MAX_MEDIA_CHUNK_BYTES
            } else {
                max_chunk_bytes.min(MAX_MEDIA_CHUNK_BYTES)
            };
            self.media_fetch = Some(MediaFetch {
                token,
                max_chunk_bytes,
            });
        }
        self
    }

    /// Answer requests until the process is signalled. The default SIGTERM/SIGINT disposition
    /// terminates the process, which is the daemon's stop condition.
    pub fn run(self: Arc<Self>, listener: TcpListener) -> ! {
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    let daemon = self.clone();
                    std::thread::spawn(move || {
                        let _ = daemon.serve_connection(stream);
                    });
                }
                Err(_) => continue,
            }
        }
        std::process::abort();
    }

    /// Handle one connection: read frames, dispatch each to its own thread, answer on the
    /// shared writer. Returns when the peer hangs up or the stream breaks; every subscription
    /// this connection owned is then unregistered, so an abandoned subscriber leaks nothing.
    fn serve_connection(self: &Arc<Self>, stream: TcpStream) -> io::Result<()> {
        let connection = self.next_connection.fetch_add(1, Ordering::SeqCst);
        let result = self.serve_connection_inner(connection, stream);
        self.subscriptions
            .lock()
            .unwrap()
            .retain(|sub| sub.owner != connection);
        result
    }

    fn serve_connection_inner(
        self: &Arc<Self>,
        connection: u64,
        stream: TcpStream,
    ) -> io::Result<()> {
        let mut reader = stream.try_clone()?;
        let writer = Arc::new(Mutex::new(stream));
        let mut media_leases = MediaLeases {
            service: self.service.as_ref(),
            leases: HashMap::new(),
        };
        loop {
            let Some(message) = read_frame(&mut reader)? else {
                return Ok(());
            };
            match message {
                ProbeMessage::GetCapabilities(request) => {
                    let mut capabilities = self.service.capabilities(&request);
                    // The transport, not the capture service, owns fetch availability: it is on
                    // only when a token was configured and is within the chunk cap.
                    match &self.media_fetch {
                        Some(fetch) => {
                            capabilities.media_fetch = true;
                            capabilities.max_media_chunk_bytes = fetch.max_chunk_bytes;
                        }
                        None => {
                            capabilities.media_fetch = false;
                            capabilities.max_media_chunk_bytes = 0;
                        }
                    }
                    // Same rule for Freeze: only a daemon that minted a freeze token and a
                    // service that can sense accepts the message, and only then advertises it. A
                    // client that does not see the flag never sends a frame this Probe would
                    // answer with `Unsupported`.
                    capabilities.freeze =
                        self.freeze_token.is_some() && self.service.supports_freeze();
                    write_frame(&writer, &ProbeMessage::Capabilities(capabilities))?;
                }
                ProbeMessage::FetchMedia(request) => {
                    self.handle_fetch(request, &mut media_leases.leases, &writer)?;
                }
                ProbeMessage::Observe(request) => {
                    let daemon = self.clone();
                    let writer = writer.clone();
                    // Per-request isolation: a capture that panics or hangs costs this response,
                    // never the accept loop or the other connections.
                    std::thread::spawn(move || daemon.handle_observe(request, writer));
                }
                ProbeMessage::Subscribe(request) => {
                    self.handle_subscribe(connection, request, writer.clone())?;
                }
                ProbeMessage::Cancel(request) => {
                    let cancelled = self.connector.lock().unwrap().cancel(&request.target);
                    write_frame(
                        &writer,
                        &ProbeMessage::Cancelled(contracts::Cancelled {
                            request_id: request.request_id,
                            cancelled,
                        }),
                    )?;
                }
                ProbeMessage::Heartbeat(beat) => {
                    let mut connector = self.connector.lock().unwrap();
                    connector.heartbeat(&beat);
                    connector.sweep_leases(beat.sent_at);
                }
                // Freeze is authenticated here; an authorized look runs off the connection
                // thread like an Observe, so a slow or panicking sensor costs this response and
                // never the accept loop. No token (or one this launch did not mint) is refused
                // before the service sees anything.
                ProbeMessage::Freeze(request) => {
                    let authorized = self
                        .freeze_token
                        .as_deref()
                        .is_some_and(|expected| tokens_match(expected, &request.token));
                    if authorized {
                        let daemon = self.clone();
                        let writer = writer.clone();
                        std::thread::spawn(move || daemon.handle_freeze(request, writer));
                    } else {
                        write_frame(
                            &writer,
                            &ProbeMessage::Frozen(Box::new(FreezeResponse {
                                request_id: request.request_id,
                                payload: ContextPayload::default(),
                                screen: None,
                                // An authentication failure is operational, not a policy
                                // decision: the client must fall back to its local sensors
                                // rather than show an empty look.
                                issues: vec![Issue::new(
                                    IssueKind::Failed,
                                    "freeze requires the daemon's bearer token",
                                )],
                            })),
                        )?;
                    }
                }
                // Responses and observations are never requests; a peer sending them is ignored.
                ProbeMessage::Capabilities(_)
                | ProbeMessage::ObserveResponse(_)
                | ProbeMessage::Observation(_)
                | ProbeMessage::Cancelled(_)
                | ProbeMessage::MediaChunk(_)
                | ProbeMessage::Presence(_)
                | ProbeMessage::Frozen(_) => {}
            }
        }
    }

    /// Serve one bounded media chunk. The first chunk for an id takes a lease; EOF or a failure
    /// releases it, and a connection that disappears releases it through [`MediaLeases`].
    fn handle_fetch(
        &self,
        request: FetchMediaRequest,
        leases: &mut HashMap<MediaId, LeaseId>,
        writer: &Arc<Mutex<TcpStream>>,
    ) -> io::Result<()> {
        let Some(fetch) = &self.media_fetch else {
            let issue = Issue::new(IssueKind::PermissionDenied, "media fetch is not enabled");
            return write_frame(writer, &chunk_without_bytes(&request, issue));
        };
        if !tokens_match(&fetch.token, &request.token) {
            let issue = Issue::new(
                IssueKind::PermissionDenied,
                "media fetch requires the daemon's bearer token",
            );
            return write_frame(writer, &chunk_without_bytes(&request, issue));
        }
        let now = SystemTime::now();
        let max_bytes = usize::try_from(request.max_bytes.min(fetch.max_chunk_bytes).max(1))
            .unwrap_or(usize::MAX);
        let lease = match leases.get(&request.media_id) {
            Some(lease) => lease.clone(),
            None => {
                let (lease, issues) =
                    self.service
                        .lease_media(&request.media_id, now, MEDIA_LEASE_TTL);
                let Some(lease) = lease else {
                    return write_frame(writer, &expired_chunk(&request, issues));
                };
                leases.insert(request.media_id.clone(), lease.clone());
                lease
            }
        };
        let (read, issues) =
            self.service
                .read_media(&request.media_id, request.offset, max_bytes, now);
        let Some(read) = read else {
            leases.remove(&request.media_id);
            let _ = self.service.release_media(&lease);
            // Keep the store's own diagnosis: an out-of-range request is `Failed`, not an expired
            // item, so the consumer does not mistake its own offset bug for normal TTL loss.
            let issues = if issues.is_empty() {
                vec![Issue::new(
                    IssueKind::Failed,
                    "the store could not read the requested range",
                )]
            } else {
                issues
            };
            return write_frame(writer, &chunk_with_issues(&request, issues));
        };
        let eof = request.offset.saturating_add(read.bytes.len() as u64) >= read.total_len;
        if eof {
            leases.remove(&request.media_id);
            let _ = self.service.release_media(&lease);
        }
        let chunk = MediaChunk {
            request_id: request.request_id,
            media_id: request.media_id,
            offset: request.offset,
            bytes: read.bytes,
            total_len: read.total_len,
            eof,
            issues,
        };
        write_frame(writer, &ProbeMessage::MediaChunk(chunk))
    }

    /// Gate one Observe, run its capture off the connection thread, then publish and answer.
    /// A capture that panics answers with a `Failed` note instead of taking the connection down.
    fn handle_observe(self: &Arc<Self>, request: ObserveRequest, writer: Arc<Mutex<TcpStream>>) {
        let decision = self
            .connector
            .lock()
            .unwrap()
            .admit(&request, SystemTime::now());
        let response = match decision {
            Decision::Capture {
                observation_id,
                cancel,
                slot: _,
                token_id,
            } => {
                let service = self.service.clone();
                let high_cost = self
                    .connector
                    .lock()
                    .unwrap()
                    .high_cost(&request.session_id, SystemTime::now());
                let captured = catch_unwind(AssertUnwindSafe(|| {
                    service.capture(&request, &observation_id, &cancel, high_cost)
                }));
                self.connector
                    .lock()
                    .unwrap()
                    .finish(&request.request_id, token_id);
                match captured {
                    Ok(mut response) => {
                        let finished_at = SystemTime::now();
                        if let Some(deadline) = request.deadline
                            && finished_at >= deadline
                        {
                            // Never answer stale: the capture's result is dropped and the
                            // client is told why.
                            response.observation.bundle = Default::default();
                            response.observation.media = Vec::new();
                            response.observation.issues = vec![Issue::new(
                                IssueKind::Expired,
                                "deadline passed before capture completed; dropped the stale result",
                            )];
                            response.issues = response.observation.issues.clone();
                        }
                        let event = response.observation.clone();
                        // Only a real, finished observation is remembered and streamed: a
                        // cancelled, failed or deadline-dropped result is answered to its
                        // caller but never published or cached. Either way the in-flight
                        // slot settles, so redelivery waiters always wake.
                        let publishable = !event.observation_id.is_empty()
                            && event
                                .issues
                                .iter()
                                .chain(response.issues.iter())
                                .all(|issue| {
                                    !matches!(
                                        issue.kind,
                                        IssueKind::Expired
                                            | IssueKind::Cancelled
                                            | IssueKind::Failed
                                    )
                                });
                        self.connector
                            .lock()
                            .unwrap()
                            .finish_capture(&observation_id, &event);
                        if publishable {
                            self.publish(event);
                        }
                        response
                    }
                    Err(_) => {
                        let issue = Issue::new(
                            IssueKind::Failed,
                            "capture panicked; the daemon is unaffected",
                        );
                        // Wake any redelivery waiters with the failure too.
                        let mut failed = event_stub(&request, observation_id.clone());
                        failed.issues = vec![issue.clone()];
                        self.connector
                            .lock()
                            .unwrap()
                            .finish_capture(&observation_id, &failed);
                        empty_response(&request, issue.clone(), issue)
                    }
                }
            }
            Decision::InFlight(slot) => ObserveResponse {
                request_id: request.request_id,
                session_id: request.session_id,
                observation: slot.wait(),
                issues: vec![],
            },
            Decision::Cached(event) => ObserveResponse {
                request_id: request.request_id,
                session_id: request.session_id,
                observation: *event,
                issues: vec![],
            },
            Decision::Debounced => {
                let issue = Issue::new(
                    IssueKind::Unsupported,
                    format!("{:?} debounced within its quiet window", request.trigger),
                );
                empty_response(&request, issue.clone(), issue)
            }
            Decision::Expired(issue) => empty_response(&request, issue.clone(), issue),
        };
        let _ = write_frame(&writer, &ProbeMessage::ObserveResponse(response));
    }

    /// Run one authenticated freeze off the connection thread and answer with its metadata. A
    /// sensor that panics becomes a `Failed` note: the connection and the daemon keep serving.
    fn handle_freeze(self: &Arc<Self>, request: FreezeRequest, writer: Arc<Mutex<TcpStream>>) {
        let request_id = request.request_id.clone();
        let frozen = catch_unwind(AssertUnwindSafe(|| {
            self.service.freeze(&request, SystemTime::now())
        }));
        let mut response = match frozen {
            Ok(response) => response,
            Err(_) => FreezeResponse {
                request_id: request_id.clone(),
                payload: ContextPayload::default(),
                screen: None,
                issues: vec![Issue::new(
                    IssueKind::Failed,
                    "freeze panicked; the daemon is unaffected",
                )],
            },
        };
        // The response is correlated by the request id, never by whatever a service put there.
        response.request_id = request_id;
        let _ = write_frame(&writer, &ProbeMessage::Frozen(Box::new(response)));
    }

    /// Replay what the cursor missed, then stream matching observations until the peer leaves.
    /// The snapshot and the registration are one critical section (log, then subscriptions —
    /// the order publish uses), so an observation published during setup is either in the
    /// replay or fanned out live, never lost and never duplicated; the pump drops anything at
    /// or below the snapshot's high-water mark, which covers the same event appearing in both.
    fn handle_subscribe(
        self: &Arc<Self>,
        connection: u64,
        request: SubscribeRequest,
        writer: Arc<Mutex<TcpStream>>,
    ) -> io::Result<()> {
        let (sender, receiver) = mpsc::sync_channel(self.subscription_queue);
        let policy = request.privacy_policy.clone();
        let (missed, subscription_id, high_water) = {
            let log = self.log.lock().unwrap();
            let (missed, _) = log.replay(
                request.resume_cursor,
                &request.session_id,
                &request.triggers,
            );
            let high_water = log.high_water();
            let mut subscriptions = self.subscriptions.lock().unwrap();
            let id = {
                let mut next = self.next_subscription.lock().unwrap();
                let id = *next;
                *next += 1;
                id
            };
            subscriptions.push(Subscription {
                id,
                owner: connection,
                session: request.session_id,
                triggers: request.triggers,
                policy: request.privacy_policy,
                sender: sender.clone(),
            });
            (missed, id, high_water)
        };

        // The pump waits on this barrier until the replay is on the wire, so live frames can
        // never overtake replayed ones on this connection.
        let replay_done = Arc::new(Barrier::new(2));
        let daemon = self.clone();
        let pump_writer = writer.clone();
        let pump_replay_done = replay_done.clone();
        std::thread::spawn(move || {
            pump_replay_done.wait();
            let mut delivered: Option<u64> = high_water;
            while let Ok(event) = receiver.recv() {
                if delivered.is_some_and(|last| event.cursor <= last) {
                    continue;
                }
                let cursor = event.cursor;
                if write_frame(&pump_writer, &ProbeMessage::Observation(event)).is_err() {
                    break;
                }
                delivered = Some(cursor);
            }
            daemon
                .subscriptions
                .lock()
                .unwrap()
                .retain(|sub| sub.id != subscription_id);
        });

        let result = (|| {
            for event in missed {
                // A replay that cannot be written means the peer is gone; unregister below.
                // The subscriber's own policy narrows replayed events like live ones.
                write_frame(
                    &writer,
                    &ProbeMessage::Observation(sanitize_event(event, &policy)),
                )?;
            }
            Ok(())
        })();
        replay_done.wait();
        if let Err(error) = result {
            self.subscriptions
                .lock()
                .unwrap()
                .retain(|sub| sub.id != subscription_id);
            return Err(error);
        }
        Ok(())
    }

    /// Append to the log and fan out to every matching live subscription in one critical
    /// section (log, then subscriptions — the order `handle_subscribe` uses), so the cursor
    /// a subscriber sees never runs ahead of an earlier cursor it has not been sent yet.
    /// A subscriber whose bounded queue is full or dead is unregistered: its client resubmits
    /// with its last cursor instead of the daemon buffering without limit.
    fn publish(self: &Arc<Self>, event: ObservationEvent) {
        let stale = {
            let mut log = self.log.lock().unwrap();
            let broadcast = log.publish(event);
            let subscriptions = self.subscriptions.lock().unwrap();
            let mut stale = Vec::new();
            for sub in subscriptions.iter() {
                if matches_filter(&broadcast, &sub.session, &sub.triggers) {
                    match sub
                        .sender
                        .try_send(sanitize_event(broadcast.clone(), &sub.policy))
                    {
                        Ok(()) => {}
                        Err(mpsc::TrySendError::Full(_))
                        | Err(mpsc::TrySendError::Disconnected(_)) => stale.push(sub.id),
                    }
                }
            }
            stale
        };
        if !stale.is_empty() {
            self.subscriptions
                .lock()
                .unwrap()
                .retain(|sub| !stale.contains(&sub.id));
        }
    }
}

/// A blank observation for the request's shape, used for failure stubs.
fn event_stub(request: &ObserveRequest, observation_id: ObservationId) -> ObservationEvent {
    ObservationEvent {
        cursor: 0,
        observation_id,
        session_id: request.session_id.clone(),
        trigger: request.trigger,
        occurred_at: request.occurred_at,
        deadline: request.deadline,
        bundle: Default::default(),
        media: vec![],
        issues: vec![],
    }
}

/// An ObserveResponse that carries only the note: no bundle, no media, no stale data.
fn empty_response(
    request: &ObserveRequest,
    event_issue: Issue,
    response_issue: Issue,
) -> ObserveResponse {
    ObserveResponse {
        request_id: request.request_id.clone(),
        session_id: request.session_id.clone(),
        observation: ObservationEvent {
            issues: vec![event_issue],
            ..event_stub(request, String::new())
        },
        issues: vec![response_issue],
    }
}

/// Read one length-prefixed frame; `Ok(None)` on a clean EOF at a frame boundary.
pub fn read_frame(reader: &mut impl Read) -> io::Result<Option<ProbeMessage>> {
    let mut len = [0u8; 4];
    // Read the first byte alone so a clean close between frames is distinguishable from a
    // truncated frame: EOF before any byte is a hang-up, EOF mid-header is an error.
    match reader.read(&mut len[..1]) {
        Ok(0) => return Ok(None),
        Ok(1) => {}
        Ok(_) => unreachable!("a one-byte read returns at most one byte"),
        Err(error) => return Err(error),
    }
    reader.read_exact(&mut len[1..])?;
    let len = u32::from_be_bytes(len);
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame exceeds the 32 MiB cap",
        ));
    }
    let mut body = vec![0u8; len as usize];
    reader.read_exact(&mut body)?;
    let message: ProbeMessage = serde_json::from_slice(&body).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bad frame json: {error}"),
        )
    })?;
    Ok(Some(message))
}

/// Write one length-prefixed frame.
pub fn write_frame(writer: &Arc<Mutex<TcpStream>>, message: &ProbeMessage) -> io::Result<()> {
    let body = serde_json::to_vec(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    let mut frame = Vec::with_capacity(body.len() + 4);
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    writer.lock().unwrap().write_all(&frame)
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread::sleep;
    use std::time::{Duration, UNIX_EPOCH};

    use contracts::{
        Budget, CancelTarget, Capabilities, CaptureKind, GetCapabilitiesRequest, Heartbeat,
        ObserveRequest, PrivacyPolicy, ProbeTrigger, SideEffect, SubscribeRequest, Tier,
        ToolManifest,
    };
    use protocols::api::{
        Reader, ReaderContext, ReaderFailure, ReaderKind, ReaderLocator, ReaderRegistry,
        ReaderReport,
    };

    use super::*;

    /// A service whose capture behaviour each test defines as a closure. It also holds a small
    /// in-memory media map and lease set for the fetch tests.
    struct FakeService {
        capture: Box<CaptureFn>,
        freeze: Option<Box<FreezeFn>>,
        media: Mutex<HashMap<MediaId, Vec<u8>>>,
        leases: Mutex<HashMap<String, MediaId>>,
        next_lease: AtomicU64,
    }

    type CaptureFn =
        dyn Fn(&ObserveRequest, &ObservationId, &Cancel, HighCost) -> ObserveResponse + Send + Sync;
    type FreezeFn = dyn Fn(&FreezeRequest, SystemTime) -> FreezeResponse + Send + Sync;

    impl FakeService {
        fn new(
            capture: impl Fn(&ObserveRequest, &ObservationId, &Cancel, HighCost) -> ObserveResponse
            + Send
            + Sync
            + 'static,
        ) -> Self {
            Self {
                capture: Box::new(capture),
                freeze: None,
                media: Mutex::new(HashMap::new()),
                leases: Mutex::new(HashMap::new()),
                next_lease: AtomicU64::new(0),
            }
        }

        /// Serves `Freeze` with `freeze`, as a sensing service would.
        fn with_freeze(
            mut self,
            freeze: impl Fn(&FreezeRequest, SystemTime) -> FreezeResponse + Send + Sync + 'static,
        ) -> Self {
            self.freeze = Some(Box::new(freeze));
            self
        }

        fn store_media(&self, id: &str, bytes: &[u8]) {
            self.media.lock().unwrap().insert(id.into(), bytes.to_vec());
        }

        /// Models an item whose TTL or eviction reclaims it between two chunks.
        fn expire_media(&self, id: &str) {
            self.media.lock().unwrap().remove(id);
        }

        fn held_leases(&self) -> usize {
            self.leases.lock().unwrap().len()
        }

        /// One capture per call, with the given trigger stamped on a marker event.
        fn counting(trigger: ProbeTrigger) -> (Arc<Self>, Arc<AtomicUsize>) {
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = calls.clone();
            let service = Arc::new(Self::new(move |request, observation_id, _, _| {
                seen.fetch_add(1, Ordering::SeqCst);
                ObserveResponse {
                    request_id: request.request_id.clone(),
                    session_id: request.session_id.clone(),
                    observation: ObservationEvent {
                        cursor: 0,
                        observation_id: observation_id.clone(),
                        session_id: request.session_id.clone(),
                        trigger,
                        occurred_at: request.occurred_at,
                        deadline: request.deadline,
                        bundle: Default::default(),
                        media: vec![],
                        issues: vec![],
                    },
                    issues: vec![],
                }
            }));
            (service, calls)
        }
    }

    impl ProbeService for Arc<FakeService> {
        fn capabilities(&self, request: &GetCapabilitiesRequest) -> Capabilities {
            Capabilities {
                request_id: request.request_id.clone(),
                protocol_version: contracts::PROTOCOL_VERSION,
                captures: vec![CaptureKind::Screenshot, CaptureKind::Video],
                max_video_duration_secs: crate::connector::MAX_VIDEO_DURATION_SECS,
                max_screenshot_age_mins: crate::connector::MAX_SCREENSHOT_AGE_MINS,
                media_fetch: false,
                max_media_chunk_bytes: 0,
                freeze: false,
                issues: vec![],
            }
        }

        fn capture(
            &self,
            request: &ObserveRequest,
            observation_id: &ObservationId,
            cancel: &Cancel,
            high_cost: HighCost,
        ) -> ObserveResponse {
            (self.capture)(request, observation_id, cancel, high_cost)
        }

        fn freeze(&self, request: &FreezeRequest, now: SystemTime) -> FreezeResponse {
            match &self.freeze {
                Some(freeze) => freeze(request, now),
                None => unsupported_freeze(request),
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
            let media = self.media.lock().unwrap();
            let Some(bytes) = media.get(id) else {
                return (
                    None,
                    vec![Issue::new(IssueKind::Expired, format!("no media {id}"))],
                );
            };
            let start = usize::try_from(offset).unwrap_or(usize::MAX);
            if start > bytes.len() {
                return (
                    None,
                    vec![Issue::new(IssueKind::Failed, "offset past the item")],
                );
            }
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
            if !self.media.lock().unwrap().contains_key(id) {
                return (
                    None,
                    vec![Issue::new(IssueKind::Expired, format!("no media {id}"))],
                );
            }
            let lease = LeaseId(format!(
                "lease-{}",
                self.next_lease.fetch_add(1, Ordering::SeqCst)
            ));
            self.leases
                .lock()
                .unwrap()
                .insert(lease.0.clone(), id.clone());
            (Some(lease), vec![])
        }

        fn release_media(&self, lease: &LeaseId) -> Vec<Issue> {
            self.leases.lock().unwrap().remove(&lease.0);
            vec![]
        }
    }

    /// Bind a daemon on a loopback port and serve it; also hand the tests the daemon so
    /// they can inspect its log and subscriptions deterministically.
    fn start(service: Arc<FakeService>) -> (SocketAddr, Arc<ProbeDaemon<Arc<FakeService>>>) {
        let daemon = Arc::new(ProbeDaemon::new(service, DebounceRules::default()));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let running = daemon.clone();
        std::thread::spawn(move || running.run(listener));
        (addr, daemon)
    }

    /// A service that keeps the trait's default read/lease methods, i.e. a backend the fetch path
    /// cannot actually serve.
    struct NoMediaService;

    impl ProbeService for NoMediaService {
        fn capabilities(&self, request: &GetCapabilitiesRequest) -> Capabilities {
            Capabilities {
                request_id: request.request_id.clone(),
                protocol_version: contracts::PROTOCOL_VERSION,
                captures: vec![CaptureKind::Screenshot],
                max_video_duration_secs: crate::connector::MAX_VIDEO_DURATION_SECS,
                max_screenshot_age_mins: crate::connector::MAX_SCREENSHOT_AGE_MINS,
                media_fetch: false,
                max_media_chunk_bytes: 0,
                freeze: false,
                issues: vec![],
            }
        }

        fn capture(
            &self,
            request: &ObserveRequest,
            observation_id: &ObservationId,
            _cancel: &Cancel,
            _high_cost: HighCost,
        ) -> ObserveResponse {
            ObserveResponse {
                request_id: request.request_id.clone(),
                session_id: request.session_id.clone(),
                observation: ObservationEvent {
                    cursor: 0,
                    observation_id: observation_id.clone(),
                    session_id: request.session_id.clone(),
                    trigger: ProbeTrigger::Explicit,
                    occurred_at: request.occurred_at,
                    deadline: request.deadline,
                    bundle: Default::default(),
                    media: vec![],
                    issues: vec![],
                },
                issues: vec![],
            }
        }
    }

    fn start_fetch(service: Arc<FakeService>, token: &str, max_chunk: u32) -> SocketAddr {
        let daemon = Arc::new(
            ProbeDaemon::new(service, DebounceRules::default()).with_media_fetch(token, max_chunk),
        );
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || daemon.run(listener));
        addr
    }

    /// A daemon whose service senses: a freeze is answered with a marker screen and no issues.
    fn start_freeze(token: &str) -> SocketAddr {
        let service = Arc::new(
            FakeService::new(|_, _, _, _| panic!("a freeze must not run a capture")).with_freeze(
                |request, _| FreezeResponse {
                    request_id: request.request_id.clone(),
                    payload: ContextPayload::default(),
                    screen: Some(contracts::ScreenMeta {
                        display: 2,
                        width: 800,
                        height: 600,
                    }),
                    issues: vec![],
                },
            ),
        );
        let daemon =
            Arc::new(ProbeDaemon::new(service, DebounceRules::default()).with_freeze(token));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || daemon.run(listener));
        addr
    }

    /// A daemon with a launch token but a service that cannot sense.
    fn start_freeze_unsensing(token: &str) -> SocketAddr {
        let (service, _) = FakeService::counting(ProbeTrigger::Explicit);
        let daemon =
            Arc::new(ProbeDaemon::new(service, DebounceRules::default()).with_freeze(token));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || daemon.run(listener));
        addr
    }

    fn freeze(addr: SocketAddr, token: &str) -> contracts::FreezeResponse {
        let mut client = Client::connect(addr);
        client.send(&ProbeMessage::Freeze(contracts::FreezeRequest {
            request_id: "f".into(),
            token: token.into(),
            policy: contracts::CapturePolicySnapshot::default(),
        }));
        match client.recv() {
            ProbeMessage::Frozen(response) => *response,
            other => panic!("expected Frozen, got {other:?}"),
        }
    }

    #[test]
    fn a_freeze_without_the_launch_token_is_refused() {
        let response = freeze(start_freeze("secret"), "");
        // Failed, not PermissionDenied: a client that cannot authenticate must degrade to its
        // local sensors instead of treating the answer as a policy refusal.
        assert_eq!(response.issues[0].kind, IssueKind::Failed);
        assert_eq!(
            response.issues[0].message,
            "freeze requires the daemon's bearer token"
        );
        assert!(response.payload.reader.is_none());
        assert!(response.payload.image.is_none());
    }

    #[test]
    fn a_freeze_with_the_wrong_token_is_refused() {
        let response = freeze(start_freeze_unsensing("secret"), "not-the-token");
        assert_eq!(response.issues[0].kind, IssueKind::Failed);
    }

    #[test]
    fn an_authorized_freeze_is_answered_by_the_service() {
        let response = freeze(start_freeze("secret"), "secret");
        assert!(response.issues.is_empty(), "{:?}", response.issues);
        assert_eq!(
            response.request_id, "f",
            "the daemon correlates the response"
        );
        assert_eq!(
            response.screen,
            Some(contracts::ScreenMeta {
                display: 2,
                width: 800,
                height: 600,
            })
        );
    }

    #[test]
    fn an_authorized_freeze_a_service_cannot_take_says_unsupported() {
        let response = freeze(start_freeze_unsensing("secret"), "secret");
        assert_eq!(response.issues[0].kind, IssueKind::Unsupported);
        assert_eq!(
            response.issues[0].message,
            "this Probe cannot freeze the senses"
        );
        assert!(response.payload.reader.is_none());
    }

    #[test]
    fn a_freeze_that_panics_answers_failed_and_the_daemon_keeps_serving() {
        let service = Arc::new(
            FakeService::new(|_, _, _, _| panic!("a freeze must not run a capture"))
                .with_freeze(|_, _| panic!("sensor crash")),
        );
        let daemon =
            Arc::new(ProbeDaemon::new(service, DebounceRules::default()).with_freeze("secret"));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || daemon.run(listener));

        let first = freeze(addr, "secret");
        assert_eq!(first.issues[0].kind, IssueKind::Failed);
        assert_eq!(first.request_id, "f");
        let second = freeze(addr, "secret");
        assert_eq!(
            second.issues[0].kind,
            IssueKind::Failed,
            "the daemon answered another freeze after the panic"
        );
    }

    #[test]
    fn a_freeze_frame_that_omits_the_token_and_policy_is_refused_not_dropped() {
        let mut client = Client::connect(start_freeze("secret"));
        client.send_raw(r#"{"type":"freeze","request_id":"f"}"#);
        match client.recv() {
            ProbeMessage::Frozen(response) => {
                assert_eq!(response.request_id, "f");
                assert_eq!(response.issues[0].kind, IssueKind::Failed);
            }
            other => panic!("expected Frozen, got {other:?}"),
        }
    }

    #[test]
    fn freeze_is_advertised_only_when_the_token_and_a_sensing_service_are_present() {
        let (service, _) = FakeService::counting(ProbeTrigger::Explicit);
        assert!(
            !capabilities(start(service).0).freeze,
            "no token, no freeze"
        );
        assert!(
            !capabilities(start_freeze_unsensing("secret")).freeze,
            "a token alone must not advertise a look this service cannot take"
        );
        assert!(capabilities(start_freeze("secret")).freeze);
    }

    fn capabilities(addr: SocketAddr) -> Capabilities {
        let mut client = Client::connect(addr);
        client.send(&ProbeMessage::GetCapabilities(GetCapabilitiesRequest {
            request_id: "c".into(),
            protocol_version: contracts::PROTOCOL_VERSION,
        }));
        match client.recv() {
            ProbeMessage::Capabilities(capabilities) => capabilities,
            other => panic!("expected Capabilities, got {other:?}"),
        }
    }

    fn fetch_chunk(
        addr: SocketAddr,
        token: &str,
        id: &str,
        offset: u64,
        max_bytes: u32,
    ) -> MediaChunk {
        let mut client = Client::connect(addr);
        client.send(&ProbeMessage::FetchMedia(FetchMediaRequest {
            request_id: "f".into(),
            media_id: id.into(),
            offset,
            max_bytes,
            token: token.into(),
        }));
        match client.recv() {
            ProbeMessage::MediaChunk(chunk) => chunk,
            other => panic!("expected MediaChunk, got {other:?}"),
        }
    }

    #[test]
    fn a_chunked_fetch_reassembles_the_bytes_and_releases_its_lease() {
        let (service, _) = FakeService::counting(ProbeTrigger::Explicit);
        let payload: Vec<u8> = (0..3000).map(|byte| byte as u8).collect();
        service.store_media("m-1", &payload);
        let addr = start_fetch(service.clone(), "secret", 1024);
        let mut client = Client::connect(addr);
        client.send(&ProbeMessage::GetCapabilities(GetCapabilitiesRequest {
            request_id: "c".into(),
            protocol_version: contracts::PROTOCOL_VERSION,
        }));
        let ProbeMessage::Capabilities(capabilities) = client.recv() else {
            panic!("expected Capabilities");
        };
        assert!(capabilities.media_fetch);
        assert_eq!(capabilities.max_media_chunk_bytes, 1024);

        let mut assembled = Vec::new();
        loop {
            client.send(&ProbeMessage::FetchMedia(FetchMediaRequest {
                request_id: "f".into(),
                media_id: "m-1".into(),
                offset: assembled.len() as u64,
                // A larger request is clamped to the advertised cap.
                max_bytes: u32::MAX,
                token: "secret".into(),
            }));
            let ProbeMessage::MediaChunk(chunk) = client.recv() else {
                panic!("expected MediaChunk");
            };
            assert!(chunk.issues.is_empty(), "{:?}", chunk.issues);
            assert!(chunk.bytes.len() <= 1024, "the chunk cap was honoured");
            assert_eq!(chunk.total_len, payload.len() as u64);
            assembled.extend_from_slice(&chunk.bytes);
            if chunk.eof {
                break;
            }
        }
        assert_eq!(assembled, payload, "the chunks reassemble the item");
        assert_eq!(service.held_leases(), 0, "EOF released the fetch lease");
    }

    #[test]
    fn a_fetch_without_a_valid_token_is_refused() {
        let (service, _) = FakeService::counting(ProbeTrigger::Explicit);
        service.store_media("m-1", b"pixels");
        let addr = start_fetch(service.clone(), "secret", 1024);

        for token in ["", "wrong"] {
            let chunk = fetch_chunk(addr, token, "m-1", 0, 1024);
            assert!(chunk.bytes.is_empty(), "no bytes for {token:?}");
            assert!(chunk.eof);
            assert!(
                chunk
                    .issues
                    .iter()
                    .any(|issue| issue.kind == IssueKind::PermissionDenied),
                "{:?}",
                chunk.issues
            );
        }
        assert_eq!(service.held_leases(), 0, "a refused fetch takes no lease");
    }

    #[test]
    fn an_unknown_item_is_expired_and_a_connection_close_releases_the_lease() {
        let (service, _) = FakeService::counting(ProbeTrigger::Explicit);
        service.store_media("m-1", &[7u8; 2048]);
        let addr = start_fetch(service.clone(), "secret", 1024);

        let unknown = fetch_chunk(addr, "secret", "m-404", 0, 1024);
        assert!(unknown.bytes.is_empty());
        assert!(unknown.eof);
        assert!(
            unknown
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Expired),
            "{:?}",
            unknown.issues
        );

        let mut client = Client::connect(addr);
        client.send(&ProbeMessage::FetchMedia(FetchMediaRequest {
            request_id: "f".into(),
            media_id: "m-1".into(),
            offset: 0,
            max_bytes: 1024,
            token: "secret".into(),
        }));
        let ProbeMessage::MediaChunk(chunk) = client.recv() else {
            panic!("expected MediaChunk");
        };
        assert!(!chunk.eof);
        assert_eq!(service.held_leases(), 1, "a mid-fetch item is leased");
        drop(client);
        for _ in 0..100 {
            if service.held_leases() == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            service.held_leases(),
            0,
            "the closed connection released it"
        );
    }

    #[test]
    fn an_item_that_expires_mid_fetch_answers_expired_and_releases_the_lease() {
        let (service, _) = FakeService::counting(ProbeTrigger::Explicit);
        service.store_media("m-1", &[7u8; 2048]);
        let addr = start_fetch(service.clone(), "secret", 1024);
        let mut client = Client::connect(addr);

        client.send(&ProbeMessage::FetchMedia(FetchMediaRequest {
            request_id: "f1".into(),
            media_id: "m-1".into(),
            offset: 0,
            max_bytes: 1024,
            token: "secret".into(),
        }));
        let ProbeMessage::MediaChunk(first) = client.recv() else {
            panic!("expected MediaChunk");
        };
        assert_eq!(first.bytes.len(), 1024);
        assert!(!first.eof);
        assert_eq!(service.held_leases(), 1);

        service.expire_media("m-1");
        client.send(&ProbeMessage::FetchMedia(FetchMediaRequest {
            request_id: "f2".into(),
            media_id: "m-1".into(),
            offset: 1024,
            max_bytes: 1024,
            token: "secret".into(),
        }));
        let ProbeMessage::MediaChunk(second) = client.recv() else {
            panic!("expected MediaChunk");
        };
        assert!(second.bytes.is_empty(), "no bytes after expiry");
        assert!(second.eof);
        assert!(
            second
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Expired),
            "{:?}",
            second.issues
        );
        assert_eq!(service.held_leases(), 0, "the failed chunk released it");
    }

    #[test]
    fn a_wrong_range_keeps_its_failed_kind_instead_of_looking_expired() {
        let (service, _) = FakeService::counting(ProbeTrigger::Explicit);
        service.store_media("m-1", b"pixels");
        let addr = start_fetch(service.clone(), "secret", 1024);

        let chunk = fetch_chunk(addr, "secret", "m-1", 99, 1024);
        assert!(chunk.bytes.is_empty());
        assert!(chunk.eof);
        assert_eq!(
            chunk.issues.first().map(|issue| issue.kind),
            Some(IssueKind::Failed),
            "{:?}",
            chunk.issues
        );
        assert_eq!(service.held_leases(), 0, "the failed chunk released it");
    }

    #[test]
    fn a_backend_without_media_support_keeps_its_unsupported_diagnosis() {
        let daemon = Arc::new(
            ProbeDaemon::new(NoMediaService, DebounceRules::default())
                .with_media_fetch("secret", 1024),
        );
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || daemon.run(listener));

        let chunk = fetch_chunk(addr, "secret", "m-1", 0, 1024);
        assert!(chunk.bytes.is_empty());
        assert_eq!(
            chunk.issues.first().map(|issue| issue.kind),
            Some(IssueKind::Unsupported),
            "{:?}",
            chunk.issues
        );
    }

    #[test]
    fn a_zero_chunk_setting_means_the_configured_cap_not_one_byte() {
        let (service, _) = FakeService::counting(ProbeTrigger::Explicit);
        let daemon = Arc::new(
            ProbeDaemon::new(service, DebounceRules::default()).with_media_fetch("secret", 0),
        );
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || daemon.run(listener));

        let mut client = Client::connect(addr);
        client.send(&ProbeMessage::GetCapabilities(GetCapabilitiesRequest {
            request_id: "c".into(),
            protocol_version: contracts::PROTOCOL_VERSION,
        }));
        let ProbeMessage::Capabilities(capabilities) = client.recv() else {
            panic!("expected Capabilities");
        };
        assert!(capabilities.media_fetch);
        assert_eq!(capabilities.max_media_chunk_bytes, MAX_MEDIA_CHUNK_BYTES);
    }

    #[test]
    fn fetch_is_not_advertised_without_a_launch_token() {
        let (service, _) = FakeService::counting(ProbeTrigger::Explicit);
        service.store_media("m-1", b"pixels");
        let (addr, _) = start(service.clone());
        let mut client = Client::connect(addr);
        client.send(&ProbeMessage::GetCapabilities(GetCapabilitiesRequest {
            request_id: "c".into(),
            protocol_version: contracts::PROTOCOL_VERSION,
        }));
        let ProbeMessage::Capabilities(capabilities) = client.recv() else {
            panic!("expected Capabilities");
        };
        assert!(!capabilities.media_fetch);
        assert_eq!(capabilities.max_media_chunk_bytes, 0);

        let chunk = fetch_chunk(addr, "secret", "m-1", 0, 1024);
        assert!(chunk.bytes.is_empty());
        assert!(
            chunk
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::PermissionDenied)
        );
    }

    struct Client {
        writer: Arc<Mutex<TcpStream>>,
        reader: TcpStream,
    }

    impl Client {
        fn connect(addr: SocketAddr) -> Self {
            let stream = TcpStream::connect(addr).unwrap();
            Client {
                writer: Arc::new(Mutex::new(stream.try_clone().unwrap())),
                reader: stream,
            }
        }

        fn send(&self, message: &ProbeMessage) {
            write_frame(&self.writer, message).unwrap();
        }

        /// Write a frame the typed sender cannot produce, e.g. one a peer built leniently.
        fn send_raw(&self, json: &str) {
            let body = json.as_bytes();
            let mut frame = Vec::with_capacity(body.len() + 4);
            frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
            frame.extend_from_slice(body);
            self.writer.lock().unwrap().write_all(&frame).unwrap();
        }

        fn recv(&mut self) -> ProbeMessage {
            read_frame(&mut self.reader).unwrap().unwrap()
        }
    }

    fn observe(session: &str, request_id: &str, trigger: ProbeTrigger) -> ObserveRequest {
        observe_at(session, request_id, trigger, 1_000)
    }

    fn observe_at(
        session: &str,
        request_id: &str,
        trigger: ProbeTrigger,
        at_secs: u64,
    ) -> ObserveRequest {
        ObserveRequest {
            request_id: request_id.into(),
            session_id: session.into(),
            trigger,
            occurred_at: UNIX_EPOCH + Duration::from_secs(at_secs),
            deadline: None,
            budget: Budget::default(),
            privacy_policy: PrivacyPolicy::default(),
            video_enabled: false,
            video_duration_secs: 0,
            screenshot_duration_mins: 10,
        }
    }

    fn unwrap_observe(message: ProbeMessage) -> ObserveResponse {
        match message {
            ProbeMessage::ObserveResponse(response) => response,
            other => panic!("expected ObserveResponse, got {other:?}"),
        }
    }

    /// A reader that claims every context, so an admitted capture proves the reader ran even
    /// though the unsupported test driver has no focused app to read.
    struct CountingReader {
        calls: Arc<AtomicUsize>,
    }

    impl Reader for CountingReader {
        fn manifest(&self) -> ToolManifest {
            ToolManifest {
                name: "pdf_reader".into(),
                description: "counting reader".into(),
                input_schema: serde_json::json!({}),
                tier: Tier::Text,
                side_effect: SideEffect::ReadsUserState,
            }
        }

        fn kind(&self) -> ReaderKind {
            ReaderKind::Pdf
        }

        fn applies(&self, _: &ReaderContext) -> bool {
            true
        }

        fn read(
            &self,
            _: &ReaderContext,
            _: Budget,
            _: &Cancel,
        ) -> Result<ReaderReport, ReaderFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(
                ReaderReport::new(ReaderKind::Pdf, ReaderLocator::file("C:\\docs\\paper.pdf"))
                    .content_window("page 1", 1024),
            )
        }
    }

    /// A daemon service that runs the production reader seam, so a test can tell whether a
    /// dropped request ever reached a reader.
    fn reader_service() -> (Arc<FakeService>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let registry = ReaderRegistry::new(vec![Arc::new(CountingReader {
            calls: calls.clone(),
        })]);
        let service = Arc::new(FakeService::new(
            move |request, observation_id, cancel, _| {
                let extracted = crate::readers::capture_readers(
                    &registry,
                    &driver::UnsupportedDriver,
                    request,
                    cancel,
                );
                ObserveResponse {
                    request_id: request.request_id.clone(),
                    session_id: request.session_id.clone(),
                    observation: ObservationEvent {
                        cursor: 0,
                        observation_id: observation_id.clone(),
                        session_id: request.session_id.clone(),
                        trigger: request.trigger,
                        occurred_at: request.occurred_at,
                        deadline: request.deadline,
                        bundle: contracts::ContextBundle {
                            evidence: extracted.evidence,
                            ..Default::default()
                        },
                        media: vec![],
                        issues: extracted.issues,
                    },
                    issues: vec![],
                }
            },
        ));
        (service, calls)
    }

    fn dropped(response: &ObserveResponse) -> bool {
        response
            .observation
            .issues
            .iter()
            .any(|issue| issue.kind == IssueKind::Expired || issue.message.contains("debounced"))
    }

    #[test]
    fn capabilities_and_observe_round_trip_over_loopback() {
        let (service, calls) = FakeService::counting(ProbeTrigger::Hotkey);
        let mut client = Client::connect(start(service).0);
        client.send(&ProbeMessage::GetCapabilities(GetCapabilitiesRequest {
            request_id: "c1".into(),
            protocol_version: contracts::PROTOCOL_VERSION,
        }));
        match client.recv() {
            ProbeMessage::Capabilities(capabilities) => {
                assert_eq!(capabilities.request_id, "c1");
                assert!(capabilities.captures.contains(&CaptureKind::Video));
            }
            other => panic!("expected Capabilities, got {other:?}"),
        }

        client.send(&ProbeMessage::Observe(observe(
            "s",
            "o1",
            ProbeTrigger::Hotkey,
        )));
        let response = unwrap_observe(client.recv());
        assert_eq!(response.request_id, "o1");
        assert_eq!(response.observation.trigger, ProbeTrigger::Hotkey);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_redelivered_observe_is_answered_from_cache_not_re_captured() {
        let (service, calls) = FakeService::counting(ProbeTrigger::SelectionStable);
        let mut client = Client::connect(start(service).0);
        let request = observe("s", "o1", ProbeTrigger::SelectionStable);
        client.send(&ProbeMessage::Observe(request.clone()));
        let first = unwrap_observe(client.recv());
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let mut redelivery = request.clone();
        redelivery.request_id = "o2".into();
        client.send(&ProbeMessage::Observe(redelivery));
        let second = unwrap_observe(client.recv());
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no second capture");
        assert_eq!(
            second.observation.observation_id, first.observation.observation_id,
            "the cached event answers the redelivery"
        );
    }

    #[test]
    fn cancel_trips_the_in_flight_capture() {
        let service = Arc::new(FakeService::new(|request, observation_id, cancel, _| {
            while !cancel.is_cancelled() {
                sleep(Duration::from_millis(5));
            }
            ObserveResponse {
                request_id: request.request_id.clone(),
                session_id: request.session_id.clone(),
                observation: ObservationEvent {
                    cursor: 0,
                    observation_id: observation_id.clone(),
                    session_id: request.session_id.clone(),
                    trigger: request.trigger,
                    occurred_at: request.occurred_at,
                    deadline: request.deadline,
                    bundle: Default::default(),
                    media: vec![],
                    issues: vec![Issue::new(IssueKind::Cancelled, "cancelled by the caller")],
                },
                issues: vec![],
            }
        }));
        let mut client = Client::connect(start(service).0);
        client.send(&ProbeMessage::Observe(observe(
            "s",
            "slow",
            ProbeTrigger::Hotkey,
        )));
        // Cancel and admission race on separate threads: resend the cancel until the gate
        // reports it actually tripped the in-flight request's token, then read the response.
        loop {
            client.send(&ProbeMessage::Cancel(contracts::CancelRequest {
                request_id: "c1".into(),
                target: CancelTarget::Request("slow".into()),
            }));
            match client.recv() {
                ProbeMessage::Cancelled(cancelled) if cancelled.cancelled == ["slow"] => break,
                _ => continue,
            }
        }
        let mut response = client.recv();
        while !matches!(response, ProbeMessage::ObserveResponse(_)) {
            response = client.recv();
        }
        let response = unwrap_observe(response);
        assert_eq!(
            response.observation.issues[0].kind,
            IssueKind::Cancelled,
            "the capture stopped early and said why"
        );
    }

    #[test]
    fn a_panicking_capture_answers_failed_and_the_daemon_keeps_serving() {
        let service = Arc::new(FakeService::new(|request, _, _, _| {
            if request.request_id == "boom" {
                panic!("the capture blew up");
            }
            ObserveResponse {
                request_id: request.request_id.clone(),
                session_id: request.session_id.clone(),
                observation: ObservationEvent {
                    cursor: 0,
                    observation_id: String::new(),
                    session_id: request.session_id.clone(),
                    trigger: request.trigger,
                    occurred_at: request.occurred_at,
                    deadline: request.deadline,
                    bundle: Default::default(),
                    media: vec![],
                    issues: vec![],
                },
                issues: vec![],
            }
        }));
        let mut client = Client::connect(start(service).0);
        client.send(&ProbeMessage::Observe(observe(
            "s",
            "boom",
            ProbeTrigger::Hotkey,
        )));
        let response = unwrap_observe(client.recv());
        assert_eq!(response.issues[0].kind, IssueKind::Failed);
        assert!(response.issues[0].message.contains("panicked"));

        // The same connection still gets answers: crash isolation, not connection death.
        client.send(&ProbeMessage::Observe(observe(
            "s",
            "fine",
            ProbeTrigger::Hotkey,
        )));
        let response = unwrap_observe(client.recv());
        assert!(response.issues.is_empty(), "{:?}", response.issues);
    }

    #[test]
    fn a_deadline_passed_mid_capture_drops_the_stale_result() {
        let service = Arc::new(FakeService::new(|request, observation_id, _, _| {
            sleep(Duration::from_millis(60));
            ObserveResponse {
                request_id: request.request_id.clone(),
                session_id: request.session_id.clone(),
                observation: ObservationEvent {
                    cursor: 0,
                    observation_id: observation_id.clone(),
                    session_id: request.session_id.clone(),
                    trigger: request.trigger,
                    occurred_at: request.occurred_at,
                    deadline: request.deadline,
                    bundle: Default::default(),
                    media: vec![],
                    issues: vec![],
                },
                issues: vec![],
            }
        }));
        let mut client = Client::connect(start(service).0);
        let mut request = observe("s", "o1", ProbeTrigger::Hotkey);
        request.deadline = Some(SystemTime::now() + Duration::from_millis(20));
        client.send(&ProbeMessage::Observe(request));
        let response = unwrap_observe(client.recv());
        assert_eq!(response.issues[0].kind, IssueKind::Expired);
        assert!(
            response.observation.bundle.evidence.is_empty()
                && response.observation.media.is_empty(),
            "the stale result is dropped, never answered"
        );
    }

    #[test]
    fn subscribe_replays_only_newer_events_then_streams_live_ones() {
        let (service, _) = FakeService::counting(ProbeTrigger::Hotkey);
        let addr = start(service).0;
        let mut publisher = Client::connect(addr);

        publisher.send(&ProbeMessage::Observe(observe(
            "s",
            "o1",
            ProbeTrigger::Hotkey,
        )));
        unwrap_observe(publisher.recv());
        publisher.send(&ProbeMessage::Observe(observe_at(
            "s",
            "o2",
            ProbeTrigger::Hotkey,
            1_001,
        )));
        unwrap_observe(publisher.recv());

        // A fresh subscriber with no cursor replays the whole stream: cursors 0 and 1. (A
        // response's own observation carries cursor 0 — it is not part of a subscription.)
        let mut fresh = Client::connect(addr);
        fresh.send(&ProbeMessage::Subscribe(SubscribeRequest {
            request_id: "sub-a".into(),
            session_id: "s".into(),
            resume_cursor: None,
            triggers: vec![],
            privacy_policy: PrivacyPolicy::default(),
        }));
        for want in 0..=1u64 {
            match fresh.recv() {
                ProbeMessage::Observation(event) => assert_eq!(event.cursor, want),
                other => panic!("expected the replayed event {want}, got {other:?}"),
            }
        }

        // A reconnecting subscriber resuming after cursor 0 sees only what came later.
        let mut resumed = Client::connect(addr);
        resumed.send(&ProbeMessage::Subscribe(SubscribeRequest {
            request_id: "sub-b".into(),
            session_id: "s".into(),
            resume_cursor: Some(0),
            triggers: vec![],
            privacy_policy: PrivacyPolicy::default(),
        }));
        match resumed.recv() {
            ProbeMessage::Observation(event) => assert_eq!(event.cursor, 1),
            other => panic!("expected only the newer event, got {other:?}"),
        }

        // A new observation on the session streams live to every subscriber.
        publisher.send(&ProbeMessage::Observe(observe_at(
            "s",
            "o3",
            ProbeTrigger::Hotkey,
            1_002,
        )));
        unwrap_observe(publisher.recv());
        for subscriber in [&mut fresh, &mut resumed] {
            match subscriber.recv() {
                ProbeMessage::Observation(event) => assert_eq!(event.cursor, 2),
                other => panic!("expected the live event, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_redelivery_mid_capture_waits_and_shares_the_single_result() {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let service = Arc::new(FakeService::new(move |request, observation_id, _, _| {
            seen.fetch_add(1, Ordering::SeqCst);
            sleep(Duration::from_millis(40));
            ObserveResponse {
                request_id: request.request_id.clone(),
                session_id: request.session_id.clone(),
                observation: ObservationEvent {
                    cursor: 0,
                    observation_id: observation_id.clone(),
                    session_id: request.session_id.clone(),
                    trigger: request.trigger,
                    occurred_at: request.occurred_at,
                    deadline: request.deadline,
                    bundle: Default::default(),
                    media: vec![],
                    issues: vec![],
                },
                issues: vec![],
            }
        }));
        let mut client = Client::connect(start(service).0);
        let request = observe("s", "r1", ProbeTrigger::Hotkey);
        client.send(&ProbeMessage::Observe(request.clone()));
        let mut retry = request.clone();
        retry.request_id = "r2".into();
        client.send(&ProbeMessage::Observe(retry));

        let mut responses = Vec::new();
        while responses.len() < 2 {
            match client.recv() {
                ProbeMessage::ObserveResponse(response) => responses.push(response),
                other => panic!("expected ObserveResponse, got {other:?}"),
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1, "one capture serves both");
        assert_eq!(
            responses[0].observation.observation_id, responses[1].observation.observation_id,
            "the redelivery shares the in-flight result"
        );
    }

    #[test]
    fn a_cancelled_capture_is_never_published_or_cached() {
        let service = Arc::new(FakeService::new(|request, observation_id, cancel, _| {
            while !cancel.is_cancelled() {
                sleep(Duration::from_millis(5));
            }
            ObserveResponse {
                request_id: request.request_id.clone(),
                session_id: request.session_id.clone(),
                observation: ObservationEvent {
                    cursor: 0,
                    observation_id: observation_id.clone(),
                    session_id: request.session_id.clone(),
                    trigger: request.trigger,
                    occurred_at: request.occurred_at,
                    deadline: request.deadline,
                    bundle: Default::default(),
                    media: vec![],
                    issues: vec![Issue::new(IssueKind::Cancelled, "cancelled by the caller")],
                },
                issues: vec![],
            }
        }));
        let (addr, daemon) = start(service);
        let mut client = Client::connect(addr);
        client.send(&ProbeMessage::Observe(observe(
            "s",
            "slow",
            ProbeTrigger::Hotkey,
        )));
        loop {
            client.send(&ProbeMessage::Cancel(contracts::CancelRequest {
                request_id: "c1".into(),
                target: CancelTarget::Request("slow".into()),
            }));
            match client.recv() {
                ProbeMessage::Cancelled(cancelled) if cancelled.cancelled == ["slow"] => break,
                _ => continue,
            }
        }
        let mut response = client.recv();
        while !matches!(response, ProbeMessage::ObserveResponse(_)) {
            response = client.recv();
        }
        assert_eq!(
            unwrap_observe(response).observation.issues[0].kind,
            IssueKind::Cancelled
        );
        assert!(
            daemon.log.lock().unwrap().events.is_empty(),
            "a cancelled capture never becomes an Observation"
        );
    }

    #[test]
    fn the_log_is_bounded_and_an_old_resume_cursor_is_clamped_with_a_note() {
        let (service, _) = FakeService::counting(ProbeTrigger::Hotkey);
        let (addr, daemon) = start(service);
        let mut publisher = Client::connect(addr);
        for n in 0..(LOG_CAP + 10) {
            publisher.send(&ProbeMessage::Observe(observe_at(
                "s",
                &format!("o{n}"),
                ProbeTrigger::Hotkey,
                1_000 + n as u64,
            )));
            unwrap_observe(publisher.recv());
        }
        let dropped_before = {
            let log = daemon.log.lock().unwrap();
            assert_eq!(log.events.len(), LOG_CAP);
            assert!(log.dropped_before > 0, "the oldest events were evicted");
            log.dropped_before
        };

        // Resuming from before the retained range starts at the oldest kept cursor and says so.
        let mut subscriber = Client::connect(addr);
        subscriber.send(&ProbeMessage::Subscribe(SubscribeRequest {
            request_id: "sub".into(),
            session_id: "s".into(),
            resume_cursor: Some(0),
            triggers: vec![],
            privacy_policy: PrivacyPolicy::default(),
        }));
        match subscriber.recv() {
            ProbeMessage::Observation(event) => {
                assert_eq!(event.cursor, dropped_before);
                assert!(
                    event
                        .issues
                        .iter()
                        .any(|issue| issue.message.contains("evicted")),
                    "the clamp is announced on the first replayed event: {:?}",
                    event.issues
                );
            }
            other => panic!("expected a clamped replay, got {other:?}"),
        }
    }

    #[test]
    fn a_max_resume_cursor_replays_nothing_and_never_panics() {
        let (service, _) = FakeService::counting(ProbeTrigger::Hotkey);
        let addr = start(service).0;
        let mut client = Client::connect(addr);
        client.send(&ProbeMessage::Observe(observe(
            "s",
            "o1",
            ProbeTrigger::Hotkey,
        )));
        unwrap_observe(client.recv());
        client.send(&ProbeMessage::Subscribe(SubscribeRequest {
            request_id: "sub".into(),
            session_id: "s".into(),
            resume_cursor: Some(u64::MAX),
            triggers: vec![],
            privacy_policy: PrivacyPolicy::default(),
        }));
        // The subscribe wrote no replay frame, so the next frame is the capabilities answer.
        client.send(&ProbeMessage::GetCapabilities(GetCapabilitiesRequest {
            request_id: "c1".into(),
            protocol_version: contracts::PROTOCOL_VERSION,
        }));
        match client.recv() {
            ProbeMessage::Capabilities(_) => {}
            other => panic!("expected Capabilities, got {other:?}"),
        }
    }

    fn text_event_service() -> Arc<FakeService> {
        Arc::new(FakeService::new(|request, observation_id, _, _| {
            let text =
                "focus: BankApp\nfocus: Editor\nurl: https://a.test\nselection changed".to_string();
            ObserveResponse {
                request_id: request.request_id.clone(),
                session_id: request.session_id.clone(),
                observation: ObservationEvent {
                    cursor: 0,
                    observation_id: observation_id.clone(),
                    session_id: request.session_id.clone(),
                    trigger: request.trigger,
                    occurred_at: request.occurred_at,
                    deadline: request.deadline,
                    bundle: contracts::ContextBundle {
                        evidence: vec![contracts::Evidence {
                            handle: contracts::EvidenceHandle("probe-obs-text".into()),
                            tier: contracts::Tier::Text,
                            content: contracts::EvidenceContent::Text(text),
                            provenance: contracts::Provenance {
                                tool: "probe.context_extractor".into(),
                                source: None,
                                at: request.occurred_at,
                                method: contracts::CaptureMethod::Sensor,
                                confidence: contracts::Confidence::Medium,
                            },
                            trust: contracts::Trust::Untrusted,
                            redaction: contracts::Redaction {
                                status: contracts::RedactionStatus::None,
                            },
                            cost: Budget::default(),
                            estimate_tokens: None,
                        }],
                        return_tail: None,
                    },
                    media: vec![],
                    issues: vec![],
                },
                issues: vec![],
            }
        }))
    }

    #[test]
    fn a_subscriber_policy_narrows_reader_metadata_but_not_the_content_window() {
        // The body repeats the locator and the legacy markers on purpose: a reader's content is
        // opaque and must survive verbatim, even though the metadata fields around it do not.
        let text = format!(
            "schema: {}\nkind: webpage\nlocator.type: url\nlocator.value: https://secret.test/doc\n\
             locator.confidence: high\nattention.selection: private words\ncontent.freshness: live\n\
             content.origin: app-live\ncontent.position_alignment: same-source\ncontent.chars: 57\n\
             content.included_chars: 57\ncontent.truncated: false\n---\n\
             url: https://secret.test/doc\nselection changed\n---\nbody text\n",
            protocols::api::READER_BLOCK_SCHEMA
        );
        let event = ObservationEvent {
            cursor: 0,
            observation_id: "o1".into(),
            session_id: "s".into(),
            trigger: ProbeTrigger::Hotkey,
            occurred_at: UNIX_EPOCH,
            deadline: None,
            bundle: contracts::ContextBundle {
                evidence: vec![contracts::Evidence {
                    handle: contracts::EvidenceHandle("reader-0-webpage_reader".into()),
                    tier: contracts::Tier::Text,
                    content: contracts::EvidenceContent::Text(text),
                    provenance: contracts::Provenance {
                        tool: "webpage_reader".into(),
                        source: Some("https://secret.test/doc".into()),
                        at: UNIX_EPOCH,
                        method: contracts::CaptureMethod::Adapter,
                        confidence: contracts::Confidence::High,
                    },
                    trust: contracts::Trust::Untrusted,
                    redaction: contracts::Redaction {
                        status: contracts::RedactionStatus::None,
                    },
                    cost: Budget::default(),
                    estimate_tokens: None,
                }],
                return_tail: None,
            },
            media: vec![],
            issues: vec![],
        };
        let policy = PrivacyPolicy {
            include_urls: false,
            include_selection: false,
            ..PrivacyPolicy::default()
        };
        let sanitized = sanitize_event(event, &policy);
        let evidence = &sanitized.bundle.evidence[0];
        let contracts::EvidenceContent::Text(text) = &evidence.content else {
            panic!("expected text")
        };
        assert!(text.starts_with(&format!(
            "schema: {}\nkind: webpage\n",
            protocols::api::READER_BLOCK_SCHEMA
        )));
        let (metadata, body) = text.split_once("---\n").unwrap();
        assert!(!metadata.contains("locator.value"), "{metadata}");
        assert!(!metadata.contains("secret.test"), "{metadata}");
        assert!(!metadata.contains("attention.selection"), "{metadata}");
        assert!(!metadata.contains("private words"), "{metadata}");
        // The body keeps its own locator, legacy markers and a literal delimiter line.
        assert_eq!(
            body,
            "url: https://secret.test/doc\nselection changed\n---\nbody text\n"
        );
        assert_eq!(evidence.provenance.source, None);
    }

    /// One event with a single reader evidence item, for the subscriber sanitizer tests.
    fn reader_event(text: String, source: Option<&str>) -> ObservationEvent {
        ObservationEvent {
            cursor: 0,
            observation_id: "o1".into(),
            session_id: "s".into(),
            trigger: ProbeTrigger::Hotkey,
            occurred_at: UNIX_EPOCH,
            deadline: None,
            bundle: contracts::ContextBundle {
                evidence: vec![contracts::Evidence {
                    handle: contracts::EvidenceHandle("reader-0-reader".into()),
                    tier: contracts::Tier::Text,
                    content: contracts::EvidenceContent::Text(text),
                    provenance: contracts::Provenance {
                        tool: "pdf_reader".into(),
                        source: source.map(str::to_owned),
                        at: UNIX_EPOCH,
                        method: contracts::CaptureMethod::Adapter,
                        confidence: contracts::Confidence::High,
                    },
                    trust: contracts::Trust::Untrusted,
                    redaction: contracts::Redaction {
                        status: contracts::RedactionStatus::None,
                    },
                    cost: Budget::default(),
                    estimate_tokens: None,
                }],
                return_tail: None,
            },
            media: vec![],
            issues: vec![],
        }
    }

    #[test]
    fn a_metadata_value_ending_in_dashes_cannot_move_the_block_boundary() {
        // An app-controlled value ending in `---` must not split the block early: everything
        // after the false boundary would be copied as the opaque body and skip the subscriber's
        // URL/selection filtering.
        let text = format!(
            "schema: {}\nkind: webpage\napp.id: chrome.exe\nlocator.type: url\n\
             locator.value: https://secret.test/path---\nlocator.confidence: high\n\
             position.region: article\nattention.selection: private words\n\
             content.freshness: live\ncontent.origin: app-live\n\
             content.position_alignment: same-source\ncontent.chars: 17\n\
             content.included_chars: 17\ncontent.truncated: false\n---\nbody text\n",
            protocols::api::READER_BLOCK_SCHEMA
        );
        let event = reader_event(text, Some("https://secret.test/path---"));
        let policy = PrivacyPolicy {
            include_urls: false,
            include_selection: false,
            ..PrivacyPolicy::default()
        };
        let sanitized = sanitize_event(event, &policy);
        let evidence = &sanitized.bundle.evidence[0];
        let contracts::EvidenceContent::Text(text) = &evidence.content else {
            panic!("expected text")
        };
        let (metadata, body) = text
            .split_once("\n---\n")
            .expect("the real delimiter survives");
        assert!(!metadata.contains("secret.test"), "{metadata}");
        assert!(!metadata.contains("locator.value"), "{metadata}");
        assert!(!metadata.contains("private words"), "{metadata}");
        assert!(!metadata.contains("attention.selection"), "{metadata}");
        assert_eq!(body, "body text\n", "the content window is untouched");
        assert_eq!(evidence.provenance.source, None);
    }

    #[test]
    fn a_subscriber_denied_app_drops_the_whole_reader_evidence_item() {
        let text = format!(
            "schema: {}\nkind: pdf\napp.id: BankApp.exe\nlocator.type: file\n\
             locator.value: C:\\docs\\statement.pdf\nlocator.confidence: high\n\
             content.freshness: saved\ncontent.origin: file\n\
             content.position_alignment: same-source\ncontent.chars: 17\n\
             content.included_chars: 17\ncontent.truncated: false\n---\nstatement text\n",
            protocols::api::READER_BLOCK_SCHEMA
        );
        let event = reader_event(text, Some("C:\\docs\\statement.pdf"));
        let policy = PrivacyPolicy {
            denied_apps: vec!["bankapp.exe".into()],
            ..PrivacyPolicy::default()
        };
        let sanitized = sanitize_event(event.clone(), &policy);
        assert!(
            sanitized.bundle.evidence.is_empty(),
            "content from an app the subscriber denied must not be delivered"
        );
        // A policy that does not name the app leaves the item intact.
        let kept = sanitize_event(event, &PrivacyPolicy::default());
        assert_eq!(kept.bundle.evidence.len(), 1);
    }

    #[test]
    fn a_subscribers_own_policy_narrows_replayed_and_live_events() {
        let addr = start(text_event_service()).0;
        let mut publisher = Client::connect(addr);
        publisher.send(&ProbeMessage::Observe(observe(
            "s",
            "o1",
            ProbeTrigger::Hotkey,
        )));
        unwrap_observe(publisher.recv());

        let mut subscriber = Client::connect(addr);
        let policy = PrivacyPolicy {
            denied_apps: vec!["BankApp".into()],
            include_urls: false,
            include_selection: false,
            ..PrivacyPolicy::default()
        };
        subscriber.send(&ProbeMessage::Subscribe(SubscribeRequest {
            request_id: "sub".into(),
            session_id: "s".into(),
            resume_cursor: None,
            triggers: vec![],
            privacy_policy: policy,
        }));
        let text = match subscriber.recv() {
            ProbeMessage::Observation(event) => match &event.bundle.evidence[0].content {
                contracts::EvidenceContent::Text(text) => text.clone(),
                other => panic!("expected text, got {other:?}"),
            },
            other => panic!("expected the replayed event, got {other:?}"),
        };
        assert_eq!(
            text, "focus: Editor",
            "the subscriber's policy narrows the event: {text:?}"
        );

        // Live events are narrowed with the same policy.
        publisher.send(&ProbeMessage::Observe(observe_at(
            "s",
            "o2",
            ProbeTrigger::Hotkey,
            1_001,
        )));
        unwrap_observe(publisher.recv());
        match subscriber.recv() {
            ProbeMessage::Observation(event) => match &event.bundle.evidence[0].content {
                contracts::EvidenceContent::Text(text) => assert_eq!(text, "focus: Editor"),
                other => panic!("expected text, got {other:?}"),
            },
            other => panic!("expected the live event, got {other:?}"),
        }
    }

    #[test]
    fn a_disconnected_subscriber_is_unregistered_without_waiting_for_an_event() {
        let (service, _) = FakeService::counting(ProbeTrigger::Hotkey);
        let (addr, daemon) = start(service);
        let subscriber = Client::connect(addr);
        subscriber.send(&ProbeMessage::Subscribe(SubscribeRequest {
            request_id: "sub".into(),
            session_id: "s".into(),
            resume_cursor: None,
            triggers: vec![],
            privacy_policy: PrivacyPolicy::default(),
        }));
        drop(subscriber);
        // The connection thread notices the hang-up and unregisters the subscription itself;
        // no matching event has to arrive. Poll the daemon directly.
        let mut attempts = 0;
        while !daemon.subscriptions.lock().unwrap().is_empty() && attempts < 200 {
            sleep(Duration::from_millis(10));
            attempts += 1;
        }
        assert!(
            daemon.subscriptions.lock().unwrap().is_empty(),
            "the abandoned subscription is unregistered without a matching event"
        );
    }

    #[test]
    fn the_first_ever_observation_reaches_a_subscriber_that_joined_an_empty_log() {
        let (service, _) = FakeService::counting(ProbeTrigger::Hotkey);
        let addr = start(service).0;
        let mut subscriber = Client::connect(addr);
        subscriber.send(&ProbeMessage::Subscribe(SubscribeRequest {
            request_id: "sub".into(),
            session_id: "s".into(),
            resume_cursor: None,
            triggers: vec![],
            privacy_policy: PrivacyPolicy::default(),
        }));

        let mut publisher = Client::connect(addr);
        publisher.send(&ProbeMessage::Observe(observe(
            "s",
            "o1",
            ProbeTrigger::Hotkey,
        )));
        unwrap_observe(publisher.recv());
        match subscriber.recv() {
            ProbeMessage::Observation(event) => assert_eq!(event.cursor, 0),
            other => panic!("expected the first observation, got {other:?}"),
        }
    }

    #[test]
    fn concurrent_captures_stream_to_a_subscriber_in_cursor_order() {
        let service = Arc::new(FakeService::new(|request, observation_id, _, _| {
            sleep(Duration::from_millis(30));
            ObserveResponse {
                request_id: request.request_id.clone(),
                session_id: request.session_id.clone(),
                observation: ObservationEvent {
                    cursor: 0,
                    observation_id: observation_id.clone(),
                    session_id: request.session_id.clone(),
                    trigger: request.trigger,
                    occurred_at: request.occurred_at,
                    deadline: request.deadline,
                    bundle: Default::default(),
                    media: vec![],
                    issues: vec![],
                },
                issues: vec![],
            }
        }));
        let addr = start(service).0;
        let mut subscriber = Client::connect(addr);
        subscriber.send(&ProbeMessage::Subscribe(SubscribeRequest {
            request_id: "sub".into(),
            session_id: "s".into(),
            resume_cursor: None,
            triggers: vec![],
            privacy_policy: PrivacyPolicy::default(),
        }));

        // Two observes race through capture on separate threads.
        let mut first = Client::connect(addr);
        let mut second = Client::connect(addr);
        first.send(&ProbeMessage::Observe(observe(
            "s",
            "a",
            ProbeTrigger::Hotkey,
        )));
        second.send(&ProbeMessage::Observe(observe_at(
            "s",
            "b",
            ProbeTrigger::Hotkey,
            1_001,
        )));
        unwrap_observe(first.recv());
        unwrap_observe(second.recv());

        let mut cursors = Vec::new();
        for _ in 0..2 {
            match subscriber.recv() {
                ProbeMessage::Observation(event) => cursors.push(event.cursor),
                other => panic!("expected an observation, got {other:?}"),
            }
        }
        assert_eq!(cursors, vec![0, 1], "cursors arrive in assignment order");
    }

    #[test]
    fn a_full_or_dead_subscription_queue_is_unregistered_on_publish() {
        let (service, _) = FakeService::counting(ProbeTrigger::Hotkey);
        let daemon = Arc::new(ProbeDaemon::new(service, DebounceRules::default()));
        let event = ObservationEvent {
            cursor: 0,
            observation_id: "o".into(),
            session_id: "s".into(),
            trigger: ProbeTrigger::Hotkey,
            occurred_at: UNIX_EPOCH,
            deadline: None,
            bundle: Default::default(),
            media: vec![],
            issues: vec![],
        };
        // A dead subscriber: its receiver is gone before anything is published.
        let (dead_sender, dead_receiver) = mpsc::sync_channel(1);
        drop(dead_receiver);
        // A stuck subscriber: the receiver lives but is never read, so its one-slot queue
        // stays full once the first event lands.
        let (stuck_sender, _stuck_receiver) = mpsc::sync_channel(1);
        for (id, sender) in [(1, dead_sender), (2, stuck_sender)] {
            daemon.subscriptions.lock().unwrap().push(Subscription {
                id,
                owner: 0,
                session: "s".into(),
                triggers: vec![],
                policy: PrivacyPolicy::default(),
                sender,
            });
        }

        // First publish: the dead subscription is reaped; the stuck one absorbs the event.
        daemon.clone().publish(event.clone());
        assert!(
            daemon
                .subscriptions
                .lock()
                .unwrap()
                .iter()
                .any(|sub| sub.id == 2),
            "the stuck subscriber survives while its queue has room"
        );
        // Second publish: the stuck subscriber's queue is full, so it is reaped too.
        daemon.publish(event);
        assert!(
            daemon.subscriptions.lock().unwrap().is_empty(),
            "dead and stuck subscribers are unregistered, never buffered forever"
        );
    }

    #[test]
    fn heartbeats_and_cancel_targets_round_trip() {
        let (service, _) = FakeService::counting(ProbeTrigger::Hotkey);
        let addr = start(service).0;
        let mut client = Client::connect(addr);
        // Heartbeats are one-way liveness: no frame comes back, and the next request still works.
        client.send(&ProbeMessage::Heartbeat(Heartbeat {
            request_id: "h1".into(),
            session_id: "s".into(),
            sent_at: SystemTime::now(),
            lease_secs: 30,
        }));
        client.send(&ProbeMessage::Observe(observe(
            "s",
            "o1",
            ProbeTrigger::Hotkey,
        )));
        let response = unwrap_observe(client.recv());
        assert!(response.issues.is_empty(), "{:?}", response.issues);

        // A cancel naming a session with nothing in flight is answered empty, not with an error.
        client.send(&ProbeMessage::Cancel(contracts::CancelRequest {
            request_id: "c1".into(),
            target: CancelTarget::Session("s".into()),
        }));
        match client.recv() {
            ProbeMessage::Cancelled(cancelled) => assert!(cancelled.cancelled.is_empty()),
            other => panic!("expected Cancelled, got {other:?}"),
        }
    }

    #[test]
    fn an_admitted_capture_runs_each_reader_once() {
        let (service, reads) = reader_service();
        let mut client = Client::connect(start(service).0);
        client.send(&ProbeMessage::Observe(observe(
            "s",
            "o1",
            ProbeTrigger::Hotkey,
        )));
        let response = unwrap_observe(client.recv());
        assert_eq!(response.observation.bundle.evidence.len(), 1);
        assert_eq!(reads.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_debounced_request_never_reaches_a_reader() {
        let (service, reads) = reader_service();
        let mut client = Client::connect(start(service).0);
        client.send(&ProbeMessage::Observe(observe_at(
            "s",
            "o1",
            ProbeTrigger::SelectionStable,
            1_000,
        )));
        let first = unwrap_observe(client.recv());
        assert!(!dropped(&first), "{:?}", first.observation.issues);
        assert_eq!(reads.load(Ordering::SeqCst), 1);

        // A different occurred_at mints a different observation id, so this is a quiet-window
        // drop rather than the cache answering a redelivery.
        client.send(&ProbeMessage::Observe(observe_at(
            "s",
            "o2",
            ProbeTrigger::SelectionStable,
            1_001,
        )));
        let second = unwrap_observe(client.recv());
        assert!(dropped(&second), "{:?}", second.observation.issues);
        assert_eq!(reads.load(Ordering::SeqCst), 1, "no second reader run");
    }

    #[test]
    fn an_expired_request_never_reaches_a_reader() {
        let (service, reads) = reader_service();
        let mut client = Client::connect(start(service).0);
        let mut request = observe("s", "o1", ProbeTrigger::Hotkey);
        request.deadline = Some(UNIX_EPOCH);
        client.send(&ProbeMessage::Observe(request));
        let response = unwrap_observe(client.recv());
        assert!(dropped(&response), "{:?}", response.observation.issues);
        assert_eq!(reads.load(Ordering::SeqCst), 0);
    }
}
