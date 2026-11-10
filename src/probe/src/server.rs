//! The Probe's loopback IPC (#194): speaks the `contracts::ProbeMessage` schema over
//! `127.0.0.1` TCP as length-prefixed serde_json frames (4-byte big-endian length, UTF-8 JSON).
//! One thread per connection and one per request, so a panic or hang inside one capture never
//! takes the accept loop or the other connections down — the daemon keeps serving. Everything
//! request-shaped is answered; heartbeats are one-way liveness and get no frame.

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, mpsc};
use std::time::SystemTime;

use common::Cancel;
use contracts::{
    Capabilities, GetCapabilitiesRequest, Issue, IssueKind, ObservationEvent, ObservationId,
    ObserveRequest, ObserveResponse, ProbeMessage, ProbeSessionId, ProbeTrigger, SubscribeRequest,
};
use rules::DebounceRules;

use crate::connector::{Connector, Decision, HighCost};

/// Frames longer than this are a bug or an attack on the loopback link; the connection is dropped.
const MAX_FRAME_BYTES: u32 = 32 * 1024 * 1024;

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
}

/// Completed observations in cursor order; a reconnecting subscriber replays from here.
#[derive(Default)]
struct EventLog {
    events: Vec<ObservationEvent>,
    next_cursor: u64,
}

impl EventLog {
    /// Assign the next stream cursor and remember the event.
    fn publish(&mut self, mut event: ObservationEvent) -> ObservationEvent {
        event.cursor = self.next_cursor;
        self.next_cursor += 1;
        self.events.push(event.clone());
        event
    }

    /// What a (re)subscriber with this cursor and filter has not seen yet.
    fn replay(
        &self,
        resume_cursor: Option<u64>,
        session: &ProbeSessionId,
        triggers: &[ProbeTrigger],
    ) -> Vec<ObservationEvent> {
        let after = resume_cursor.map_or(0, |cursor| cursor + 1);
        self.events
            .iter()
            .filter(|event| event.cursor >= after && matches_filter(event, session, triggers))
            .cloned()
            .collect()
    }
}

/// One live subscription: events for one session and trigger set, pumped to its connection.
struct Subscription {
    id: u64,
    session: ProbeSessionId,
    triggers: Vec<ProbeTrigger>,
    sender: mpsc::Sender<ObservationEvent>,
}

fn matches_filter(
    event: &ObservationEvent,
    session: &ProbeSessionId,
    triggers: &[ProbeTrigger],
) -> bool {
    event.session_id == *session && (triggers.is_empty() || triggers.contains(&event.trigger))
}

/// The Probe over loopback TCP. `S` is the capture implementation the process injects; the
/// daemon adds the protocol, the Connector's lifecycle gates and the subscription stream.
pub struct ProbeDaemon<S: ProbeService> {
    service: Arc<S>,
    connector: Mutex<Connector>,
    log: Mutex<EventLog>,
    subscriptions: Mutex<Vec<Subscription>>,
    next_subscription: Mutex<u64>,
}

