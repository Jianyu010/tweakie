use std::sync::Arc;
use std::time::{Duration, SystemTime};

use common::Cancel;
use contracts::{
    AttentionClip, Budget, Evidence, Issue, IssueKind, LeaseId, MediaId, MediaKind, MediaRef,
    ToolManifest,
};

pub use media_manager::api::{CapturePolicy, EvidenceCachePort};

/// One byte range of an ephemeral item, read for another process. `total_len` is the item's full
/// length so the reader can size its reassembly and detect truncation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaRead {
    pub bytes: Vec<u8>,
    pub total_len: u64,
}

/// What one ephemeral put says about the item beyond kind, bytes and lifetime. It is not a
/// serialized boundary type: the store's budget and whether it may evict stay with the store.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaPutPolicy {
    /// The display the bytes show, as the driver numbers them.
    pub display: Option<u64>,
    /// How readily a put-time budget eviction may reclaim the item.
    pub priority: MediaPriority,
}

/// How valuable an ephemeral item is under memory pressure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MediaPriority {
    /// An item of a display the user is not looking at.
    InactiveDisplay,
    /// An ordinary item; also the historical default.
    #[default]
    Normal,
    /// Never reclaimed by a put (a TTL sweep still applies).
    Pinned,
}

/// Where the Probe writes the pixels and clips behind an observation's `media` refs. The runtime
/// injects the media manager (#193); the Probe only ever sees this trait, so the media store can
/// land, change or crash independently of the capture path. Strictly ephemeral: nothing here is
/// persisted (Invariants 4 & 6). A caller that knows more about an item opts in through
/// [`Self::put_ephemeral_with`]; an implementor that cannot evict keeps the refuse-only behavior
/// of [`Self::put_ephemeral`] through its default.
pub trait MediaPort: Send + Sync {
    /// Stores `bytes` as memory-resident media expiring after `ttl`; returns the handle the
    /// observation carries plus any issues (over budget, denied, …). A failed put returns a ref
    /// with empty `id`, never made-up data. `capture` is the caller's privacy policy: the store
    /// refuses the put with `PermissionDenied` while capture is paused or the frontmost app is
    /// denied, and writes nothing. This path never asks the store to evict.
    fn put_ephemeral(
        &self,
        kind: MediaKind,
        bytes: &[u8],
        ttl: Duration,
        capture: &CapturePolicy<'_>,
    ) -> (MediaRef, Vec<Issue>);

    /// Stores `bytes` with display identity and priority, expiring after `ttl` from `now`; the
    /// same `now` governs lease liveness, so caller and store agree on time. An eviction-capable
    /// store overrides this and may reclaim unleased, unpinned items to make room. The default
    /// ignores the put policy and delegates to [`Self::put_ephemeral`], so the historical
    /// refuse-only contract remains for stores that do not opt in. `capture` is applied by both
    /// paths; the Probe has no pause signal of its own, so it passes `paused: false` and the
    /// policy it can derive from the request. A failed put still returns an empty-id ref.
    fn put_ephemeral_with(
        &self,
        kind: MediaKind,
        bytes: &[u8],
        ttl: Duration,
        now: SystemTime,
        policy: MediaPutPolicy,
        capture: &CapturePolicy<'_>,
    ) -> (MediaRef, Vec<Issue>) {
        let _ = (now, policy);
        self.put_ephemeral(kind, bytes, ttl, capture)
    }

    /// Reads up to `max_bytes` from `offset` of an item, expiring it at `now` first. A store that
    /// cannot serve reads keeps the default: an `Unsupported` issue and no bytes. A live lease
    /// taken with [`Self::lease_ephemeral`] keeps the item from being evicted or swept meanwhile.
    fn read_ephemeral(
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
                "this media store cannot read ephemeral items back",
            )],
        )
    }

    /// Takes a reader's hold on an item. The default refuses because a store that cannot read has
    /// nothing to protect; a caller must not fetch without it.
    fn lease_ephemeral(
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
                "this media store cannot lease ephemeral items for reading",
            )],
        )
    }

    /// Gives a reader's hold back; a store that cannot lease has nothing to release.
    fn release_ephemeral(&self, lease: &LeaseId) -> Vec<Issue> {
        let _ = lease;
        Vec::new()
    }
}

/// Structured one-shot model calls (`inference`), for the model leaves.
pub trait ModelPort: Send + Sync {
    /// The model's answer as JSON matching `schema`.
    fn infer(
        &self,
        prompt: &str,
        images: &[Vec<u8>],
        schema: &serde_json::Value,
    ) -> Result<serde_json::Value, Issue>;
}

