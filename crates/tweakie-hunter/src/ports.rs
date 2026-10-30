use std::sync::Arc;
use std::time::Duration;

use tweakie_common::Cancel;
use tweakie_contracts::{AttentionClip, Budget, Evidence, Issue, ToolManifest};

pub use tweakie_store::api::EvidenceCachePort;

/// Structured one-shot model calls (`tweakie-inference`), for the model leaves.
pub trait ModelPort: Send + Sync {
    /// The model's answer as JSON matching `schema`.
    fn infer(
        &self,
        prompt: &str,
        images: &[Vec<u8>],
        schema: &serde_json::Value,
    ) -> Result<serde_json::Value, Issue>;
}

/// The hunt tool registry (`tweakie-tools`), which calls Guard on every invoke.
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

/// The rolling attention buffer (`tweakie-recorder`).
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
