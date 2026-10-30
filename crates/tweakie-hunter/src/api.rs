//! The facade: everything other crates may use from `tweakie-hunter`.

use tweakie_common::Cancel;
use tweakie_contracts::{Budget, EvidenceHandle, HuntOutcome, HuntRequest, Issue};

pub use crate::attention::{MAX_FRAMES, Visit, visits};
pub use crate::ports::{ModelPort, Ports, RecorderPort, ToolRegistryPort};
pub use crate::v0::bundle_from_packet as v0_bundle;

pub struct Hunter {
    #[expect(dead_code, reason = "read once the stages are built (#53)")]
    ports: Ports,
}

impl Hunter {
    pub fn new(ports: Ports) -> Self {
        Self { ports }
    }

    /// Attention → Strategist → Executor → Assembler. Not built: an empty outcome with an
    /// `Unsupported` issue.
    pub fn hunt(&self, request: HuntRequest, budget: Budget, cancel: Cancel) -> HuntOutcome {
        let _ = (request, budget, cancel);
        HuntOutcome::issue(Issue::unsupported("hunter.hunt"))
    }

    /// More of one piece of evidence, for `context.expand`. Not built.
    pub fn expand(&self, handle: EvidenceHandle, budget: Budget) -> HuntOutcome {
        let _ = (handle, budget);
        HuntOutcome::issue(Issue::unsupported("hunter.expand"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tweakie_contracts::{AttentionClip, Evidence, ToolManifest};

    use super::*;

    /// Fake L2s (spec §6 rule 13).
    struct Fake;

    impl ModelPort for Fake {
        fn infer(
            &self,
            _: &str,
            _: &[Vec<u8>],
            _: &serde_json::Value,
        ) -> Result<serde_json::Value, Issue> {
            Err(Issue::unsupported("fake.infer"))
        }
    }

    impl ToolRegistryPort for Fake {
        fn catalog(&self) -> Vec<ToolManifest> {
            vec![]
        }
        fn invoke(&self, _: &str, _: &serde_json::Value, _: Budget) -> Result<Evidence, Issue> {
            Err(Issue::unsupported("fake.invoke"))
        }
    }

    impl RecorderPort for Fake {
        fn snapshot(&self, _: Duration) -> AttentionClip {
            AttentionClip::default()
        }
    }

    fn hunter() -> Hunter {
        let fake = Arc::new(Fake);
        Hunter::new(Ports {
            model: fake.clone(),
            tools: fake.clone(),
            recorder: fake,
        })
    }

    #[test]
    fn hunt_and_expand_are_unsupported_notes() {
        let h = hunter();
        let out = h.hunt(HuntRequest::default(), Budget::default(), Cancel::default());
        assert!(out.bundle.evidence.is_empty());
        assert_eq!(out.issues, [Issue::unsupported("hunter.hunt")]);
        let out = h.expand(EvidenceHandle("e1".into()), Budget::default());
        assert_eq!(out.issues, [Issue::unsupported("hunter.expand")]);
    }
}
