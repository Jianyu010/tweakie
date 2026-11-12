//! Fetching producer-relative ephemeral media from the Probe over its loopback IPC (ADR-0008,
//! #242). The bytes are reassembled in memory and re-homed into this process's `MediaManager`;
//! they never touch disk (Invariants 4 & 6), and a media id from another process is never
//! treated as globally valid.

use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use contracts::{
    FetchMediaRequest, GetCapabilitiesRequest, Issue, IssueKind, MediaId, MediaRef,
    PROTOCOL_VERSION, ProbeMessage, TtlPolicy,
};
use media_manager::api::{EphemeralEviction, EphemeralPriority, EphemeralPutOptions, MediaManager};
use probe::api::{MAX_MEDIA_CHUNK_BYTES, read_frame, write_frame};

/// Reads one ephemeral item by fetching consecutive chunks and reassembling them. `None` on
/// failure, with the reason; a truncated or stalled transfer is a failure rather than partial
/// bytes. The connection is dropped at EOF, which releases the Probe's lease. A Probe that does
/// not advertise `media_fetch` is sent no fetch request at all.
pub fn fetch_media(addr: SocketAddr, token: &str, id: &MediaId) -> (Option<Vec<u8>>, Vec<Issue>) {
    let stream = match TcpStream::connect(addr) {
        Ok(stream) => stream,
        Err(error) => {
            return (
                None,
                vec![failed(format!("cannot reach the Probe: {error}"))],
            );
        }
    };
    let writer = match stream.try_clone() {
        Ok(writer) => Arc::new(Mutex::new(writer)),
        Err(error) => {
            return (
                None,
                vec![failed(format!("cannot use the Probe link: {error}"))],
            );
        }
    };
    let mut reader = stream;
    let max_bytes = match negotiate(&writer, &mut reader) {
        Ok(max_bytes) => max_bytes,
        Err(issues) => return (None, issues),
    };
    let mut assembled = Vec::new();
    loop {
        let offset = assembled.len() as u64;
        let request_id = format!("fetch-{offset}");
        let request = ProbeMessage::FetchMedia(FetchMediaRequest {
            request_id: request_id.clone(),
            media_id: id.clone(),
            offset,
            max_bytes,
            token: token.to_owned(),
        });
        if let Err(error) = write_frame(&writer, &request) {
            return (
                None,
                vec![failed(format!("media fetch request failed: {error}"))],
            );
        }
        let message = match read_frame(&mut reader) {
            Ok(Some(message)) => message,
            Ok(None) => return (None, vec![failed("the Probe closed the media fetch")]),
            Err(error) => {
                return (
                    None,
                    vec![failed(format!("media fetch response failed: {error}"))],
                );
            }
        };
        let ProbeMessage::MediaChunk(chunk) = message else {
            return (
                None,
                vec![failed(
                    "the Probe answered media fetch with another message",
                )],
            );
        };
        if !chunk.issues.is_empty() {
            return (None, chunk.issues);
        }
        if chunk.request_id != request_id || chunk.media_id != *id || chunk.offset != offset {
            return (
                None,
                vec![failed(
                    "the Probe sent a chunk for another request or range",
                )],
            );
        }
        assembled.extend_from_slice(&chunk.bytes);
        if chunk.eof {
            if chunk.total_len != assembled.len() as u64 {
                return (
                    None,
                    vec![failed(
                        "the media fetch ended before the item's full length",
                    )],
                );
            }
            return (Some(assembled), Vec::new());
        }
        if chunk.bytes.is_empty() {
            return (
                None,
                vec![failed("the media fetch stalled on an empty chunk")],
            );
        }
    }
}

/// Fetches `media` from the Probe and stores the bytes in `manager` as this process's own
/// ephemeral item, under `ttl` from `now`. The original ref stays producer-relative; the returned
/// ref names the local copy and may be read here. Failure stores nothing.
pub fn fetch_into(
    manager: &Arc<Mutex<MediaManager>>,
    addr: SocketAddr,
    token: &str,
    media: &MediaRef,
    ttl: Duration,
    now: SystemTime,
) -> (Option<MediaRef>, Vec<Issue>) {
    let (bytes, issues) = fetch_media(addr, token, &media.id);
    let Some(bytes) = bytes else {
        return (None, issues);
    };
    let mut manager = lock(manager);
    // A put path sweeps only memory, and the fetched copy obeys this store's budget and eviction
    // rules; nothing here opens the artifact database or writes a file.
    manager.gc_ephemeral(now);
    let report = manager.put_ephemeral_with(
        media.kind,
        &bytes,
        TtlPolicy {
            created_at: now,
            duration: ttl,
        },
        now,
        EphemeralPutOptions {
            budget_bytes: None,
            eviction: EphemeralEviction::Evict,
            display: None,
            priority: EphemeralPriority::Normal,
        },
    );
    let mut issues = issues;
    issues.extend(report.issues);
    issues.extend(report.evicted.iter().map(|id| {
        Issue::new(
            IssueKind::OverBudget,
            format!("evicted media {id} to stay within the ephemeral byte cap"),
        )
    }));
    (report.media, issues)
}

