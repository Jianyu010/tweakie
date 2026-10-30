//! The facade: everything other crates may use from `tweakie-hunter`.

use tweakie_common::Cancel;
use tweakie_contracts::{Budget, EvidenceHandle, HuntOutcome, HuntRequest, Issue, IssueKind};

use crate::assembler;
use crate::executor;
use crate::plan;

pub use crate::attention::{MAX_FRAMES, Visit, visits};
pub use crate::ports::{ModelPort, Ports, RecorderPort, ToolRegistryPort};
pub use crate::v0::bundle_from_packet as v0_bundle;

pub struct Hunter {
    ports: Ports,
}

impl Hunter {
    pub fn new(ports: Ports) -> Self {
        Self { ports }
    }

    /// Attention → Strategist → Executor → Assembler. There is no Strategist yet (#53): the plan
    /// is the deterministic ladder over the catalog (#4, slice C). The executor gathers what it
    /// can and explains what it could not; the assembler ranks, dedupes and fits the budget.
    pub fn hunt(&self, request: HuntRequest, budget: Budget, cancel: Cancel) -> HuntOutcome {
        let planned = plan::build(&self.ports.tools.catalog(), request.target);
        let execution = executor::run(
            &planned.plan,
            self.ports.tools.as_ref(),
            request.target,
            budget,
            &cancel,
        );
        let mut outcome = assembler::assemble(execution.evidence, budget, request.target);

        let mut issues = execution.issues;
        if planned.plan.steps.is_empty() {
            issues.insert(
                0,
                Issue::new(
                    IssueKind::Unsupported,
                    "no hunt tool in the catalog provides any tier of the ladder",
                ),
            );
        }
        issues.extend(outcome.issues);
        outcome.issues = issues;

        let mut trace = planned.trace;
        trace.extend(execution.trace);
        trace.extend(outcome.trace);
        outcome.trace = trace;
        outcome
    }

    /// More of one piece of evidence, for `context.expand`. Not built (slice E, #4).
    pub fn expand(&self, handle: EvidenceHandle, budget: Budget) -> HuntOutcome {
        let _ = (handle, budget);
        HuntOutcome::issue(Issue::unsupported("hunter.expand"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use tweakie_contracts::{
        AttentionClip, Budget, CaptureMethod, Confidence, Evidence, EvidenceContent,
        EvidenceHandle, Provenance, Redaction, RedactionStatus, SideEffect, Tier, ToolManifest,
        Trust,
    };

    use super::*;

    /// Fake L2s (spec §6 rule 13): no catalog, every tool call unsupported.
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
        fn invoke(
            &self,
            _: &str,
            _: &serde_json::Value,
            _: Budget,
            _: &Cancel,
        ) -> Result<Evidence, Issue> {
            Err(Issue::unsupported("fake.invoke"))
        }
    }

    impl RecorderPort for Fake {
        fn snapshot(&self, _: Duration) -> AttentionClip {
            AttentionClip::default()
        }
    }

    fn hunter(tools: Arc<dyn ToolRegistryPort>) -> Hunter {
        let fake = Arc::new(Fake);
        Hunter::new(Ports {
            model: fake.clone(),
            tools,
            recorder: fake,
        })
    }

    fn tree_manifest() -> ToolManifest {
        ToolManifest {
            name: "ui_tree".into(),
            description: "the accessibility tree".into(),
            input_schema: serde_json::json!({}),
            tier: Tier::UiTree,
            side_effect: SideEffect::ReadsUserState,
        }
    }

    /// A registry with one UI-tree tool that returns `answer`.
    struct OneTool {
        answer: Result<Evidence, Issue>,
    }

    impl ToolRegistryPort for OneTool {
        fn catalog(&self) -> Vec<ToolManifest> {
            vec![tree_manifest()]
        }
        fn invoke(
            &self,
            tool: &str,
            _: &serde_json::Value,
            _: Budget,
            _: &Cancel,
        ) -> Result<Evidence, Issue> {
            assert_eq!(tool, "ui_tree");
            self.answer.clone()
        }
    }

    fn tree() -> Evidence {
        Evidence {
            handle: EvidenceHandle("h-1".into()),
            tier: Tier::UiTree,
            content: EvidenceContent::Text("Window \"Notepad\"\n".into()),
            provenance: Provenance {
                tool: "ui_tree".into(),
                source: Some("Notepad".into()),
                at: SystemTime::UNIX_EPOCH,
                method: CaptureMethod::UiTree,
                confidence: Confidence::High,
            },
            trust: Trust::Untrusted,
            redaction: Redaction {
                status: RedactionStatus::None,
            },
            cost: Budget::default(),
            estimate_tokens: None,
        }
    }

    #[test]
    fn hunt_assembles_the_executors_evidence() {
        let h = hunter(Arc::new(OneTool { answer: Ok(tree()) }));
        let out = h.hunt(HuntRequest::default(), Budget::default(), Cancel::default());
        assert_eq!(out.bundle.evidence.len(), 1);
        assert_eq!(out.bundle.evidence[0].handle, EvidenceHandle("h-1".into()));
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert!(
            out.bundle.return_tail.is_none(),
            "the runtime sets the tail"
        );
        assert!(
            out.trace
                .iter()
                .any(|event| event.source == "hunter.executor")
        );
        assert!(
            out.trace
                .iter()
                .any(|event| event.source == "hunter.assembler")
        );
    }

    #[test]
    fn hunt_explains_a_tier_it_could_not_use() {
        let h = hunter(Arc::new(OneTool {
            answer: Err(Issue::new(
                tweakie_contracts::IssueKind::PermissionDenied,
                "Accessibility is off",
            )),
        }));
        let out = h.hunt(HuntRequest::default(), Budget::default(), Cancel::default());
        assert!(out.bundle.evidence.is_empty());
        assert_eq!(
            out.issues[0].kind,
            tweakie_contracts::IssueKind::PermissionDenied,
            "the tool's own issue survives"
        );
    }

    #[test]
    fn a_catalog_with_no_tier_is_a_noted_unsupported() {
        let fake = Arc::new(Fake);
        let h = hunter(fake);
        let out = h.hunt(HuntRequest::default(), Budget::default(), Cancel::default());
        assert!(out.bundle.evidence.is_empty());
        assert_eq!(out.issues[0].kind, IssueKind::Unsupported);
        assert!(
            out.issues[0]
                .message
                .contains("no hunt tool in the catalog provides any tier"),
            "{:?}",
            out.issues
        );
        assert_eq!(
            out.trace
                .iter()
                .filter(|event| event.source == "hunter.plan")
                .count(),
            5,
            "each rung says why it is absent"
        );
    }

    #[test]
    fn expand_is_still_unsupported() {
        let h = hunter(Arc::new(Fake));
        let out = h.expand(EvidenceHandle("e1".into()), Budget::default());
        assert_eq!(out.issues, [Issue::unsupported("hunter.expand")]);
    }
}
