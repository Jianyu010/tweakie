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
    MetadataKind, MetadataRecord, TtlPolicy,
};

use crate::database::{Database, Schema, metadata_repo, unix_millis};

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

/// What a metadata search may narrow by. `limit` 0 means the store's default page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetadataQuery {
    /// One probe session's records.
    pub session_id: Option<String>,
    /// One record kind.
    pub kind: Option<MetadataKind>,
    /// The stable app id extracted from the payload's documented `app`/`bundleId` keys.
    pub app: Option<String>,
    /// The URL extracted from `url`/`pageUrl`.
    pub url: Option<String>,
    /// The document identity extracted from `document`/`documentPath`.
    pub document: Option<String>,
    pub since: Option<SystemTime>,
    pub until: Option<SystemTime>,
    /// Full-text terms matched against the flattened payload.
    pub text: Option<String>,
    pub limit: usize,
}

/// What a privacy erasure removes from the metadata store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaErase {
    /// Every metadata record.
    All,
    /// Records recorded inside the closed interval.
    TimeRange {
        since: SystemTime,
        until: SystemTime,
    },
    /// Every record of one probe session.
    Session { session_id: String },
    /// Every record attributed to one stable app id.
    App { app_id: String },
}

/// What a metadata erasure removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaEraseReport {
    pub records: usize,
}

/// One ephemeral item in memory: its bytes and the handle that names it.
#[derive(Debug)]
struct EphemeralItem {
    media: MediaRef,
    bytes: Vec<u8>,
    /// Insertion sequence, for a deterministic oldest-first eviction order.
    seq: u64,
}

/// The most records the in-memory metadata index holds; `media.sqlite3` under the base
/// directory stays the full log, so the cap only bounds live memory.
pub const MAX_METADATA_INDEX: usize = 1024;

/// The default page a metadata query without an explicit limit returns.
const DEFAULT_METADATA_QUERY_LIMIT: usize = 100;

#[derive(Debug)]
struct Lease {
    media_id: MediaId,
    expires_at: SystemTime,
}

