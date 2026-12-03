//! The facade: everything other crates may use from `engines`.

use std::sync::Arc;

use contracts::{
    ActMode, ActionEffects, ActionOutcome, ActionReceipt, ActionReport, ActionRequest,
    ActionTarget, Issue, IssueKind,
};
use driver::{NodeAction, NodeActionRequest, NodeResolution, OsDriver, SnapshotResolver};

/// An engine the Tweaker can act through: one rung of its ladder.
pub trait ActionEngine: Send + Sync {
    fn name(&self) -> &str;

    fn invoke(&self, request: &ActionRequest, mode: ActMode) -> ActionReport;
}

/// The quiet accessibility rung (P6): acts on a node of the current snapshot through the OS
/// accessibility patterns (UI Automation on Windows, AX on macOS). A verb it does not handle stays
/// `Unsupported` so the ladder can fall through; otherwise it resolves the reference, so an expired
/// or ambiguous one is refused instead of mapped by position, and it never focuses, clicks, types
/// or writes the clipboard. A `set-value` is verified by one bounded re-read; `invoke` reports no
/// independent observation.
pub struct QuietNodeEngine {
    driver: Arc<dyn OsDriver>,
    snapshots: Arc<dyn SnapshotResolver>,
    rung: &'static str,
}

impl QuietNodeEngine {
    pub fn new(
        driver: Arc<dyn OsDriver>,
        snapshots: Arc<dyn SnapshotResolver>,
        rung: &'static str,
    ) -> Self {
        Self {
            driver,
            snapshots,
            rung,
        }
    }

    /// Whether the observation is the requested value's bounded form at the read cap. The driver
    /// never reads past [`driver::ACTION_VALUE_READ_CAP`], so an observation that reaches the cap
    /// may be a prefix of something longer; this cannot verify such a write, but it explains why
    /// an applied one is reported unverified.
    fn is_capped_read(value: &str, observed: &str) -> bool {
        let cap = driver::ACTION_VALUE_READ_CAP;
        value.chars().count() >= cap && observed == value.chars().take(cap).collect::<String>()
    }

    /// The action a verb names, or the note saying this rung does not handle it.
    fn node_action(request: &ActionRequest) -> Result<NodeAction, Issue> {
        match request.verb.as_str() {
            "invoke" => Ok(NodeAction::Invoke),
            "set-value" => request
                .args
                .get("value")
                .and_then(|value| value.as_str())
                .map(|value| NodeAction::SetValue(value.to_string()))
                .ok_or_else(|| {
                    Issue::new(
                        IssueKind::Failed,
                        "set-value needs a string `value` argument",
                    )
                }),
            other => Err(Issue::new(
                IssueKind::Unsupported,
                format!("the quiet engine does not handle `{other}`"),
            )),
        }
    }
}

impl ActionEngine for QuietNodeEngine {
    fn name(&self) -> &str {
        self.rung
    }

