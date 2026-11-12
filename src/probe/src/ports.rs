use std::sync::Arc;
use std::time::Duration;

use common::Cancel;
use contracts::{AttentionClip, Budget, Evidence, Issue, MediaKind, MediaRef, ToolManifest};

pub use media_manager::api::EvidenceCachePort;

/// Where the Probe writes the pixels and clips behind an observation's `media` refs. The runtime
/// injects the media manager (#193); the Probe only ever sees this trait, so the media store can
/// land, change or crash independently of the capture path. Strictly ephemeral: nothing here is
/// persisted (Invariants 4 & 6). Any budget eviction policy (display identity, priority,
/// leases) belongs to the injected manager, not this port; carrying that policy across this
/// port is pending follow-up work (see #221's status entry).
pub trait MediaPort: Send + Sync {
    /// Stores `bytes` as memory-resident media expiring after `ttl`; returns the handle the
    /// observation carries plus any issues (over budget, denied, …). A failed put returns a ref
    /// with empty `id`, never made-up data.
    fn put_ephemeral(&self, kind: MediaKind, bytes: &[u8], ttl: Duration)
    -> (MediaRef, Vec<Issue>);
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

/// The hunt tool registry (`protocols`), which calls Guard on every invoke.
pub trait ToolRegistryPort: Send + Sync {
    fn catalog(&self) -> Vec<ToolManifest>;

    /// Runs one step. `budget` is narrowed to what is left of the hunt's; `cancel` lets a long
    /// read stop early (spec §6 rule 9). A failed call says what it spent before failing, so the
    /// walk debits it too: a tool that did work and then errored still spent the hunt's budget.
    fn invoke(
        &self,
        tool: &str,
        args: &serde_json::Value,
        budget: Budget,
        cancel: &Cancel,
    ) -> Result<Evidence, ToolFailure>;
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
