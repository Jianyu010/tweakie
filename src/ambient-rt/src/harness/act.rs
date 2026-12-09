//! The one write tool (P6): `act` over the quiet accessibility ladder, behind Guard.
//!
//! The handler is the boundary between the model's ticket-free request and the runtime. It
//! resolves the target against the same snapshot the read tools produced, takes the stable app
//! id from the run's capture binding, and asks the engine registry, which passes Guard before
//! any engine runs. The model receives only an [`ActionSummary`]; the full report — including a
//! confirmation ticket — goes to the UI-only offer slot and never into a tool result.

use std::sync::{Arc, Mutex};

use common::Cancel;
use contracts::{
    ActMode, ActionEffects, ActionOutcome, ActionReceipt, ActionReport, ActionRequest,
    ActionSummary, ActionTarget, ContextBundle, DESKTOP_ACT, Issue, IssueKind, SideEffect,
    ToolCall, ToolResult, TweakieTool,
};
use driver::{NodeResolution, SnapshotResolver};
use engines::api::Engines;
use model_call::api::AgentToolSpec;

use crate::harness::desktop::ActionGate;
use crate::harness::tool_dispatch::ToolDispatchPort;

/// The provider-facing declaration of `desktop.act`.
pub fn desktop_act_spec() -> AgentToolSpec {
    AgentToolSpec {
        name: DESKTOP_ACT.into(),
        description: "Act on the window this ask captured, through the quiet accessibility engine. One action per run. Name a verb and a node from the current desktop.snapshot: `invoke` presses it, `set-value` writes a string value, `toggle` flips its check state, `select` selects it, and `expand`/`collapse` change a tab or tree node's expansion. Every verb uses the node's accessibility pattern: none moves the pointer, types, pastes or writes the clipboard, and a focus change is reported only if it was observed. The node must advertise the verb in its snapshot actions; otherwise the call is refused before anything runs. An action outside the user's grants asks the user to authorize it in the panel; an irreversible one asks for the user's confirmation. You never choose the engine and never confirm your own action."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "verb": {
                    "type": "string",
                    "enum": ["invoke", "set-value", "toggle", "select", "expand", "collapse"],
                    "description": "A semantic action the target advertises in its snapshot actions. All act through the node's accessibility pattern; none types, pastes or moves the pointer."
                },
                "target": {
                    "type": "object",
                    "description": "The node to act on, as returned by desktop.snapshot.",
                    "properties": {
                        "node": {
                            "type": "object",
                            "properties": {
                                "snapshot": { "type": "string" },
                                "node": { "type": "string" }
                            },
                            "required": ["snapshot", "node"]
                        }
                    },
                    "required": ["node"]
                },
                "args": {
                    "type": "object",
                    "description": "The verb's arguments, e.g. {\"value\": \"...\"} for set-value."
                }
            },
            "required": ["verb", "target"]
        }),
        side_effect: SideEffect::Mutates,
    }
}

/// The full report of one action, for the panel only. When the action waits for confirmation it
/// carries the ticket so the user can confirm; it never enters a `ToolResult`, an
/// `AgentMessage`, history or provider serialization.
#[derive(Debug, Clone, PartialEq)]
pub struct ActionOffer {
    pub request: ActionRequest,
    pub app: String,
    pub mode: ActMode,
    pub report: ActionReport,
    /// Whether the policy always confirms this verb. The panel shows one merged card instead of
    /// asking for authorization and then a confirmation.
    pub irreversible: bool,
}

/// `act` over one run's engine ladder and snapshot.
pub struct ActTools {
    engines: Arc<Engines>,
    /// The capture gates the ask was taken under; a later revocation refuses the action exactly
    /// as it refuses a read, and the panel re-runs the same gate before a confirmation.
    gate: ActionGate,
    /// The same store the read tools wrote, so the model's node reference resolves here.
    snapshots: Arc<dyn SnapshotResolver>,
    /// The UI-only side channel. One run may act once, so at most one offer is recorded.
    offer: Arc<Mutex<Option<ActionOffer>>>,
}

impl ActTools {
    pub fn new(
        engines: Arc<Engines>,
        gate: ActionGate,
        snapshots: Arc<dyn SnapshotResolver>,
        offer: Arc<Mutex<Option<ActionOffer>>>,
    ) -> Self {
        Self {
            engines,
            gate,
            snapshots,
            offer,
        }
    }