    fn invoke(&self, request: &ActionRequest, mode: ActMode) -> ActionReport {
        let rung = self.rung.to_string();
        let not_done = |issue: Issue| ActionReport {
            outcome: ActionOutcome::NotDone(issue),
            receipt: ActionReceipt {
                rung: rung.clone(),
                mode,
                target: request.target.clone(),
                dispatched: false,
                verified: false,
                effects: ActionEffects::default(),
                issues: Vec::new(),
            },
        };
        let Some(ActionTarget::Node(reference)) = &request.target else {
            return not_done(Issue::new(
                IssueKind::Unsupported,
                "the quiet engine needs a node target",
            ));
        };
        // Decide whether this rung handles the verb before touching the snapshot: an unhandled
        // verb must stay `Unsupported` so the ladder can fall through, even when the reference
        // would also be expired or ambiguous.
        let action = match Self::node_action(request) {
            Ok(action) => action,
            Err(issue) => return not_done(issue),
        };
        let (snapshot, node) = match self.snapshots.resolve(reference) {
            NodeResolution::Found { snapshot, node } => (snapshot, node),
            NodeResolution::Expired(expiry) => {
                return not_done(Issue::new(
                    IssueKind::Expired,
                    format!("the node reference expired: {expiry:?}"),
                ));
            }
            NodeResolution::Ambiguous => {
                return not_done(Issue::new(
                    IssueKind::Ambiguous,
                    "the reference does not name one stable node, so it was not mapped by position",
                ));
            }
        };
        let Some(window) = snapshot.window else {
            return not_done(Issue::new(
                IssueKind::Expired,
                "the snapshot is not bound to a window",
            ));
        };
        let node_request = NodeActionRequest {
            reference: contracts::NodeRef {
                snapshot: snapshot.id.clone(),
                node,
            },
            expected_pid: snapshot.pid,
            expected_window: Some(window),
            action: action.clone(),
            max_depth: snapshot.max_depth,
            max_nodes: snapshot.max_nodes,
        };
        match self.driver.act_on_node(&node_request) {
            Err(error) => not_done(error.issue()),
            Ok(result) => {
                let verified = match (&action, &result.observed_value) {
                    // An observation that reaches the read cap may be the prefix of a longer
                    // stored value, so it proves nothing even when it equals the request.
                    (NodeAction::SetValue(value), Some(observed)) => {
                        observed == value
                            && observed.chars().count() < driver::ACTION_VALUE_READ_CAP
                    }
                    _ => false,
                };
                let mut effects = ActionEffects::default();
                if verified {
                    effects.text_changed = true;
                }
                let mut issues = Vec::new();
                if let (NodeAction::SetValue(value), Some(observed)) =
                    (&action, &result.observed_value)
                    && !verified
                    && Self::is_capped_read(value, observed)
                {
                    issues.push(Issue::new(
                        IssueKind::Downgraded,
                        "the value reaches the re-read cap, so its end may be unobserved; the \
                         write is reported unverified",
                    ));
                }
                ActionReport {
                    outcome: ActionOutcome::Done {
                        rung: rung.clone(),
                        verified,
                    },
                    receipt: ActionReceipt {
                        rung,
                        mode,
                        target: request.target.clone(),
                        dispatched: result.dispatched,
                        verified,
                        effects,
                        issues,
                    },
                }
            }
        }
    }
}

/// The engine registry. It holds the ladder's rungs in order and gives the first rung that
/// answers the request the call; a rung that does not handle a target or verb returns
/// `Unsupported` and the next rung is tried. Any other outcome is final: a refusal is never
/// silently escalated to another engine.
#[derive(Default)]
pub struct Engines {
    engines: Vec<Box<dyn ActionEngine>>,
}

impl Engines {
    pub fn new(engines: Vec<Box<dyn ActionEngine>>) -> Self {
        Self { engines }
    }

    pub fn invoke(&self, request: &ActionRequest, mode: ActMode) -> ActionReport {
        let mut last = None;
        for engine in &self.engines {
            let report = engine.invoke(request, mode);
            let unsupported = matches!(
                &report.outcome,
                ActionOutcome::NotDone(issue) if issue.kind == IssueKind::Unsupported
            );
            if !unsupported {
                return report;
            }
            last = Some(report);
        }
        last.unwrap_or_else(|| ActionReport {
            outcome: ActionOutcome::NotDone(Issue::new(
                IssueKind::Unsupported,
                "no action engine is registered",
            )),
            receipt: ActionReceipt {
                rung: String::new(),
                mode,
                target: request.target.clone(),
                dispatched: false,
                verified: false,
                effects: ActionEffects::default(),
                issues: Vec::new(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use contracts::{ActionOutcome, ActionRequest, ActionTarget, NodeId, NodeRef, SnapshotId};
    use driver::{DriverError, Expiry, NodeActionResult, NodeResolution, Platform, UiSnapshot};

    use super::*;

    struct FakeDriver {
        calls: Mutex<Vec<NodeActionRequest>>,
        result: Result<NodeActionResult, DriverError>,
    }

    impl FakeDriver {
        fn ok(observed: Option<&str>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                result: Ok(NodeActionResult {
                    dispatched: true,
                    observed_value: observed.map(str::to_string),
                }),
            }
        }

        fn observed(value: String) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                result: Ok(NodeActionResult {
                    dispatched: true,
                    observed_value: Some(value),
                }),
            }
        }

        fn failing(error: DriverError) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                result: Err(error),
            }
        }
    }

