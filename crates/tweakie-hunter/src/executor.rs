//! Executor: walks the Quick lane's ladder over the tool registry (#4, slice C).
//!
//! The plan holds one step per tier, cheapest first, chained in order. The executor runs them
//! until one yields evidence it can rely on, so a complete UI tree never also pays for a
//! screenshot. The fallback verdicts are #170 §3's:
//!
//! - **Empty** or **failed** (unsupported, denied, any error): keep what earlier rungs found,
//!   note why, and try the next rung. The tool's own issue keeps its kind, next to a
//!   [`IssueKind::Downgraded`] note, so a missing permission still reaches the user.
//! - **Low confidence**: keep the item *and* try the next rung; the assembler ranks both.
//! - **Over budget**: stop, and every rung that was not tried gets an [`IssueKind::OverBudget`]
//!   note, so "not done" is explainable.
//! - **Cancelled**: stop, with one [`IssueKind::Cancelled`] note and a trace naming the rungs left
//!   untried.
//!
//! The walk is sequential: a fallback ladder cannot run its rungs in parallel. The parallel DAG
//! over independent steps waits for the Strategist (#53). The walk does not do the final fit —
//! it tracks the token budget only so it does not pay for an image it cannot afford; the assembler
//! decides what the bundle holds.

use std::time::{Instant, SystemTime};

use tweakie_common::Cancel;
use tweakie_contracts::{
    Budget, Confidence, Evidence, HuntPlan, HuntStep, Issue, IssueKind, TargetModel, TraceEvent,
};

use crate::assembler;
use crate::plan::tier_label;
use crate::ports::ToolRegistryPort;

/// What the walk produced: the items to assemble, what it could not do, and the trail.
#[derive(Default)]
pub(crate) struct Execution {
    pub evidence: Vec<Evidence>,
    pub issues: Vec<Issue>,
    pub trace: Vec<TraceEvent>,
}

impl Execution {
    fn note(&mut self, message: String) {
        self.trace.push(TraceEvent {
            at: SystemTime::now(),
            source: "hunter.executor".into(),
            message,
        });
    }
}

/// Why the walk stopped before the end of the plan.
#[derive(Clone, Copy)]
enum Stop {
    Cancelled,
    OutOfTime,
    OutOfTokens,
}

/// Runs `plan`'s steps in order and returns what they found.
pub(crate) fn run(
    plan: &HuntPlan,
    tools: &dyn ToolRegistryPort,
    target: TargetModel,
    budget: Budget,
    cancel: &Cancel,
) -> Execution {
    let mut execution = Execution::default();
    let deadline = budget.time.map(|time| Instant::now() + time);
    // What is left of the token budget. The assembler fits the same budget again at the end; the
    // walk only avoids spending tokens on an image it already cannot pay for.
    let mut left = budget.tokens;
    let mut stop = None;
    let mut untried_from = 0;

    for (index, step) in plan.steps.iter().enumerate() {
        untried_from = index;
        if cancel.is_cancelled() {
            stop = Some(Stop::Cancelled);
            break;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            stop = Some(Stop::OutOfTime);
            break;
        }
        if let Some(remaining) = left
            && let Some(reserve) = step.budget.tokens
            && reserve > remaining
        {
            stop = Some(Stop::OutOfTokens);
            break;
        }

        match tools.invoke(
            &step.tool,
            &step.args,
            narrowed(step, left, deadline),
            cancel,
        ) {
            Ok(evidence) if assembler::is_empty(&evidence) => {
                let next = plan.steps.get(index + 1);
                execution.note(format!("{}: found nothing", step.tool));
                execution.issues.push(Issue::new(
                    IssueKind::Downgraded,
                    match next {
                        Some(next) => format!(
                            "the {} tier found nothing; trying the {} tier",
                            tier_label(step.tier),
                            tier_label(next.tier)
                        ),
                        None => format!(
                            "the {} tier found nothing; it was the last tier",
                            tier_label(step.tier)
                        ),
                    },
                ));
            }
            Ok(evidence) if evidence.provenance.confidence == Confidence::Low => {
                left = spend(left, &evidence, target);
                execution.note(format!(
                    "{}: kept a low-confidence {} item and trying the next tier",
                    step.tool,
                    tier_label(evidence.tier)
                ));
                execution.evidence.push(evidence);
            }
            Ok(evidence) => {
                // The walk ends here: what this item costs is the assembler's fit to do.
                let untried = plan.steps.len() - index - 1;
                execution.note(format!(
                    "{}: answered at the {} tier; {untried} later tier(s) not tried",
                    step.tool,
                    tier_label(evidence.tier)
                ));
                execution.evidence.push(evidence);
                return execution;
            }
            Err(issue) => {
                execution.note(format!("{}: {}", step.tool, issue.message));
                execution.issues.push(issue);
                if let Some(next) = plan.steps.get(index + 1) {
                    execution.issues.push(Issue::new(
                        IssueKind::Downgraded,
                        format!(
                            "the {} tier failed; trying the {} tier",
                            tier_label(step.tier),
                            tier_label(next.tier)
                        ),
                    ));
                }
            }
        }
    }

    let Some(stop) = stop else {
        return execution;
    };
    let untried = &plan.steps[untried_from..];
    let Some(first) = untried.first() else {
        return execution;
    };
    match stop {
        Stop::Cancelled => {
            execution.issues.push(Issue::new(
                IssueKind::Cancelled,
                format!(
                    "the hunt was cancelled before the {} tier",
                    tier_label(first.tier)
                ),
            ));
            execution.note(format!("cancelled; {} tier(s) not tried", untried.len()));
        }
        Stop::OutOfTime => {
            for step in untried {
                execution.issues.push(Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "the hunt's time budget ran out before the {} tier was tried",
                        tier_label(step.tier)
                    ),
                ));
            }
            execution.note(format!("out of time; {} tier(s) not tried", untried.len()));
        }
        Stop::OutOfTokens => {
            let remaining = left.unwrap_or_default();
            for step in untried {
                let reserve = step.budget.tokens.unwrap_or(target.image_tokens);
                execution.issues.push(Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "the token budget has ~{remaining} left, less than the ~{reserve} a {} needs",
                        tier_label(step.tier)
                    ),
                ));
            }
            execution.note(format!(
                "out of tokens; {} tier(s) not tried",
                untried.len()
            ));
        }
    }
    execution
}

