//! The unified Recorder/Writer/MediaManager data boundary (#193, RFC #198): ephemeral media
//! strictly in memory, persistent artifacts on the filesystem, structured metadata in a small
//! store — with leases and TTL GC so a reader can hold an item past its expiry without pinning
//! memory forever. Nothing here panics on bad input; every call returns what it has plus
//! `Issue`s.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use contracts::{
    ArtifactDescriptor, Issue, IssueKind, LeaseId, MediaId, MediaKind, MediaLocation, MediaRef,
    MetadataKind, MetadataRecord, TtlPolicy,
};
use sha2::{Digest, Sha256};

use crate::database::{
    Database, Schema, artifacts_repo, from_unix_millis, metadata_repo, unix_millis,
};

/// The default hold a reader gets on an item: long enough to read a frame, short enough that a
/// crashed reader cannot pin memory for long.
pub const DEFAULT_LEASE_TTL: Duration = Duration::from_secs(300);

/// How much ephemeral media one manager holds by default (32 MiB, as the evidence cache).
pub const DEFAULT_EPHEMERAL_BUDGET_BYTES: u64 = 32 * 1024 * 1024;

/// The caller's capture rules, passed in so the manager applies no policy of its own: when
/// capture is paused (Secure Input, lock) or the frontmost app is denied, sensitive records,
/// ephemeral media and artifacts are refused with an `Issue` noting why — a privacy gate that
/// degrades, never fails.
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
    /// Incomplete writes removed from `media/tmp`.
    pub temp_files_removed: usize,
    /// Unreferenced objects removed from `media/objects`.
    pub orphan_objects_removed: usize,
    /// Rows whose object file was missing and were therefore dropped.
    pub missing_rows_removed: usize,
    /// Legacy `media/<name>` files imported into the object store this sweep.
    pub imported_legacy: usize,
    /// What the artifact sweep could not do; an unavailable store skips the sweep instead of
    /// deleting files its rows cannot vouch for.
    pub issues: Vec<Issue>,
}

/// What a put may do when the newcomer does not fit the ephemeral budget.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EphemeralEviction {
    /// Refuse with `OverBudget` and evict nothing; the historical behavior.
    #[default]
    Refuse,
    /// Reclaim eligible items first; if the newcomer still cannot fit, refuse without
    /// evicting anything.
    Evict,
}

/// An item's value to later put-time evictions. TTL `gc` still reclaims every item once it is
/// expired and unleased, so a pinned item cannot pin memory forever.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EphemeralPriority {
    /// A frame of a display the user is not looking at: reclaimed before normal frames.
    InactiveDisplay,
    /// An ordinary item (an active display, or no display identity).
    #[default]
    Normal,
    /// Never reclaimed by a put.
    Pinned,
}

/// Per-put ephemeral storage policy. `Default` is the refuse-only behavior of
/// [`MediaManager::put_ephemeral`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EphemeralPutOptions {
    /// Per-put budget override; `None` uses the manager's budget.
    pub budget_bytes: Option<u64>,
    pub eviction: EphemeralEviction,
    /// The display the item shows. Each display's newest unexpired frame (a `Frame` or
    /// `Screenshot`) is protected from evictions made for another display.
    pub display: Option<u64>,
    pub priority: EphemeralPriority,
}

/// What one put did: the stored handle, the items it reclaimed in eviction order, and why it
/// was refused. A refused put never evicts anything.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EphemeralPutReport {
    pub media: Option<MediaRef>,
    pub evicted: Vec<MediaId>,
    pub issues: Vec<Issue>,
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

/// What one artifact-store sweep did.
#[derive(Debug, Default)]
struct ArtifactSweep {
    temp_files_removed: usize,
    orphan_objects_removed: usize,
    missing_rows_removed: usize,
    imported_legacy: usize,
    issues: Vec<Issue>,
}

/// The subdirectories of the artifact root: content-addressed objects and in-flight writes.
const OBJECTS_DIR: &str = "objects";
const TMP_DIR: &str = "tmp";

/// What one row's object looked like during a sweep. `Unreadable` is not `Missing`: a
/// transient permission, sharing or I/O error must keep the row and its object.
enum ObjectCheck {
    Present,
    Missing,
    Damaged,
    Unreadable(String),
}

/// One ephemeral item in memory: its bytes and the handle that names it.
#[derive(Debug)]
struct EphemeralItem {
    media: MediaRef,
    bytes: Vec<u8>,
    /// Insertion sequence, for a deterministic oldest-first eviction order.
    seq: u64,
    /// The display this item shows, when the caller named one.
    display: Option<u64>,
    priority: EphemeralPriority,
}

/// Only buffers at least this large are worth retaining: smaller frames allocate cheaply and
/// would crowd out the high-resolution buffers the pool exists for.
const BUFFER_POOL_MIN_BYTES: usize = 256 * 1024;
/// The default number of retained buffers.
const DEFAULT_BUFFER_POOL_BUFFERS: usize = 16;
/// The default total capacity of retained buffers.
const DEFAULT_BUFFER_POOL_BYTES: usize = 16 * 1024 * 1024;

/// A bounded pool of zeroed frame buffers, so a burst of high-resolution puts reuses
/// allocations instead of spiking transient memory. It holds no item identity and no reference
/// to a session: a released buffer is zeroed across its whole capacity before it is retained,
/// so neither stale pixels nor an earlier session's content can be observed through a later
/// put. Buffers are stored with `len == capacity` after zeroing; `take` empties the length
/// before the caller fills it.
#[derive(Debug)]
struct BufferPool {
    buffers: Vec<Vec<u8>>,
    /// Sum of the retained buffers' capacities.
    bytes: usize,
    byte_cap: usize,
    count_cap: usize,
    /// Test-only count of puts served from the pool.
    #[cfg(test)]
    reuses: u64,
}

impl BufferPool {
    fn new(byte_cap: usize, count_cap: usize) -> Self {
        Self {
            buffers: Vec::new(),
            bytes: 0,
            byte_cap,
            count_cap,
            #[cfg(test)]
            reuses: 0,
        }
    }

    /// A buffer with at least `len` capacity, preferring the smallest suitable one. A frame
    /// below [`BUFFER_POOL_MIN_BYTES`] allocates its own buffer rather than consuming a
    /// retained high-resolution one, and a buffer more than twice `len` is left for a frame
    /// that needs it: excess checked-out capacity is otherwise uncounted, and a 16 MiB buffer
    /// backing a 300 KiB frame would defeat the item budget and the pool caps. The returned
    /// buffer is empty.
    fn take(&mut self, len: usize) -> Vec<u8> {
        if len < BUFFER_POOL_MIN_BYTES {
            return Vec::with_capacity(len);
        }
        let largest_useful = len.saturating_mul(2);
        let smallest = self
            .buffers
            .iter()
            .enumerate()
            .filter(|(_, buffer)| buffer.capacity() >= len && buffer.capacity() <= largest_useful)
            .min_by_key(|(_, buffer)| buffer.capacity())
            .map(|(index, _)| index);
        if let Some(index) = smallest {
            let mut buffer = self.buffers.swap_remove(index);
            self.bytes = self.bytes.saturating_sub(buffer.capacity());
            #[cfg(test)]
            {
                self.reuses += 1;
            }
            buffer.clear();
            return buffer;
        }
        Vec::with_capacity(len)
    }

    /// Retains a released buffer if it is large enough and both caps allow it, zeroing its
    /// whole capacity first; otherwise the buffer is dropped.
    fn release(&mut self, mut buffer: Vec<u8>) {
        let capacity = buffer.capacity();
        if capacity < BUFFER_POOL_MIN_BYTES
            || self.buffers.len() >= self.count_cap
            || self.bytes.saturating_add(capacity) > self.byte_cap
        {
            return;
        }
        // `resize` fills any capacity beyond the current length; `fill` zeroes the bytes the
        // frame itself occupied.
        buffer.resize(capacity, 0);
        buffer.fill(0);
        self.bytes += capacity;
        self.buffers.push(buffer);
    }
}

/// One item a put may reclaim, with its eviction-rank key (`expired`, not inactive, not a
/// frame, sequence; ascending) and its size in bytes.
struct Reclaimable {
    rank: (u8, u8, u8, u64),
    id: MediaId,
    size: u64,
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
    /// Large released frame buffers, reused by later puts; bounded separately from the
    /// ephemeral budget and always zeroed before reuse.
    buffer_pool: BufferPool,
    next_seq: u64,
    next_media: u64,
    next_lease: u64,
    /// Insertion order; `gc` walks it oldest first.
    order: Vec<MediaId>,
    ephemeral: HashMap<MediaId, EphemeralItem>,
    leases: HashMap<String, Lease>,
    artifacts: HashMap<MediaId, ArtifactDescriptor>,
    /// Logical names already recorded, so a reused name is refused; loaded with the rows.
    artifact_names: HashMap<String, MediaId>,
    /// The rows and the legacy files were loaded/swept once this run.
    artifacts_loaded: bool,
    artifacts_swept: bool,
    /// How old a temp file or unreferenced object must be before the sweep removes it, so a
    /// second writer's in-flight file is not mistaken for a crash leftover.
    sweep_grace: Duration,
    /// Objects whose content this process has already hashed, with the mtime and length they
    /// had then, so repeated `gc` sweeps do not re-read the whole store.
    verified_objects: HashMap<PathBuf, (SystemTime, u64)>,
    metadata: Vec<MetadataRecord>,
    /// `base/media.sqlite3`, opened lazily so a memory-only manager never touches the disk.
    db: Option<Database>,
}

/// `Observation`s and `BubbleFeedback`s carry what the user saw or did; `SessionTransition`s
/// are coarse state a paused session still records.
fn is_sensitive(kind: contracts::MetadataKind) -> bool {
    !matches!(kind, contracts::MetadataKind::SessionTransition)
}

/// The lowercase hex SHA-256 of `data`, the object store's content identity (#220).
fn sha256_hex(data: &[u8]) -> String {
    hex_digest(Sha256::digest(data))
}

/// The lowercase hex form of a digest.
fn hex_digest(digest: impl AsRef<[u8]>) -> String {
    let mut hex = String::with_capacity(64);
    for byte in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Streams a file through SHA-256, so an existing object is verified by content rather than
/// trusted by its name or length.
fn file_sha256(path: &Path) -> std::io::Result<String> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex_digest(hasher.finalize()))
}

/// Whether `time` survives the index's millisecond round trip. A row whose time does not
/// cannot be reloaded, so such a write is refused rather than leaving a row that load skips
/// while a sweep would keep it.
fn is_storable_time(time: SystemTime) -> bool {
    from_unix_millis(unix_millis(time)).is_some()
}

/// The object path relative to the artifact root, always `objects/<2 hex>/<sha256>`.
fn object_rel_path(hex: &str) -> String {
    format!("{OBJECTS_DIR}/{}/{hex}", &hex[..2])
}