/// The data boundary every other component stores media through. `base` holds the on-disk
/// stores (`media/` for artifacts, `media.sqlite3` for records, opened lazily); ephemeral bytes
/// never reach it (invariants 4 & 6).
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
    /// `base/media.sqlite3`, opened lazily so a memory-only manager never touches the disk.
    db: Option<Database>,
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
            db: None,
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
    /// recent [`MAX_METADATA_INDEX`] in memory and inserting every accepted record into
    /// `media.sqlite3` under the base directory. A sibling legacy `metadata.jsonl` is imported
    /// once and then removed, malformed lines included and reported, so a later start cannot
    /// re-import records an erasure removed. The
    /// privacy gate drops sensitive records —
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
                    metadata_repo::kind_name(record.kind),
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
                    metadata_repo::kind_name(record.kind),
                    record.id
                ),
            )];
        }

        let mut issues = self.ensure_database();
        if self.metadata.len() >= MAX_METADATA_INDEX {
            self.metadata.remove(0);
        }
        self.metadata.push(record.clone());
        let store_issue = match self.db.as_ref() {
            Some(db) => db
                .with_writable_connection(|conn| metadata_repo::insert(conn, &record))
                .err(),
            None => Some(Issue::new(
                IssueKind::Failed,
                "media.sqlite3 is unavailable".to_owned(),
            )),
        };
        if let Some(issue) = store_issue {
            issues.push(Issue::new(
                IssueKind::Failed,
                format!(
                    "metadata record {} kept in memory only: {}",
                    record.id, issue.message
                ),
            ));
        }
        issues
    }

    /// The most recent records, oldest of at most [`MAX_METADATA_INDEX`] entries; the full log
    /// is `media.sqlite3` under the base directory.
    pub fn metadata(&self) -> &[MetadataRecord] {
        &self.metadata
    }

    /// Searches structured metadata by session, kind, app, URL, document, time and keyword.
    pub fn query_metadata(&mut self, query: &MetadataQuery) -> (Vec<MetadataRecord>, Vec<Issue>) {
        let mut issues = self.ensure_database();
        let result = self.db.as_ref().map(|db| {
            db.with_connection(|conn| {
                metadata_repo::query(conn, query, DEFAULT_METADATA_QUERY_LIMIT)
            })
        });
        match result {
            Some(Ok((records, skipped))) => {
                if skipped > 0 {
                    issues.push(Issue::new(
                        IssueKind::Failed,
                        format!("{skipped} stored metadata records could not be read"),
                    ));
                }
                (records, issues)
            }
            Some(Err(issue)) => {
                issues.push(issue);
                (Vec::new(), issues)
            }
            None => (Vec::new(), issues),
        }
    }

    /// Removes what `target` names, then checkpoints and vacuums so erased text does not linger.
    /// The in-memory index is pruned only after the store confirms the erasure, on the same
    /// millisecond grid the database compares, so both views stay consistent. Legacy text
    /// files are removed after any successful erasure, and erase-all removes them even when
    /// the store could not erase, since the user's intent is to leave no record text on disk.
    pub fn erase_metadata(&mut self, target: &MediaErase) -> (MediaEraseReport, Vec<Issue>) {
        let mut issues = self.ensure_database();
        let mut erased = false;
        let report = match self
            .db
            .as_ref()
            .map(|db| db.with_writable_connection(|conn| metadata_repo::erase(conn, target)))
        {
            Some(Ok(records)) => {
                erased = true;
                if let Some(db) = self.db.as_ref() {
                    issues.extend(db.vacuum());
                }
                prune_metadata(&mut self.metadata, target);
                MediaEraseReport { records }
            }
            Some(Err(issue)) => {
                issues.push(issue);
                MediaEraseReport::default()
            }
            None => MediaEraseReport::default(),
        };
        if erased || matches!(target, MediaErase::All) {
            issues.extend(self.remove_legacy_files());
        }
        (report, issues)
    }

    /// Opens `base/media.sqlite3` on first use and imports a sibling legacy `metadata.jsonl`.
    fn ensure_database(&mut self) -> Vec<Issue> {
        if self.db.is_some() {
            return Vec::new();
        }
        let (db, mut issues) = Database::open(self.base.join("media.sqlite3"), Schema::Media);
        let legacy = self.base.join("metadata.jsonl");
        if legacy.exists() {
            match db.with_writable_connection(|conn| metadata_repo::import_jsonl(conn, &legacy)) {
                Ok(report) => {
                    if report.skipped > 0 {
                        // Unparseable lines cannot be attributed to a record, so they are
                        // discarded with the file rather than left to be re-imported later.
                        issues.push(Issue::new(
                            IssueKind::Failed,
                            format!(
                                "imported {} metadata.jsonl records; {} malformed lines were \
                                 discarded",
                                report.imported, report.skipped
                            ),
                        ));
                    }
                    issues.extend(remove_imported_legacy(&legacy));
                }
                // The import transaction rolled back, so the file still holds data this
                // store does not have; keep it for a later, writable attempt.
                Err(issue) => issues.push(issue),
            }
        }
        self.db = Some(db);
        issues
    }

    /// Removes legacy logs left by an earlier version, including the non-importable rename
    /// target used when deletion previously failed. If the importable log cannot be deleted,
    /// it is renamed out of the importer's path so it cannot resurrect erased records.
    fn remove_legacy_files(&self) -> Vec<Issue> {
        let mut issues = Vec::new();
        let rejected = self.base.join("metadata.jsonl.rejected");
        if rejected.exists()
            && let Err(error) = std::fs::remove_file(&rejected)
        {
            issues.push(Issue::new(
                IssueKind::Failed,
                format!("could not remove {}: {error}", rejected.display()),
            ));
        }
        let legacy = self.base.join("metadata.jsonl");
        if legacy.exists() {
            issues.extend(remove_imported_legacy(&legacy));
        }
        issues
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
}