/// The budget one step may see: what is left of the hunt's time, and of its tokens. A text step
/// gets the whole remainder as a hint (its own cost is known only after it runs); an image step is
/// capped by its reserve.
fn narrowed(step: &HuntStep, left: Option<u64>, deadline: Option<Instant>) -> Budget {
    let tokens = match (step.budget.tokens, left) {
        (Some(reserve), Some(left)) => Some(reserve.min(left)),
        (Some(reserve), None) => Some(reserve),
        (None, left) => left,
    };
    Budget {
        time: deadline.map(|deadline| deadline.saturating_duration_since(Instant::now())),
        tokens,
        ..step.budget
    }
}

/// Subtract what a kept item costs from the remaining token budget.
fn spend(left: Option<u64>, evidence: &Evidence, target: TargetModel) -> Option<u64> {
    left.map(|left| left.saturating_sub(assembler::estimate_tokens(evidence, target)))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use tweakie_contracts::{
        Budget, CaptureMethod, EvidenceContent, EvidenceHandle, Image, ImageRegion, IssueKind,
        Provenance, Redaction, RedactionStatus, Tier, ToolManifest, Trust,
    };

    use super::*;
    use crate::plan::is_image;

    type Answer = Box<dyn Fn(&str) -> Result<Evidence, Issue> + Send + Sync>;

    /// A registry that answers every tool through one closure and records the calls and budgets.
    struct Registry {
        answer: Answer,
        calls: Mutex<Vec<String>>,
        budgets: Mutex<Vec<Budget>>,
    }

    impl Registry {
        fn new(answer: impl Fn(&str) -> Result<Evidence, Issue> + Send + Sync + 'static) -> Self {
            Self {
                answer: Box::new(answer),
                calls: Mutex::new(Vec::new()),
                budgets: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn budgets(&self) -> Vec<Budget> {
            self.budgets.lock().unwrap().clone()
        }
    }

    impl ToolRegistryPort for Registry {
        fn catalog(&self) -> Vec<ToolManifest> {
            Vec::new()
        }

        fn invoke(
            &self,
            tool: &str,
            _: &serde_json::Value,
            budget: Budget,
            _: &Cancel,
        ) -> Result<Evidence, Issue> {
            self.calls.lock().unwrap().push(tool.into());
            self.budgets.lock().unwrap().push(budget);
            (self.answer)(tool)
        }
    }

    fn step(id: u32, tier: Tier, tool: &str) -> HuntStep {
        HuntStep {
            id,
            tool: tool.into(),
            tier,
            args: serde_json::json!({}),
            reason: "test".into(),
            after: if id == 1 { Vec::new() } else { vec![id - 1] },
            budget: Budget {
                tokens: is_image(tier).then_some(1_600),
                ..Budget::default()
            },
            stop_rule: "test".into(),
        }
    }

    fn plan(steps: Vec<HuntStep>) -> HuntPlan {
        HuntPlan { steps }
    }

    fn evidence(tier: Tier, tool: &str, confidence: Confidence, body: &str) -> Evidence {
        Evidence {
            handle: EvidenceHandle(format!("h-{tool}")),
            tier,
            content: EvidenceContent::Text(body.into()),
            provenance: Provenance {
                tool: tool.into(),
                source: None,
                at: SystemTime::UNIX_EPOCH,
                method: CaptureMethod::UiTree,
                confidence,
            },
            trust: Trust::Untrusted,
            redaction: Redaction {
                status: RedactionStatus::None,
            },
            cost: Budget::default(),
            estimate_tokens: None,
        }
    }

    fn image(tier: Tier, tool: &str) -> Evidence {
        Evidence {
            handle: EvidenceHandle(format!("h-{tool}")),
            tier,
            content: EvidenceContent::Image(Image {
                jpeg: vec![1],
                width: 1,
                height: 1,
                display: None,
                region: ImageRegion::FullDisplay,
                cursor: None,
            }),
            provenance: Provenance {
                tool: tool.into(),
                source: None,
                at: SystemTime::UNIX_EPOCH,
                method: CaptureMethod::Screenshot,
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

    fn ladder() -> HuntPlan {
        plan(vec![
            step(1, Tier::UiTree, "ui_tree"),
            step(2, Tier::Crop, "crop"),
            step(3, Tier::Screenshot, "screenshot"),
        ])
    }

    fn run_plan(
        plan: &HuntPlan,
        registry: &Registry,
        budget: Budget,
        cancel: &Cancel,
    ) -> Execution {
        run(plan, registry, TargetModel::default(), budget, cancel)
    }

    #[test]
    fn the_first_sure_tier_ends_the_walk() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => Ok(evidence(Tier::UiTree, "ui_tree", Confidence::High, "tree")),
            other => panic!("{other} must not run"),
        });
        let execution = run_plan(&ladder(), &registry, Budget::default(), &Cancel::default());
        assert_eq!(registry.calls(), ["ui_tree"]);
        assert_eq!(execution.evidence.len(), 1);
        assert!(execution.issues.is_empty());
        assert!(
            execution
                .trace
                .iter()
                .any(|event| event.message.contains("2 later tier(s) not tried"))
        );
    }

    #[test]
    fn an_empty_tier_falls_through_with_a_downgrade_note() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => Ok(evidence(Tier::UiTree, "ui_tree", Confidence::High, "  ")),
            _ => Ok(image(Tier::Crop, "crop")),
        });
        let execution = run_plan(&ladder(), &registry, Budget::default(), &Cancel::default());
        assert_eq!(registry.calls(), ["ui_tree", "crop"]);
        assert_eq!(execution.evidence.len(), 1, "only the crop is kept");
        assert_eq!(execution.issues.len(), 1);
        assert_eq!(execution.issues[0].kind, IssueKind::Downgraded);
        assert!(
            execution.issues[0]
                .message
                .contains("the UI tree tier found nothing; trying the crop tier")
        );
    }

    #[test]
    fn an_unsupported_tool_keeps_its_kind_and_the_walk_goes_on() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => Err(Issue::unsupported("ui_tree")),
            _ => Ok(image(Tier::Crop, "crop")),
        });
        let execution = run_plan(&ladder(), &registry, Budget::default(), &Cancel::default());
        assert_eq!(execution.evidence.len(), 1);
        assert_eq!(execution.issues[0].kind, IssueKind::Unsupported);
        assert_eq!(execution.issues[1].kind, IssueKind::Downgraded);
        assert!(
            execution.issues[1]
                .message
                .contains("the UI tree tier failed; trying the crop tier")
        );
    }

    #[test]
    fn a_permission_denial_keeps_its_kind() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => Err(Issue::new(
                IssueKind::PermissionDenied,
                "Accessibility is off",
            )),
            _ => Ok(image(Tier::Crop, "crop")),
        });
        let execution = run_plan(&ladder(), &registry, Budget::default(), &Cancel::default());
        assert_eq!(execution.issues[0].kind, IssueKind::PermissionDenied);
        assert_eq!(execution.issues[1].kind, IssueKind::Downgraded);
    }

    #[test]
    fn a_low_confidence_item_is_kept_and_the_next_tier_tried() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => Ok(evidence(
                Tier::UiTree,
                "ui_tree",
                Confidence::Low,
                "partial tree",
            )),
            _ => Ok(image(Tier::Crop, "crop")),
        });
        let execution = run_plan(&ladder(), &registry, Budget::default(), &Cancel::default());
        assert_eq!(registry.calls(), ["ui_tree", "crop"]);
        assert_eq!(
            execution
                .evidence
                .iter()
                .map(|evidence| evidence.tier)
                .collect::<Vec<_>>(),
            [Tier::UiTree, Tier::Crop]
        );
        assert!(
            execution.issues.is_empty(),
            "a partial read is not an error"
        );
    }

    #[test]
    fn a_failure_keeps_its_issue_and_the_last_tier_has_no_downgrade() {
        let registry = Registry::new(|_| Err(Issue::new(IssueKind::Failed, "the driver hung")));
        let execution = run_plan(&ladder(), &registry, Budget::default(), &Cancel::default());
        assert!(execution.evidence.is_empty());
        // Each tier keeps the tool's own issue; the first two also explain the fallback.
        assert_eq!(execution.issues.len(), 5);
        assert_eq!(
            execution
                .issues
                .iter()
                .map(|issue| issue.kind)
                .collect::<Vec<_>>(),
            [
                IssueKind::Failed,
                IssueKind::Downgraded,
                IssueKind::Failed,
                IssueKind::Downgraded,
                IssueKind::Failed,
            ]
        );
    }

    #[test]
    fn an_image_the_budget_cannot_pay_for_stops_the_walk() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => Ok(evidence(Tier::UiTree, "ui_tree", Confidence::Low, "tree")),
            other => panic!("{other} must not run"),
        });
        let budget = Budget {
            tokens: Some(10),
            ..Budget::default()
        };
        let execution = run_plan(&ladder(), &registry, budget, &Cancel::default());
        assert_eq!(registry.calls(), ["ui_tree"], "the crop is never gathered");
        assert_eq!(execution.evidence.len(), 1);
        // The crop (1,600) and the screenshot (1,600) are both untried and both explained.
        let over: Vec<&Issue> = execution
            .issues
            .iter()
            .filter(|issue| issue.kind == IssueKind::OverBudget)
            .collect();
        assert_eq!(over.len(), 2);
        assert!(over[0].message.contains("less than the ~1600 a crop needs"));
    }

    #[test]
    fn running_out_of_time_marks_every_untried_tier() {
        let registry = Registry::new(|_| panic!("nothing must run"));
        let budget = Budget {
            time: Some(Duration::ZERO),
            ..Budget::default()
        };
        let execution = run_plan(&ladder(), &registry, budget, &Cancel::default());
        assert!(registry.calls().is_empty());
        assert_eq!(execution.issues.len(), 3);
        assert!(
            execution
                .issues
                .iter()
                .all(|issue| issue.kind == IssueKind::OverBudget)
        );
        assert!(execution.issues[0].message.contains("time budget"));
    }

    #[test]
    fn a_cancelled_hunt_stops_and_says_why() {
        let registry = Registry::new(|_| panic!("nothing must run"));
        let cancel = Cancel::default();
        cancel.cancel();
        let execution = run_plan(&ladder(), &registry, Budget::default(), &cancel);
        assert!(registry.calls().is_empty());
        assert_eq!(execution.issues.len(), 1);
        assert_eq!(execution.issues[0].kind, IssueKind::Cancelled);
        assert!(
            execution.issues[0]
                .message
                .contains("before the UI tree tier")
        );
        assert!(
            execution
                .trace
                .iter()
                .any(|event| event.message.contains("3 tier(s) not tried"))
        );
    }

    #[test]
    fn an_image_step_is_capped_by_its_reserve_and_the_time_left() {
        let registry = Registry::new(|_| Ok(image(Tier::Crop, "crop")));
        let plan = plan(vec![step(1, Tier::Crop, "crop")]);
        let budget = Budget {
            tokens: Some(2_000),
            time: Some(Duration::from_secs(30)),
            ..Budget::default()
        };
        run_plan(&plan, &registry, budget, &Cancel::default());
        let seen = registry.budgets()[0];
        assert_eq!(seen.tokens, Some(1_600), "the step's own reservation");
        assert!(
            seen.time
                .is_some_and(|time| time <= Duration::from_secs(30))
        );
    }

    #[test]
    fn a_text_step_sees_the_whole_remaining_budget() {
        let registry = Registry::new(|_| {
            Ok(evidence(
                Tier::Text,
                "document",
                Confidence::High,
                "some text",
            ))
        });
        let plan = plan(vec![step(1, Tier::Text, "document")]);
        let budget = Budget {
            tokens: Some(100),
            ..Budget::default()
        };
        run_plan(&plan, &registry, budget, &Cancel::default());
        assert_eq!(registry.budgets()[0].tokens, Some(100));
    }

    #[test]
    fn an_empty_plan_does_nothing() {
        let registry = Registry::new(|_| panic!("nothing must run"));
        let execution = run_plan(
            &plan(Vec::new()),
            &registry,
            Budget::default(),
            &Cancel::default(),
        );
        assert!(execution.evidence.is_empty());
        assert!(execution.issues.is_empty());
        assert!(execution.trace.is_empty());
    }
}
