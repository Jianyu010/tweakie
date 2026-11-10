//! The unified Recorder/Writer/MediaManager data boundary (#193, RFC #198): ephemeral media
//! strictly in memory, persistent artifacts on the filesystem, structured metadata in a small
//! store — with leases and TTL GC so a reader can hold an item past its expiry without pinning
//! memory forever. Nothing here panics on bad input; every call returns what it has plus
//! `Issue`s.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use contracts::{
    ArtifactDescriptor, Issue, IssueKind, LeaseId, MediaId, MediaKind, MediaLocation, MediaRef,
    MetadataRecord, TtlPolicy,
};

/// The default hold a reader gets on an item: long enough to read a frame, short enough that a
/// crashed reader cannot pin memory for long.
pub const DEFAULT_LEASE_TTL: Duration = Duration::from_secs(300);

/// How much ephemeral media one manager holds by default (32 MiB, as the evidence cache).
pub const DEFAULT_EPHEMERAL_BUDGET_BYTES: u64 = 32 * 1024 * 1024;

/// The caller's capture rules, passed in so the manager applies no policy of its own: when
/// capture is paused (Secure Input, lock) or the frontmost app is denied, sensitive records are
/// dropped with an `Issue` noting why — a privacy gate that degrades, never fails.
#[derive(Debug, Clone, Copy, Default)]
pub struct CapturePolicy<'a> {
    /// The Recorder is paused (Secure Input, lock): nothing sensitive is written.
    pub paused: bool,
    /// Stable app ids whose content may not be recorded.
    pub denied_apps: &'a [String],
    /// The app in front at record time, when known.
    pub frontmost_app: Option<&'a str>,
}

/// What `gc` did, so callers and tests can see the eviction order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GcReport {
    /// Expired ephemeral items removed, oldest first.
    pub evicted: Vec<MediaId>,
    /// Leases that expired on their own and were dropped.
    pub leases_expired: usize,
}

/// One ephemeral item in memory: its bytes and the handle that names it.
#[derive(Debug)]
struct EphemeralItem {
    media: MediaRef,
    bytes: Vec<u8>,
    /// Insertion sequence, for a deterministic oldest-first eviction order.
    seq: u64,
}

/// The most records the in-memory metadata index holds; `metadata.jsonl` under the base
/// directory stays the full log, so the cap only bounds live memory.
pub const MAX_METADATA_INDEX: usize = 1024;

#[derive(Debug)]
struct Lease {
    media_id: MediaId,
    expires_at: SystemTime,
}

/// The data boundary every other component stores media through. `base` holds the on-disk
/// stores (`media/` for artifacts, `metadata.jsonl` for records); ephemeral bytes never reach
/// it (invariants 4 & 6).
#[derive(Debug)]
pub struct MediaManager {
    base: PathBuf,
    artifact_root: PathBuf,
    ephemeral_budget_bytes: u64,
    ephemeral_bytes: u64,
    next_seq: u64,
    next_media: u64,
    next_lease: u64,
    /// Insertion order; `gc` walks it oldest first.
    order: Vec<MediaId>,
    ephemeral: HashMap<MediaId, EphemeralItem>,
    leases: HashMap<String, Lease>,
    artifacts: HashMap<MediaId, ArtifactDescriptor>,
    metadata: Vec<MetadataRecord>,
}

/// `Observation`s and `BubbleFeedback`s carry what the user saw or did; `SessionTransition`s
/// are coarse state a paused session still records.
fn is_sensitive(kind: contracts::MetadataKind) -> bool {
    !matches!(kind, contracts::MetadataKind::SessionTransition)
}