/// The two path components of a stored object path, or `None` when it is not exactly
/// `objects/<2 hex>/<64 hex>` under the artifact root. A row with any other shape is refused
/// rather than joined into a path that could leave the root.
fn object_parts(object: &str) -> Option<(&str, &str)> {
    let mut components = Path::new(object).components();
    let root = components.next()?;
    let prefix = components.next()?;
    let name = components.next()?;
    if components.next().is_some() {
        return None;
    }
    let (
        std::path::Component::Normal(root),
        std::path::Component::Normal(prefix),
        std::path::Component::Normal(name),
    ) = (root, prefix, name)
    else {
        return None;
    };
    let root = root.to_str()?;
    let prefix = prefix.to_str()?;
    let name = name.to_str()?;
    (root == OBJECTS_DIR
        && prefix.len() == 2
        && name.len() == 64
        && prefix.bytes().all(|byte| byte.is_ascii_hexdigit())
        && name.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .then_some((prefix, name))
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
            buffer_pool: BufferPool::new(DEFAULT_BUFFER_POOL_BYTES, DEFAULT_BUFFER_POOL_BUFFERS),
            next_seq: 0,
            next_media: 0,
            next_lease: 0,
            order: Vec::new(),
            ephemeral: HashMap::new(),
            leases: HashMap::new(),
            artifacts: HashMap::new(),
            artifact_names: HashMap::new(),
            artifacts_loaded: false,
            artifacts_swept: false,
            sweep_grace: Duration::from_secs(10 * 60),
            verified_objects: HashMap::new(),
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

    /// The issue a media write would receive under `policy`, computed without touching the store.
    /// A caller that must not even sweep or lock before admission (for example a port adapter
    /// that sweeps before every put) checks this first; every write method checks it again.
    pub fn capture_refusal(&self, policy: &CapturePolicy<'_>, subject: &str) -> Option<Issue> {
        capture_refusal_issue(policy, subject)
    }

    /// Stores bytes strictly in memory with a TTL; they are never written to disk. A put that
    /// would pass the ephemeral budget is refused with `OverBudget` — a leased item is never
    /// evicted to make room. [`Self::put_ephemeral_with`] opts into budget eviction explicitly.
    ///
    /// The privacy gate is applied first: a paused capture or a denied frontmost app refuses the
    /// put with `PermissionDenied`, stores nothing and creates no file. Every ephemeral media
    /// kind is sensitive.
    pub fn put_ephemeral(
        &mut self,
        kind: MediaKind,
        bytes: &[u8],
        ttl: TtlPolicy,
        budget_bytes: Option<u64>,
        policy: &CapturePolicy<'_>,
    ) -> (Option<MediaRef>, Vec<Issue>) {
        let report = self.put_ephemeral_with(
            kind,
            bytes,
            ttl,
            ttl.created_at,
            EphemeralPutOptions {
                budget_bytes,
                ..EphemeralPutOptions::default()
            },
            policy,
        );
        (report.media, report.issues)
    }

    /// Stores bytes in memory under an explicit policy. An evicting put reclaims, in order,
    /// expired items, then frames of inactive displays, then other unleased frames, then the
    /// oldest item — never a live-leased item, a pinned one, or a display's newest unexpired
    /// frame (unless the newcomer belongs to that display). If the newcomer still cannot fit,
    /// the put is refused and **nothing** is evicted. `now` is the clock used for TTL expiry
    /// and lease liveness; pass the same clock to `gc`. Ephemeral bytes never reach disk.
    ///
    /// The privacy gate runs before the budget check or any eviction: a paused capture or a
    /// denied frontmost app refuses the put with `PermissionDenied` and stores nothing.
    pub fn put_ephemeral_with(
        &mut self,
        kind: MediaKind,
        bytes: &[u8],
        ttl: TtlPolicy,
        now: SystemTime,
        options: EphemeralPutOptions,
        policy: &CapturePolicy<'_>,
    ) -> EphemeralPutReport {
        let mut report = EphemeralPutReport::default();
        if let Some(issue) = self.capture_refusal(policy, &format!("ephemeral {kind:?} media")) {
            report.issues.push(issue);
            return report;
        }
        let budget = options.budget_bytes.unwrap_or(self.ephemeral_budget_bytes);
        let newcomer = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if newcomer > budget {
            report.issues.push(if options.eviction == EphemeralEviction::Refuse {
                // Refuse keeps its historical message for every over-budget put.
                ephemeral_over_budget(bytes.len(), budget)
            } else {
                Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "ephemeral media of {} bytes is larger than the {} byte budget; not stored",
                        bytes.len(),
                        budget
                    ),
                )
            });
            return report;
        }
        if self.ephemeral_bytes.saturating_add(newcomer) > budget {
            if options.eviction == EphemeralEviction::Refuse {
                report
                    .issues
                    .push(ephemeral_over_budget(bytes.len(), budget));
                return report;
            }
            let candidates = self.reclaimable(now, options.display);
            let reclaimable = candidates
                .iter()
                .fold(0u64, |sum, candidate| sum.saturating_add(candidate.size));
            if self
                .ephemeral_bytes
                .saturating_sub(reclaimable)
                .saturating_add(newcomer)
                > budget
            {
                report.issues.push(Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "ephemeral media of {} bytes would pass the {} byte budget; not stored \
                         ({} of {} bytes are reclaimable; live leases, pinned items and each \
                         display's newest frame were kept)",
                        bytes.len(),
                        budget,
                        reclaimable,
                        self.ephemeral_bytes
                    ),
                ));
                return report;
            }
            for candidate in candidates {
                if self.ephemeral_bytes.saturating_add(newcomer) <= budget {
                    break;
                }
                if let Some(item) = self.ephemeral.remove(&candidate.id) {
                    self.ephemeral_bytes = self.ephemeral_bytes.saturating_sub(candidate.size);
                    self.buffer_pool.release(item.bytes);
                    report.evicted.push(candidate.id);
                }
            }
            // `gc` indexes `ephemeral` while walking `order`; a stale id would panic.
            self.order.retain(|id| self.ephemeral.contains_key(id));
        }
        report.media =
            Some(self.insert_ephemeral(kind, bytes, ttl, options.display, options.priority));
        report
    }

    /// Items a put may reclaim, in eviction order, with their sizes: expired first, then
    /// inactive-display items, then frames, then the rest, oldest first. Live-leased items,
    /// pinned items and each display's newest unexpired frame are excluded.
    fn reclaimable(&self, now: SystemTime, incoming_display: Option<u64>) -> Vec<Reclaimable> {
        // Protection is per display's newest *frame*: a newer crop or clip on the same
        // display must not shield itself while the frame it belongs to stays evictable.
        let mut newest: HashMap<u64, (u64, &MediaId)> = HashMap::new();
        for (id, item) in &self.ephemeral {
            let Some(display) = item.display else {
                continue;
            };
            if is_expired(item, now) || !is_frame_kind(item.media.kind) {
                continue;
            }
            let newer = newest.get(&display).is_none_or(|(seq, _)| item.seq > *seq);
            if newer {
                newest.insert(display, (item.seq, id));
            }
        }
        let mut candidates: Vec<Reclaimable> = self
            .ephemeral
            .iter()
            .filter(|(id, item)| {
                if item.priority == EphemeralPriority::Pinned
                    || is_live_leased(id, &self.leases, now)
                {
                    return false;
                }
                match (item.display, incoming_display) {
                    (Some(display), incoming) if incoming != Some(display) => newest
                        .get(&display)
                        .is_none_or(|(_, newest_id)| *newest_id != *id),
                    _ => true,
                }
            })
            .map(|(id, item)| Reclaimable {
                rank: (
                    u8::from(!is_expired(item, now)),
                    u8::from(item.priority != EphemeralPriority::InactiveDisplay),
                    u8::from(!is_frame_kind(item.media.kind)),
                    item.seq,
                ),
                id: id.clone(),
                size: u64::try_from(item.bytes.len()).unwrap_or(u64::MAX),
            })
            .collect();
        candidates.sort_by_key(|candidate| candidate.rank);
        candidates
    }

    /// Inserts one item and returns its handle; callers have already made room.
    fn insert_ephemeral(
        &mut self,
        kind: MediaKind,
        bytes: &[u8],
        ttl: TtlPolicy,
        display: Option<u64>,
        priority: EphemeralPriority,
    ) -> MediaRef {
        self.next_media += 1;
        let id = format!("m-{}", self.next_media);
        self.next_seq += 1;
        let media = MediaRef {
            id: id.clone(),
            kind,
            location: MediaLocation::Memory,
            ttl: Some(ttl),
            size_bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            created_at: ttl.created_at,
            issues: Vec::new(),
        };
        self.ephemeral_bytes = self
            .ephemeral_bytes
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        self.order.push(id.clone());
        let mut stored = self.buffer_pool.take(bytes.len());
        stored.extend_from_slice(bytes);
        self.ephemeral.insert(
            id,
            EphemeralItem {
                media: media.clone(),
                bytes: stored,
                seq: self.next_seq,
                display,
                priority,
            },
        );
        media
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

    /// Writes a user-approved persistent artifact into the content-addressed store and records
    /// its descriptor under `file_name`: identical bytes are stored once, while the logical
    /// name stays unique and exact. A file name that is not one safe path segment is refused;
    /// so is a name already recorded, even after a restart.
    ///
    /// The privacy gate runs before any directory, database or object write: a paused capture or
    /// a denied frontmost app refuses the artifact with `PermissionDenied` and writes nothing.
    pub fn put_artifact(
        &mut self,
        file_name: &str,
        bytes: &[u8],
        media_type: &str,
        now: SystemTime,
        policy: &CapturePolicy<'_>,
    ) -> (Option<ArtifactDescriptor>, Vec<Issue>) {
        if let Some(issue) = self.capture_refusal(policy, &format!("artifact {file_name:?}")) {
            return (None, vec![issue]);
        }
        if !is_safe_file_name(file_name) {
            return (
                None,
                vec![Issue::new(
                    IssueKind::Failed,
                    format!("artifact file name {file_name:?} is not a safe single path segment"),
                )],
            );
        }
        // Refuse before any object is written: a descriptor the index cannot reload would
        // otherwise occupy its name and id while `load_artifacts` skips it.
        if !is_storable_time(now) {
            return (
                None,
                vec![Issue::new(
                    IssueKind::Failed,
                    format!("artifact timestamp {now:?} is outside the range the index can store"),
                )],
            );
        }
        let mut issues = self.ensure_database();
        if !self.artifacts_swept {
            let sweep = self.sweep_artifacts();
            issues.extend(sweep.issues);
            self.artifacts_swept = true;
        }
        // The base first: a base created lazily was never canonicalized, so a symlink planted
        // at it before the first write must be refused here, not resolved.
        if let Err(error) =
            ensure_real_dir(&self.base).and_then(|()| ensure_real_dir(&self.artifact_root))
        {
            issues.push(Issue::new(
                IssueKind::Failed,
                format!("cannot create {}: {error}", self.artifact_root.display()),
            ));
            return (None, issues);
        }
        if self.artifact_names.contains_key(file_name) {
            issues.push(Issue::new(
                IssueKind::Failed,
                format!("artifact {file_name:?} already exists; refusing to replace it"),
            ));
            return (None, issues);
        }
        if !self.db.as_ref().is_some_and(Database::writable) {
            issues.push(Issue::new(
                IssueKind::Failed,
                "the artifact index is unavailable; the artifact was not written".to_owned(),
            ));
            return (None, issues);
        }

        let hex = match self.store_object(bytes) {
            Ok(hex) => hex,
            Err(issue) => {
                issues.push(issue);
                return (None, issues);
            }
        };
        match self.record_artifact(file_name, &hex, media_type, bytes.len(), now) {
            Ok(descriptor) => {
                issues.extend(self.checkpoint_if_due());
                (Some(descriptor), issues)
            }
            Err(issue) => {
                issues.push(issue);
                (None, issues)
            }
        }
    }

    /// Runs a passive WAL checkpoint for a caller's periodic tick. Writes also check the log
    /// size themselves. A manager that has not opened the database does nothing, so an
    /// ephemeral-only caller still creates no file (Invariant 4). A checkpoint a reader keeps
    /// from completing is returned as an `Issue` and retried on a later tick.
    pub fn checkpoint(&mut self) -> Vec<Issue> {
        self.db
            .as_ref()
            .map(Database::checkpoint_passive)
            .unwrap_or_default()
    }

    /// The threshold check after a successful write. The database is opened lazily, so this
    /// never opens it.
    fn checkpoint_if_due(&self) -> Vec<Issue> {
        self.db
            .as_ref()
            .and_then(Database::checkpoint_if_due)
            .unwrap_or_default()
    }

    /// The descriptor of a stored artifact. Persisted descriptors are loaded on the first
    /// database-backed operation of this manager (a put, a metadata call or `gc`).
    pub fn get_artifact(&self, id: &MediaId) -> Option<ArtifactDescriptor> {
        self.artifacts.get(id).cloned()
    }

    /// Writes `bytes` into `media/tmp`, fsyncs, then atomically renames it to its
    /// content-addressed object path. Identical bytes already stored are reused. On failure the
    /// temporary file is removed, so no half-written bytes match a descriptor.
    fn store_object(&self, bytes: &[u8]) -> Result<String, Issue> {
        use std::io::Write as _;
        let hex = sha256_hex(bytes);
        self.store_content(&hex, |file| file.write_all(bytes))?;
        Ok(hex)
    }

    /// Copies `source` into the object store under its already-computed `hex`, so importing a
    /// legacy file streams it instead of buffering it in memory. The copied object is re-hashed:
    /// the source must still hold the content its name claims.
    fn store_object_from_file(&self, source: &Path, hex: &str) -> Result<(), Issue> {
        let mut input = std::fs::File::open(source).map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("cannot read {}: {error}", source.display()),
            )
        })?;
        self.store_content(hex, |file| std::io::copy(&mut input, file).map(|_| ()))?;
        let target = self.artifact_root.join(object_rel_path(hex));
        match file_sha256(&target) {
            Ok(actual) if actual == hex => Ok(()),
            Ok(actual) => {
                std::fs::remove_file(&target).ok();
                Err(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "{} changed while it was imported (sha256:{actual}); not stored",
                        source.display()
                    ),
                ))
            }
            Err(error) => Err(Issue::new(
                IssueKind::Failed,
                format!(
                    "cannot verify imported object {}: {error}",
                    target.display()
                ),
            )),
        }
    }

    /// The shared write path: reuse an existing object after verifying its hash, otherwise
    /// write through `write` into a fresh temporary file and rename it into place.
    fn store_content(
        &self,
        hex: &str,
        write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
    ) -> Result<(), Issue> {
        let objects_root = self.artifact_root.join(OBJECTS_DIR);
        let prefix_dir = objects_root.join(&hex[..2]);
        let target = prefix_dir.join(hex);

        // A planted link anywhere in the chain would redirect the write out of the root.
        ensure_real_dir(&self.base)
            .and_then(|()| ensure_real_dir(&self.artifact_root))
            .and_then(|()| ensure_real_dir(&objects_root))
            .and_then(|()| ensure_real_dir(&prefix_dir))
            .map_err(|error| {
                Issue::new(
                    IssueKind::Failed,
                    format!("cannot create {}: {error}", prefix_dir.display()),
                )
            })?;

        match std::fs::symlink_metadata(&target) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(Issue::new(
                    IssueKind::Failed,
                    format!("{} is a symlink; refusing to reuse it", target.display()),
                ));
            }
            Ok(metadata) if metadata.is_file() => {
                return match file_sha256(&target) {
                    Ok(actual) if actual == hex => Ok(()),
                    Ok(actual) => Err(Issue::new(
                        IssueKind::Failed,
                        format!(
                            "object {} hashes to sha256:{actual}, not sha256:{hex}; refusing to \
                             reuse it",
                            target.display()
                        ),
                    )),
                    Err(error) => Err(Issue::new(
                        IssueKind::Failed,
                        format!("cannot verify object {}: {error}", target.display()),
                    )),
                };
            }
            Ok(_) => {
                return Err(Issue::new(
                    IssueKind::Failed,
                    format!("{} exists and is not a regular file", target.display()),
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(Issue::new(
                    IssueKind::Failed,
                    format!("cannot inspect {}: {error}", target.display()),
                ));
            }
        }

        let tmp_root = self.artifact_root.join(TMP_DIR);
        ensure_real_dir(&tmp_root).map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("cannot create {}: {error}", tmp_root.display()),
            )
        })?;
        let temp = tmp_root.join(format!(
            "{}-{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let write_result = (|| -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)?;
            write(&mut file)?;
            file.sync_all()
        })();
        if let Err(error) = write_result {
            std::fs::remove_file(&temp).ok();
            return Err(Issue::new(
                IssueKind::Failed,
                format!("cannot write {}: {error}", temp.display()),
            ));
        }
        if let Err(error) = std::fs::rename(&temp, &target) {
            std::fs::remove_file(&temp).ok();
            // Another writer may have installed the same content first; that is dedup, not a
            // failure, as long as what is there hashes to the expected content.
            if matches!(file_sha256(&target), Ok(actual) if actual == hex) {
                return Ok(());
            }
            return Err(Issue::new(
                IssueKind::Failed,
                format!(
                    "cannot move {} to {}: {error}",
                    temp.display(),
                    target.display()
                ),
            ));
        }
        sync_dir(&prefix_dir);
        Ok(())
    }

    /// Records a new logical name for the object `hex`, inserting the row before returning so
    /// a name that cannot be persisted is never reported as stored.
    fn record_artifact(
        &mut self,
        file_name: &str,
        hex: &str,
        media_type: &str,
        size_bytes: usize,
        created_at: SystemTime,
    ) -> Result<ArtifactDescriptor, Issue> {
        if !is_storable_time(created_at) {
            return Err(Issue::new(
                IssueKind::Failed,
                format!(
                    "artifact {file_name:?} was not recorded: its timestamp is outside the \
                         range the index can store"
                ),
            ));
        }
        let object = object_rel_path(hex);
        let path = self.artifact_root.join(&object);
        let hash = format!("sha256:{hex}");
        let id_num = self.next_media + 1;
        // Persisted artifacts use their own id namespace: an ephemeral item may be minted from
        // the same counter before the index is loaded, and both maps are keyed by this string.
        let id = format!("a-{id_num}");
        let row = artifacts_repo::StoredArtifact {
            media_id: id.clone(),
            name: file_name.to_owned(),
            object: object.clone(),
            sha256: hash.clone(),
            media_type: media_type.to_owned(),
            size_bytes: size_bytes as u64,
            created_at: unix_millis(created_at),
        };
        let stored = self
            .db
            .as_ref()
            .ok_or_else(|| {
                Issue::new(
                    IssueKind::Failed,
                    "the artifact index is unavailable".to_owned(),
                )
            })?
            .with_writable_connection(|conn| artifacts_repo::insert(conn, &row));
        match stored {
            Ok(()) => {}
            Err(issue) => {
                return Err(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "artifact {file_name:?} was not recorded ({}) so it is not stored",
                        issue.message
                    ),
                ));
            }
        }
        self.next_media = id_num;
        let descriptor = ArtifactDescriptor {
            media: MediaRef {
                id: id.clone(),
                kind: MediaKind::Artifact,
                location: MediaLocation::Filesystem {
                    path: path.clone(),
                    content_hash: hash.clone(),
                },
                ttl: None,
                size_bytes: size_bytes as u64,
                created_at,
                issues: Vec::new(),
            },
            path,
            content_hash: hash,
            media_type: media_type.to_owned(),
        };
        self.artifacts.insert(id.clone(), descriptor.clone());
        self.artifact_names.insert(file_name.to_owned(), id);
        Ok(descriptor)
    }

    /// Whether `path` is old enough that no live writer should still own it. A future mtime is
    /// treated as not old: deleting it could race another writer with a skewed clock.
    fn is_sweepable(&self, path: &Path) -> Result<bool, String> {
        let modified = std::fs::symlink_metadata(path)
            .and_then(|metadata| metadata.modified())
            .map_err(|error| {
                format!(
                    "cannot read the modification time of {}: {error}",
                    path.display()
                )
            })?;
        Ok(SystemTime::now()
            .duration_since(modified)
            .is_ok_and(|age| age >= self.sweep_grace))
    }

    /// Verifies one object path against its expected digest. A file already verified this run
    /// at the same mtime and length is trusted from the cache; anything else is re-hashed.
    fn check_object(&mut self, path: &Path, hex: &str) -> ObjectCheck {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return ObjectCheck::Missing;
            }
            Err(error) => {
                return ObjectCheck::Unreadable(format!(
                    "cannot inspect object {}: {error}",
                    path.display()
                ));
            }
        };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return ObjectCheck::Damaged;
        }
        let modified = match metadata.modified() {
            Ok(modified) => modified,
            Err(error) => {
                return ObjectCheck::Unreadable(format!(
                    "cannot read the modification time of {}: {error}",
                    path.display()
                ));
            }
        };
        if self.verified_objects.get(path) == Some(&(modified, metadata.len())) {
            return ObjectCheck::Present;
        }
        match file_sha256(path) {
            Ok(actual) if actual == hex => {
                self.verified_objects
                    .insert(path.to_owned(), (modified, metadata.len()));
                ObjectCheck::Present
            }
            Ok(_) => ObjectCheck::Damaged,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => ObjectCheck::Missing,
            Err(error) => {
                ObjectCheck::Unreadable(format!("cannot verify object {}: {error}", path.display()))
            }
        }
    }

    /// Reconciles the object store with the index: incomplete temporary files, legacy
    /// `media/<name>` files, rows whose object is missing, and objects no row references. The
    /// sweep is skipped entirely when the index is unavailable, because it cannot tell a
    /// current object from an orphan.
    fn sweep_artifacts(&mut self) -> ArtifactSweep {
        let mut sweep = ArtifactSweep::default();
        if !self.db.as_ref().is_some_and(Database::writable) {
            return sweep;
        }
        // The artifact root is `base/media`; checking only the final component would follow a
        // base replaced by a symlink after construction. Refuse the whole chain first.
        if let Err(error) =
            refuse_symlink(&self.base).and_then(|()| refuse_symlink(&self.artifact_root))
        {
            sweep.issues.push(Issue::new(
                IssueKind::Failed,
                format!("artifact sweep skipped: {error}"),
            ));
            return sweep;
        }
        let root = self.artifact_root.clone();
        match std::fs::symlink_metadata(&root) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                sweep.issues.push(Issue::new(
                    IssueKind::Failed,
                    format!("{} is a symlink; artifact sweep skipped", root.display()),
                ));
                return sweep;
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return sweep,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return sweep,
            Err(error) => {
                sweep.issues.push(Issue::new(
                    IssueKind::Failed,
                    format!("cannot inspect {}: {error}", root.display()),
                ));
                return sweep;
            }
        }

        // The object store itself must be a real directory: walking a symlink here would
        // enumerate (and the orphan pass would delete) files outside the artifact root.
        let objects_root = root.join(OBJECTS_DIR);
        match std::fs::symlink_metadata(&objects_root) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                sweep.issues.push(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "{} is a symlink; artifact sweep skipped",
                        objects_root.display()
                    ),
                ));
                return sweep;
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                sweep.issues.push(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "{} is not a directory; artifact sweep skipped",
                        objects_root.display()
                    ),
                ));
                return sweep;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                sweep.issues.push(Issue::new(
                    IssueKind::Failed,
                    format!("cannot inspect {}: {error}", objects_root.display()),
                ));
                return sweep;
            }
        }

        // 1. Incomplete writes. A crash between create and rename leaves only tmp files.
        let tmp_root = root.join(TMP_DIR);
        match std::fs::symlink_metadata(&tmp_root) {
            Ok(metadata) if metadata.file_type().is_symlink() => sweep.issues.push(Issue::new(
                IssueKind::Failed,
                format!(
                    "{} is a symlink; temporary files were not swept",
                    tmp_root.display()
                ),
            )),
            Ok(metadata) if metadata.is_dir() => match std::fs::read_dir(&tmp_root) {
                Ok(entries) => {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
                        if is_dir {
                            sweep.issues.push(Issue::new(
                                IssueKind::Failed,
                                format!(
                                    "unexpected directory {} in the artifact temporary area; \
                                         left in place",
                                    path.display()
                                ),
                            ));
                            continue;
                        }
                        match self.is_sweepable(&path) {
                            Ok(true) => {}
                            Ok(false) => continue,
                            Err(error) => {
                                sweep.issues.push(Issue::new(IssueKind::Failed, error));
                                continue;
                            }
                        }
                        match std::fs::remove_file(&path) {
                            Ok(()) => sweep.temp_files_removed += 1,
                            Err(error) => sweep.issues.push(Issue::new(
                                IssueKind::Failed,
                                format!("cannot remove {}: {error}", path.display()),
                            )),
                        }
                    }
                }
                Err(error) => sweep.issues.push(Issue::new(
                    IssueKind::Failed,
                    format!("cannot read {}: {error}", tmp_root.display()),
                )),
            },
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => sweep.issues.push(Issue::new(
                IssueKind::Failed,
                format!("cannot inspect {}: {error}", tmp_root.display()),
            )),
        }

        // 2. Rows whose object is gone or damaged. Reconcile before importing legacy files:
        // an import must never delete the last copy of bytes whose row is about to be dropped.
        let rows = self
            .db
            .as_ref()
            .map(|db| db.with_connection(artifacts_repo::all));
        let rows = match rows {
            Some(Ok(rows)) => rows,
            Some(Err(issue)) => {
                sweep.issues.push(issue);
                return sweep;
            }
            None => return sweep,
        };
        let mut referenced = HashSet::new();
        for row in rows {
            let safe_name = is_safe_file_name(&row.name);
            let parts = object_parts(&row.object);
            let expected = parts.map(|(_, name)| name);
            let timestamp = from_unix_millis(row.created_at);
            // The sweep and the loader must agree on which rows are usable; a row the loader
            // would skip must not stay behind occupying its name and id.
            let consistent = expected.is_some_and(|name| row.sha256 == format!("sha256:{name}"))
                && timestamp.is_some();
            if safe_name
                && consistent
                && let Some((prefix, name)) = parts
            {
                match self.check_object(&root.join(OBJECTS_DIR).join(prefix).join(name), name) {
                    ObjectCheck::Present => {
                        referenced.insert(row.object);
                        continue;
                    }
                    ObjectCheck::Unreadable(message) => {
                        sweep.issues.push(Issue::new(IssueKind::Failed, message));
                        // A transient read failure must not cost the row or the object.
                        referenced.insert(row.object);
                        continue;
                    }
                    ObjectCheck::Missing | ObjectCheck::Damaged => {}
                }
            }
            let removed = self.db.as_ref().map(|db| {
                db.with_writable_connection(|conn| artifacts_repo::delete(conn, &row.media_id))
            });
            match removed {
                Some(Ok(_)) => {}
                Some(Err(issue)) => {
                    sweep.issues.push(issue);
                    // Without a confirmed delete the object must stay referenced.
                    referenced.insert(row.object);
                    continue;
                }
                None => continue,
            }
            sweep.missing_rows_removed += 1;
            if let Some((prefix, name)) = parts {
                self.verified_objects
                    .remove(&root.join(OBJECTS_DIR).join(prefix).join(name));
            }
            self.artifacts.remove(&row.media_id);
            self.artifact_names.remove(&row.name);
            sweep.issues.push(Issue::new(
                IssueKind::Failed,
                if !safe_name {
                    format!(
                        "artifact name {:?} is not a safe path segment; its row was dropped",
                        row.name
                    )
                } else if parts.is_none() || expected.is_some_and(|name| {
                    row.sha256 != format!("sha256:{name}")
                }) {
                    format!(
                        "artifact {:?} has an unsafe or inconsistent object path {:?}; its row \
                         was dropped",
                        row.name, row.object
                    )
                } else if timestamp.is_none() {
                    format!(
                        "artifact {:?} has an unrepresentable timestamp; its row was dropped",
                        row.name
                    )
                } else {
                    format!(
                        "artifact {:?} pointed at missing or damaged object {}; its row was dropped",
                        row.name, row.object
                    )
                },
            ));
        }

        // 3. Legacy name-addressed files, imported once into the object store. A dropped row
        // has already freed its name, so its legacy file is imported rather than deleted.
        let (imported, imported_objects, legacy_issues) = self.import_legacy_artifacts();
        sweep.imported_legacy = imported;
        sweep.issues.extend(legacy_issues);
        // An imported object has a row of its own by now, but the row snapshot above predates
        // the import; reference those objects explicitly so the orphan pass cannot delete the
        // bytes the import just reused or created.
        referenced.extend(imported_objects);

        // 4. Objects no row references. The directory is walked without following symlinks.
        if objects_root.exists() {
            let mut files = Vec::new();
            walk_files(&objects_root, &mut files, &mut sweep.issues);
            for path in files {
                let object = relative_object_path(&root, &path);
                if object
                    .as_ref()
                    .is_some_and(|object| referenced.contains(object))
                {
                    continue;
                }
                match self.is_sweepable(&path) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(error) => {
                        sweep.issues.push(Issue::new(IssueKind::Failed, error));
                        continue;
                    }
                }
                match std::fs::remove_file(&path) {
                    Ok(()) => {
                        sweep.orphan_objects_removed += 1;
                        if object.is_none() {
                            sweep.issues.push(Issue::new(
                                IssueKind::Failed,
                                format!(
                                    "removed {} because it is not a valid object path",
                                    path.display()
                                ),
                            ));
                        }
                    }
                    Err(error) => sweep.issues.push(Issue::new(
                        IssueKind::Failed,
                        format!("cannot remove orphan object {}: {error}", path.display()),
                    )),
                }
            }
        }
        if sweep.orphan_objects_removed > 0 {
            sweep.issues.push(Issue::new(
                IssueKind::Failed,
                format!(
                    "removed {} unreferenced artifact object(s)",
                    sweep.orphan_objects_removed
                ),
            ));
        }
        sweep
    }

    /// Imports files written by the name-addressed store into the object store, keeping their
    /// logical names. A file whose name is already recorded is removed only when its bytes are
    /// the recorded content; otherwise it is reported and left. Symlinks are never followed.
    fn import_legacy_artifacts(&mut self) -> (usize, Vec<String>, Vec<Issue>) {
        let mut imported = 0;
        let mut imported_objects = Vec::new();
        let mut issues = Vec::new();
        let entries = match std::fs::read_dir(&self.artifact_root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return (0, imported_objects, issues);
            }
            Err(error) => {
                issues.push(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "cannot read {} for legacy artifacts: {error}",
                        self.artifact_root.display()
                    ),
                ));
                return (0, imported_objects, issues);
            }
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if file_type.is_dir() {
                if name != OBJECTS_DIR && name != TMP_DIR {
                    issues.push(Issue::new(
                        IssueKind::Failed,
                        format!(
                            "unexpected directory {} in the artifact root; left in place",
                            entry.path().display()
                        ),
                    ));
                }
                continue;
            }
            if file_type.is_symlink() {
                issues.push(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "legacy artifact {} is a symlink; not followed",
                        entry.path().display()
                    ),
                ));
                continue;
            }
            if name == OBJECTS_DIR || name == TMP_DIR {
                issues.push(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "reserved artifact name {name:?} is a file, not a directory; left in place"
                    ),
                ));
                continue;
            }
            if !is_safe_file_name(&name) {
                issues.push(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "legacy artifact name {name:?} is not a safe path segment; left in place"
                    ),
                ));
                continue;
            }
            let metadata = match entry.metadata() {
                Ok(metadata) if metadata.is_file() => metadata,
                Ok(_) => {
                    issues.push(Issue::new(
                        IssueKind::Failed,
                        format!(
                            "legacy artifact {} is not a regular file; left in place",
                            entry.path().display()
                        ),
                    ));
                    continue;
                }
                Err(error) => {
                    issues.push(Issue::new(
                        IssueKind::Failed,
                        format!(
                            "cannot inspect legacy artifact {}: {error}",
                            entry.path().display()
                        ),
                    ));
                    continue;
                }
            };
            // Hash the file in a stream; an import must not buffer a large legacy blob.
            let hex = match file_sha256(&entry.path()) {
                Ok(hex) => hex,
                Err(error) => {
                    issues.push(Issue::new(
                        IssueKind::Failed,
                        format!(
                            "cannot read legacy artifact {}: {error}",
                            entry.path().display()
                        ),
                    ));
                    continue;
                }
            };
            if let Some(existing) = self
                .artifact_names
                .get(&name)
                .and_then(|id| self.artifacts.get(id))
            {
                let object_present = matches!(
                    file_sha256(&self.artifact_root.join(object_rel_path(&hex))),
                    Ok(actual) if actual == hex
                );
                if existing.content_hash == format!("sha256:{hex}") && object_present {
                    match std::fs::remove_file(entry.path()) {
                        Ok(()) => {}
                        Err(error) => issues.push(Issue::new(
                            IssueKind::Failed,
                            format!(
                                "legacy artifact {} was already imported but could not be removed: \
                                 {error}",
                                entry.path().display()
                            ),
                        )),
                    }
                } else if existing.content_hash == format!("sha256:{hex}") {
                    issues.push(Issue::new(
                        IssueKind::Failed,
                        format!(
                            "the recorded object for legacy artifact {name:?} is missing; the \
                             legacy file was kept"
                        ),
                    ));
                } else {
                    issues.push(Issue::new(
                        IssueKind::Failed,
                        format!(
                            "legacy artifact {name:?} differs from the recorded artifact of that \
                             name; left in place"
                        ),
                    ));
                }
                continue;
            }
            if let Err(issue) = self.store_object_from_file(&entry.path(), &hex) {
                issues.push(issue);
                continue;
            }
            let created_at = metadata
                .modified()
                .ok()
                .filter(|time| is_storable_time(*time))
                .unwrap_or_else(SystemTime::now);
            let size = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
            match self.record_artifact(&name, &hex, "application/octet-stream", size, created_at) {
                Ok(_) => {
                    match std::fs::remove_file(entry.path()) {
                        Ok(()) => {}
                        Err(error) => issues.push(Issue::new(
                            IssueKind::Failed,
                            format!(
                                "imported legacy artifact {} but could not remove it: {error}",
                                entry.path().display()
                            ),
                        )),
                    }
                    imported += 1;
                    imported_objects.push(object_rel_path(&hex));
                }
                Err(issue) => issues.push(issue),
            }
        }
        (imported, imported_objects, issues)
    }

    /// Loads persisted descriptor rows once, so names stay unique across restarts and
    /// `get_artifact` sees them after the first database-backed call. A read-only store is
    /// still readable; only an unavailable connection is skipped, and its open failure was
    /// already reported. A read failure is returned and retried on the next call. A row whose
    /// path or hash is inconsistent or whose object is not a regular file is not served; it is
    /// reported, and the sweep drops it.
    fn load_artifacts(&mut self) -> Vec<Issue> {
        if self.artifacts_loaded {
            return Vec::new();
        }
        if !self.db.as_ref().is_some_and(Database::readable) {
            return Vec::new();
        }
        if let Err(error) =
            refuse_symlink(&self.base).and_then(|()| refuse_symlink(&self.artifact_root))
        {
            return vec![Issue::new(
                IssueKind::Failed,
                format!("stored artifacts were not loaded: {error}"),
            )];
        }
        let objects_root = self.artifact_root.join(OBJECTS_DIR);
        if std::fs::symlink_metadata(&objects_root)
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
        {
            return vec![Issue::new(
                IssueKind::Failed,
                format!(
                    "{} is a symlink; stored artifacts were not loaded",
                    objects_root.display()
                ),
            )];
        }
        let rows = match self
            .db
            .as_ref()
            .map(|db| db.with_connection(artifacts_repo::all))
        {
            Some(Ok(rows)) => rows,
            Some(Err(issue)) => return vec![issue],
            None => return Vec::new(),
        };
        self.artifacts_loaded = true;
        let mut issues = Vec::new();
        for row in rows {
            let Some((prefix, name)) = object_parts(&row.object) else {
                continue;
            };
            if !is_safe_file_name(&row.name) {
                continue;
            }
            let Some(created_at) = from_unix_millis(row.created_at) else {
                continue;
            };
            let id = row.media_id.clone();
            if let Some(seq) = id
                .strip_prefix("a-")
                .and_then(|number| number.parse::<u64>().ok())
            {
                self.next_media = self.next_media.max(seq);
            }
            let path = self.artifact_root.join(OBJECTS_DIR).join(prefix).join(name);
            // Never serve a descriptor whose hash does not name its object, or whose object is
            // not a regular file. Content is re-hashed by the sweep; loading checks identity.
            let consistent = row.sha256 == format!("sha256:{name}");
            let regular = std::fs::symlink_metadata(&path)
                .is_ok_and(|metadata| !metadata.file_type().is_symlink() && metadata.is_file());
            if !consistent || !regular {
                issues.push(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "artifact {:?} was not loaded: its object is missing or inconsistent",
                        row.name
                    ),
                ));
                continue;
            }
            let descriptor = ArtifactDescriptor {
                media: MediaRef {
                    id: id.clone(),
                    kind: MediaKind::Artifact,
                    location: MediaLocation::Filesystem {
                        path: path.clone(),
                        content_hash: row.sha256.clone(),
                    },
                    ttl: None,
                    size_bytes: row.size_bytes,
                    created_at,
                    issues: Vec::new(),
                },
                path,
                content_hash: row.sha256,
                media_type: row.media_type,
            };
            self.artifact_names.insert(row.name, id.clone());
            self.artifacts.insert(id, descriptor);
        }
        issues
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
        } else {
            issues.extend(self.checkpoint_if_due());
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
    /// Retries a failed artifact load, since an earlier call may have found the index
    /// temporarily unreadable.
    fn ensure_database(&mut self) -> Vec<Issue> {
        if self.db.is_some() {
            return self.load_artifacts();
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
        issues.extend(self.load_artifacts());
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

    /// Reclaims expired leases and expired-TTL ephemeral items deterministically, oldest first,
    /// never evicting an item a still-live lease holds. Strictly in memory: unlike [`Self::gc`],
    /// it never opens the database or touches `base/media`, so an ephemeral-only caller can
    /// sweep before every put without creating a file.
    pub fn gc_ephemeral(&mut self, now: SystemTime) -> GcReport {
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
                self.buffer_pool.release(item.bytes);
                report.evicted.push(id.clone());
            }
        }
        self.order.retain(|id| self.ephemeral.contains_key(id));
        report
    }

    /// Reclaims expired leases and ephemeral items in memory (see [`Self::gc_ephemeral`]), then
    /// — only when this manager has touched its persistent side — repairs the artifact store.
    /// A manager that has held ephemeral frames only still creates no file on disk.
    pub fn gc(&mut self, now: SystemTime) -> GcReport {
        let mut report = self.gc_ephemeral(now);

        // Artifacts are swept only when this manager has touched the persistent side, so a
        // manager that has held ephemeral frames only still creates no file on disk.
        if self.db.is_some() || self.artifact_root.exists() || !self.artifacts.is_empty() {
            report.issues.extend(self.ensure_database());
            let sweep = self.sweep_artifacts();
            report.temp_files_removed = sweep.temp_files_removed;
            report.orphan_objects_removed = sweep.orphan_objects_removed;
            report.missing_rows_removed = sweep.missing_rows_removed;
            report.imported_legacy = sweep.imported_legacy;
            report.issues.extend(sweep.issues);
            self.artifacts_swept = true;
            report.issues.extend(self.checkpoint_if_due());
        }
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

/// Best-effort directory fsync after a rename, so a crash right after a successful put is less
/// likely to lose the name. Windows has no directory fsync; the file itself was synced.
fn sync_dir(path: &Path) {
    #[cfg(unix)]
    {
        if let Ok(dir) = std::fs::File::open(path) {
            dir.sync_all().ok();
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Collects every non-directory entry under `root` without following symlinks, so a planted
/// link cannot make the sweep walk out of the object store.
fn walk_files(root: &Path, files: &mut Vec<PathBuf>, issues: &mut Vec<Issue>) {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => {
            issues.push(Issue::new(
                IssueKind::Failed,
                format!("cannot read {}: {error}", root.display()),
            ));
            return;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => walk_files(&path, files, issues),
            Ok(_) => files.push(path),
            Err(error) => issues.push(Issue::new(
                IssueKind::Failed,
                format!("cannot inspect {}: {error}", path.display()),
            )),
        }
    }
}

/// The object-relative path (`objects/<2 hex>/<hex>`) of a file under the artifact root.
fn relative_object_path(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            std::path::Component::Normal(part) => parts.push(part.to_str()?),
            _ => return None,
        }
    }
    let object = parts.join("/");
    object_parts(&object).map(|_| object.clone())
}

/// Is any live lease holding `id`?
fn is_leased(id: &MediaId, leases: &HashMap<String, Lease>) -> bool {
    leases.values().any(|lease| &lease.media_id == id)
}

/// Is a lease on `id` still live at `now`? An expired lease entry does not pin an item, even
/// before `gc` drops it.
fn is_live_leased(id: &MediaId, leases: &HashMap<String, Lease>, now: SystemTime) -> bool {
    leases
        .values()
        .any(|lease| &lease.media_id == id && now < lease.expires_at)
}

/// Whether an ephemeral item's TTL has passed at `now`.
fn is_expired(item: &EphemeralItem, now: SystemTime) -> bool {
    item.media.ttl.is_some_and(|ttl| ttl.is_expired(now))
}

/// Kinds that carry a display's picture, for the "unleased frames" eviction class.
fn is_frame_kind(kind: MediaKind) -> bool {
    matches!(kind, MediaKind::Frame | MediaKind::Screenshot)
}

/// The historical refuse message, shared by the refuse-only and evicting put paths.
fn ephemeral_over_budget(bytes: usize, budget: u64) -> Issue {
    Issue::new(
        IssueKind::OverBudget,
        format!(
            "ephemeral media of {bytes} bytes would pass the {budget} byte budget; \
             not stored (a leased item is never evicted to make room)"
        ),
    )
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

/// The privacy refusal every media write entry point shares: a paused capture or a denied
/// frontmost app refuses the write, stores nothing and creates no file. `subject` names what
/// would have been stored, for the issue the caller receives.
fn capture_refusal_issue(policy: &CapturePolicy<'_>, subject: &str) -> Option<Issue> {
    if policy.paused {
        return Some(Issue::new(
            IssueKind::PermissionDenied,
            format!("capture is paused; {subject} not stored"),
        ));
    }
    if frontmost_is_denied(policy) {
        return Some(Issue::new(
            IssueKind::PermissionDenied,
            format!(
                "frontmost app {:?} is on the deny list; {subject} not stored",
                policy.frontmost_app.unwrap_or_default()
            ),
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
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
        let mut manager = MediaManager::new(&dir);
        // Tests plant crash leftovers and expect the sweep to remove them at once.
        manager.sweep_grace = Duration::ZERO;
        (manager, dir)
    }

    /// Options for an evicting put against an explicit per-put budget.
    fn evicting(budget: u64) -> EphemeralPutOptions {
        EphemeralPutOptions {
            budget_bytes: Some(budget),
            eviction: EphemeralEviction::Evict,
            ..EphemeralPutOptions::default()
        }
    }

    /// Every file under the object store, walked without following symlinks.
    fn object_files(root: &Path) -> Vec<PathBuf> {
        fn walk(dir: &Path, files: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    walk(&path, files);
                } else {
                    files.push(path);
                }
            }
        }
        let objects = root.join(OBJECTS_DIR);
        let mut files = Vec::new();
        if objects.exists() {
            walk(&objects, &mut files);
        }
        files
    }

    /// The persisted artifact rows, read straight from `media.sqlite3`.
    fn artifact_rows(dir: &Path) -> Vec<(String, String, String, String)> {
        let conn = rusqlite::Connection::open(dir.join("media.sqlite3")).unwrap();
        let mut statement = conn
            .prepare("SELECT media_id, name, object, sha256 FROM artifacts ORDER BY rowid")
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn ephemeral_put_stays_in_memory_and_nothing_hits_disk() {
        let (mut manager, dir) = open();

        let (media, issues) = manager.put_ephemeral(
            MediaKind::Screenshot,
            b"fake pixels",
            ttl(T0, 30),
            Some(1_000_000),
            &CapturePolicy::default(),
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
    fn a_paused_capture_refuses_ephemeral_puts_without_storing_or_writing_anything() {
        let (mut manager, dir) = open();
        let policy = CapturePolicy {
            paused: true,
            ..CapturePolicy::default()
        };

        let (media, issues) = manager.put_ephemeral(
            MediaKind::Screenshot,
            b"secret pixels",
            ttl(T0, 30),
            Some(1_000_000),
            &policy,
        );

        assert!(media.is_none(), "a refused put has no handle");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].kind, IssueKind::PermissionDenied);
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "a refused ephemeral put creates no file or database"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_denied_frontmost_app_refuses_ephemeral_puts() {
        let (mut manager, dir) = open();
        let denied = ["BankApp".to_owned()];
        let policy = CapturePolicy {
            denied_apps: &denied,
            frontmost_app: Some("BankApp"),
            ..CapturePolicy::default()
        };

        let (media, issues) = manager.put_ephemeral(
            MediaKind::Screenshot,
            b"secret pixels",
            ttl(T0, 30),
            Some(1_000_000),
            &policy,
        );

        assert!(media.is_none());
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].kind, IssueKind::PermissionDenied);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_unidentified_frontmost_app_fails_closed_for_ephemeral_puts() {
        let (mut manager, dir) = open();
        let denied = ["BankApp".to_owned()];
        let policy = CapturePolicy {
            denied_apps: &denied,
            frontmost_app: None,
            ..CapturePolicy::default()
        };

        let (media, issues) = manager.put_ephemeral(
            MediaKind::Screenshot,
            b"secret pixels",
            ttl(T0, 30),
            Some(1_000_000),
            &policy,
        );

        assert!(
            media.is_none(),
            "an unknown app is denied whenever a deny list exists"
        );
        assert_eq!(issues[0].kind, IssueKind::PermissionDenied);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_allowing_policy_still_stores_ephemeral_bytes() {
        let (mut manager, dir) = open();
        let denied = ["BankApp".to_owned()];
        let policy = CapturePolicy {
            denied_apps: &denied,
            frontmost_app: Some("IDE"),
            ..CapturePolicy::default()
        };

        let (media, issues) = manager.put_ephemeral(
            MediaKind::Screenshot,
            b"allowed pixels",
            ttl(T0, 30),
            Some(1_000_000),
            &policy,
        );

        assert!(issues.is_empty(), "{issues:?}");
        let media = media.expect("allowed");
        assert_eq!(
            manager.get_ephemeral(&media.id).expect("held"),
            b"allowed pixels"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_paused_or_denied_capture_refuses_artifacts_before_writing_anything() {
        let (mut manager, dir) = open();
        let denied = ["BankApp".to_owned()];
        for policy in [
            CapturePolicy {
                paused: true,
                ..CapturePolicy::default()
            },
            CapturePolicy {
                denied_apps: &denied,
                frontmost_app: Some("BankApp"),
                ..CapturePolicy::default()
            },
            CapturePolicy {
                denied_apps: &denied,
                frontmost_app: None,
                ..CapturePolicy::default()
            },
        ] {
            let (artifact, issues) =
                manager.put_artifact("clip.png", b"png bytes", "image/png", T0, &policy);
            assert!(artifact.is_none());
            assert_eq!(issues.len(), 1);
            assert_eq!(issues[0].kind, IssueKind::PermissionDenied);
            assert!(
                !manager.artifact_root().exists(),
                "a refused artifact creates no directory"
            );
        }
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "no database or file was created by any refused artifact"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_allowing_policy_still_writes_artifacts() {
        let (mut manager, dir) = open();
        let denied = ["BankApp".to_owned()];
        let policy = CapturePolicy {
            denied_apps: &denied,
            frontmost_app: Some("IDE"),
            ..CapturePolicy::default()
        };

        let (artifact, issues) =
            manager.put_artifact("clip.png", b"png bytes", "image/png", T0, &policy);

        assert!(issues.is_empty(), "{issues:?}");
        assert!(artifact.is_some(), "an allowed artifact is written");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_over_budget_put_returns_an_issue_and_evicts_nothing() {
        let (mut manager, dir) = open();
        let budget = Some(10);

        let (first, issues) = manager.put_ephemeral(
            MediaKind::Frame,
            b"12345",
            ttl(T0, 30),
            budget,
            &CapturePolicy::default(),
        );
        assert!(issues.is_empty());
        let first = first.unwrap();
        let (lease, issues) = manager.acquire(&first.id, T0, Duration::from_secs(60));
        assert!(issues.is_empty());
        let lease = lease.unwrap();

        let (refused, issues) = manager.put_ephemeral(
            MediaKind::Frame,
            b"6789012",
            ttl(T0, 30),
            budget,
            &CapturePolicy::default(),
        );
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
    fn an_evicting_put_reclaims_expired_items_before_inactive_ones() {
        let (mut manager, dir) = open();
        let expired = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"aaaa",
                ttl(T0, 1),
                T0,
                evicting(10),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();
        let inactive = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"bbbb",
                ttl(T0, 30),
                T0,
                EphemeralPutOptions {
                    display: Some(1),
                    priority: EphemeralPriority::InactiveDisplay,
                    ..evicting(10)
                },
                &CapturePolicy::default(),
            )
            .media
            .unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            b"cccc",
            ttl(T0, 30),
            T0 + Duration::from_secs(5),
            EphemeralPutOptions {
                display: Some(1),
                ..evicting(10)
            },
            &CapturePolicy::default(),
        );

        assert!(report.issues.is_empty());
        assert_eq!(report.evicted, vec![expired.id]);
        assert!(report.media.is_some());
        assert!(
            manager.get_ephemeral(&inactive.id).is_some(),
            "an unexpired inactive item is only reclaimed after every expired one"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_evicting_put_prefers_frames_on_inactive_displays() {
        let (mut manager, dir) = open();
        let inactive = || EphemeralPutOptions {
            display: Some(2),
            priority: EphemeralPriority::InactiveDisplay,
            ..evicting(12)
        };
        let older_inactive = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"aaaa",
                ttl(T0, 30),
                T0,
                inactive(),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();
        let newest_inactive = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"bbbb",
                ttl(T0, 30),
                T0,
                inactive(),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();
        let active = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"cccc",
                ttl(T0, 30),
                T0,
                EphemeralPutOptions {
                    display: Some(1),
                    ..evicting(12)
                },
                &CapturePolicy::default(),
            )
            .media
            .unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            b"dddd",
            ttl(T0, 30),
            T0,
            EphemeralPutOptions {
                display: Some(1),
                ..evicting(12)
            },
            &CapturePolicy::default(),
        );

        assert!(report.issues.is_empty());
        assert_eq!(report.evicted, vec![older_inactive.id]);
        assert!(
            manager.get_ephemeral(&newest_inactive.id).is_some(),
            "each display keeps its newest frame"
        );
        assert!(
            manager.get_ephemeral(&active.id).is_some(),
            "an active-display frame is kept while an evictable inactive one remains"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_evicting_put_evicts_oldest_first_and_reports_the_order() {
        let (mut manager, dir) = open();
        let first = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"1111",
                ttl(T0, 30),
                T0,
                evicting(16),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();
        let second = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"2222",
                ttl(T0, 30),
                T0,
                evicting(16),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();
        let third = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"3333",
                ttl(T0, 30),
                T0,
                evicting(16),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            &[0u8; 16],
            ttl(T0, 30),
            T0,
            evicting(16),
            &CapturePolicy::default(),
        );

        assert!(report.issues.is_empty());
        assert_eq!(report.evicted, vec![first.id, second.id, third.id]);
        assert_eq!(report.media.unwrap().size_bytes, 16);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_live_lease_is_never_evicted_by_a_put() {
        let (mut manager, dir) = open();
        let leased = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"aaaaaa",
                ttl(T0, 30),
                T0,
                evicting(12),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();
        let unleased = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"bbbbb",
                ttl(T0, 30),
                T0,
                evicting(12),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();
        let (lease, issues) = manager.acquire(&leased.id, T0, Duration::from_secs(60));
        assert!(issues.is_empty());
        let lease = lease.unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            b"cccccc",
            ttl(T0, 30),
            T0,
            evicting(12),
            &CapturePolicy::default(),
        );

        assert!(report.issues.is_empty());
        assert_eq!(report.evicted, vec![unleased.id]);
        assert!(manager.get_ephemeral(&leased.id).is_some());
        assert!(manager.release(&lease).is_empty());
        std::fs::remove_dir_all(dir).ok();

        // With only the leased item left, the put is refused instead of evicting it.
        let (mut manager, dir) = open();
        let leased = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"aaaaaa",
                ttl(T0, 30),
                T0,
                evicting(10),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();
        let (lease, issues) = manager.acquire(&leased.id, T0, Duration::from_secs(60));
        assert!(issues.is_empty());
        let lease = lease.unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            b"bbbbbb",
            ttl(T0, 30),
            T0,
            evicting(10),
            &CapturePolicy::default(),
        );

        assert!(report.media.is_none());
        assert!(report.evicted.is_empty());
        assert_eq!(report.issues[0].kind, IssueKind::OverBudget);
        assert!(manager.get_ephemeral(&leased.id).is_some());
        assert!(manager.release(&lease).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_expired_lease_no_longer_pins_an_item_from_put_eviction() {
        let (mut manager, dir) = open();
        let media = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"aaaaaa",
                ttl(T0, 30),
                T0,
                evicting(10),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();
        let (lease, issues) = manager.acquire(&media.id, T0, Duration::from_secs(5));
        assert!(issues.is_empty());

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            b"bbbbbb",
            ttl(T0, 30),
            T0 + Duration::from_secs(10),
            evicting(10),
            &CapturePolicy::default(),
        );

        assert!(report.issues.is_empty());
        assert_eq!(report.evicted, vec![media.id]);
        assert!(manager.release(&lease.unwrap()).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_pinned_item_survives_put_eviction_but_gc_still_reclaims_it() {
        let (mut manager, dir) = open();
        let pinned = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"aaaa",
                ttl(T0, 30),
                T0,
                EphemeralPutOptions {
                    display: Some(1),
                    priority: EphemeralPriority::Pinned,
                    ..evicting(10)
                },
                &CapturePolicy::default(),
            )
            .media
            .unwrap();
        let normal = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"bbbb",
                ttl(T0, 30),
                T0,
                EphemeralPutOptions {
                    display: Some(1),
                    ..evicting(10)
                },
                &CapturePolicy::default(),
            )
            .media
            .unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            b"cccccc",
            ttl(T0, 30),
            T0,
            EphemeralPutOptions {
                display: Some(1),
                ..evicting(10)
            },
            &CapturePolicy::default(),
        );

        assert!(report.issues.is_empty());
        assert_eq!(report.evicted, vec![normal.id]);
        assert!(manager.get_ephemeral(&pinned.id).is_some());
        let newcomer = report.media.unwrap();

        let report = manager.gc(T0 + Duration::from_secs(40));

        assert_eq!(report.evicted, vec![pinned.id, newcomer.id]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn another_displays_newest_frame_is_protected_from_eviction() {
        let (mut manager, dir) = open();
        let older = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"aaa",
                ttl(T0, 30),
                T0,
                EphemeralPutOptions {
                    display: Some(1),
                    ..evicting(10)
                },
                &CapturePolicy::default(),
            )
            .media
            .unwrap();
        let newest = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"bbb",
                ttl(T0, 30),
                T0,
                EphemeralPutOptions {
                    display: Some(1),
                    ..evicting(10)
                },
                &CapturePolicy::default(),
            )
            .media
            .unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            b"cccccc",
            ttl(T0, 30),
            T0,
            EphemeralPutOptions {
                display: Some(2),
                ..evicting(10)
            },
            &CapturePolicy::default(),
        );

        assert!(report.issues.is_empty());
        assert_eq!(report.evicted, vec![older.id]);
        assert!(
            manager.get_ephemeral(&newest.id).is_some(),
            "another display's put evicts an older frame of display 1, not its newest"
        );
        std::fs::remove_dir_all(dir).ok();

        // When only the protected newest frame remains, the put is refused.
        let (mut manager, dir) = open();
        let kept = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"bbbbb",
                ttl(T0, 30),
                T0,
                EphemeralPutOptions {
                    display: Some(1),
                    ..evicting(10)
                },
                &CapturePolicy::default(),
            )
            .media
            .unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            b"cccccc",
            ttl(T0, 30),
            T0,
            EphemeralPutOptions {
                display: Some(2),
                ..evicting(10)
            },
            &CapturePolicy::default(),
        );

        assert!(report.media.is_none());
        assert!(report.evicted.is_empty());
        assert_eq!(report.issues[0].kind, IssueKind::OverBudget);
        assert!(manager.get_ephemeral(&kept.id).is_some());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn only_a_displays_newest_frame_is_protected_not_a_newer_other_item() {
        let (mut manager, dir) = open();
        let frame = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"aaaa",
                ttl(T0, 30),
                T0,
                EphemeralPutOptions {
                    display: Some(1),
                    ..evicting(10)
                },
                &CapturePolicy::default(),
            )
            .media
            .unwrap();
        // A newer non-frame item on the same display must not shield itself while the
        // display's newest frame stays evictable.
        let crop = manager
            .put_ephemeral_with(
                MediaKind::CursorCrop,
                b"bbbb",
                ttl(T0, 30),
                T0,
                EphemeralPutOptions {
                    display: Some(1),
                    ..evicting(10)
                },
                &CapturePolicy::default(),
            )
            .media
            .unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            b"cccccc",
            ttl(T0, 30),
            T0,
            EphemeralPutOptions {
                display: Some(2),
                ..evicting(10)
            },
            &CapturePolicy::default(),
        );

        assert!(report.issues.is_empty());
        assert_eq!(report.evicted, vec![crop.id]);
        assert!(
            manager.get_ephemeral(&frame.id).is_some(),
            "display 1 keeps its newest frame, not merely its newest item"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_new_frame_of_the_same_display_may_replace_its_newest() {
        let (mut manager, dir) = open();
        let previous = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"aaaaaa",
                ttl(T0, 30),
                T0,
                EphemeralPutOptions {
                    display: Some(1),
                    ..evicting(10)
                },
                &CapturePolicy::default(),
            )
            .media
            .unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            b"bbbbbb",
            ttl(T0, 30),
            T0,
            EphemeralPutOptions {
                display: Some(1),
                ..evicting(10)
            },
            &CapturePolicy::default(),
        );

        assert!(report.issues.is_empty());
        assert_eq!(report.evicted, vec![previous.id]);
        assert!(report.media.is_some());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_oversized_item_is_refused_without_evicting_anything() {
        let (mut manager, dir) = open();
        let kept = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"aaaaa",
                ttl(T0, 30),
                T0,
                evicting(10),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            &[0u8; 11],
            ttl(T0, 30),
            T0,
            evicting(10),
            &CapturePolicy::default(),
        );

        assert!(report.media.is_none());
        assert!(report.evicted.is_empty());
        assert_eq!(report.issues[0].kind, IssueKind::OverBudget);
        assert!(manager.get_ephemeral(&kept.id).is_some());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_put_that_cannot_fit_after_reclaiming_evicts_nothing() {
        let (mut manager, dir) = open();
        let left = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"aaaa",
                ttl(T0, 30),
                T0,
                EphemeralPutOptions {
                    display: Some(1),
                    ..evicting(10)
                },
                &CapturePolicy::default(),
            )
            .media
            .unwrap();
        let right = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"bbbb",
                ttl(T0, 30),
                T0,
                EphemeralPutOptions {
                    display: Some(2),
                    ..evicting(10)
                },
                &CapturePolicy::default(),
            )
            .media
            .unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            b"cccccc",
            ttl(T0, 30),
            T0,
            EphemeralPutOptions {
                display: Some(3),
                ..evicting(10)
            },
            &CapturePolicy::default(),
        );

        assert!(report.media.is_none());
        assert!(report.evicted.is_empty());
        assert_eq!(report.issues[0].kind, IssueKind::OverBudget);
        assert!(manager.get_ephemeral(&left.id).is_some());
        assert!(manager.get_ephemeral(&right.id).is_some());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_refuse_policy_evicts_nothing_and_keeps_the_historical_issue() {
        let (mut manager, dir) = open();
        let kept = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"aaaaa",
                ttl(T0, 30),
                T0,
                evicting(10),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            b"bbbbbb",
            ttl(T0, 30),
            T0,
            EphemeralPutOptions {
                budget_bytes: Some(10),
                ..EphemeralPutOptions::default()
            },
            &CapturePolicy::default(),
        );

        assert!(report.media.is_none());
        assert!(report.evicted.is_empty());
        assert_eq!(report.issues, vec![ephemeral_over_budget(6, 10)]);
        assert!(manager.get_ephemeral(&kept.id).is_some());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_put_eviction_leaves_gc_consistent() {
        let (mut manager, dir) = open();
        let first = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"aaaaa",
                ttl(T0, 30),
                T0,
                evicting(10),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();
        let second = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"bbbb",
                ttl(T0, 30),
                T0,
                evicting(10),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            b"ccccc",
            ttl(T0, 30),
            T0,
            evicting(10),
            &CapturePolicy::default(),
        );
        assert_eq!(report.evicted, vec![first.id.clone()]);
        assert!(manager.get_ephemeral(&first.id).is_none());
        let third = report.media.unwrap();

        // `gc` indexes `ephemeral` while walking `order`: a stale evicted id would panic.
        let report = manager.gc(T0 + Duration::from_secs(40));

        assert_eq!(report.evicted, vec![second.id, third.id]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn evicting_puts_and_gc_never_create_a_file() {
        let (mut manager, dir) = open();
        let evicted = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"aaaa",
                ttl(T0, 30),
                T0,
                evicting(8),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();
        manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"bbbb",
                ttl(T0, 30),
                T0,
                evicting(8),
                &CapturePolicy::default(),
            )
            .media
            .unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            b"cccc",
            ttl(T0, 30),
            T0,
            evicting(8),
            &CapturePolicy::default(),
        );
        assert_eq!(report.evicted, vec![evicted.id]);
        let report = manager.gc(T0 + Duration::from_secs(60));

        assert_eq!(report.evicted.len(), 2);
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "eviction and gc never create a database, object or log"
        );
        assert!(!manager.artifact_root().exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_manager_budget_applies_when_the_put_has_none() {
        let (manager, dir) = open();
        let mut manager = manager.with_ephemeral_budget(10);
        let first = manager
            .put_ephemeral_with(
                MediaKind::Frame,
                b"aaaaa",
                ttl(T0, 30),
                T0,
                EphemeralPutOptions {
                    eviction: EphemeralEviction::Evict,
                    ..EphemeralPutOptions::default()
                },
                &CapturePolicy::default(),
            )
            .media
            .unwrap();

        let report = manager.put_ephemeral_with(
            MediaKind::Frame,
            b"bbbbbb",
            ttl(T0, 30),
            T0,
            EphemeralPutOptions {
                eviction: EphemeralEviction::Evict,
                ..EphemeralPutOptions::default()
            },
            &CapturePolicy::default(),
        );

        assert!(report.issues.is_empty());
        assert_eq!(report.evicted, vec![first.id]);
        assert!(report.media.is_some());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn artifact_put_writes_the_file_and_records_the_descriptor() {
        let (mut manager, dir) = open();

        let (descriptor, issues) = manager.put_artifact(
            "clip.png",
            b"png bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );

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
        assert_eq!(
            descriptor.content_hash,
            format!("sha256:{}", sha256_hex(b"png bytes")),
            "the content identity is SHA-256"
        );
        assert_eq!(
            std::fs::read(&descriptor.path).unwrap(),
            b"png bytes",
            "the artifact is on disk under the root"
        );
        let digest = descriptor.content_hash.trim_start_matches("sha256:");
        assert_eq!(
            descriptor.path,
            manager
                .artifact_root()
                .join(OBJECTS_DIR)
                .join(&digest[..2])
                .join(digest),
            "the object path is content-addressed"
        );
        assert!(!manager.artifact_root().join("clip.png").exists());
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
            let (descriptor, issues) =
                manager.put_artifact(name, b"bytes", "image/png", T0, &CapturePolicy::default());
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

        let (first, issues) = manager.put_artifact(
            "shot.png",
            b"first",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
        assert!(issues.is_empty());
        let first = first.unwrap();

        let (second, issues) = manager.put_artifact(
            "shot.png",
            b"second-bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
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
    fn identical_bytes_share_one_object_and_both_names_survive_a_restart() {
        let dir = unique_temp_dir("media-manager-artifact-dedup");
        let mut manager = MediaManager::new(&dir);
        let (first, issues) = manager.put_artifact(
            "a.png",
            b"same bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
        assert!(issues.is_empty(), "{issues:?}");
        let first = first.unwrap();
        let (second, issues) = manager.put_artifact(
            "b.png",
            b"same bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
        assert!(issues.is_empty(), "{issues:?}");
        let second = second.unwrap();

        assert_eq!(first.path, second.path, "identical bytes share one object");
        assert_eq!(first.content_hash, second.content_hash);
        assert_eq!(
            object_files(manager.artifact_root()).len(),
            1,
            "the content is stored once"
        );
        let rows = artifact_rows(&dir);
        assert_eq!(rows.len(), 2, "each logical name keeps its own row");
        assert_eq!(rows[0].1, "a.png");
        assert_eq!(rows[1].1, "b.png");
        drop(manager);

        let mut reopened = MediaManager::new(&dir);
        let report = reopened.gc(T0);
        assert!(report.issues.is_empty(), "{:?}", report.issues);
        assert_eq!(
            report.orphan_objects_removed, 0,
            "the shared object is referenced"
        );
        assert_eq!(
            reopened.get_artifact(&first.media.id),
            Some(first.clone()),
            "descriptors reload from the index"
        );
        assert_eq!(reopened.get_artifact(&second.media.id), Some(second));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_artifact_name_stays_taken_after_a_restart() {
        let dir = unique_temp_dir("media-manager-artifact-name-restart");
        let mut manager = MediaManager::new(&dir);
        let (first, issues) = manager.put_artifact(
            "shot.png",
            b"first",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
        assert!(issues.is_empty(), "{issues:?}");
        let first = first.unwrap();
        drop(manager);

        let mut manager = MediaManager::new(&dir);
        let (second, issues) = manager.put_artifact(
            "shot.png",
            b"second",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );

        assert!(second.is_none(), "the persisted name is still taken");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].kind, IssueKind::Failed);
        let report = manager.gc(T0);
        assert!(report.issues.is_empty(), "{:?}", report.issues);
        assert_eq!(manager.get_artifact(&first.media.id), Some(first));
        assert_eq!(
            object_files(manager.artifact_root()).len(),
            1,
            "the refused put stored no second object"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn gc_removes_temporary_and_orphan_objects_and_rows_with_missing_objects() {
        let dir = unique_temp_dir("media-manager-artifact-gc");
        let mut manager = MediaManager::new(&dir);
        manager.sweep_grace = Duration::ZERO;
        let (descriptor, issues) = manager.put_artifact(
            "kept.png",
            b"kept",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
        assert!(issues.is_empty(), "{issues:?}");
        let descriptor = descriptor.unwrap();

        let objects = manager.artifact_root().join(OBJECTS_DIR);
        let tmp = manager.artifact_root().join(TMP_DIR);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("half-written.tmp"), b"half").unwrap();
        let stray_dir = objects.join("aa");
        std::fs::create_dir_all(&stray_dir).unwrap();
        let stray = stray_dir.join("f".repeat(64));
        std::fs::write(&stray, b"orphan").unwrap();

        let report = manager.gc(T0);

        assert_eq!(report.temp_files_removed, 1, "{:?}", report.issues);
        assert!(!tmp.join("half-written.tmp").exists());
        assert_eq!(report.orphan_objects_removed, 1, "{:?}", report.issues);
        assert!(!stray.exists());
        assert!(
            std::fs::read(&descriptor.path).is_ok(),
            "the referenced object stays"
        );

        std::fs::remove_file(&descriptor.path).unwrap();
        let report = manager.gc(T0);
        assert_eq!(report.missing_rows_removed, 1, "{:?}", report.issues);
        assert_eq!(
            manager.get_artifact(&descriptor.media.id),
            None,
            "the row of a missing object is dropped"
        );
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.message.contains("missing")),
            "{:?}",
            report.issues
        );
        assert_eq!(artifact_rows(&dir).len(), 0);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_fresh_temporary_file_is_left_for_a_live_writer() {
        let dir = unique_temp_dir("media-manager-artifact-grace");
        let mut manager = MediaManager::new(&dir);
        let (_, issues) = manager.put_artifact(
            "kept.png",
            b"kept",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
        assert!(issues.is_empty(), "{issues:?}");
        let tmp = manager.artifact_root().join(TMP_DIR);
        std::fs::create_dir_all(&tmp).unwrap();
        let fresh = tmp.join("another-writer.tmp");
        std::fs::write(&fresh, b"in flight").unwrap();

        let report = manager.gc(T0);

        assert_eq!(report.temp_files_removed, 0);
        assert!(
            fresh.exists(),
            "a fresh temp file may belong to another live writer"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn legacy_named_artifacts_are_imported_once() {
        let dir = unique_temp_dir("media-manager-artifact-legacy");
        let root = dir.join("media");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("old.png"), b"legacy bytes").unwrap();

        let mut manager = MediaManager::new(&dir);
        let report = manager.gc(T0);

        assert_eq!(report.imported_legacy, 1, "{:?}", report.issues);
        assert!(
            !root.join("old.png").exists(),
            "the legacy file is moved in"
        );
        assert_eq!(object_files(&root).len(), 1);
        let rows = artifact_rows(&dir);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "old.png");
        assert_eq!(rows[0].3, format!("sha256:{}", sha256_hex(b"legacy bytes")));
        assert_eq!(
            std::fs::read(root.join(&rows[0].2)).unwrap(),
            b"legacy bytes",
            "the object holds the legacy content"
        );

        let report = manager.gc(T0);
        assert_eq!(report.imported_legacy, 0, "the import happens once");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_imported_legacy_object_is_not_deleted_as_an_orphan() {
        let dir = unique_temp_dir("media-manager-artifact-import-orphan");
        let root = dir.join("media");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("old.png"), b"legacy bytes").unwrap();
        let mut manager = MediaManager::new(&dir);
        // With no grace, only the reference built during the import keeps the object alive.
        manager.sweep_grace = Duration::ZERO;

        let report = manager.gc(T0);

        assert_eq!(report.imported_legacy, 1, "{:?}", report.issues);
        assert_eq!(report.orphan_objects_removed, 0, "{:?}", report.issues);
        let rows = artifact_rows(&dir);
        assert_eq!(rows.len(), 1);
        assert_eq!(
            std::fs::read(root.join(&rows[0].2)).unwrap(),
            b"legacy bytes",
            "the import and the orphan pass agree on the object"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_legacy_file_survives_a_row_whose_object_is_missing() {
        let dir = unique_temp_dir("media-manager-artifact-legacy-rescue");
        let mut manager = MediaManager::new(&dir);
        let (descriptor, issues) = manager.put_artifact(
            "a.png",
            b"bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
        assert!(issues.is_empty(), "{issues:?}");
        let descriptor = descriptor.unwrap();
        // Simulate a crash after the row insert but before the object rename: the row and the
        // legacy file survive, the object does not.
        std::fs::remove_file(&descriptor.path).unwrap();
        std::fs::write(manager.artifact_root().join("a.png"), b"bytes").unwrap();

        let report = manager.gc(T0);

        assert_eq!(report.missing_rows_removed, 1, "{:?}", report.issues);
        assert_eq!(report.imported_legacy, 1, "{:?}", report.issues);
        let rows = artifact_rows(&dir);
        assert_eq!(
            rows.len(),
            1,
            "the legacy bytes became the new artifact row"
        );
        assert_eq!(rows[0].1, "a.png");
        assert_eq!(rows[0].3, format!("sha256:{}", sha256_hex(b"bytes")));
        assert_eq!(
            std::fs::read(manager.artifact_root().join(&rows[0].2)).unwrap(),
            b"bytes",
            "the only surviving copy was not deleted"
        );
        assert!(!manager.artifact_root().join("a.png").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_same_length_tampered_object_is_not_reused_or_served() {
        let dir = unique_temp_dir("media-manager-artifact-tamper");
        let mut manager = MediaManager::new(&dir);
        manager.sweep_grace = Duration::ZERO;
        let (descriptor, issues) = manager.put_artifact(
            "a.png",
            b"bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
        assert!(issues.is_empty(), "{issues:?}");
        let descriptor = descriptor.unwrap();
        std::fs::write(&descriptor.path, b"BYTES").unwrap();

        let (reused, issues) = manager.put_artifact(
            "b.png",
            b"bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
        assert!(reused.is_none(), "the tampered object was not reused");
        assert!(
            issues
                .iter()
                .any(|issue| issue.message.contains("hashes to")),
            "{issues:?}"
        );

        let report = manager.gc(T0);
        assert_eq!(report.missing_rows_removed, 1, "{:?}", report.issues);
        assert_eq!(report.orphan_objects_removed, 1, "{:?}", report.issues);
        assert!(artifact_rows(&dir).is_empty());
        assert_eq!(manager.get_artifact(&descriptor.media.id), None);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_artifact_read_failure_is_reported_and_retried() {
        let dir = unique_temp_dir("media-manager-artifact-read-failure");
        {
            let (db, issues) = Database::open(dir.join("media.sqlite3"), Schema::Media);
            assert!(issues.is_empty(), "{issues:?}");
            drop(db);
        }
        {
            let conn = rusqlite::Connection::open(dir.join("media.sqlite3")).unwrap();
            conn.execute("DROP TABLE artifacts", []).unwrap();
        }
        let mut manager = MediaManager::new(&dir);

        let issues = manager.append_metadata(
            record("md-1", MetadataKind::SessionTransition),
            &CapturePolicy::default(),
        );

        assert!(
            issues
                .iter()
                .any(|issue| issue.message.contains("artifacts")),
            "the index read failure is reported, not swallowed: {issues:?}"
        );
        assert_eq!(
            manager.metadata().len(),
            1,
            "the metadata write itself still succeeds"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_metadata_write_burst_keeps_the_media_wal_bounded() {
        use crate::database::WAL_CHECKPOINT_THRESHOLD_BYTES;

        let (mut manager, dir) = open();
        let text = "x".repeat(64 * 1024);
        for index in 0..96u64 {
            let issues = manager.append_metadata(
                record_with_payload(
                    &format!("md-{index}"),
                    MetadataKind::Observation,
                    T0 + Duration::from_secs(index),
                    serde_json::json!({ "text": text }),
                ),
                &CapturePolicy::default(),
            );
            assert!(
                !issues
                    .iter()
                    .any(|issue| issue.message.contains("passive WAL checkpoint")),
                "an uncontended burst checkpoints cleanly: {issues:?}"
            );
        }

        let wal = dir.join("media.sqlite3-wal");
        let size = std::fs::metadata(&wal).map_or(0, |metadata| metadata.len());
        assert!(
            size < 2 * WAL_CHECKPOINT_THRESHOLD_BYTES,
            "the automatic checkpoint bounds the log: {size} bytes"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_busy_media_checkpoint_reports_and_retries() {
        let (mut manager, dir) = open();
        let (descriptor, issues) = manager.put_artifact(
            "a.png",
            b"bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
        assert!(issues.is_empty(), "{issues:?}");
        assert!(descriptor.is_some());
        let reader = rusqlite::Connection::open(dir.join("media.sqlite3")).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM artifacts;")
            .unwrap();
        // This frame is newer than the reader's snapshot, so a passive checkpoint cannot copy
        // it and must report the log as still busy.
        let (descriptor, issues) = manager.put_artifact(
            "b.png",
            b"more bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
        assert!(issues.is_empty(), "{issues:?}");
        assert!(descriptor.is_some());

        let issues = manager.checkpoint();
        assert!(
            issues.iter().any(|issue| issue
                .message
                .contains("passive WAL checkpoint is incomplete")),
            "a checkpoint limited by a reader is reported: {issues:?}"
        );

        reader.execute_batch("COMMIT;").unwrap();
        assert!(
            manager.checkpoint().is_empty(),
            "the log is retried on the next tick"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_artifact_load_failure_is_retried_after_the_index_recovers() {
        let dir = unique_temp_dir("media-manager-artifact-load-retry");
        let descriptor = {
            let mut manager = MediaManager::new(&dir);
            let (descriptor, issues) = manager.put_artifact(
                "a.png",
                b"bytes",
                "image/png",
                T0,
                &CapturePolicy::default(),
            );
            assert!(issues.is_empty(), "{issues:?}");
            descriptor.unwrap()
        };
        {
            let conn = rusqlite::Connection::open(dir.join("media.sqlite3")).unwrap();
            conn.execute("ALTER TABLE artifacts RENAME TO artifacts_hidden", [])
                .unwrap();
        }
        let mut manager = MediaManager::new(&dir);
        let issues = manager.append_metadata(
            record("md-1", MetadataKind::SessionTransition),
            &CapturePolicy::default(),
        );
        assert!(
            issues
                .iter()
                .any(|issue| issue.message.contains("artifacts")),
            "the first load failure is reported: {issues:?}"
        );
        assert_eq!(
            manager.get_artifact(&descriptor.media.id),
            None,
            "the failed load is not presented as an empty index"
        );
        {
            let conn = rusqlite::Connection::open(dir.join("media.sqlite3")).unwrap();
            conn.execute("ALTER TABLE artifacts_hidden RENAME TO artifacts", [])
                .unwrap();
        }

        let issues = manager.append_metadata(
            record("md-2", MetadataKind::SessionTransition),
            &CapturePolicy::default(),
        );

        assert!(
            !issues
                .iter()
                .any(|issue| issue.message.contains("artifacts")),
            "the retry succeeds once the index is readable: {issues:?}"
        );
        assert_eq!(
            manager.get_artifact(&descriptor.media.id),
            Some(descriptor),
            "the persisted descriptor is loaded on the retry"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_unrepresentable_artifact_time_is_refused_before_anything_is_written() {
        let (mut manager, dir) = open();
        let far_future = T0 + Duration::from_millis(253_402_300_800_000);

        let (descriptor, issues) = manager.put_artifact(
            "a.png",
            b"bytes",
            "image/png",
            far_future,
            &CapturePolicy::default(),
        );

        assert!(descriptor.is_none());
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].kind, IssueKind::Failed);
        assert!(
            issues[0].message.contains("timestamp"),
            "the reason names the timestamp: {issues:?}"
        );
        assert!(
            !manager.artifact_root().exists(),
            "the refused put created no object"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_row_the_loader_skips_is_dropped_by_the_next_sweep() {
        let dir = unique_temp_dir("media-manager-artifact-unloadable-row");
        let descriptor = {
            let mut manager = MediaManager::new(&dir);
            let (descriptor, issues) = manager.put_artifact(
                "a.png",
                b"bytes",
                "image/png",
                T0,
                &CapturePolicy::default(),
            );
            assert!(issues.is_empty(), "{issues:?}");
            descriptor.unwrap()
        };
        let object = descriptor.content_hash.trim_start_matches("sha256:");
        {
            let conn = rusqlite::Connection::open(dir.join("media.sqlite3")).unwrap();
            conn.execute(
                "INSERT INTO artifacts \
                 (media_id, name, object, sha256, media_type, size_bytes, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    "a-99",
                    "bad.png",
                    format!("{OBJECTS_DIR}/{}/{}", &object[..2], object),
                    descriptor.content_hash,
                    "image/png",
                    5i64,
                    i64::MAX,
                ],
            )
            .unwrap();
        }
        let mut manager = MediaManager::new(&dir);

        let report = manager.gc(T0);

        assert_eq!(report.missing_rows_removed, 1, "{:?}", report.issues);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.message.contains("timestamp")),
            "{:?}",
            report.issues
        );
        assert!(manager.get_artifact(&descriptor.media.id).is_some());
        let (placed, issues) = manager.put_artifact(
            "bad.png",
            b"new bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
        assert!(
            placed.is_some(),
            "the dropped row freed its name: {issues:?}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_row_whose_hash_does_not_name_its_object_is_not_served() {
        let dir = unique_temp_dir("media-manager-artifact-inconsistent-row");
        let descriptor = {
            let mut manager = MediaManager::new(&dir);
            let (descriptor, issues) = manager.put_artifact(
                "a.png",
                b"bytes",
                "image/png",
                T0,
                &CapturePolicy::default(),
            );
            assert!(issues.is_empty(), "{issues:?}");
            descriptor.unwrap()
        };
        let object = descriptor.content_hash.trim_start_matches("sha256:");
        {
            let conn = rusqlite::Connection::open(dir.join("media.sqlite3")).unwrap();
            conn.execute(
                "INSERT INTO artifacts \
                 (media_id, name, object, sha256, media_type, size_bytes, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    "a-99",
                    "liar.png",
                    format!("{OBJECTS_DIR}/{}/{}", &object[..2], object),
                    format!("sha256:{}", "0".repeat(64)),
                    "image/png",
                    5i64,
                    0i64,
                ],
            )
            .unwrap();
        }
        let mut manager = MediaManager::new(&dir);

        let issues = manager.append_metadata(
            record("md-1", MetadataKind::SessionTransition),
            &CapturePolicy::default(),
        );

        assert!(
            issues
                .iter()
                .any(|issue| issue.message.contains("not loaded")),
            "the mismatched row is reported: {issues:?}"
        );
        assert!(manager.get_artifact(&"a-99".to_owned()).is_none());
        assert_eq!(
            manager.get_artifact(&descriptor.media.id),
            Some(descriptor),
            "the consistent row still loads"
        );
        let report = manager.gc(T0);
        assert_eq!(report.missing_rows_removed, 1, "{:?}", report.issues);
        let (placed, issues) = manager.put_artifact(
            "liar.png",
            b"new bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
        assert!(
            placed.is_some(),
            "the dropped row freed its name: {issues:?}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_persisted_artifact_id_never_collides_with_an_ephemeral_id() {
        let dir = unique_temp_dir("media-manager-artifact-id-namespace");
        let descriptor = {
            let mut manager = MediaManager::new(&dir);
            let (descriptor, issues) = manager.put_artifact(
                "a.png",
                b"bytes",
                "image/png",
                T0,
                &CapturePolicy::default(),
            );
            assert!(issues.is_empty(), "{issues:?}");
            descriptor.unwrap()
        };
        let mut manager = MediaManager::new(&dir);
        let (ephemeral, issues) = manager.put_ephemeral(
            MediaKind::Frame,
            b"pixels",
            ttl(T0, 30),
            None,
            &CapturePolicy::default(),
        );
        assert!(issues.is_empty(), "{issues:?}");
        let ephemeral = ephemeral.unwrap();

        // The index is loaded only now, after the ephemeral id was minted from the same counter.
        let report = manager.gc(T0);

        assert!(report.issues.is_empty(), "{:?}", report.issues);
        assert_ne!(
            ephemeral.id, descriptor.media.id,
            "ephemeral and persisted media ids live in separate namespaces"
        );
        assert_eq!(manager.get_ref(&ephemeral.id), Some(ephemeral.clone()));
        assert_eq!(
            manager.get_ref(&descriptor.media.id),
            Some(descriptor.media.clone()),
            "each id resolves to its own item"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_read_only_index_still_serves_persisted_artifacts() {
        let dir = unique_temp_dir("media-manager-artifact-read-only");
        let mut manager = MediaManager::new(&dir);
        let (descriptor, issues) = manager.put_artifact(
            "a.png",
            b"bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
        assert!(issues.is_empty(), "{issues:?}");
        let descriptor = descriptor.unwrap();
        drop(manager);
        {
            let conn = rusqlite::Connection::open(dir.join("media.sqlite3")).unwrap();
            conn.pragma_update(None, "user_version", 3i64).unwrap();
        }

        let mut manager = MediaManager::new(&dir);
        let report = manager.gc(T0);

        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.message.contains("read-only")),
            "the newer schema is reported: {:?}",
            report.issues
        );
        assert_eq!(
            manager.get_artifact(&descriptor.media.id),
            Some(descriptor),
            "a read-only store is still readable"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_v1_media_store_migrates_to_v2_and_keeps_working() {
        let dir = unique_temp_dir("media-manager-artifact-migrate");
        {
            let (db, issues) = Database::open(dir.join("media.sqlite3"), Schema::Media);
            assert!(issues.is_empty(), "{issues:?}");
            drop(db);
        }
        {
            let conn = rusqlite::Connection::open(dir.join("media.sqlite3")).unwrap();
            conn.execute("DROP TABLE artifacts", []).unwrap();
            conn.pragma_update(None, "user_version", 1i64).unwrap();
        }

        let mut manager = MediaManager::new(&dir);
        let (descriptor, issues) = manager.put_artifact(
            "migrated.png",
            b"bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );

        assert!(issues.is_empty(), "{issues:?}");
        assert!(descriptor.is_some(), "the v2 artifact index is usable");
        let conn = rusqlite::Connection::open(dir.join("media.sqlite3")).unwrap();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 2);
        assert_eq!(artifact_rows(&dir).len(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_failed_object_write_leaves_no_partial_file() {
        let dir = unique_temp_dir("media-manager-artifact-failure");
        let mut manager = MediaManager::new(&dir);
        let hex = sha256_hex(b"bytes");
        // A directory where the object belongs makes the atomic rename impossible.
        std::fs::create_dir_all(
            manager
                .artifact_root()
                .join(OBJECTS_DIR)
                .join(&hex[..2])
                .join(&hex),
        )
        .unwrap();

        let (descriptor, issues) = manager.put_artifact(
            "a.png",
            b"bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );

        assert!(descriptor.is_none());
        assert_eq!(issues[0].kind, IssueKind::Failed);
        assert!(
            std::fs::read_dir(manager.artifact_root().join(TMP_DIR))
                .map(|mut entries| entries.next().is_none())
                .unwrap_or(true),
            "no temporary file survives the failed write"
        );
        assert_eq!(artifact_rows(&dir).len(), 0, "no row for unpersisted bytes");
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
        let (media, issues) = manager.put_ephemeral(
            MediaKind::CursorCrop,
            b"crop",
            ttl(T0, 10),
            None,
            &CapturePolicy::default(),
        );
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
            .put_ephemeral(
                MediaKind::Frame,
                b"a",
                ttl(T0, 1),
                None,
                &CapturePolicy::default(),
            )
            .0
            .unwrap();
        let old = manager
            .put_ephemeral(
                MediaKind::Frame,
                b"bb",
                ttl(T0, 2),
                None,
                &CapturePolicy::default(),
            )
            .0
            .unwrap();
        let (lease, _) = manager.acquire(&young.id, T0, Duration::from_secs(500));
        let middle = manager
            .put_ephemeral(
                MediaKind::Screenshot,
                b"ccc",
                ttl(T0, 3),
                None,
                &CapturePolicy::default(),
            )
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
    fn a_burst_of_large_frames_reuses_pooled_buffers() {
        let (mut manager, dir) = open();
        manager.ephemeral_budget_bytes = 600 * 1024;
        manager.buffer_pool = BufferPool::new(4 * 1024 * 1024, 4);
        let frame = vec![0xAB; 512 * 1024];

        for _ in 0..6 {
            let report = manager.put_ephemeral_with(
                MediaKind::Screenshot,
                &frame,
                ttl(T0, 60),
                T0,
                evicting(600 * 1024),
                &CapturePolicy::default(),
            );
            assert!(report.media.is_some(), "{:?}", report.issues);
        }

        assert!(
            manager.buffer_pool.reuses >= 4,
            "evicted frame buffers are reused by later puts"
        );
        assert!(manager.buffer_pool.buffers.len() <= 4);
        assert!(manager.buffer_pool.bytes <= 4 * 1024 * 1024);
        assert!(manager.ephemeral_bytes <= 600 * 1024);
        assert!(
            !dir.join("media.sqlite3").exists() && !manager.artifact_root.exists(),
            "a memory-only burst still creates no file"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn released_buffers_are_zeroed_across_their_capacity() {
        let (mut manager, dir) = open();
        manager.buffer_pool = BufferPool::new(4 * 1024 * 1024, 4);
        let frame = vec![0xAB; 512 * 1024];
        let (media, issues) = manager.put_ephemeral(
            MediaKind::Screenshot,
            &frame,
            ttl(T0, 1),
            None,
            &CapturePolicy::default(),
        );
        assert!(media.is_some());
        assert!(issues.is_empty(), "{issues:?}");

        let report = manager.gc_ephemeral(T0 + Duration::from_secs(2));

        assert_eq!(report.evicted.len(), 1);
        assert_eq!(manager.buffer_pool.buffers.len(), 1);
        let buffer = &manager.buffer_pool.buffers[0];
        assert_eq!(buffer.len(), buffer.capacity());
        assert!(
            buffer.iter().all(|byte| *byte == 0),
            "a released buffer has no stale pixels anywhere in its capacity"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_pool_drops_buffers_past_its_byte_and_count_caps() {
        let (mut manager, dir) = open();
        manager.ephemeral_budget_bytes = 8 * 1024 * 1024;
        manager.buffer_pool = BufferPool::new(1024 * 1024, 2);
        let frame = vec![1u8; 512 * 1024];
        for _ in 0..3 {
            let (media, issues) = manager.put_ephemeral(
                MediaKind::Screenshot,
                &frame,
                ttl(T0, 1),
                None,
                &CapturePolicy::default(),
            );
            assert!(media.is_some());
            assert!(issues.is_empty(), "{issues:?}");
        }

        let report = manager.gc_ephemeral(T0 + Duration::from_secs(2));

        assert_eq!(report.evicted.len(), 3);
        assert_eq!(manager.buffer_pool.buffers.len(), 2, "the count cap holds");
        assert!(
            manager.buffer_pool.bytes <= 1024 * 1024,
            "the byte cap holds"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_refused_put_retains_no_buffer() {
        let (mut manager, dir) = open();
        manager.buffer_pool = BufferPool::new(4 * 1024 * 1024, 4);
        let frame = vec![0xCD; 512 * 1024];
        let paused = CapturePolicy {
            paused: true,
            ..CapturePolicy::default()
        };

        let (media, issues) =
            manager.put_ephemeral(MediaKind::Screenshot, &frame, ttl(T0, 60), None, &paused);

        assert!(media.is_none());
        assert_eq!(issues[0].kind, IssueKind::PermissionDenied);
        assert!(manager.ephemeral.is_empty());
        assert!(manager.buffer_pool.buffers.is_empty());
        assert_eq!(manager.buffer_pool.bytes, 0);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_reused_buffer_carries_only_the_new_frame() {
        let (mut manager, dir) = open();
        manager.ephemeral_budget_bytes = 1024 * 1024;
        manager.buffer_pool = BufferPool::new(4 * 1024 * 1024, 4);
        let first = vec![0xAB; 512 * 1024];
        let second = vec![0xCD; 400 * 1024];
        let (first_ref, issues) = manager.put_ephemeral(
            MediaKind::Screenshot,
            &first,
            ttl(T0, 60),
            None,
            &CapturePolicy::default(),
        );
        assert!(first_ref.is_some());
        assert!(issues.is_empty(), "{issues:?}");

        let report = manager.put_ephemeral_with(
            MediaKind::Screenshot,
            &second,
            ttl(T0, 60),
            T0,
            evicting(800 * 1024),
            &CapturePolicy::default(),
        );
        let second_ref = report.media.expect("the second frame is stored");

        assert_eq!(manager.buffer_pool.reuses, 1);
        assert_eq!(
            manager.get_ephemeral(&second_ref.id),
            Some(second.as_slice()),
            "the reused buffer holds exactly the new frame"
        );
        assert!(manager.get_ephemeral(&first_ref.unwrap().id).is_none());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_small_frame_does_not_consume_a_pooled_high_resolution_buffer() {
        let (mut manager, dir) = open();
        manager.buffer_pool = BufferPool::new(4 * 1024 * 1024, 4);
        let large = vec![0xAB; 512 * 1024];
        let (media, issues) = manager.put_ephemeral(
            MediaKind::Screenshot,
            &large,
            ttl(T0, 1),
            None,
            &CapturePolicy::default(),
        );
        assert!(media.is_some());
        assert!(issues.is_empty(), "{issues:?}");
        manager.gc_ephemeral(T0 + Duration::from_secs(2));
        assert_eq!(manager.buffer_pool.buffers.len(), 1);

        let (media, issues) = manager.put_ephemeral(
            MediaKind::Screenshot,
            b"a small frame",
            ttl(T0, 60),
            None,
            &CapturePolicy::default(),
        );

        assert!(media.is_some());
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(manager.buffer_pool.reuses, 0);
        assert_eq!(manager.buffer_pool.buffers.len(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_oversized_buffer_is_left_for_a_large_frame() {
        let (mut manager, dir) = open();
        manager.ephemeral_budget_bytes = 8 * 1024 * 1024;
        manager.buffer_pool = BufferPool::new(16 * 1024 * 1024, 16);
        let large = vec![0xAB; 4 * 1024 * 1024];
        let (media, issues) = manager.put_ephemeral(
            MediaKind::Screenshot,
            &large,
            ttl(T0, 1),
            None,
            &CapturePolicy::default(),
        );
        assert!(media.is_some());
        assert!(issues.is_empty(), "{issues:?}");
        manager.gc_ephemeral(T0 + Duration::from_secs(2));
        assert_eq!(manager.buffer_pool.buffers.len(), 1);

        // A 256 KiB frame must not take the 4 MiB buffer: checked-out capacity is not counted
        // by the item budget, so an arbitrarily larger buffer would hide memory outside it.
        let medium = vec![0xCD; 256 * 1024];
        let (media, issues) = manager.put_ephemeral(
            MediaKind::Screenshot,
            &medium,
            ttl(T0, 60),
            None,
            &CapturePolicy::default(),
        );
        assert!(media.is_some());
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(manager.buffer_pool.reuses, 0);
        assert_eq!(
            manager.buffer_pool.buffers.len(),
            1,
            "the large buffer stays pooled"
        );
        assert!(
            manager
                .ephemeral
                .values()
                .all(|item| item.bytes.capacity() <= 2 * item.bytes.len()),
            "a checked-out buffer is at most twice its frame"
        );

        // A 3 MiB frame may use it: 4 MiB is within twice that frame's size.
        let bigger = vec![0xEF; 3 * 1024 * 1024];
        let (media, issues) = manager.put_ephemeral(
            MediaKind::Screenshot,
            &bigger,
            ttl(T0, 60),
            None,
            &CapturePolicy::default(),
        );
        assert!(media.is_some());
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(manager.buffer_pool.reuses, 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn gc_ephemeral_reclaims_expired_items_and_leases() {
        let (mut manager, dir) = open();
        let expired = manager
            .put_ephemeral(
                MediaKind::Frame,
                b"a",
                ttl(T0, 5),
                None,
                &CapturePolicy::default(),
            )
            .0
            .unwrap();
        let held = manager
            .put_ephemeral(
                MediaKind::Frame,
                b"bb",
                ttl(T0, 5),
                None,
                &CapturePolicy::default(),
            )
            .0
            .unwrap();
        let (lease, _) = manager.acquire(&held.id, T0, Duration::from_secs(50));

        let report = manager.gc_ephemeral(T0 + Duration::from_secs(10));
        assert_eq!(report.evicted, vec![expired.id.clone()]);
        assert_eq!(report.leases_expired, 0);
        assert_eq!(manager.get_ephemeral(&expired.id), None);
        assert!(
            manager.get_ephemeral(&held.id).is_some(),
            "a live lease still holds its item"
        );

        let report = manager.gc_ephemeral(T0 + Duration::from_secs(60));
        assert_eq!(report.leases_expired, 1);
        assert_eq!(report.evicted, vec![held.id.clone()]);
        assert!(manager.release(&lease.unwrap())[0].kind == IssueKind::Failed);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn gc_ephemeral_never_opens_the_artifact_store() {
        let (mut manager, dir) = open();
        std::fs::create_dir_all(manager.artifact_root()).unwrap();
        let keep = manager.artifact_root().join("keep.bin");
        std::fs::write(&keep, b"keep").unwrap();
        let media = manager
            .put_ephemeral(
                MediaKind::Frame,
                b"a",
                ttl(T0, 1),
                None,
                &CapturePolicy::default(),
            )
            .0
            .unwrap();

        let report = manager.gc_ephemeral(T0 + Duration::from_secs(2));

        assert_eq!(report.evicted, vec![media.id]);
        assert_eq!(
            std::fs::read(&keep).unwrap(),
            b"keep",
            "the artifact directory is not swept"
        );
        assert!(
            !manager.base.join("media.sqlite3").exists(),
            "no database is opened or created"
        );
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
            .put_ephemeral(
                MediaKind::Frame,
                b"a",
                ttl(T0, 30),
                None,
                &CapturePolicy::default(),
            )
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
    fn a_symlinked_object_directory_is_refused_not_followed() {
        use std::os::unix::fs::symlink;
        let (mut manager, dir) = open();
        std::fs::create_dir_all(manager.artifact_root()).unwrap();
        let outside = unique_temp_dir("media-manager-outside-objects");
        std::fs::write(outside.join("keep.txt"), b"outside bytes").unwrap();
        symlink(&outside, manager.artifact_root().join(OBJECTS_DIR))
            .expect("a planted symlink for the object store");

        let (descriptor, issues) = manager.put_artifact(
            "a.png",
            b"bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );

        assert!(
            descriptor.is_none(),
            "the symlinked object store was refused"
        );
        assert_eq!(issues[0].kind, IssueKind::Failed);
        assert_eq!(
            std::fs::read(outside.join("keep.txt")).unwrap(),
            b"outside bytes",
            "the sweep did not walk or delete through the symlinked object store"
        );
        std::fs::remove_dir_all(dir).ok();
        std::fs::remove_dir_all(outside).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_legacy_artifact_is_not_followed() {
        use std::os::unix::fs::symlink;
        let (mut manager, dir) = open();
        std::fs::create_dir_all(manager.artifact_root()).unwrap();
        let outside = dir.join("outside-target");
        std::fs::write(&outside, b"outside bytes").unwrap();
        symlink(&outside, manager.artifact_root().join("leak.png"))
            .expect("a planted symlink in the legacy root");

        let report = manager.gc(T0);

        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.message.contains("symlink")),
            "{:?}",
            report.issues
        );
        assert_eq!(report.imported_legacy, 0);
        assert_eq!(
            std::fs::read(&outside).unwrap(),
            b"outside bytes",
            "the linked file was neither read nor removed"
        );
        assert!(object_files(manager.artifact_root()).is_empty());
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

        let (descriptor, issues) = manager.put_artifact(
            "a.png",
            b"bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );

        assert!(descriptor.is_none());
        assert!(!issues.is_empty());
        assert!(issues.iter().all(|issue| issue.kind == IssueKind::Failed));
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

        let (descriptor, issues) = manager.put_artifact(
            "a.png",
            b"bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );

        assert!(descriptor.is_none());
        assert!(!issues.is_empty());
        assert!(issues.iter().all(|issue| issue.kind == IssueKind::Failed));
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
    fn a_base_swapped_for_a_symlink_after_open_is_not_swept() {
        use std::os::unix::fs::symlink;
        let dir = unique_temp_dir("media-manager-base-swap");
        let mut manager = MediaManager::new(&dir);
        manager.sweep_grace = Duration::ZERO;
        let (descriptor, issues) = manager.put_artifact(
            "a.png",
            b"bytes",
            "image/png",
            T0,
            &CapturePolicy::default(),
        );
        assert!(issues.is_empty(), "{issues:?}");
        let descriptor = descriptor.unwrap();

        // Replace the real base after the index was opened: `media` under the link is a real
        // directory, so only checking the final component would sweep it.
        std::fs::remove_dir_all(&dir).unwrap();
        let outside = unique_temp_dir("media-manager-outside-base");
        let planted = outside
            .join("media")
            .join(OBJECTS_DIR)
            .join("aa")
            .join("f".repeat(64));
        std::fs::create_dir_all(planted.parent().unwrap()).unwrap();
        std::fs::write(&planted, b"outside bytes").unwrap();
        symlink(&outside, &dir).expect("a planted symlink for the base");

        let report = manager.gc(T0);

        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.message.contains("symlink")),
            "{:?}",
            report.issues
        );
        assert_eq!(report.orphan_objects_removed, 0);
        assert_eq!(
            report.missing_rows_removed, 0,
            "the rows were not reconciled"
        );
        assert_eq!(
            std::fs::read(&planted).unwrap(),
            b"outside bytes",
            "nothing outside the real base was swept"
        );
        assert!(
            std::fs::symlink_metadata(&dir)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the planted link was left as found"
        );
        assert_eq!(
            manager.get_artifact(&descriptor.media.id),
            Some(descriptor),
            "the sweep changed no row"
        );
        std::fs::remove_file(&dir).ok();
        std::fs::remove_dir_all(outside).ok();
    }

    /// The in-memory indexes agree with each other, the byte counter and the leases.
    fn assert_ephemeral_accounting(manager: &MediaManager) {
        let bytes: u64 = manager
            .ephemeral
            .values()
            .map(|item| item.bytes.len() as u64)
            .sum();
        assert_eq!(manager.ephemeral_bytes, bytes, "byte counter drift");
        assert_eq!(
            manager.order.len(),
            manager.ephemeral.len(),
            "order and item map disagree"
        );
        let mut seen = std::collections::HashSet::new();
        for id in &manager.order {
            assert!(seen.insert(id.clone()), "duplicate order id {id}");
            assert!(manager.ephemeral.contains_key(id), "dangling order id {id}");
        }
        for lease in manager.leases.values() {
            assert!(
                manager.ephemeral.contains_key(&lease.media_id),
                "lease {:?} names a missing item",
                lease.media_id
            );
        }
    }

    #[test]
    fn concurrent_puts_and_sweeps_keep_the_ephemeral_accounting_consistent() {
        let (manager, dir) = open();
        let manager = Arc::new(Mutex::new(manager.with_ephemeral_budget(4 * 1024)));
        let mut writers = Vec::new();
        for worker in 0..4u64 {
            let manager = Arc::clone(&manager);
            writers.push(std::thread::spawn(move || {
                let mut stored = 0;
                let mut evictions = 0;
                for step in 0..32u64 {
                    let policy = EphemeralPutOptions {
                        budget_bytes: None,
                        eviction: EphemeralEviction::Evict,
                        display: Some(worker % 2),
                        priority: if step % 3 == 0 {
                            EphemeralPriority::InactiveDisplay
                        } else {
                            EphemeralPriority::Normal
                        },
                    };
                    // Half the frames expire almost at once, half outlive the sweeps.
                    let ttl = ttl(T0, if worker % 2 == 0 { 1 } else { 60 });
                    let report = manager.lock().unwrap().put_ephemeral_with(
                        MediaKind::Screenshot,
                        &[worker as u8; 512],
                        ttl,
                        T0 + Duration::from_secs(step),
                        policy,
                        &CapturePolicy::default(),
                    );
                    stored += usize::from(report.media.is_some());
                    evictions += report.evicted.len();
                }
                (stored, evictions)
            }));
        }
        let sweeper = {
            let manager = Arc::clone(&manager);
            std::thread::spawn(move || {
                for step in 0..32u64 {
                    manager
                        .lock()
                        .unwrap()
                        .gc_ephemeral(T0 + Duration::from_secs(step));
                }
            })
        };
        let mut stored = 0;
        let mut evictions = 0;
        for writer in writers {
            let (worker_stored, worker_evictions) = writer.join().expect("a writer panicked");
            stored += worker_stored;
            evictions += worker_evictions;
        }
        sweeper.join().expect("the sweeper panicked");
        assert_eq!(stored, 4 * 32, "every evicting put stored its frame");
        assert!(
            evictions > 0,
            "the small budget forced puts to reclaim frames"
        );

        let mut manager = manager.lock().unwrap();
        manager.gc_ephemeral(T0 + Duration::from_secs(5));
        assert!(manager.ephemeral_bytes <= 4 * 1024, "the budget held");
        assert!(manager.leases.is_empty());
        assert!(
            manager
                .ephemeral
                .values()
                .all(|item| !is_expired(item, T0 + Duration::from_secs(5))),
            "the final sweep reclaimed every expired item"
        );
        assert_ephemeral_accounting(&manager);
        drop(manager);
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "concurrent ephemeral puts and sweeps created no file"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_live_lease_survives_concurrent_puts_sweeps_and_lease_churn() {
        let (manager, dir) = open();
        let manager = Arc::new(Mutex::new(manager.with_ephemeral_budget(2 * 1024)));
        let anchor_bytes = [7u8; 256];
        let report = manager.lock().unwrap().put_ephemeral_with(
            MediaKind::Screenshot,
            &anchor_bytes,
            ttl(T0, 60),
            T0,
            EphemeralPutOptions {
                budget_bytes: None,
                eviction: EphemeralEviction::Evict,
                display: None,
                priority: EphemeralPriority::Normal,
            },
            &CapturePolicy::default(),
        );
        assert!(report.issues.is_empty(), "{:?}", report.issues);
        let anchor = report.media.expect("the anchor is stored");
        let (lease, issues) =
            manager
                .lock()
                .unwrap()
                .acquire(&anchor.id, T0, Duration::from_secs(3600));
        assert!(issues.is_empty(), "{issues:?}");
        let lease = lease.expect("the anchor is leased");

        let mut writers = Vec::new();
        for worker in 0..3u64 {
            let manager = Arc::clone(&manager);
            writers.push(std::thread::spawn(move || {
                for step in 0..32u64 {
                    // One writer's frames expire early, so the sweeper has candidates that
                    // only a live lease (or the budget) can protect.
                    manager.lock().unwrap().put_ephemeral_with(
                        MediaKind::Screenshot,
                        &[worker as u8; 256],
                        ttl(T0, if worker == 0 { 1 } else { 60 }),
                        T0 + Duration::from_secs(step),
                        EphemeralPutOptions {
                            budget_bytes: None,
                            eviction: EphemeralEviction::Evict,
                            display: None,
                            priority: EphemeralPriority::Normal,
                        },
                        &CapturePolicy::default(),
                    );
                }
            }));
        }
        let sweeper = {
            let manager = Arc::clone(&manager);
            std::thread::spawn(move || {
                // Run past the anchor's and every short-TTL frame's expiry, so the sweep sees
                // expired items while the long-lived lease is still held.
                for step in 0..80u64 {
                    manager
                        .lock()
                        .unwrap()
                        .gc_ephemeral(T0 + Duration::from_secs(step));
                }
            })
        };
        let mut churn = Vec::new();
        for _ in 0..2 {
            let manager = Arc::clone(&manager);
            let anchor_id = anchor.id.clone();
            churn.push(std::thread::spawn(move || {
                for _ in 0..32 {
                    let (lease, issues) =
                        manager
                            .lock()
                            .unwrap()
                            .acquire(&anchor_id, T0, Duration::from_secs(3600));
                    assert!(issues.is_empty(), "{issues:?}");
                    let lease = lease.expect("the anchor is never evictable while leased");
                    let issues = manager.lock().unwrap().release(&lease);
                    assert!(issues.is_empty(), "{issues:?}");
                }
            }));
        }
        for thread in writers.into_iter().chain(churn) {
            thread.join().expect("a writer panicked");
        }
        sweeper.join().expect("the sweeper panicked");

        let mut manager = manager.lock().unwrap();
        assert_eq!(
            manager.get_ephemeral(&anchor.id),
            Some(&anchor_bytes[..]),
            "an evicting put never reclaims a live-leased item"
        );
        assert_eq!(
            manager.leases.len(),
            1,
            "every churn lease was released; only the long-lived lease remains"
        );
        assert!(manager.ephemeral_bytes <= 2 * 1024, "the budget held");
        assert_ephemeral_accounting(&manager);

        // The anchor's TTL (60 s) has passed while its lease (3600 s) is live: a sweep must
        // spare the expired item, not just put-time eviction.
        let sweeps = manager.gc_ephemeral(T0 + Duration::from_secs(120));
        assert!(
            !sweeps.evicted.contains(&anchor.id),
            "an expired item under a live lease survived the sweep: {sweeps:?}"
        );
        assert!(manager.get_ephemeral(&anchor.id).is_some());

        assert!(manager.release(&lease).is_empty());
        let report = manager.gc_ephemeral(T0 + Duration::from_secs(3601));
        assert!(
            report.evicted.contains(&anchor.id),
            "once released and expired, the anchor is reclaimable: {report:?}"
        );
        assert!(manager.get_ephemeral(&anchor.id).is_none());
        assert!(manager.leases.is_empty());
        assert_ephemeral_accounting(&manager);
        drop(manager);
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "puts, sweeps and leases created no file"
        );
        std::fs::remove_dir_all(dir).ok();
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
