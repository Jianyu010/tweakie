use std::sync::Arc;
use std::time::Duration;

use tweakie_common::Cancel;
use tweakie_contracts::{AttentionClip, Budget, Evidence, Issue, ToolManifest};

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
    /// read stop early (spec §6 rule 9).
    fn invoke(
        &self,
        tool: &str,
        args: &serde_json::Value,
        budget: Budget,
        cancel: &Cancel,
    ) -> Result<Evidence, Issue>;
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
}