    /// The registry, so the panel can run the same ladder with a confirmed ticket.
    pub fn engines(&self) -> Arc<Engines> {
        Arc::clone(&self.engines)
    }

    /// Takes the offer waiting for the panel, if any. Only the UI calls this.
    pub fn take_offer(&self) -> Option<ActionOffer> {
        self.offer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    fn report_result(
        &self,
        call: &ToolCall,
        request: &ActionRequest,
        mode: ActMode,
        report: ActionReport,
    ) -> ToolResult {
        let summary = ActionSummary::of(request, &report);
        // The panel records every outcome, so a granted action and a refusal are visible there
        // too; only a confirmation carries a ticket.
        if let Some(app) = self.gate.app_id().map(str::to_owned) {
            *self.offer.lock().unwrap_or_else(|error| error.into_inner()) = Some(ActionOffer {
                request: request.clone(),
                app,
                mode,
                report: report.clone(),
                irreversible: self.engines.is_irreversible(&request.verb),
            });
        }
        let issues = match &report.outcome {
            ActionOutcome::Done { .. } => report.receipt.issues.clone(),
            ActionOutcome::NeedsConfirmation(_) | ActionOutcome::NeedsAuthorization => Vec::new(),
            ActionOutcome::NotDone(issue) => std::iter::once(issue.clone())
                .chain(report.receipt.issues.iter().cloned())
                .collect(),
        };
        ToolResult {
            id: call.id.clone(),
            bundle: ContextBundle::default(),
            issues,
            cached: false,
            action: Some(summary),
        }
    }

    fn refused(
        &self,
        call: &ToolCall,
        request: &ActionRequest,
        mode: ActMode,
        issue: Issue,
    ) -> ToolResult {
        self.report_result(
            call,
            request,
            mode,
            ActionReport {
                outcome: ActionOutcome::NotDone(issue),
                receipt: ActionReceipt {
                    rung: String::new(),
                    mode,
                    target: request.target.clone(),
                    dispatched: false,
                    verified: false,
                    observation: contracts::ActionObservation::default(),
                    effects: ActionEffects::default(),
                    issues: Vec::new(),
                },
            },
        )
    }
}

impl ToolDispatchPort for ActTools {
    fn call(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult {
        let TweakieTool::DesktopAct { request } = &call.tool else {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    "the desktop.act dispatcher runs only desktop.act",
                ),
            );
        };
        if cancel.is_cancelled() {
            return self.refused(
                call,
                request,
                ActMode::Inline,
                Issue::new(
                    IssueKind::Cancelled,
                    "the run was cancelled before the act ran",
                ),
            );
        }
        let Some(ActionTarget::Node(reference)) = &request.target else {
            return self.refused(
                call,
                request,
                ActMode::Inline,
                Issue::new(
                    IssueKind::Unsupported,
                    "act needs a node target from the current desktop.snapshot",
                ),
            );
        };
        let resolved = match self.snapshots.resolve(reference) {
            NodeResolution::Found { snapshot, node } => (snapshot, node),
            NodeResolution::Expired(expiry) => {
                return self.refused(
                    call,
                    request,
                    ActMode::Inline,
                    Issue::new(
                        IssueKind::Expired,
                        format!("the node reference expired: {expiry:?}"),
                    ),
                );
            }
            NodeResolution::Ambiguous => {
                return self.refused(
                    call,
                    request,
                    ActMode::Inline,
                    Issue::new(
                        IssueKind::Ambiguous,
                        "the reference does not name one stable node, so it was not mapped by \
                         position",
                    ),
                );
            }
        };
        // A completed probe that recorded the node's actions proves which verbs it supports. A
        // verb missing from that set is refused here, before Guard or the driver: it is never
        // tried in the hope a pattern exists. An empty set means unknown or unprobed (another
        // platform, a non-interactive role or a cut walk), so it falls through to the driver's
        // own pattern check instead of being read as "unsupported".
        if let Some(verb) = contracts::NodeVerb::parse(&request.verb)
            && let Some(node) = resolved.0.node(&resolved.1)
            && !node.actions.is_empty()
        {
            let declared = node
                .actions
                .iter()
                .filter_map(|kind| kind.verb())
                .any(|known| known == verb);
            if !declared {
                return self.refused(
                    call,
                    request,
                    ActMode::Inline,
                    Issue::new(
                        IssueKind::Unsupported,
                        format!(
                            "the node does not advertise `{}`, so nothing was run",
                            request.verb
                        ),
                    ),
                );
            }
        }
        // A write runs only where a read would: the same allowlist, pause, process and window
        // checks, and the same foreground rule. A revoked allowance or a locked screen refuses
        // the action before Guard is asked; a missing binding has no app to act in.
        if let Err(issue) = self.gate.check() {
            return self.refused(call, request, ActMode::Inline, issue);
        }
        let Some(app) = self.gate.app_id().map(str::to_owned) else {
            return self.refused(
                call,
                request,
                ActMode::Inline,
                Issue::new(
                    IssueKind::PermissionDenied,
                    "this conversation captured no app to act in",
                ),
            );
        };
        // The snapshot resolve and the gate above are driver calls of their own; a stop that
        // landed meanwhile must still win over the write itself.
        if cancel.is_cancelled() {
            return self.refused(
                call,
                request,
                ActMode::Inline,
                Issue::new(
                    IssueKind::Cancelled,
                    "the run was cancelled before the act ran",
                ),
            );
        }
        // One quiet rung, inline mode: the window the ask captured, never a background window
        // the user did not show Tweakie.
        let report = self.engines.invoke(request, &app, ActMode::Inline);
        self.report_result(call, request, ActMode::Inline, report)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use contracts::{
        ActionBudget, ActionGrant, ActionPolicy, NodeId, NodeRef, SnapshotId, ToolCallId,
        TraceEvent,
    };
    use driver::{CapturePolicy, Expiry, OsDriver, Platform, UiSnapshot};
    use engines::api::quiet_rung;
    use guard::api::{ActionPolicyPort, AuditPort, Guard};