/// A length-prefixed FNV-1a checksum, std-only: a cheap content identity for dedup and
/// descriptor comparison, not a security boundary.
fn content_hash(data: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in data {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("fnv1a64:{hash:016x}:len:{}", data.len())
}

/// True when `name` is a single safe path segment. Validated by structure, not characters:
/// any `:` (a Windows drive prefix would make `join` discard the root), any separator or
/// traversal, a trailing dot or space (normalized away by Win32), or a reserved Windows device
/// stem refuses the name, so the write can never escape the artifact root nor alias a device.
fn is_safe_file_name(name: &str) -> bool {
    if name.is_empty() || name.contains(['/', '\\', ':', '\0']) || name.ends_with(['.', ' ']) {
        return false;
    }
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(std::path::Component::Normal(_)))
        || components.next().is_some()
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_lowercase();
    !matches!(
        stem.as_str(),
        "con"
            | "prn"
            | "aux"
            | "nul"
            | "com1"
            | "com2"
            | "com3"
            | "com4"
            | "com5"
            | "com6"
            | "com7"
            | "com8"
            | "com9"
            | "lpt1"
            | "lpt2"
            | "lpt3"
            | "lpt4"
            | "lpt5"
            | "lpt6"
            | "lpt7"
            | "lpt8"
            | "lpt9"
    )
}

impl MediaManager {
    /// Opens a manager whose artifact root is `base/media`; directories are created lazily on
    /// the first write, so a memory-only manager never touches the disk. A symlinked base is
    /// resolved to its real directory, so a later swap of the link cannot redirect writes.
    pub fn new(base: impl Into<PathBuf>) -> Self {
        let base = base.into();
        let base = base.canonicalize().unwrap_or(base);
        Self {
            artifact_root: base.join("media"),
            base,
            ephemeral_budget_bytes: DEFAULT_EPHEMERAL_BUDGET_BYTES,
            ephemeral_bytes: 0,
            next_seq: 0,
            next_media: 0,
            next_lease: 0,
            order: Vec::new(),
            ephemeral: HashMap::new(),
            leases: HashMap::new(),
            artifacts: HashMap::new(),
            metadata: Vec::new(),
        }
    }

    /// Opens a manager with an explicit ephemeral budget.
    pub fn with_ephemeral_budget(mut self, budget_bytes: u64) -> Self {
        self.ephemeral_budget_bytes = budget_bytes;
        self
    }

    /// Where persistent artifacts are written.
    pub fn artifact_root(&self) -> &Path {
        &self.artifact_root
    }