/// Asks what the Probe serves and returns the chunk size to request. A peer that does not
/// advertise `media_fetch` gets no further traffic, as ADR-0008 requires.
fn negotiate(writer: &Arc<Mutex<TcpStream>>, reader: &mut TcpStream) -> Result<u32, Vec<Issue>> {
    let request = ProbeMessage::GetCapabilities(GetCapabilitiesRequest {
        request_id: "fetch-capabilities".into(),
        protocol_version: PROTOCOL_VERSION,
    });
    if let Err(error) = write_frame(writer, &request) {
        return Err(vec![failed(format!("media fetch request failed: {error}"))]);
    }
    let advertised = match read_frame(reader) {
        Ok(Some(ProbeMessage::Capabilities(advertised))) => advertised,
        Ok(Some(_)) => {
            return Err(vec![failed(
                "the Probe answered capability negotiation with another message",
            )]);
        }
        Ok(None) => return Err(vec![failed("the Probe closed the media fetch")]),
        Err(error) => {
            return Err(vec![failed(format!(
                "media fetch response failed: {error}"
            ))]);
        }
    };
    if !advertised.media_fetch || advertised.max_media_chunk_bytes == 0 {
        return Err(vec![Issue::new(
            IssueKind::Unsupported,
            "the Probe does not serve media fetch",
        )]);
    }
    Ok(advertised.max_media_chunk_bytes.min(MAX_MEDIA_CHUNK_BYTES))
}