    use super::*;
    use crate::harness::desktop::DesktopBinding;

    struct TestPolicy(ActionPolicy);

    impl ActionPolicyPort for TestPolicy {
        fn policy(&self) -> ActionPolicy {
            self.0.clone()
        }

        fn set_stopped(&self, _: bool) -> Result<(), Issue> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct TestAudit {
        events: Mutex<Vec<TraceEvent>>,
    }

    impl AuditPort for TestAudit {
        fn append(&self, event: TraceEvent) -> Result<(), Issue> {
            self.events.lock().unwrap().push(event);
            Ok(())
        }
    }

    fn policy(verbs: &[&str], irreversible: &[&str]) -> ActionPolicy {
        ActionPolicy {
            grants: vec![ActionGrant {
                app: "com.apple.TextEdit".into(),
                verbs: verbs.iter().map(|verb| (*verb).into()).collect(),
                mode: None,
                budget: None,
            }],
            budget: ActionBudget {
                per_session: 5,
                per_hour: 5,
            },
            irreversible: irreversible.iter().map(|verb| (*verb).into()).collect(),
            stopped: false,
        }
    }

    fn registry(
        policy: ActionPolicy,
        driver: Arc<dyn OsDriver>,
        snapshots: Arc<dyn SnapshotResolver>,
    ) -> Arc<Engines> {
        let guard = Arc::new(Guard::new(
            Arc::new(TestPolicy(policy)),
            Arc::new(TestAudit::default()) as Arc<dyn AuditPort>,
        ));
        Arc::new(Engines::new(
            guard,
            vec![Box::new(engines::api::QuietNodeEngine::new(
                driver,
                snapshots,
                quiet_rung(),
            ))],
        ))
    }

    fn snapshot_with(actions: Vec<driver::NodeActionKind>) -> Arc<UiSnapshot> {
        Arc::new(UiSnapshot {
            id: SnapshotId("s-1".into()),
            window: Some(driver::WindowId(7)),
            pid: 42,
            started_at: None,
            captured_at: std::time::UNIX_EPOCH,
            root: driver::UiNode {
                role: driver::UiRole::Button,
                id: Some(NodeId("uia-rt:1.2".into())),
                enabled: true,
                actions,
                ..driver::UiNode::default()
            },
            truncated: false,
            issues: Vec::new(),
            max_depth: 12,
            max_nodes: 2_000,
        })
    }