    /// Stores bytes strictly in memory with a TTL; they are never written to disk. A put that
    /// would pass the ephemeral budget is refused with `OverBudget` — a leased item is never
    /// evicted to make room.
    pub fn put_ephemeral(
        &mut self,
        kind: MediaKind,
        bytes: &[u8],
        ttl: TtlPolicy,
        budget_bytes: Option<u64>,
    ) -> (Option<MediaRef>, Vec<Issue>) {
        let budget = budget_bytes.unwrap_or(self.ephemeral_budget_bytes);
        if self.ephemeral_bytes + bytes.len() as u64 > budget {
            return (
                None,
                vec![Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "ephemeral media of {} bytes would pass the {} byte budget; \
                         not stored (a leased item is never evicted to make room)",
                        bytes.len(),
                        budget
                    ),
                )],
            );
        }

        self.next_media += 1;
        let id = format!("m-{}", self.next_media);
        self.next_seq += 1;
        let media = MediaRef {
            id: id.clone(),
            kind,
            location: MediaLocation::Memory,
            ttl: Some(ttl),
            size_bytes: bytes.len() as u64,
            created_at: ttl.created_at,
            issues: Vec::new(),
        };
        self.ephemeral_bytes += bytes.len() as u64;
        self.order.push(id.clone());
        self.ephemeral.insert(
            id,
            EphemeralItem {
                media: media.clone(),
                bytes: bytes.to_vec(),
                seq: self.next_seq,
            },
        );
        (Some(media), Vec::new())
    }

    /// The bytes behind an ephemeral item, when it is still held.
    pub fn get_ephemeral(&self, id: &MediaId) -> Option<&[u8]> {
        self.ephemeral.get(id).map(|item| item.bytes.as_slice())
    }

    /// The handle of an item, ephemeral or artifact, when the manager holds it.
    pub fn get_ref(&self, id: &MediaId) -> Option<MediaRef> {
        self.ephemeral
            .get(id)
            .map(|item| item.media.clone())
            .or_else(|| {
                self.artifacts
                    .get(id)
                    .map(|descriptor| descriptor.media.clone())
            })
    }

    /// Writes a user-approved persistent artifact under the artifact root and records its
    /// descriptor. A file name that is not one safe path segment is refused.
    pub fn put_artifact(
        &mut self,
        file_name: &str,
        bytes: &[u8],
        media_type: &str,
        now: SystemTime,
    ) -> (Option<ArtifactDescriptor>, Vec<Issue>) {
        if !is_safe_file_name(file_name) {
            return (
                None,
                vec![Issue::new(
                    IssueKind::Failed,
                    format!("artifact file name {file_name:?} is not a safe single path segment"),
                )],
            );
        }
        // The base first: a base created lazily was never canonicalized, so a symlink planted
        // at it before the first write must be refused here, not resolved.
        if let Err(error) =
            ensure_real_dir(&self.base).and_then(|()| ensure_real_dir(&self.artifact_root))
        {
            return (
                None,
                vec![Issue::new(
                    IssueKind::Failed,
                    format!("cannot create {}: {error}", self.artifact_root.display()),
                )],
            );
        }
        let path = self.artifact_root.join(file_name);
        // create_new (O_EXCL) refuses any pre-existing entry — file or symlink, dangling or
        // not — so the write cannot follow a planted symlink out of the root, and two managers
        // on one base cannot both win the name. A failed write must not leave bytes that match
        // no descriptor nor block the name, so the partial file is removed before reporting.
        let write_result = (|| -> std::io::Result<()> {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            file.write_all(bytes)
        })();
        if let Err(error) = write_result {
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                std::fs::remove_file(&path).ok();
                return (
                    None,
                    vec![Issue::new(
                        IssueKind::Failed,
                        format!("cannot write {}: {error}", path.display()),
                    )],
                );
            }
            // A second put under one name must not leave the first descriptor's hash pointing
            // at different bytes: refuse, and keep name → bytes → hash identity exact.
            return (
                None,
                vec![Issue::new(
                    IssueKind::Failed,
                    format!(
                        "artifact {} already exists; refusing to overwrite it",
                        path.display()
                    ),
                )],
            );
        }

        let hash = content_hash(bytes);
        self.next_media += 1;
        let id = format!("m-{}", self.next_media);
        let media = MediaRef {
            id: id.clone(),
            kind: MediaKind::Artifact,
            location: MediaLocation::Filesystem {
                path: path.clone(),
                content_hash: hash.clone(),
            },
            ttl: None,
            size_bytes: bytes.len() as u64,
            created_at: now,
            issues: Vec::new(),
        };
        let descriptor = ArtifactDescriptor {
            media: media.clone(),
            path,
            content_hash: hash,
            media_type: media_type.to_owned(),
        };
        self.artifacts.insert(id, descriptor.clone());
        (Some(descriptor), Vec::new())
    }

    /// The descriptor of a stored artifact.
    pub fn get_artifact(&self, id: &MediaId) -> Option<ArtifactDescriptor> {
        self.artifacts.get(id).cloned()
    }

    /// Records one metadata record (never pixels, never full text dumps), keeping the most
    /// recent [`MAX_METADATA_INDEX`] in memory and appending every accepted record to
    /// `metadata.jsonl` under the base directory. The privacy gate drops sensitive records —
    /// while capture is paused, or when the frontmost app is denied (an unidentified app is
    /// denied whenever a deny list exists, failing closed like the driver policy, #177) —
    /// with an `Issue` noting why; a write failure keeps the in-memory record and reports it.
    pub fn append_metadata(
        &mut self,
        record: MetadataRecord,
        policy: &CapturePolicy<'_>,
    ) -> Vec<Issue> {
        if policy.paused && is_sensitive(record.kind) {
            return vec![Issue::new(
                IssueKind::PermissionDenied,
                format!(
                    "capture is paused; {} record {} not stored",
                    serde_kind(&record.kind),
                    record.id
                ),
            )];
        }
        if is_sensitive(record.kind) && frontmost_is_denied(policy) {
            return vec![Issue::new(
                IssueKind::PermissionDenied,
                format!(
                    "frontmost app {:?} is on the deny list; {} record {} not stored",
                    policy.frontmost_app.unwrap_or_default(),
                    serde_kind(&record.kind),
                    record.id
                ),
            )];
        }

        if self.metadata.len() >= MAX_METADATA_INDEX {
            self.metadata.remove(0);
        }
        self.metadata.push(record.clone());
        if let Err(error) = self.persist_metadata(&record) {
            return vec![Issue::new(
                IssueKind::Failed,
                format!("metadata record {} kept in memory only: {error}", record.id),
            )];
        }
        Vec::new()
    }

    /// The most recent records, oldest of at most [`MAX_METADATA_INDEX`] entries; the full log
    /// is `metadata.jsonl` under the base directory.
    pub fn metadata(&self) -> &[MetadataRecord] {
        &self.metadata
    }

    /// A reader's hold on an item: `gc` never evicts an item under a live lease. The lease
    /// expires on its own after `lease_ttl`, so a crashed reader cannot pin memory forever.
    pub fn acquire(
        &mut self,
        media_id: &MediaId,
        now: SystemTime,
        lease_ttl: Duration,
    ) -> (Option<LeaseId>, Vec<Issue>) {
        if !self.ephemeral.contains_key(media_id) {
            return (
                None,
                vec![Issue::new(
                    IssueKind::Failed,
                    format!("unknown ephemeral media id {media_id:?}"),
                )],
            );
        }
        let Some(expires_at) = now.checked_add(lease_ttl) else {
            return (
                None,
                vec![Issue::new(
                    IssueKind::Failed,
                    format!("lease TTL of {lease_ttl:?} overflows the clock"),
                )],
            );
        };
        self.next_lease += 1;
        let lease = LeaseId(format!("lease-{}", self.next_lease));
        self.leases.insert(
            lease.0.clone(),
            Lease {
                media_id: media_id.clone(),
                expires_at,
            },
        );
        (Some(lease), Vec::new())
    }

    /// Gives a hold back; unknown leases are a note, not an error worth failing over.
    pub fn release(&mut self, lease: &LeaseId) -> Vec<Issue> {
        if self.leases.remove(&lease.0).is_none() {
            return vec![Issue::new(
                IssueKind::Failed,
                format!("unknown lease {:?}", lease.0),
            )];
        }
        Vec::new()
    }

    /// Reclaims expired leases, then evicts expired-TTL ephemeral items deterministically,
    /// oldest first, never evicting an item a still-live lease holds.
    pub fn gc(&mut self, now: SystemTime) -> GcReport {
        let before = self.leases.len();
        self.leases.retain(|_, lease| now < lease.expires_at);
        let mut report = GcReport {
            leases_expired: before - self.leases.len(),
            ..GcReport::default()
        };

        let leases = &self.leases;
        let mut expired: Vec<&MediaId> = self
            .order
            .iter()
            .filter(|&id| {
                let item = &self.ephemeral[id];
                item.media.ttl.is_some_and(|ttl| ttl.is_expired(now)) && !is_leased(id, leases)
            })
            .collect();
        expired.sort_by_key(|id| self.ephemeral[*id].seq);
        for id in expired {
            if let Some(item) = self.ephemeral.remove(id) {
                self.ephemeral_bytes -= item.bytes.len() as u64;
                report.evicted.push(id.clone());
            }
        }
        self.order.retain(|id| self.ephemeral.contains_key(id));
        report
    }

    /// Appends one record as JSONL; the base directory is created on the first write.
    fn persist_metadata(&self, record: &MetadataRecord) -> std::io::Result<()> {
        ensure_real_dir(&self.base)?;
        let path = self.base.join("metadata.jsonl");
        refuse_symlink(&path)?;
        let mut line = serde_json::to_string(record)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        line.push('\n');
        use std::io::Write as _;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?
            .write_all(line.as_bytes())
    }
}