/// Mirrors a successful store erasure in the in-memory index, using the same millisecond
/// resolution the database stored and compared.
fn prune_metadata(records: &mut Vec<MetadataRecord>, target: &MediaErase) {
    match target {
        MediaErase::All => records.clear(),
        MediaErase::TimeRange { since, until } => {
            let since = unix_millis(*since);
            let until = unix_millis(*until);
            records.retain(|record| {
                let recorded_at = unix_millis(record.recorded_at);
                recorded_at < since || recorded_at > until
            });
        }
        MediaErase::Session { session_id } => {
            records.retain(|record| &record.session_id != session_id);
        }
        MediaErase::App { app_id } => records.retain(|record| {
            metadata_repo::app_of(&record.payload).as_deref() != Some(app_id.as_str())
        }),
    }
}

/// Removes a legacy log whose contents are now in SQLite. If deletion fails, renaming it to a
/// name the importer never reads keeps a later start from re-importing erased records.
fn remove_imported_legacy(legacy: &Path) -> Vec<Issue> {
    match std::fs::remove_file(legacy) {
        Ok(()) => Vec::new(),
        Err(error) => {
            let rejected = legacy.with_extension("jsonl.rejected");
            match std::fs::rename(legacy, &rejected) {
                Ok(()) => vec![Issue::new(
                    IssueKind::Failed,
                    format!(
                        "imported {} but could not remove it ({error}); renamed it to {} so it \
                         is not re-imported",
                        legacy.display(),
                        rejected.display()
                    ),
                )],
                Err(rename_error) => vec![Issue::new(
                    IssueKind::Failed,
                    format!(
                        "imported {} but could not remove it ({error}) nor rename it \
                         ({rename_error}); a later start may re-import it",
                        legacy.display()
                    ),
                )],
            }
        }
    }
}