fn lock(manager: &Arc<Mutex<MediaManager>>) -> MutexGuard<'_, MediaManager> {
    manager
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn failed(message: impl Into<String>) -> Issue {
    Issue::new(IssueKind::Failed, message)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::{Ipv4Addr, SocketAddr, TcpListener};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use contracts::{
        Capabilities, CaptureKind, GetCapabilitiesRequest, LeaseId, ObserveRequest,
        ObserveResponse, PROTOCOL_VERSION,
    };
    use probe::api::{HighCost, MediaRead, ProbeDaemon, ProbeService};
    use rules::DebounceRules;

    use super::*;

    static NEXT: AtomicU64 = AtomicU64::new(0);

    const T0: SystemTime = SystemTime::UNIX_EPOCH;

    struct FakeProbe {
        media: Mutex<HashMap<MediaId, Vec<u8>>>,
        leases: Mutex<HashMap<String, MediaId>>,
        reads: AtomicU64,
        next_lease: AtomicU64,
    }

    impl FakeProbe {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                media: Mutex::new(HashMap::new()),
                leases: Mutex::new(HashMap::new()),
                reads: AtomicU64::new(0),
                next_lease: AtomicU64::new(0),
            })
        }

        fn store(&self, id: &str, bytes: &[u8]) {
            self.media.lock().unwrap().insert(id.into(), bytes.to_vec());
        }

        fn leases(&self) -> usize {
            self.leases.lock().unwrap().len()
        }

        fn reads(&self) -> u64 {
            self.reads.load(Ordering::SeqCst)
        }
    }

    /// The daemon takes a service by value; this local newtype keeps the fake shared with the
    /// test while still implementing the trait (the orphan rule rejects `Arc<FakeProbe>`).
    struct Service(Arc<FakeProbe>);

    impl std::ops::Deref for Service {
        type Target = FakeProbe;

        fn deref(&self) -> &FakeProbe {
            &self.0
        }
    }

    impl ProbeService for Service {
        fn capabilities(&self, request: &GetCapabilitiesRequest) -> Capabilities {
            Capabilities {
                request_id: request.request_id.clone(),
                protocol_version: PROTOCOL_VERSION,
                captures: vec![CaptureKind::Screenshot],
                max_video_duration_secs: 0,
                max_screenshot_age_mins: 10,
                media_fetch: false,
                max_media_chunk_bytes: 0,
                issues: vec![],
            }
        }

        fn capture(
            &self,
            request: &ObserveRequest,
            observation_id: &contracts::ObservationId,
            _cancel: &common::Cancel,
            _high_cost: HighCost,
        ) -> ObserveResponse {
            ObserveResponse {
                request_id: request.request_id.clone(),
                session_id: request.session_id.clone(),
                observation: contracts::ObservationEvent {
                    cursor: 0,
                    observation_id: observation_id.clone(),
                    session_id: request.session_id.clone(),
                    trigger: contracts::ProbeTrigger::Explicit,
                    occurred_at: SystemTime::UNIX_EPOCH,
                    deadline: None,
                    bundle: contracts::ContextBundle::default(),
                    media: vec![],
                    issues: vec![],
                },
                issues: vec![],
            }
        }

        fn read_media(
            &self,
            id: &MediaId,
            offset: u64,
            max_bytes: usize,
            _now: SystemTime,
        ) -> (Option<MediaRead>, Vec<Issue>) {
            self.reads.fetch_add(1, Ordering::SeqCst);
            let media = self.media.lock().unwrap();
            let Some(bytes) = media.get(id) else {
                return (None, vec![Issue::new(IssueKind::Expired, "gone")]);
            };
            let start = usize::try_from(offset).unwrap_or(usize::MAX);
            if start > bytes.len() {
                return (None, vec![failed("offset past the item")]);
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
                return (None, vec![Issue::new(IssueKind::Expired, "gone")]);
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

    fn serve(service: Arc<FakeProbe>, token: &str, max_chunk: u32) -> SocketAddr {
        let daemon = Arc::new(
            ProbeDaemon::new(Service(service), DebounceRules::default())
                .with_media_fetch(token, max_chunk),
        );
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || daemon.run(listener));
        addr
    }

    fn temp_base() -> PathBuf {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("tweakie-probe-client-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ref_of(kind: contracts::MediaKind, id: &str) -> MediaRef {
        MediaRef {
            id: id.into(),
            kind,
            location: contracts::MediaLocation::Memory,
            ttl: None,
            size_bytes: 0,
            created_at: T0,
            issues: vec![],
        }
    }

    #[test]
    fn a_chunked_fetch_reassembles_and_re_homes_into_memory() {
        let probe = FakeProbe::new();
        let payload: Vec<u8> = (0..50).map(|byte| byte as u8).collect();
        probe.store("remote-42", &payload);
        let addr = serve(probe.clone(), "secret", 7);
        let dir = temp_base();
        let manager = Arc::new(Mutex::new(
            MediaManager::new(&dir).with_ephemeral_budget(1024),
        ));

        let (stored, issues) = fetch_into(
            &manager,
            addr,
            "secret",
            &ref_of(contracts::MediaKind::Screenshot, "remote-42"),
            Duration::from_secs(60),
            T0,
        );
        assert!(issues.is_empty(), "{issues:?}");
        let stored = stored.expect("the fetched copy is stored");
        assert_ne!(stored.id, "remote-42", "the local copy gets its own id");
        assert_eq!(
            manager
                .lock()
                .unwrap()
                .get_ephemeral(&stored.id)
                .expect("held in memory"),
            payload
        );
        assert_eq!(probe.leases(), 0, "EOF released the Probe lease");
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "fetching and re-homing created no file"
        );

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_wrong_token_fetches_nothing_and_stores_nothing() {
        let probe = FakeProbe::new();
        probe.store("m-1", b"pixels");
        let addr = serve(probe.clone(), "secret", 1024);
        let dir = temp_base();
        let manager = Arc::new(Mutex::new(MediaManager::new(&dir)));

        let (stored, issues) = fetch_into(
            &manager,
            addr,
            "wrong",
            &ref_of(contracts::MediaKind::Screenshot, "m-1"),
            Duration::from_secs(60),
            T0,
        );
        assert!(stored.is_none());
        assert!(
            issues
                .iter()
                .any(|issue| issue.kind == IssueKind::PermissionDenied),
            "{issues:?}"
        );
        assert!(
            manager
                .lock()
                .unwrap()
                .get_ephemeral(&"m-1".to_owned())
                .is_none()
        );
        assert_eq!(probe.leases(), 0);
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_probe_without_fetch_is_sent_no_fetch_traffic() {
        let probe = FakeProbe::new();
        probe.store("remote-42", b"pixels");
        // An empty launch token leaves fetch unconfigured: the capability stays off.
        let addr = serve(probe.clone(), "", 1024);
        let dir = temp_base();
        let manager = Arc::new(Mutex::new(MediaManager::new(&dir)));

        let (stored, issues) = fetch_into(
            &manager,
            addr,
            "secret",
            &ref_of(contracts::MediaKind::Screenshot, "remote-42"),
            Duration::from_secs(60),
            T0,
        );
        assert!(stored.is_none());
        assert!(
            issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Unsupported),
            "{issues:?}"
        );
        assert_eq!(probe.reads(), 0, "no byte range was requested");
        assert_eq!(probe.leases(), 0);
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());

        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_expired_item_reports_expired_and_stores_nothing() {
        let probe = FakeProbe::new();
        let addr = serve(probe.clone(), "secret", 1024);
        let dir = temp_base();
        let manager = Arc::new(Mutex::new(MediaManager::new(&dir)));

        let (stored, issues) = fetch_into(
            &manager,
            addr,
            "secret",
            &ref_of(contracts::MediaKind::Screenshot, "m-404"),
            Duration::from_secs(60),
            T0,
        );
        assert!(stored.is_none());
        assert!(
            issues.iter().any(|issue| issue.kind == IssueKind::Expired),
            "{issues:?}"
        );
        assert!(std::fs::read_dir(&dir).unwrap().next().is_none());

        std::fs::remove_dir_all(dir).ok();
    }
}