    impl OsDriver for FakeDriver {
        fn platform(&self) -> Platform {
            Platform::Windows
        }

        fn permissions(&self) -> Vec<driver::PermissionStatus> {
            Vec::new()
        }

        fn request_permission(&self, _: driver::Permission) -> driver::Result<()> {
            Ok(())
        }

        fn focused_app(&self) -> driver::Result<driver::FocusedApp> {
            Ok(driver::FocusedApp::default())
        }

        fn cursor(&self) -> driver::Result<driver::CursorPosition> {
            Ok(driver::CursorPosition {
                display: driver::DisplayId(0),
                x: 0.0,
                y: 0.0,
            })
        }

        fn screenshot(&self, _: &driver::ScreenshotRequest) -> driver::Result<driver::Screenshot> {
            Err(DriverError::unsupported("screenshot", Platform::Windows))
        }

        fn idle_time(&self) -> driver::Result<Option<std::time::Duration>> {
            Ok(None)
        }

        fn selected_text(&self, _: Option<&driver::FocusedApp>) -> driver::Result<Option<String>> {
            Ok(None)
        }

        fn browser_url(&self, _: &driver::FocusedApp) -> driver::Result<Option<String>> {
            Ok(None)
        }

        fn ui_tree(&self, _: &driver::UiTreeRequest) -> driver::Result<driver::UiNode> {
            Ok(driver::UiNode::default())
        }

        fn perform(&self, _: &driver::InputAction) -> driver::Result<()> {
            Ok(())
        }

        fn act_on_node(&self, request: &NodeActionRequest) -> driver::Result<NodeActionResult> {
            self.calls
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(request.clone());
            self.result.clone()
        }

        fn register_hotkey(
            &self,
            _: driver::HotKey,
            _: driver::HotKeyCallback,
        ) -> driver::Result<driver::HotKeyId> {
            Err(DriverError::unsupported(
                "register_hotkey",
                Platform::Windows,
            ))
        }

        fn unregister_hotkey(&self, _: driver::HotKeyId) -> driver::Result<()> {
            Ok(())
        }

        fn secret_get(&self, _: &str) -> driver::Result<Option<String>> {
            Ok(None)
        }

        fn secret_set(&self, _: &str, _: &str) -> driver::Result<()> {
            Ok(())
        }

        fn secret_delete(&self, _: &str) -> driver::Result<()> {
            Ok(())
        }
    }

    struct FakeSnapshots(NodeResolution);

    impl SnapshotResolver for FakeSnapshots {
        fn resolve(&self, _: &NodeRef) -> NodeResolution {
            self.0.clone()
        }
    }

    fn node(role: driver::UiRole) -> driver::UiNode {
        driver::UiNode {
            role,
            ..Default::default()
        }
    }

    fn snapshot() -> Arc<UiSnapshot> {
        Arc::new(UiSnapshot {
            id: SnapshotId("s-1".into()),
            window: Some(driver::WindowId(7)),
            pid: 42,
            started_at: None,
            captured_at: std::time::UNIX_EPOCH,
            root: node(driver::UiRole::Window),
            truncated: false,
            issues: Vec::new(),
            max_depth: 12,
            max_nodes: 2_000,
        })
    }

    fn reference() -> NodeRef {
        NodeRef {
            snapshot: SnapshotId("s-1".into()),
            node: NodeId("uia-rt:1.2".into()),
        }
    }

    fn request(verb: &str, args: serde_json::Value, target: Option<ActionTarget>) -> ActionRequest {
        ActionRequest {
            verb: verb.into(),
            target,
            args,
        }
    }

    fn found() -> NodeResolution {
        NodeResolution::Found {
            snapshot: snapshot(),
            node: NodeId("uia-rt:1.2".into()),
        }
    }