/// What one invoked step produced: the items to assemble, and optional notes about work it could
/// not do. A composite rung runs several readers at once, so a step can yield more than one item;
/// a reader that failed is one item's absence, not a failed step, and it arrives as a note here.
#[derive(Debug, Default, PartialEq)]
pub struct ToolOutcome {
    pub evidence: Vec<Evidence>,
    pub issues: Vec<Issue>,
    /// Cost and actions spent on work that produced only a note: a composite rung's reader
    /// that did its work and then failed. Kept items carry their own cost; the walk charges
    /// both, so a rung cannot spend the hunt's budget without the walk noticing.
    pub spent: Budget,
}

impl ToolOutcome {
    /// One item and no notes.
    pub fn one(evidence: Evidence) -> Self {
        Self {
            evidence: vec![evidence],
            issues: Vec::new(),
            spent: Budget::default(),
        }
    }
}

/// The hunt tool registry (`protocols`), which calls Guard on every invoke.
pub trait ToolRegistryPort: Send + Sync {
    fn catalog(&self) -> Vec<ToolManifest>;

    /// Runs one step. `budget` is narrowed to what is left of the hunt's; `cancel` lets a long
    /// read stop early (spec §6 rule 9). A failed call says what it spent before failing, so the
    /// walk debits it too: a tool that did work and then errored still spent the hunt's budget.
    /// An empty outcome means the step ran and found nothing; it is not a failure.
    fn invoke(
        &self,
        tool: &str,
        args: &serde_json::Value,
        budget: Budget,
        cancel: &Cancel,
    ) -> Result<ToolOutcome, ToolFailure>;
}

/// A failed invocation: the issue to record, and what the tool spent before it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolFailure {
    pub issue: Issue,
    /// Cost and actions the attempt spent. An issue alone (via [`From`]) reports nothing spent:
    /// a check that refused to start, such as an unsupported tool.
    pub spent: Budget,
}

impl ToolFailure {
    /// A failure that spent nothing.
    pub fn new(issue: Issue) -> Self {
        Self {
            issue,
            spent: Budget::default(),
        }
    }

    /// A failure that spent `spent` before it failed.
    pub fn spent(issue: Issue, spent: Budget) -> Self {
        Self { issue, spent }
    }
}

impl From<Issue> for ToolFailure {
    fn from(issue: Issue) -> Self {
        Self::new(issue)
    }
}

/// The rolling attention buffer (`recorder`).
pub trait RecorderPort: Send + Sync {
    fn snapshot(&self, window: Duration) -> AttentionClip;
}

/// What the composition root injects.
#[derive(Clone)]
pub struct Ports {
    pub model: Arc<dyn ModelPort>,
    pub tools: Arc<dyn ToolRegistryPort>,
    pub recorder: Arc<dyn RecorderPort>,
    /// Where the assembler stores every full item it emits or drops, keyed by the handle the
    /// item carries (#4, slice E). `expand` reads it back.
    pub cache: Arc<dyn EvidenceCachePort>,
    /// The cache session this hunt was started in. The Runtime captures it when the ask begins;
    /// an insert carrying a session the cache has already left is refused, so a hunt abandoned
    /// by a new ask or a conversation switch cannot write into the next session (#4, slice E).
    pub cache_session: u64,
}

#[cfg(test)]
mod tests {
    use contracts::{IssueKind, MediaLocation};

    use super::*;

    /// A store that predates the policy-aware put: only the refuse-only method exists.
    struct Refusing;

    impl MediaPort for Refusing {
        fn put_ephemeral(
            &self,
            kind: MediaKind,
            bytes: &[u8],
            _ttl: Duration,
            _capture: &CapturePolicy<'_>,
        ) -> (MediaRef, Vec<Issue>) {
            (
                MediaRef {
                    id: String::new(),
                    kind,
                    location: MediaLocation::Memory,
                    ttl: None,
                    size_bytes: 0,
                    created_at: SystemTime::UNIX_EPOCH,
                    issues: vec![],
                },
                vec![Issue::new(
                    IssueKind::OverBudget,
                    format!("refused {} bytes", bytes.len()),
                )],
            )
        }
    }

    #[test]
    fn the_default_policy_put_keeps_the_refuse_only_contract() {
        let store = Refusing;
        let (media, issues) = store.put_ephemeral_with(
            MediaKind::Screenshot,
            b"pixels",
            Duration::from_secs(30),
            SystemTime::UNIX_EPOCH,
            MediaPutPolicy {
                display: Some(2),
                priority: MediaPriority::Pinned,
            },
            &CapturePolicy::default(),
        );

        assert!(
            media.id.is_empty(),
            "the default returns the store's refusal"
        );
        assert_eq!(issues[0].kind, IssueKind::OverBudget);
        assert_eq!(issues[0].message, "refused 6 bytes");
    }
}