impl<S: ProbeService> ProbeDaemon<S> {
    pub fn new(service: S, debounce: DebounceRules) -> Self {
        Self {
            service: Arc::new(service),
            connector: Mutex::new(Connector::new(debounce)),
            log: Mutex::new(EventLog::default()),
            subscriptions: Mutex::new(Vec::new()),
            next_subscription: Mutex::new(0),
        }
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
    /// shared writer. Returns when the peer hangs up or the stream breaks.
    fn serve_connection(self: &Arc<Self>, stream: TcpStream) -> io::Result<()> {
        let mut reader = stream.try_clone()?;
        let writer = Arc::new(Mutex::new(stream));
        loop {
            let Some(message) = read_frame(&mut reader)? else {
                return Ok(());
            };
            match message {
                ProbeMessage::GetCapabilities(request) => {
                    let response = ProbeMessage::Capabilities(self.service.capabilities(&request));
                    write_frame(&writer, &response)?;
                }
                ProbeMessage::Observe(request) => {
                    let daemon = self.clone();
                    let writer = writer.clone();
                    // Per-request isolation: a capture that panics or hangs costs this response,
                    // never the accept loop or the other connections.
                    std::thread::spawn(move || daemon.handle_observe(request, writer));
                }
                ProbeMessage::Subscribe(request) => {
                    self.handle_subscribe(request, writer.clone())?;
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
                    self.connector.lock().unwrap().heartbeat(&beat);
                }
                // Responses and observations are never requests; a peer sending them is ignored.
                ProbeMessage::Capabilities(_)
                | ProbeMessage::ObserveResponse(_)
                | ProbeMessage::Observation(_)
                | ProbeMessage::Cancelled(_) => {}
            }
        }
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
                self.connector.lock().unwrap().finish(&request.request_id);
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
                        if event
                            .issues
                            .iter()
                            .all(|issue| issue.kind != IssueKind::Expired)
                        {
                            self.connector.lock().unwrap().complete(&event);
                            self.publish(event);
                        }
                        response
                    }
                    Err(_) => {
                        let issue = Issue::new(
                            IssueKind::Failed,
                            "capture panicked; the daemon is unaffected",
                        );
                        empty_response(&request, issue.clone(), issue)
                    }
                }
            }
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

    /// Replay what the cursor missed, then stream matching observations until the peer leaves.
    fn handle_subscribe(
        self: &Arc<Self>,
        request: SubscribeRequest,
        writer: Arc<Mutex<TcpStream>>,
    ) -> io::Result<()> {
        let missed = {
            let log = self.log.lock().unwrap();
            log.replay(
                request.resume_cursor,
                &request.session_id,
                &request.triggers,
            )
        };
        let (sender, receiver) = mpsc::channel();
        for event in missed {
            // A replay that cannot be written means the peer is gone; do not register.
            write_frame(&writer, &ProbeMessage::Observation(event))?;
        }
        let subscription_id = {
            let mut next = self.next_subscription.lock().unwrap();
            let id = *next;
            *next += 1;
            self.subscriptions.lock().unwrap().push(Subscription {
                id,
                session: request.session_id,
                triggers: request.triggers,
                sender: sender.clone(),
            });
            id
        };

        let daemon = self.clone();
        // The pump owns the event stream; when the peer hangs up (writes fail or the daemon
        // drops), the channel disconnects and the subscription is unregistered.
        std::thread::spawn(move || {
            while let Ok(event) = receiver.recv() {
                if write_frame(&writer, &ProbeMessage::Observation(event)).is_err() {
                    break;
                }
            }
            daemon
                .subscriptions
                .lock()
                .unwrap()
                .retain(|sub| sub.id != subscription_id);
        });
        Ok(())
    }

    /// Append to the log and fan out to every matching live subscription.
    fn publish(self: &Arc<Self>, event: ObservationEvent) {
        let broadcast = {
            let mut log = self.log.lock().unwrap();
            log.publish(event)
        };
        let subscriptions = self.subscriptions.lock().unwrap();
        for sub in subscriptions.iter() {
            if matches_filter(&broadcast, &sub.session, &sub.triggers) {
                let _ = sub.sender.send(broadcast.clone());
            }
        }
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
            cursor: 0,
            observation_id: String::new(),
            session_id: request.session_id.clone(),
            trigger: request.trigger,
            occurred_at: request.occurred_at,
            deadline: request.deadline,
            bundle: Default::default(),
            media: vec![],
            issues: vec![event_issue],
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
        ObserveRequest, PrivacyPolicy, ProbeTrigger, SubscribeRequest,
    };

    use super::*;

    /// A service whose capture behaviour each test defines as a closure.
    struct FakeService {
        capture: Box<CaptureFn>,
    }

    type CaptureFn =
        dyn Fn(&ObserveRequest, &ObservationId, &Cancel, HighCost) -> ObserveResponse + Send + Sync;

    impl FakeService {
        fn new(
            capture: impl Fn(&ObserveRequest, &ObservationId, &Cancel, HighCost) -> ObserveResponse
            + Send
            + Sync
            + 'static,
        ) -> Self {
            Self {
                capture: Box::new(capture),
            }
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
    }

    fn start(service: Arc<FakeService>) -> SocketAddr {
        let daemon = Arc::new(ProbeDaemon::new(service, DebounceRules::default()));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || daemon.run(listener));
        addr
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

    #[test]
    fn capabilities_and_observe_round_trip_over_loopback() {
        let (service, calls) = FakeService::counting(ProbeTrigger::Hotkey);
        let mut client = Client::connect(start(service));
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
        let mut client = Client::connect(start(service));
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
        let mut client = Client::connect(start(service));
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
        let mut client = Client::connect(start(service));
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
        let mut client = Client::connect(start(service));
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
        let addr = start(service);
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
    fn heartbeats_and_cancel_targets_round_trip() {
        let (service, _) = FakeService::counting(ProbeTrigger::Hotkey);
        let addr = {
            let daemon = Arc::new(ProbeDaemon::new(service, DebounceRules::default()));
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let addr = listener.local_addr().unwrap();
            std::thread::spawn(move || daemon.run(listener));
            addr
        };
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
}