    fn snapshot() -> Arc<UiSnapshot> {
        snapshot_with(vec![
            driver::NodeActionKind::Invoke,
            driver::NodeActionKind::Value,
            driver::NodeActionKind::Toggle,
            driver::NodeActionKind::Select,
            driver::NodeActionKind::Expand,
            driver::NodeActionKind::Collapse,
        ])
    }

    fn reference() -> NodeRef {
        NodeRef {
            snapshot: SnapshotId("s-1".into()),
            node: NodeId("uia-rt:1.2".into()),
        }
    }

    fn found() -> NodeResolution {
        NodeResolution::Found {
            snapshot: snapshot(),
            node: NodeId("uia-rt:1.2".into()),
        }
    }

    /// A resolver that answers with a fixed verdict, without a snapshot store.
    struct Fixed(NodeResolution);

    impl SnapshotResolver for Fixed {
        fn resolve(&self, _: &NodeRef) -> NodeResolution {
            self.0.clone()
        }
    }

    /// What a test flips: dispatch count, capture pause, the app in front and the capture
    /// allowlist the run was taken under.
    struct Control {
        calls: Arc<AtomicUsize>,
        paused: Arc<AtomicBool>,
        foreground: Arc<AtomicBool>,
        allowlist: CapturePolicy,
    }

    struct NoDriver {
        calls: Arc<AtomicUsize>,
        paused: Arc<AtomicBool>,
        foreground: Arc<AtomicBool>,
    }

    impl OsDriver for NoDriver {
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
            Ok(if self.foreground.load(Ordering::SeqCst) {
                driver::FocusedApp {
                    id: Some("com.apple.TextEdit".into()),
                    pid: Some(42),
                    window: Some(driver::WindowId(7)),
                    ..driver::FocusedApp::default()
                }
            } else {
                driver::FocusedApp {
                    id: Some("com.example.Other".into()),
                    pid: Some(7),
                    window: Some(driver::WindowId(9)),
                    ..driver::FocusedApp::default()
                }
            })
        }

        fn capture_pause(&self) -> driver::Result<Option<driver::PauseReason>> {
            Ok(self
                .paused
                .load(Ordering::SeqCst)
                .then_some(driver::PauseReason::SecureInput))
        }

        fn cursor(&self) -> driver::Result<driver::CursorPosition> {
            Ok(driver::CursorPosition {
                display: driver::DisplayId(0),
                x: 0.0,
                y: 0.0,
            })
        }

        fn screenshot(&self, _: &driver::ScreenshotRequest) -> driver::Result<driver::Screenshot> {
            Err(driver::DriverError::unsupported(
                "screenshot",
                Platform::Windows,
            ))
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

        fn act_on_node(
            &self,
            _: &driver::NodeActionRequest,
        ) -> driver::Result<driver::NodeActionResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(driver::NodeActionResult {
                dispatched: true,
                observed_value: None,
                state: driver::NodeState::default(),
                observation: driver::NodeObservation::default(),
            })
        }