/// Refuse when `path` is a symlink: the store never writes through a link it did not create
/// (a planted link at `metadata.jsonl`, `media.sqlite3` or `base/media` would send the write
/// elsewhere).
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
        record_with_payload(
            id,
            kind,
            T0,
            serde_json::json!({"trigger": "selection-stable"}),
        )
    }

    fn record_with_payload(
        id: &str,
        kind: MetadataKind,
        recorded_at: SystemTime,
        payload: serde_json::Value,
    ) -> MetadataRecord {
        MetadataRecord {
            id: id.into(),
            session_id: "sess-1".into(),
            kind,
            recorded_at,
            payload,
        }
    }

    fn open() -> (MediaManager, PathBuf) {
        let dir = unique_temp_dir("media-manager");
        (MediaManager::new(&dir), dir)
    }

    #[test]
    fn ephemeral_put_stays_in_memory_and_nothing_hits_disk() {
        let (mut manager, dir) = open();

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
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "an ephemeral-only manager creates no database, artifact or log"
        );

        let policy = CapturePolicy::default();
        assert_eq!(
            manager.append_metadata(record("md-1", MetadataKind::Observation), &policy),
            [],
            "a permitted record persists"
        );
        assert!(
            !manager.artifact_root().exists(),
            "no artifact write, no artifact directory"
        );
        assert!(
            dir.join("media.sqlite3").exists(),
            "metadata lives in SQLite"
        );
        assert!(
            !dir.join("metadata.jsonl").exists(),
            "the JSONL write path is gone"
        );
        assert_eq!(
            manager.get_ephemeral(&media.id).expect("still held"),
            b"fake pixels",
            "writing metadata does not move pixels"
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
        let (stored, issues) = manager.query_metadata(&MetadataQuery {
            limit: 100,
            ..MetadataQuery::default()
        });
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(stored.len(), 3, "only the permitted records are stored");
        assert!(stored.iter().any(|record| record.id == "md-1"));
        assert!(!stored.iter().any(|record| record.id == "md-2"));
        assert!(!dir.join("metadata.jsonl").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_in_memory_metadata_index_is_capped_but_the_database_log_is_full() {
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
        let (stored, issues) = manager.query_metadata(&MetadataQuery {
            limit: MAX_METADATA_INDEX + 10,
            ..MetadataQuery::default()
        });
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(stored.len(), MAX_METADATA_INDEX + 2);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn metadata_migrates_legacy_jsonl_then_removes_it() {
        let dir = unique_temp_dir("media-manager-migrate");
        let mut legacy = String::new();
        for id in ["md-1", "md-2"] {
            legacy
                .push_str(&serde_json::to_string(&record(id, MetadataKind::Observation)).unwrap());
            legacy.push('\n');
        }
        std::fs::write(dir.join("metadata.jsonl"), legacy).unwrap();

        let mut manager = MediaManager::new(&dir);
        let issues = manager.append_metadata(
            record("md-3", MetadataKind::SessionTransition),
            &CapturePolicy::default(),
        );

        assert!(issues.is_empty(), "{issues:?}");
        assert!(
            !dir.join("metadata.jsonl").exists(),
            "the fully imported legacy log is removed"
        );
        let (stored, query_issues) = manager.query_metadata(&MetadataQuery {
            limit: 100,
            ..MetadataQuery::default()
        });
        assert!(query_issues.is_empty(), "{query_issues:?}");
        assert_eq!(stored.len(), 3);
        for id in ["md-1", "md-2", "md-3"] {
            assert!(stored.iter().any(|record| record.id == id), "{id} imported");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_malformed_legacy_jsonl_is_imported_then_removed() {
        let dir = unique_temp_dir("media-manager-bad-legacy");
        let valid = serde_json::to_string(&record("md-1", MetadataKind::Observation)).unwrap();
        std::fs::write(
            dir.join("metadata.jsonl"),
            format!("{valid}\nnot a metadata record\n"),
        )
        .unwrap();

        let mut manager = MediaManager::new(&dir);
        let issues = manager.append_metadata(
            record("md-2", MetadataKind::SessionTransition),
            &CapturePolicy::default(),
        );

        assert!(
            issues
                .iter()
                .any(|issue| issue.message.contains("malformed")),
            "{issues:?}"
        );
        assert!(
            !dir.join("metadata.jsonl").exists(),
            "the log is removed, so a later start cannot re-import erased records"
        );
        let (stored, _) = manager.query_metadata(&MetadataQuery {
            limit: 100,
            ..MetadataQuery::default()
        });
        assert!(
            stored.iter().any(|record| record.id == "md-1"),
            "valid line imported"
        );
        assert!(stored.iter().any(|record| record.id == "md-2"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn erasing_all_removes_legacy_and_rejected_files() {
        let dir = unique_temp_dir("media-manager-erase-legacy");
        std::fs::write(dir.join("metadata.jsonl.rejected"), b"raw legacy line").unwrap();
        let mut manager = MediaManager::new(&dir);
        manager.append_metadata(
            record("md-1", MetadataKind::SessionTransition),
            &CapturePolicy::default(),
        );

        let (_, issues) = manager.erase_metadata(&MediaErase::All);

        assert!(issues.is_empty(), "{issues:?}");
        assert!(
            !dir.join("metadata.jsonl.rejected").exists(),
            "erase-all leaves no legacy text on disk"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn metadata_queries_filter_and_survive_reopen() {
        let dir = unique_temp_dir("media-manager-query");
        let policy = CapturePolicy::default();
        let mut manager = MediaManager::new(&dir);
        manager.append_metadata(
            record_with_payload(
                "md-a",
                MetadataKind::Observation,
                T0 + Duration::from_secs(1),
                serde_json::json!({
                    "appId": "com.a",
                    "url": "https://example.com/report",
                    "documentId": "doc-1",
                    "title": "Budget notes",
                }),
            ),
            &policy,
        );
        manager.append_metadata(
            record_with_payload(
                "md-b",
                MetadataKind::BubbleFeedback,
                T0 + Duration::from_secs(10),
                serde_json::json!({
                    "appId": "com.b",
                    "url": "https://example.com/other",
                    "documentId": "doc-2",
                }),
            ),
            &policy,
        );
        drop(manager);

        let mut manager = MediaManager::new(&dir);
        let mut query = |narrow: MetadataQuery| {
            let (found, issues) = manager.query_metadata(&narrow);
            assert!(issues.is_empty(), "{issues:?}");
            found
                .iter()
                .map(|record| record.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            query(MetadataQuery {
                app: Some("com.a".into()),
                ..MetadataQuery::default()
            }),
            ["md-a"]
        );
        assert_eq!(
            query(MetadataQuery {
                url: Some("https://example.com/other".into()),
                ..MetadataQuery::default()
            }),
            ["md-b"]
        );
        assert_eq!(
            query(MetadataQuery {
                document: Some("doc-1".into()),
                ..MetadataQuery::default()
            }),
            ["md-a"]
        );
        assert_eq!(
            query(MetadataQuery {
                text: Some("Budget".into()),
                ..MetadataQuery::default()
            }),
            ["md-a"]
        );
        assert_eq!(
            query(MetadataQuery {
                kind: Some(MetadataKind::BubbleFeedback),
                ..MetadataQuery::default()
            }),
            ["md-b"]
        );
        assert_eq!(
            query(MetadataQuery {
                session_id: Some("sess-1".into()),
                ..MetadataQuery::default()
            }),
            ["md-b", "md-a"]
        );
        assert_eq!(
            query(MetadataQuery {
                since: Some(T0 + Duration::from_secs(5)),
                ..MetadataQuery::default()
            }),
            ["md-b"]
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn metadata_erasure_removes_matching_records() {
        let dir = unique_temp_dir("media-manager-erase");
        let policy = CapturePolicy::default();
        let mut manager = MediaManager::new(&dir);
        manager.append_metadata(
            record_with_payload(
                "md-a",
                MetadataKind::Observation,
                T0 + Duration::from_secs(1),
                serde_json::json!({"appId": "com.a"}),
            ),
            &policy,
        );
        manager.append_metadata(
            record_with_payload(
                "md-b",
                MetadataKind::Observation,
                T0 + Duration::from_secs(10),
                serde_json::json!({"appId": "com.b"}),
            ),
            &policy,
        );
        manager.append_metadata(record("md-c", MetadataKind::SessionTransition), &policy);

        let (report, issues) = manager.erase_metadata(&MediaErase::App {
            app_id: "com.a".into(),
        });
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(report.records, 1);
        assert!(!manager.metadata().iter().any(|record| record.id == "md-a"));

        let (report, issues) = manager.erase_metadata(&MediaErase::TimeRange {
            since: T0,
            until: T0 + Duration::from_secs(5),
        });
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(report.records, 1, "md-c at T0 is inside the window");

        let (report, _) = manager.erase_metadata(&MediaErase::Session {
            session_id: "sess-1".into(),
        });
        assert_eq!(report.records, 1, "md-b is the last remaining record");
        let (stored, _) = manager.query_metadata(&MetadataQuery::default());
        assert!(stored.is_empty());
        assert!(manager.metadata().is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn erase_all_removes_legacy_metadata_when_the_store_is_unavailable() {
        let dir = unique_temp_dir("media-manager-erase-unavailable");
        std::fs::write(dir.join("metadata.jsonl"), b"raw legacy text").unwrap();
        // A directory at the store path is an unusable store, not physical damage.
        std::fs::create_dir_all(dir.join("media.sqlite3")).unwrap();
        let mut manager = MediaManager::new(&dir);

        let (report, issues) = manager.erase_metadata(&MediaErase::All);

        assert_eq!(report.records, 0);
        assert!(!issues.is_empty(), "the unusable store is reported");
        assert!(
            !dir.join("metadata.jsonl").exists(),
            "erase-all removes legacy text even when the store cannot erase"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_successful_selective_erasure_removes_rejected_legacy_text() {
        let dir = unique_temp_dir("media-manager-erase-rejected");
        std::fs::write(dir.join("metadata.jsonl.rejected"), b"raw legacy line").unwrap();
        let mut manager = MediaManager::new(&dir);
        manager.append_metadata(
            record("md-1", MetadataKind::SessionTransition),
            &CapturePolicy::default(),
        );

        let (report, issues) = manager.erase_metadata(&MediaErase::Session {
            session_id: "sess-1".into(),
        });

        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(report.records, 1);
        assert!(
            !dir.join("metadata.jsonl.rejected").exists(),
            "a rejected file is erased text and a selective erasure removes it"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_failed_store_erasure_keeps_the_in_memory_index() {
        let dir = unique_temp_dir("media-manager-readonly-erase");
        {
            let conn = rusqlite::Connection::open(dir.join("media.sqlite3")).unwrap();
            conn.pragma_update(None, "user_version", 99i64).unwrap();
        }
        let mut manager = MediaManager::new(&dir);
        let issues = manager.append_metadata(
            record("md-1", MetadataKind::SessionTransition),
            &CapturePolicy::default(),
        );
        assert!(
            !issues.is_empty(),
            "a read-only store reports the failed write"
        );
        assert_eq!(manager.metadata().len(), 1, "the record stays in memory");

        let (report, issues) = manager.erase_metadata(&MediaErase::All);

        assert_eq!(report.records, 0);
        assert!(!issues.is_empty(), "the store refused the erasure");
        assert_eq!(
            manager.metadata().len(),
            1,
            "the in-memory index mirrors the store, so it is not pruned on failure"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn metadata_erasure_matches_the_store_at_millisecond_resolution() {
        let dir = unique_temp_dir("media-manager-erase-millis");
        let policy = CapturePolicy::default();
        let mut manager = MediaManager::new(&dir);
        manager.append_metadata(
            record_with_payload(
                "md-a",
                MetadataKind::Observation,
                T0 + Duration::from_millis(1_000),
                serde_json::json!({}),
            ),
            &policy,
        );
        manager.append_metadata(
            record_with_payload(
                "md-b",
                MetadataKind::Observation,
                T0 + Duration::from_millis(1_800),
                serde_json::json!({}),
            ),
            &policy,
        );

        let (report, issues) = manager.erase_metadata(&MediaErase::TimeRange {
            since: T0,
            until: T0 + Duration::from_millis(1_500),
        });

        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(report.records, 1, "only the record inside the window");
        assert_eq!(
            manager
                .metadata()
                .iter()
                .map(|record| record.id.as_str())
                .collect::<Vec<_>>(),
            ["md-b"],
            "the in-memory index uses the same millisecond grid"
        );
        let (stored, _) = manager.query_metadata(&MetadataQuery::default());
        assert_eq!(
            stored
                .iter()
                .map(|record| record.id.as_str())
                .collect::<Vec<_>>(),
            ["md-b"]
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_corrupt_media_store_is_backed_up_and_rebuilt() {
        let dir = unique_temp_dir("media-manager-corrupt");
        std::fs::write(dir.join("media.sqlite3"), b"not a database").unwrap();

        let mut manager = MediaManager::new(&dir);
        let issues = manager.append_metadata(
            record("md-1", MetadataKind::Observation),
            &CapturePolicy::default(),
        );

        assert!(issues.iter().any(|issue| issue.kind == IssueKind::Failed));
        let (stored, query_issues) = manager.query_metadata(&MetadataQuery::default());
        assert!(query_issues.is_empty(), "{query_issues:?}");
        assert_eq!(stored.len(), 1, "the record is saved to the rebuilt store");
        let backups = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"))
            .count();
        assert_eq!(backups, 1);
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
    fn a_symlinked_metadata_store_is_refused_not_followed() {
        use std::os::unix::fs::symlink;
        let (mut manager, dir) = open();
        std::fs::create_dir_all(&dir).unwrap();
        let outside = dir.join("outside-store");
        symlink(&outside, dir.join("media.sqlite3")).expect("a planted symlink for the store");

        let issues = manager.append_metadata(
            record("md-1", MetadataKind::Observation),
            &CapturePolicy::default(),
        );

        assert!(issues.iter().any(|issue| issue.kind == IssueKind::Failed));
        assert!(
            !outside.exists(),
            "the database was not created through the symlink"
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