/// Refuse when `path` is a symlink: the store never writes through a link it did not create
/// (a planted link at `metadata.jsonl` or `base/media` would send the write elsewhere).
fn refuse_symlink(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "{} is a symlink; refusing to write through it",
                path.display()
            ),
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Create `path` and its parents, refusing to resolve through a symlink at `path` itself.
fn ensure_real_dir(path: &Path) -> std::io::Result<()> {
    refuse_symlink(path)?;
    std::fs::create_dir_all(path)
}

/// Is any live lease holding `id`?
fn is_leased(id: &MediaId, leases: &HashMap<String, Lease>) -> bool {
    leases.values().any(|lease| &lease.media_id == id)
}

/// Is the frontmost app denied? An unidentified app — `None`, or the empty stable id the
/// driver yields when it cannot identify the frontmost app — is denied whenever a deny list
/// exists, default-deny as the driver policy (#177): the gate fails closed, never open.
fn frontmost_is_denied(policy: &CapturePolicy<'_>) -> bool {
    match policy.frontmost_app {
        Some(app) if !app.is_empty() => policy.denied_apps.iter().any(|denied| denied == app),
        _ => !policy.denied_apps.is_empty(),
    }
}

/// The kebab-case name a `MetadataKind` serializes as, for issue messages.
fn serde_kind(kind: &contracts::MetadataKind) -> &'static str {
    match kind {
        contracts::MetadataKind::Observation => "observation",
        contracts::MetadataKind::SessionTransition => "session-transition",
        contracts::MetadataKind::BubbleFeedback => "bubble-feedback",
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use contracts::{LeaseId, MediaKind, MediaLocation, MetadataKind, MetadataRecord, TtlPolicy};

    use super::*;
    use crate::testutil::unique_temp_dir;

    const T0: SystemTime = SystemTime::UNIX_EPOCH;

    fn ttl(created_at: SystemTime, duration_secs: u64) -> TtlPolicy {
        TtlPolicy {
            created_at,
            duration: Duration::from_secs(duration_secs),
        }
    }

    fn record(id: &str, kind: MetadataKind) -> MetadataRecord {
        MetadataRecord {
            id: id.into(),
            session_id: "sess-1".into(),
            kind,
            recorded_at: T0,
            payload: serde_json::json!({"trigger": "selection-stable"}),
        }
    }

    fn open() -> (MediaManager, PathBuf) {
        let dir = unique_temp_dir("media-manager");
        (MediaManager::new(&dir), dir)
    }

    #[test]
    fn ephemeral_put_stays_in_memory_and_nothing_hits_disk() {
        let (mut manager, dir) = open();
        let policy = CapturePolicy::default();

        let (media, issues) = manager.put_ephemeral(
            MediaKind::Screenshot,
            b"fake pixels",
            ttl(T0, 30),
            Some(1_000_000),
        );

        assert!(issues.is_empty());
        let media = media.expect("stored");
        assert_eq!(media.kind, MediaKind::Screenshot);
        assert_eq!(media.location, MediaLocation::Memory);
        assert!(media.ttl.is_some());
        assert_eq!(
            manager
                .get_ephemeral(&media.id)
                .expect("the bytes are held"),
            b"fake pixels"
        );
        assert_eq!(
            manager.append_metadata(record("md-1", MetadataKind::Observation), &policy),
            [],
            "a permitted record persists, creating the base dir only"
        );
        assert!(
            !manager.artifact_root().exists(),
            "no artifact write, no artifact directory"
        );
        assert_eq!(
            std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .filter(|name| name != "metadata.jsonl")
                .count(),
            0,
            "no media file was written for an ephemeral put"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_over_budget_put_returns_an_issue_and_evicts_nothing() {
        let (mut manager, dir) = open();
        let budget = Some(10);

        let (first, issues) =
            manager.put_ephemeral(MediaKind::Frame, b"12345", ttl(T0, 30), budget);
        assert!(issues.is_empty());
        let first = first.unwrap();
        let (lease, issues) = manager.acquire(&first.id, T0, Duration::from_secs(60));
        assert!(issues.is_empty());
        let lease = lease.unwrap();

        let (refused, issues) =
            manager.put_ephemeral(MediaKind::Frame, b"6789012", ttl(T0, 30), budget);
        assert!(refused.is_none());
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].kind, IssueKind::OverBudget);
        assert!(
            manager.get_ephemeral(&first.id).is_some(),
            "the stored item survived the refused put"
        );

        let report = manager.gc(T0 + Duration::from_secs(45));
        assert_eq!(report.leases_expired, 0, "the lease is still live at 45 s");
        assert!(
            !report.evicted.contains(&first.id),
            "a live lease pins the item past its TTL"
        );
        assert!(manager.get_ephemeral(&first.id).is_some());

        assert!(manager.release(&lease).is_empty());
        let report = manager.gc(T0 + Duration::from_secs(120));
        assert_eq!(report.evicted, vec![first.id]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn artifact_put_writes_the_file_and_records_the_descriptor() {
        let (mut manager, dir) = open();

        let (descriptor, issues) = manager.put_artifact("clip.png", b"png bytes", "image/png", T0);

        assert!(issues.is_empty());
        let descriptor = descriptor.unwrap();
        assert_eq!(descriptor.media_type, "image/png");
        assert_eq!(descriptor.media.size_bytes, 9);
        assert_eq!(
            descriptor.media.location,
            MediaLocation::Filesystem {
                path: descriptor.path.clone(),
                content_hash: descriptor.content_hash.clone(),
            }
        );
        assert!(
            descriptor.content_hash.starts_with("fnv1a64:"),
            "the hash is the length-prefixed checksum: {}",
            descriptor.content_hash
        );
        assert_eq!(
            std::fs::read(&descriptor.path).unwrap(),
            b"png bytes",
            "the artifact is on disk under the root"
        );
        assert!(descriptor.path.starts_with(manager.artifact_root()));
        assert_eq!(manager.get_artifact(&descriptor.media.id), Some(descriptor));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_unsafe_artifact_name_is_refused_with_an_issue() {
        let (mut manager, dir) = open();

        for name in [
            "../escape.png",
            "a/b.png",
            "",
            "..",
            "C:evil.png",
            "c\\evil.png",
            "con.png",
            "NUL",
            "trailing.",
            "trailing ",
            "a\0b.png",
        ] {
            let (descriptor, issues) = manager.put_artifact(name, b"bytes", "image/png", T0);
            assert!(descriptor.is_none(), "{name:?} was refused");
            assert_eq!(issues.len(), 1, "{name:?}");
            assert_eq!(issues[0].kind, IssueKind::Failed);
        }
        assert!(
            !manager.artifact_root().exists(),
            "a refused put created nothing"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_reused_artifact_name_is_refused_and_the_first_descriptor_stays_exact() {
        let (mut manager, dir) = open();

        let (first, issues) = manager.put_artifact("shot.png", b"first", "image/png", T0);
        assert!(issues.is_empty());
        let first = first.unwrap();

        let (second, issues) = manager.put_artifact("shot.png", b"second-bytes", "image/png", T0);
        assert!(second.is_none(), "the name is taken");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].kind, IssueKind::Failed);

        assert_eq!(
            std::fs::read(&first.path).unwrap(),
            b"first",
            "the on-disk bytes still match the first descriptor's hash"
        );
        assert_eq!(manager.get_artifact(&first.media.id), Some(first));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_privacy_gate_drops_sensitive_records_and_keeps_session_transitions() {
        let (mut manager, dir) = open();
        let running = CapturePolicy::default();
        let paused = CapturePolicy {
            paused: true,
            ..CapturePolicy::default()
        };
        let denied_apps = vec!["com.bad.app".to_owned()];
        let denied = CapturePolicy {
            denied_apps: &denied_apps,
            frontmost_app: Some("com.bad.app"),
            ..CapturePolicy::default()
        };

        assert!(
            manager
                .append_metadata(record("md-1", MetadataKind::Observation), &running)
                .is_empty()
        );
        let dropped = manager.append_metadata(record("md-2", MetadataKind::Observation), &paused);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].kind, IssueKind::PermissionDenied);
        let dropped =
            manager.append_metadata(record("md-3", MetadataKind::BubbleFeedback), &denied);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].kind, IssueKind::PermissionDenied);

        // An unidentified frontmost app fails closed when a deny list exists, as the driver
        // policy default-denies unidentified apps (#177).
        let unknown_frontmost = CapturePolicy {
            denied_apps: &denied_apps,
            frontmost_app: None,
            ..CapturePolicy::default()
        };
        let dropped = manager.append_metadata(
            record("md-5", MetadataKind::Observation),
            &unknown_frontmost,
        );
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].kind, IssueKind::PermissionDenied);
        // With no deny list at all, an unknown frontmost app denies nothing.
        let no_deny_list = CapturePolicy {
            frontmost_app: None,
            ..CapturePolicy::default()
        };
        assert!(
            manager
                .append_metadata(record("md-6", MetadataKind::Observation), &no_deny_list)
                .is_empty()
        );

        // A session transition is coarse state: even paused, it is recorded.
        assert!(
            manager
                .append_metadata(record("md-4", MetadataKind::SessionTransition), &paused)
                .is_empty()
        );

        let ids: Vec<&str> = manager
            .metadata()
            .iter()
            .map(|record| record.id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["md-1", "md-6", "md-4"],
            "the dropped records are absent"
        );
        let jsonl = std::fs::read_to_string(dir.join("metadata.jsonl")).unwrap();
        assert!(jsonl.contains("md-1"));
        assert!(!jsonl.contains("md-2"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_in_memory_metadata_index_is_capped_but_the_jsonl_log_is_full() {
        let (mut manager, dir) = open();
        let policy = CapturePolicy::default();

        for n in 0..MAX_METADATA_INDEX + 2 {
            manager.append_metadata(
                record(&format!("md-{n}"), MetadataKind::SessionTransition),
                &policy,
            );
        }

        let ids: Vec<&str> = manager
            .metadata()
            .iter()
            .map(|record| record.id.as_str())
            .collect();
        assert_eq!(ids.len(), MAX_METADATA_INDEX);
        assert_eq!(
            ids.first(),
            Some(&"md-2"),
            "the oldest index entry fell off"
        );
        let jsonl = std::fs::read_to_string(dir.join("metadata.jsonl")).unwrap();
        assert_eq!(jsonl.lines().count(), MAX_METADATA_INDEX + 2);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_live_lease_prevents_gc_and_an_expired_one_allows_it() {
        let (mut manager, dir) = open();
        let (media, issues) =
            manager.put_ephemeral(MediaKind::CursorCrop, b"crop", ttl(T0, 10), None);
        assert!(issues.is_empty());
        let media = media.unwrap();
        let (lease, issues) = manager.acquire(&media.id, T0, Duration::from_secs(15));
        assert!(issues.is_empty());
        let lease = lease.unwrap();

        let report = manager.gc(T0 + Duration::from_secs(12));
        assert!(report.evicted.is_empty(), "the lease holds the item");
        assert_eq!(report.leases_expired, 0);
        assert!(manager.get_ephemeral(&media.id).is_some());

        let report = manager.gc(T0 + Duration::from_secs(40));
        assert_eq!(report.leases_expired, 1, "the lease died on its own TTL");
        assert_eq!(report.evicted, vec![media.id.clone()]);
        assert_eq!(
            manager.get_ephemeral(&media.id),
            None,
            "an expired lease lets GC reclaim the item"
        );
        assert_eq!(
            manager.release(&lease)[0].kind,
            IssueKind::Failed,
            "the lease is already reclaimed; a note, not a panic"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn gc_evicts_in_insertion_order_not_expiry_order() {
        let (mut manager, dir) = open();
        // All three are expired at GC time but were inserted young → old → middle; the
        // eviction must follow insertion order (oldest first), skipping the leased item.
        let young = manager
            .put_ephemeral(MediaKind::Frame, b"a", ttl(T0, 1), None)
            .0
            .unwrap();
        let old = manager
            .put_ephemeral(MediaKind::Frame, b"bb", ttl(T0, 2), None)
            .0
            .unwrap();
        let (lease, _) = manager.acquire(&young.id, T0, Duration::from_secs(500));
        let middle = manager
            .put_ephemeral(MediaKind::Screenshot, b"ccc", ttl(T0, 3), None)
            .0
            .unwrap();

        let report = manager.gc(T0 + Duration::from_secs(3));

        assert_eq!(report.evicted, vec![old.id.clone(), middle.id.clone()]);
        assert!(
            manager.get_ephemeral(&young.id).is_some(),
            "the leased item survives even though its TTL passed first"
        );
        assert!(manager.release(&lease.unwrap()).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn unknown_ids_are_issues_not_panics() {
        let (mut manager, dir) = open();

        let missing = "m-missing".to_owned();
        let (lease, issues) = manager.acquire(&missing, T0, Duration::from_secs(1));
        assert!(lease.is_none());
        assert_eq!(issues[0].kind, IssueKind::Failed);
        assert_eq!(
            manager.release(&LeaseId("lease-missing".into()))[0].kind,
            IssueKind::Failed
        );
        assert_eq!(manager.get_ephemeral(&missing), None);
        assert_eq!(manager.get_ref(&missing), None);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_overflowing_lease_ttl_is_an_issue_not_a_panic() {
        let (mut manager, dir) = open();
        let media = manager
            .put_ephemeral(MediaKind::Frame, b"a", ttl(T0, 30), None)
            .0
            .unwrap();

        let (lease, issues) = manager.acquire(&media.id, T0, Duration::MAX);

        assert!(lease.is_none());
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].kind, IssueKind::Failed);
        // The item is untouched and the failed acquire took no lease: gc still evicts it.
        assert!(manager.get_ephemeral(&media.id).is_some());
        let report = manager.gc(T0 + Duration::from_secs(60));
        assert_eq!(report.evicted, vec![media.id]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_artifact_name_is_refused_not_followed() {
        use std::os::unix::fs::symlink;
        let (mut manager, dir) = open();
        std::fs::create_dir_all(manager.artifact_root()).unwrap();
        let outside = dir.join("outside-target");
        symlink(&outside, manager.artifact_root().join("planted.png"))
            .expect("a dangling symlink inside the root");

        let (descriptor, issues) = manager.put_artifact("planted.png", b"bytes", "image/png", T0);

        assert!(descriptor.is_none(), "the symlinked name was refused");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].kind, IssueKind::Failed);
        assert!(
            !outside.exists(),
            "the write did not follow the symlink out of the root"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_metadata_log_is_refused_not_followed() {
        use std::os::unix::fs::symlink;
        let (mut manager, dir) = open();
        std::fs::create_dir_all(&dir).unwrap();
        let outside = dir.join("outside-log");
        symlink(&outside, dir.join("metadata.jsonl")).expect("a planted symlink for the log");

        let issues = manager.append_metadata(
            record("md-1", MetadataKind::Observation),
            &CapturePolicy::default(),
        );

        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].kind, IssueKind::Failed);
        assert!(
            !outside.exists(),
            "the record was not appended through the symlink"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_artifact_root_is_refused_not_followed() {
        use std::os::unix::fs::symlink;
        let (mut manager, dir) = open();
        std::fs::create_dir_all(&dir).unwrap();
        let outside = unique_temp_dir("media-manager-outside");
        symlink(&outside, dir.join("media")).expect("a planted symlink for the root");

        let (descriptor, issues) = manager.put_artifact("a.png", b"bytes", "image/png", T0);

        assert!(descriptor.is_none());
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].kind, IssueKind::Failed);
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            0,
            "no artifact bytes landed in the linked directory"
        );
        std::fs::remove_dir_all(dir).ok();
        std::fs::remove_dir_all(outside).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_base_is_refused_not_followed_on_the_artifact_path() {
        use std::os::unix::fs::symlink;
        let dir = unique_temp_dir("media-manager").join("base");
        let outside = unique_temp_dir("media-manager-outside");
        // The base does not exist at construction, so new() cannot canonicalize it; a symlink
        // planted before the first artifact write must still be refused.
        let mut manager = MediaManager::new(&dir);
        symlink(&outside, &dir).expect("a planted symlink for the base");

        let (descriptor, issues) = manager.put_artifact("a.png", b"bytes", "image/png", T0);

        assert!(descriptor.is_none());
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].kind, IssueKind::Failed);
        assert_eq!(
            std::fs::read_dir(&outside).unwrap().count(),
            0,
            "no artifact bytes landed in the linked directory"
        );
        std::fs::remove_dir_all(dir).ok();
        std::fs::remove_dir_all(outside).ok();
    }

    #[test]
    fn an_empty_frontmost_app_id_fails_closed_like_an_unknown_one() {
        let (mut manager, dir) = open();
        let denied_apps = vec!["com.bad.app".to_owned()];
        let empty_id = CapturePolicy {
            denied_apps: &denied_apps,
            frontmost_app: Some(""),
            ..CapturePolicy::default()
        };

        let dropped = manager.append_metadata(record("md-1", MetadataKind::Observation), &empty_id);
        assert_eq!(dropped.len(), 1);
        assert_eq!(dropped[0].kind, IssueKind::PermissionDenied);
        assert!(
            manager.metadata().is_empty(),
            "the empty id is treated as unidentified, not as an allowed app"
        );
        std::fs::remove_dir_all(dir).ok();
    }
}