        fn register_hotkey(
            &self,
            _: driver::HotKey,
            _: driver::HotKeyCallback,
        ) -> driver::Result<driver::HotKeyId> {
            Err(driver::DriverError::unsupported(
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

    fn act_call(request: ActionRequest) -> ToolCall {
        ToolCall {
            id: ToolCallId("call-act".into()),
            tool: TweakieTool::DesktopAct { request },
        }
    }

    fn node_request(verb: &str) -> ActionRequest {
        ActionRequest {
            verb: verb.into(),
            target: Some(ActionTarget::Node(reference())),
            args: serde_json::json!({}),
        }
    }

    /// The process and window the ask captured, still live and still allowed.
    fn binding() -> DesktopBinding {
        DesktopBinding {
            app_id: Some("com.apple.TextEdit".into()),
            pid: 42,
            window: Some(driver::WindowId(7)),
            started_at: None,
        }
    }

    fn tools_with(
        policy: ActionPolicy,
        resolution: NodeResolution,
        bound: Option<DesktopBinding>,
    ) -> (ActTools, Control) {
        let allowlist = CapturePolicy::default();
        allowlist.set(vec!["com.apple.TextEdit".into()]);
        let control = Control {
            calls: Arc::new(AtomicUsize::new(0)),
            paused: Arc::new(AtomicBool::new(false)),
            foreground: Arc::new(AtomicBool::new(true)),
            allowlist,
        };
        let driver: Arc<dyn OsDriver> = Arc::new(NoDriver {
            calls: Arc::clone(&control.calls),
            paused: Arc::clone(&control.paused),
            foreground: Arc::clone(&control.foreground),
        });
        let snapshots = Arc::new(Fixed(resolution)) as Arc<dyn SnapshotResolver>;
        let gate = ActionGate::new(Arc::clone(&driver), control.allowlist.clone(), bound);
        let tools = ActTools::new(
            registry(policy, driver, Arc::clone(&snapshots)),
            gate,
            snapshots,
            Arc::new(Mutex::new(None)),
        );
        (tools, control)
    }

    fn tools(policy: ActionPolicy, resolution: NodeResolution) -> (ActTools, Control) {
        tools_with(policy, resolution, Some(binding()))
    }

    #[test]
    fn a_granted_invoke_reaches_the_engine_and_reports_a_summary() {
        let (tools, control) = tools(policy(&["invoke"], &[]), found());
        let call = act_call(node_request("invoke"));
        let result = tools.call(&call, &Cancel::default());
        assert_eq!(control.calls.load(Ordering::SeqCst), 1);
        let summary = result.action.expect("an act result carries a summary");
        assert_eq!(summary.verb, "invoke");
        assert_eq!(summary.rung.as_deref(), Some(quiet_rung()));
        assert!(summary.dispatched);
        assert!(!summary.needs_confirmation);
        // The panel records the granted action too, so the user can see what ran.
        let offer = tools.take_offer().expect("the panel records the action");
        assert!(matches!(offer.report.outcome, ActionOutcome::Done { .. }));
        assert_eq!(offer.app, "com.apple.TextEdit");
    }

    #[test]
    fn an_ungranted_verb_offers_authorization_without_dispatch() {
        let (tools, control) = tools(ActionPolicy::default(), found());
        let result = tools.call(&act_call(node_request("invoke")), &Cancel::default());
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        // Waiting for the user's authorization is an outcome, not an error the model must
        // handle, and nothing reaches the engine.
        assert!(result.issues.is_empty());
        let summary = result.action.expect("an act result carries a summary");
        assert!(summary.needs_authorization);
        assert!(!summary.needs_confirmation);
        assert!(!summary.dispatched);
        let offer = tools.take_offer().expect("an authorization is offered");
        assert_eq!(offer.app, "com.apple.TextEdit");
        assert!(!offer.irreversible);
        assert!(matches!(
            offer.report.outcome,
            ActionOutcome::NeedsAuthorization
        ));
    }

    #[test]
    fn the_tool_advertises_every_semantic_verb() {
        let spec = desktop_act_spec();
        let verbs = spec.input_schema["properties"]["verb"]["enum"]
            .as_array()
            .expect("the verb list is an enum");
        let expected: Vec<_> = contracts::NodeVerb::ALL
            .into_iter()
            .map(|verb| verb.as_str())
            .collect();
        let listed: Vec<_> = verbs
            .iter()
            .map(|verb| verb.as_str().expect("a verb is a string").to_owned())
            .collect();
        assert_eq!(listed, expected);
    }

    #[test]
    fn a_verb_the_node_does_not_advertise_is_refused_before_the_driver() {
        let resolution = NodeResolution::Found {
            snapshot: snapshot_with(vec![driver::NodeActionKind::Invoke]),
            node: NodeId("uia-rt:1.2".into()),
        };
        let (tools, control) = tools(policy(&["toggle"], &[]), resolution);
        let result = tools.call(&act_call(node_request("toggle")), &Cancel::default());
        // The snapshot did not record a toggle capability, so nothing is guessed and nothing
        // reaches the gate or the driver.
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(result.issues[0].message.contains("toggle"));
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        let summary = result.action.expect("an act result carries a summary");
        assert!(!summary.dispatched);
        assert!(!summary.verified);
        assert!(
            tools.take_offer().is_some(),
            "the refusal is visible in the panel"
        );
    }

    #[test]
    fn an_unprobed_action_set_is_unknown_and_falls_through_to_the_driver() {
        // An empty action set is "unknown", not "unsupported": a platform without probing or a
        // truncated walk still reaches the driver, whose pattern lookup is the real check.
        let resolution = NodeResolution::Found {
            snapshot: snapshot_with(Vec::new()),
            node: NodeId("uia-rt:1.2".into()),
        };
        let (tools, control) = tools(policy(&["toggle"], &[]), resolution);
        let result = tools.call(&act_call(node_request("toggle")), &Cancel::default());
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        assert_eq!(control.calls.load(Ordering::SeqCst), 1);
        let summary = result.action.expect("an act result carries a summary");
        assert!(summary.dispatched);
    }

    #[test]
    fn a_declared_state_verb_reaches_the_driver() {
        let (tools, control) = tools(policy(&["toggle"], &[]), found());
        let result = tools.call(&act_call(node_request("toggle")), &Cancel::default());
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        assert_eq!(control.calls.load(Ordering::SeqCst), 1);
        let summary = result.action.expect("an act result carries a summary");
        assert!(summary.dispatched);
    }

    #[test]
    fn an_irreversible_verb_offers_a_confirmation_but_the_result_stays_ticket_free() {
        let (tools, control) = tools(policy(&["delete"], &["delete"]), found());
        let result = tools.call(&act_call(node_request("delete")), &Cancel::default());
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        let summary = result
            .action
            .clone()
            .expect("an act result carries a summary");
        assert!(summary.needs_confirmation);
        assert!(!summary.dispatched);
        // No issue: waiting for the user is an outcome, not an error.
        assert!(result.issues.is_empty());
        // The full report, with the ticket, is on the UI-only channel.
        let offer = tools.take_offer().expect("a confirmation is offered");
        assert_eq!(offer.app, "com.apple.TextEdit");
        assert!(offer.irreversible);
        let ActionOutcome::NeedsConfirmation(ticket) = &offer.report.outcome else {
            panic!("the offer carries the ticket");
        };
        assert!(!format!("{result:?}").contains(&ticket.0));
    }

    #[test]
    fn an_expired_or_ambiguous_reference_never_reaches_guard_or_engine() {
        for (resolution, expected) in [
            (
                NodeResolution::Expired(Expiry::AnotherSnapshot),
                IssueKind::Expired,
            ),
            (NodeResolution::Ambiguous, IssueKind::Ambiguous),
        ] {
            let (tools, control) = tools(policy(&["invoke"], &[]), resolution);
            let result = tools.call(&act_call(node_request("invoke")), &Cancel::default());
            assert_eq!(control.calls.load(Ordering::SeqCst), 0);
            assert_eq!(result.issues[0].kind, expected);
        }
    }

    #[test]
    fn a_non_node_target_and_a_missing_app_are_refused() {
        let (tools, control) = tools(policy(&["invoke"], &[]), found());
        let no_target = ActionRequest {
            verb: "invoke".into(),
            target: Some(ActionTarget::Point { x: 0.5, y: 0.5 }),
            args: serde_json::json!({}),
        };
        let result = tools.call(&act_call(no_target), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);

        let (no_app, no_app_control) = tools_with(policy(&["invoke"], &[]), found(), None);
        let result = no_app.call(&act_call(node_request("invoke")), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::PermissionDenied);
        assert_eq!(no_app_control.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_paused_unallowed_or_unfocused_capture_never_reaches_guard_or_engine() {
        let (tools, control) = tools(policy(&["invoke"], &[]), found());
        let call = act_call(node_request("invoke"));

        control.paused.store(true, Ordering::SeqCst);
        let result = tools.call(&call, &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::PermissionDenied);
        assert!(
            result.issues[0].message.contains("paused"),
            "{}",
            result.issues[0].message
        );
        control.paused.store(false, Ordering::SeqCst);

        control.allowlist.set(Vec::new());
        let result = tools.call(&call, &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::PermissionDenied);
        assert!(
            result.issues[0].message.contains("allow"),
            "{}",
            result.issues[0].message
        );
        control.allowlist.set(vec!["com.apple.TextEdit".into()]);

        // Another app in front is refused exactly like a read: a quiet action never reaches a
        // window the user is not looking at.
        control.foreground.store(false, Ordering::SeqCst);
        let result = tools.call(&call, &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Failed);
        assert!(
            result.issues[0].message.contains("foreground"),
            "{}",
            result.issues[0].message
        );
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_cancelled_run_never_acts() {
        let (tools, control) = tools(policy(&["invoke"], &[]), found());
        let cancel = Cancel::default();
        cancel.cancel();
        let result = tools.call(&act_call(node_request("invoke")), &cancel);
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        assert_eq!(result.issues[0].kind, IssueKind::Cancelled);
    }
}