    #[test]
    fn a_node_target_is_dispatched_and_a_verified_value_sets_text_changed() {
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::ok(Some("hello"))),
            Arc::new(FakeSnapshots(found())),
            "uia",
        );
        let request = request(
            "set-value",
            serde_json::json!({ "value": "hello" }),
            Some(ActionTarget::Node(reference())),
        );
        let report = engine.invoke(&request, ActMode::Background);
        assert_eq!(
            report.outcome,
            ActionOutcome::Done {
                rung: "uia".into(),
                verified: true
            }
        );
        assert!(report.receipt.dispatched);
        assert!(report.receipt.verified);
        assert!(report.receipt.effects.text_changed);
        assert!(!report.receipt.effects.focus_changed);
    }

    #[test]
    fn an_invoke_is_dispatched_but_not_verified() {
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::ok(None)),
            Arc::new(FakeSnapshots(found())),
            "ax",
        );
        let request = request(
            "invoke",
            serde_json::json!({}),
            Some(ActionTarget::Node(reference())),
        );
        let report = engine.invoke(&request, ActMode::Inline);
        assert_eq!(
            report.outcome,
            ActionOutcome::Done {
                rung: "ax".into(),
                verified: false
            }
        );
        assert!(report.receipt.dispatched);
        assert!(!report.receipt.verified);
        assert_eq!(report.receipt.effects, ActionEffects::default());
    }

    #[test]
    fn a_mismatched_value_is_not_verified() {
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::ok(Some("something else"))),
            Arc::new(FakeSnapshots(found())),
            "uia",
        );
        let request = request(
            "set-value",
            serde_json::json!({ "value": "hello" }),
            Some(ActionTarget::Node(reference())),
        );
        let report = engine.invoke(&request, ActMode::Background);
        assert_eq!(
            report.outcome,
            ActionOutcome::Done {
                rung: "uia".into(),
                verified: false
            }
        );
        assert!(!report.receipt.effects.text_changed);
    }

    #[test]
    fn a_value_longer_than_the_read_cap_is_dispatched_but_only_explained() {
        // The re-read stops at the cap, so a matching prefix cannot prove the tail was applied;
        // the write stays unverified with a note rather than a guess in either direction.
        let value = "a".repeat(driver::ACTION_VALUE_READ_CAP + 10);
        let observed = "a".repeat(driver::ACTION_VALUE_READ_CAP);
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::observed(observed.clone())),
            Arc::new(FakeSnapshots(found())),
            "uia",
        );
        let request = request(
            "set-value",
            serde_json::json!({ "value": value }),
            Some(ActionTarget::Node(reference())),
        );
        let report = engine.invoke(&request, ActMode::Background);
        assert_eq!(
            report.outcome,
            ActionOutcome::Done {
                rung: "uia".into(),
                verified: false
            }
        );
        assert!(report.receipt.dispatched);
        assert!(!report.receipt.effects.text_changed);
        assert_eq!(report.receipt.issues.len(), 1);
        assert_eq!(report.receipt.issues[0].kind, IssueKind::Downgraded);

        // A short observation is the whole value: it never matches a longer request, and it is
        // not a capped prefix, so no note is added.
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::observed("a".repeat(10))),
            Arc::new(FakeSnapshots(found())),
            "uia",
        );
        let report = engine.invoke(&request, ActMode::Background);
        assert!(matches!(
            report.outcome,
            ActionOutcome::Done {
                verified: false,
                ..
            }
        ));
        assert!(report.receipt.issues.is_empty());
    }

    #[test]
    fn a_value_exactly_at_the_read_cap_is_not_verified() {
        // At the boundary the re-read may still be the prefix of a longer stored value, so an
        // exact match is not proof; it is reported with the same note instead.
        let value = "a".repeat(driver::ACTION_VALUE_READ_CAP);
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::observed(value.clone())),
            Arc::new(FakeSnapshots(found())),
            "uia",
        );
        let request = request(
            "set-value",
            serde_json::json!({ "value": value }),
            Some(ActionTarget::Node(reference())),
        );
        let report = engine.invoke(&request, ActMode::Background);
        assert!(matches!(
            report.outcome,
            ActionOutcome::Done {
                verified: false,
                ..
            }
        ));
        assert!(report.receipt.dispatched);
        assert_eq!(report.receipt.issues.len(), 1);
        assert_eq!(report.receipt.issues[0].kind, IssueKind::Downgraded);
    }

    #[test]
    fn an_expired_reference_never_dispatches() {
        let driver = FakeDriver::ok(None);
        let engine = QuietNodeEngine::new(
            Arc::new(driver),
            Arc::new(FakeSnapshots(NodeResolution::Expired(
                Expiry::AnotherSnapshot,
            ))),
            "uia",
        );
        let request = request(
            "invoke",
            serde_json::json!({}),
            Some(ActionTarget::Node(reference())),
        );
        let report = engine.invoke(&request, ActMode::Inline);
        assert!(matches!(
            report.outcome,
            ActionOutcome::NotDone(Issue {
                kind: IssueKind::Expired,
                ..
            })
        ));
        assert!(!report.receipt.dispatched);
    }

    #[test]
    fn an_ambiguous_reference_never_dispatches() {
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::ok(None)),
            Arc::new(FakeSnapshots(NodeResolution::Ambiguous)),
            "uia",
        );
        let request = request(
            "invoke",
            serde_json::json!({}),
            Some(ActionTarget::Node(reference())),
        );
        let report = engine.invoke(&request, ActMode::Inline);
        assert!(matches!(
            report.outcome,
            ActionOutcome::NotDone(Issue {
                kind: IssueKind::Ambiguous,
                ..
            })
        ));
    }

    #[test]
    fn an_unhandled_verb_stays_unsupported_even_when_the_reference_expired() {
        // The verb check comes first, so the static ladder can fall through to a rung that
        // handles it instead of stopping on a snapshot verdict this rung never needed.
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::ok(None)),
            Arc::new(FakeSnapshots(NodeResolution::Expired(
                Expiry::AnotherSnapshot,
            ))),
            "uia",
        );
        let request = request(
            "click",
            serde_json::json!({}),
            Some(ActionTarget::Node(reference())),
        );
        let report = engine.invoke(&request, ActMode::Inline);
        assert!(matches!(
            report.outcome,
            ActionOutcome::NotDone(Issue {
                kind: IssueKind::Unsupported,
                ..
            })
        ));
    }

    #[test]
    fn a_non_node_target_is_unsupported() {
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::ok(None)),
            Arc::new(FakeSnapshots(found())),
            "uia",
        );
        let request = request("invoke", serde_json::json!({}), None);
        let report = engine.invoke(&request, ActMode::Inline);
        assert!(matches!(
            report.outcome,
            ActionOutcome::NotDone(Issue {
                kind: IssueKind::Unsupported,
                ..
            })
        ));
    }

    #[test]
    fn a_set_value_without_a_string_value_is_refused() {
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::ok(None)),
            Arc::new(FakeSnapshots(found())),
            "uia",
        );
        let request = request(
            "set-value",
            serde_json::json!({ "value": 42 }),
            Some(ActionTarget::Node(reference())),
        );
        let report = engine.invoke(&request, ActMode::Background);
        assert!(matches!(
            report.outcome,
            ActionOutcome::NotDone(Issue {
                kind: IssueKind::Failed,
                ..
            })
        ));
    }

    #[test]
    fn a_driver_failure_is_not_done_and_never_verified() {
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::failing(DriverError::Os {
                operation: "act_on_node",
                message: "the node refused the value".into(),
            })),
            Arc::new(FakeSnapshots(found())),
            "uia",
        );
        let request = request(
            "set-value",
            serde_json::json!({ "value": "hello" }),
            Some(ActionTarget::Node(reference())),
        );
        let report = engine.invoke(&request, ActMode::Background);
        assert!(matches!(
            report.outcome,
            ActionOutcome::NotDone(Issue {
                kind: IssueKind::Failed,
                ..
            })
        ));
        assert!(!report.receipt.dispatched);
        assert!(!report.receipt.verified);
    }

    #[test]
    fn an_unregistered_ladder_answers_unsupported() {
        let engines = Engines::default();
        let request = request("invoke", serde_json::json!({}), None);
        let report = engines.invoke(&request, ActMode::Inline);
        assert!(matches!(
            report.outcome,
            ActionOutcome::NotDone(Issue {
                kind: IssueKind::Unsupported,
                ..
            })
        ));
    }
}
