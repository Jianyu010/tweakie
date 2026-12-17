//! The one write tool (P6): `act` over the quiet accessibility ladder, behind Guard.
//!
//! The handler is the boundary between the model's ticket-free request and the runtime. It
//! resolves the target against the same snapshot the read tools produced, takes the stable app
//! id from the run's capture binding, and asks the engine registry, which passes Guard before
//! any engine runs. The model receives only an [`ActionSummary`]; the full report — including a
//! confirmation ticket — goes to the UI-only offer slot and never into a tool result.

use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use common::Cancel;
use contracts::{
    ActMode, ActionBatchReport, ActionEffects, ActionOutcome, ActionReceipt, ActionReport,
    ActionRequest, ActionSummary, ActionTarget, ContextBundle, DESKTOP_ACT, EvidenceHandle, Issue,
    IssueKind, NodeId, NodeVerb, SideEffect, SnapshotId, ToolCall, ToolResult, TweakieTool,
};
use driver::{
    NodeResolution, PopupTreeRequest, PopupWindowRequest, SnapshotPublisher, UiSnapshot,
    UiTreeRequest, snapshot_name_matches,
};
use engines::api::{Engines, check_action_args};
use model_call::api::AgentToolSpec;

use crate::harness::desktop::{ActionGate, any_truncated, evidence, next_snapshot_id};
use crate::harness::tool_dispatch::ToolDispatchPort;

/// The provider-facing declaration of `desktop.act`.
pub fn desktop_act_spec() -> AgentToolSpec {
    AgentToolSpec {
        name: DESKTOP_ACT.into(),
        description: "Act on the window this ask captured, through the quiet accessibility engine. One action per call, or a short batch in `steps` when the action policy allows more than one action per run. Name a verb and a node from the current desktop.snapshot: `invoke` presses it, `set-value` writes a string value, `toggle` flips its check state, `select` selects it, `expand`/`collapse` change a tab or tree node's expansion, `open-menu` presses a node and reads the menu it opens as its own tree, `scroll` moves a container's view one page up, down, left or right, and `scroll-to` brings a named node of a container into view, using the node's scroll-item pattern when it has one and otherwise one page of the container's own scroll; the name is matched as the snapshot prints it. `type` sends a string into a focused field, `paste` places the same kind of string through the clipboard after saving the user's text-only clipboard and restoring it afterwards, and `key` sends one allowlisted key (enter, escape, tab, backspace or an arrow) to the focused node; all three focus the node and run only inline, and `type` and `paste` need the node's `text` capability. Every other verb uses an accessibility pattern; none but the input verbs changes focus or writes the clipboard, and none types through the pointer. A focus change is reported only if it was observed. The node must advertise the verb in its snapshot actions, or the scrolling capability for `scroll-to`, `invoke` for `open-menu` or `text` for `type` and `paste`; a `key` needs no advertised action, only keyboard focus. Otherwise the call is refused before anything runs. A scroll, scroll-to or open-menu changes what is addressable: every earlier node reference expires and the result names the one new snapshot id; for open-menu it is the menu's own window, outside the bound window's tree. An action outside the user's grants asks the user to authorize it in the panel; an irreversible or input action asks for the user's confirmation every time. A batch names its actions in `steps` and the user sees the whole preview on one card, never one card per action; it runs only semantic verbs, its `scroll`, `scroll-to` or `open-menu` step must be last, and the first step that cannot run stops it — the steps after it do not run and the result gives their count. You never choose the engine and never confirm your own action. For editing text in a document workspace, use content.edit instead; desktop.act is the fallback for apps without a content adapter."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "verb": {
                    "type": "string",
                    "enum": ["invoke", "set-value", "toggle", "select", "expand", "collapse", "open-menu", "scroll", "scroll-to", "type", "paste", "key"],
                    "description": "An action the target advertises in its snapshot actions. `type`, `paste` and `key` are the input verbs; every other verb acts through the node's accessibility pattern, and none moves the pointer."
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
                    "description": "The verb's arguments, e.g. {\"value\": \"...\"} for set-value, {\"text\": \"...\"} for type and paste, {\"key\": \"enter\"} for key (enter, escape, tab, backspace, up, down, left or right), {\"direction\": \"down\"} for scroll (up, down, left or right), or {\"name\": \"...\", \"role\": \"...\", \"direction\": \"down\"} for scroll-to, which needs the node's accessible name, an optional role that narrows the match, and the direction its one-page fallback scroll moves."
                },
                "steps": {
                    "type": "array",
                    "minItems": 2,
                    "maxItems": 5,
                    "description": "A batch of 2 to 5 actions run in order under one confirmation card. Do not also give `verb`, `target` or `args`. Only semantic verbs; a `scroll`, `scroll-to` or `open-menu` step must be last, and the first step that cannot run stops the batch.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "verb": { "type": "string" },
                            "target": { "type": "object" },
                            "args": { "type": "object" }
                        },
                        "required": ["verb", "target"],
                        "additionalProperties": false
                    }
                },
                "mode": {
                    "type": "string",
                    "enum": ["inline", "background"],
                    "default": "inline",
                    "description": "How the action runs relative to the user's foreground: `inline` (the default) acts in the bound window while the app stays in front. `background` acts on the bound window while another window may be in front, without focusing or raising it; only `invoke`, `set-value`, `toggle`, `select`, `expand`, `collapse`, `scroll` and `scroll-to` qualify, and a background grant is separate from an inline one. One mode covers a whole batch."
                }
            },
            "additionalProperties": false,
            "anyOf": [
                { "required": ["verb", "target"] },
                { "required": ["steps"] }
            ]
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
    /// A batch's steps, in preview order. Empty for a single action; a non-empty list is what
    /// the panel's confirm and authorize clicks hand back to the runtime as a batch.
    pub steps: Vec<ActionRequest>,
}

/// `act` over one run's engine ladder and snapshot.
pub struct ActTools {
    engines: Arc<Engines>,
    /// The capture gates the ask was taken under; a later revocation refuses the action exactly
    /// as it refuses a read, and the panel re-runs the same gate before a confirmation.
    gate: ActionGate,
    /// The same store the read tools wrote, so the model's node reference resolves here. A scroll
    /// or open-menu also renews it, so the references it expires are the ones the read tools
    /// installed.
    snapshots: Arc<dyn SnapshotPublisher>,
    /// The UI-only side channel. One run may act once, so at most one offer is recorded.
    offer: Arc<Mutex<Option<ActionOffer>>>,
}

/// The one snapshot a successful renewal installed, and the bounded tree text that names it.
struct Renewed {
    id: SnapshotId,
    source: Option<String>,
    text: String,
    truncated: bool,
    /// The walk itself was cut, independent of the rendered-text cap. Only this decides whether a
    /// missing scroll-to target is unknown rather than absent.
    walk_truncated: bool,
    /// The tree as read, kept only for a scroll-to, which looks for its target in it.
    root: Option<driver::UiNode>,
}

/// The store and capture gates a renewal needs. The panel's confirmed and authorized clicks run
/// the action through the registry directly rather than through [`ActTools`]; they hold this so
/// they renew the same store the model's references came from.
#[derive(Clone)]
pub struct ActionRenewal {
    snapshots: Arc<dyn SnapshotPublisher>,
    gate: ActionGate,
}

impl ActionRenewal {
    /// A scroll changes the tree under every reference. The old read expires at once, then
    /// exactly one new read is installed; a failed read leaves the references expired instead of
    /// keeping the old tree resolvable. One bounded local read, no retry. The tree is copied out
    /// only when `keep_tree` is set: a scroll-to matches against it, a plain scroll does not.
    fn renew(&self, keep_tree: bool, mode: ActMode) -> Result<Renewed, Issue> {
        self.snapshots.expire();
        // The action passed the gate before it ran, but this read happens after it; re-run the
        // same capture gates `desktop.read`'s refresh does, so an allowance revoked, a pause
        // turned on or a window changed during the action is not read around. A background
        // action's re-read also skips the foreground rule, exactly as its action did. The wait
        // belongs to the request, not this re-read: a card-authorized action renews right after
        // the click, which is itself input.
        self.gate.check_authorized(mode)?;
        let Some(binding) = self.gate.binding() else {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "this conversation captured no app to re-read after the scroll",
            ));
        };
        let request = UiTreeRequest {
            expected_pid: Some(binding.pid),
            expected_window: binding.window,
            expected_started_at: binding.started_at,
            allow_background: mode == ActMode::Background,
            ..UiTreeRequest::default()
        };
        let root = self
            .gate
            .driver()
            .ui_tree(&request)
            .map_err(|error| error.issue())?;
        let now = SystemTime::now();
        let id = next_snapshot_id(now);
        let (tree_text, text_truncated) = protocols::api::render_snapshot_tree(&root);
        let walk_truncated = any_truncated(&root);
        let truncated = text_truncated || walk_truncated;
        let source = root.name.clone();
        let found_in = keep_tree.then(|| root.clone());
        self.snapshots.replace(UiSnapshot {
            id: id.clone(),
            window: binding.window,
            pid: binding.pid,
            started_at: binding.started_at,
            captured_at: now,
            root,
            truncated,
            issues: if truncated {
                vec![Issue::new(
                    IssueKind::Downgraded,
                    "the accessibility tree was truncated; unlisted nodes cannot be read",
                )]
            } else {
                Vec::new()
            },
            max_depth: request.max_depth,
            max_nodes: request.max_nodes,
        });
        Ok(Renewed {
            text: format!("snapshot {}\n{tree_text}", id.0),
            id,
            source,
            truncated,
            walk_truncated,
            root: found_in,
        })
    }

    /// The popup windows visible before an `open-menu` press, so its read can accept only a
    /// window that appeared after it. Every other verb has no baseline. A failed sample refuses
    /// the press: without it a window that was already open could be installed as the menu.
    pub fn menu_baseline(
        &self,
        request: &ActionRequest,
        mode: ActMode,
    ) -> Result<Vec<driver::WindowId>, Issue> {
        if NodeVerb::parse(&request.verb) != Some(NodeVerb::OpenMenu) {
            return Ok(Vec::new());
        }
        self.gate.check_authorized(mode)?;
        let Some(binding) = self.gate.binding() else {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "this conversation captured no app to read a menu from",
            ));
        };
        let Some(owner) = binding.window else {
            return Err(Issue::new(
                IssueKind::Expired,
                "the snapshot was not bound to a window, so no menu could be found",
            ));
        };
        let mut sample = PopupWindowRequest::new(binding.pid, owner);
        sample.expected_started_at = binding.started_at;
        self.gate
            .driver()
            .popup_windows(&sample)
            .map_err(|error| error.issue())
    }

    /// The menu window an `open-menu` opened, read as the one addressable tree. Unlike a scroll,
    /// a failed read leaves the bound window's snapshot in place: the menu opened outside it and
    /// is not evidence that its tree changed. Only a tree with a menu role installs, so a popup
    /// without one is refused instead of replacing the bound window. `before` are the popup
    /// windows that were already visible before the press.
    fn renew_menu(&self, before: &[driver::WindowId], mode: ActMode) -> Result<Renewed, Issue> {
        self.gate.check_authorized(mode)?;
        let Some(binding) = self.gate.binding() else {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "this conversation captured no app to read a menu from",
            ));
        };
        let Some(owner) = binding.window else {
            return Err(Issue::new(
                IssueKind::Expired,
                "the snapshot was not bound to a window, so no menu could be found",
            ));
        };
        let defaults = UiTreeRequest::default();
        let mut request =
            PopupTreeRequest::new(binding.pid, owner, defaults.max_depth, defaults.max_nodes);
        request.expected_started_at = binding.started_at;
        request.before = before.to_vec();
        let popup = self
            .gate
            .driver()
            .popup_tree(&request)
            .map_err(|error| error.issue())?;
        if !has_menu_role(&popup.root) {
            // A cut walk never reached a menu role; that is an unread menu, not a window that
            // is not a menu.
            if any_truncated(&popup.root) {
                return Err(Issue::new(
                    IssueKind::Expired,
                    "the menu window was read only in part, so no menu role was reached and it \
                     was not installed",
                ));
            }
            return Err(Issue::new(
                IssueKind::Unsupported,
                "the window that opened carries no menu role, so it was not installed as a menu",
            ));
        }
        let now = SystemTime::now();
        let id = next_snapshot_id(now);
        let (tree_text, text_truncated) = protocols::api::render_snapshot_tree(&popup.root);
        let walk_truncated = any_truncated(&popup.root);
        let truncated = text_truncated || walk_truncated;
        let source = popup.root.name.clone();
        self.snapshots.replace(UiSnapshot {
            id: id.clone(),
            window: Some(popup.window),
            pid: binding.pid,
            started_at: binding.started_at,
            captured_at: now,
            root: popup.root,
            truncated,
            issues: if truncated {
                vec![Issue::new(
                    IssueKind::Downgraded,
                    "the menu tree was truncated; unlisted nodes cannot be read",
                )]
            } else {
                Vec::new()
            },
            max_depth: request.max_depth,
            max_nodes: request.max_nodes,
        });
        Ok(Renewed {
            text: format!("snapshot {}\n{tree_text}", id.0),
            id,
            source,
            truncated,
            walk_truncated,
            root: None,
        })
    }

    /// Renews after a dispatched scroll, scroll-to or open-menu. A scroll folds a failure into
    /// the report as a note on the completed action, never a failure; its references are already
    /// expired. A scroll-to's target is then looked up in the renewed tree. An open-menu that
    /// found no menu keeps the bound snapshot and reports the read's own issue kind.
    pub fn renew_report(
        &self,
        request: &ActionRequest,
        report: &mut ActionReport,
        menu_before: &[driver::WindowId],
        mode: ActMode,
    ) {
        let verb = NodeVerb::parse(&request.verb);
        if !report.receipt.dispatched {
            return;
        }
        match verb {
            Some(NodeVerb::Scroll | NodeVerb::ScrollTo) => {
                let scroll_to = verb == Some(NodeVerb::ScrollTo);
                match self.renew(scroll_to, mode) {
                    Ok(renewed) => apply_scroll_to_match(request, report, &renewed),
                    Err(issue) => report.receipt.issues.push(Issue::new(
                        IssueKind::Downgraded,
                        format!(
                            "the scroll ran but the window was not re-read; earlier node \
                             references expired: {}",
                            issue.message
                        ),
                    )),
                }
            }
            Some(NodeVerb::OpenMenu) => match self.renew_menu(menu_before, mode) {
                Ok(_) => mark_menu_verified(report),
                Err(issue) => report.receipt.issues.push(Issue::new(
                    issue.kind,
                    format!(
                        "the menu was pressed but its window was not read; earlier node \
                         references stay valid: {}",
                        issue.message
                    ),
                )),
            },
            _ => {}
        }
    }
}

/// The menu window is the effect: it opened and its tree was read.
fn mark_menu_verified(report: &mut ActionReport) {
    report.receipt.verified = true;
    report.receipt.observation.postcondition = Some(true);
    report.receipt.effects.windows_changed = true;
    if let ActionOutcome::Done { verified, .. } = &mut report.outcome {
        *verified = true;
    }
}

/// A scroll-to is only done when its target is in the renewed tree. One match verifies the
/// action; none is a missing node (or unknown when the read was truncated); several are
/// ambiguous. Nothing is mapped by position.
fn apply_scroll_to_match(request: &ActionRequest, report: &mut ActionReport, renewed: &Renewed) {
    if NodeVerb::parse(&request.verb) != Some(NodeVerb::ScrollTo) {
        return;
    }
    // The engine trimmed the same arguments before building the driver action; match against the
    // same values, or a padded request would verify against a name the driver never searched.
    let name = request
        .args
        .get("name")
        .and_then(|name| name.as_str())
        .map(str::trim)
        .unwrap_or_default();
    let role = request
        .args
        .get("role")
        .and_then(|role| role.as_str())
        .map(str::trim)
        .filter(|role| !role.is_empty());
    let Some(root) = renewed.root.as_ref() else {
        return;
    };
    // The driver searched only inside the container the request named; the same-named node
    // elsewhere in the window is not evidence that the container's target came into view.
    let Some(ActionTarget::Node(reference)) = &request.target else {
        return;
    };
    let Some(container) = node_with_id(root, &reference.node) else {
        report.receipt.issues.push(Issue::new(
            IssueKind::Downgraded,
            format!(
                "the container could not be re-identified in the renewed snapshot, so `{name}` \
                 was not verified"
            ),
        ));
        return;
    };
    let matches = descendants_named(container, name, role);
    match matches.as_slice() {
        [node] => {
            report.receipt.verified = true;
            report.receipt.observation.postcondition = Some(true);
            if let ActionOutcome::Done { verified, .. } = &mut report.outcome {
                *verified = true;
            }
            if node.id.is_none() || node.id_is_fallback {
                report.receipt.issues.push(Issue::new(
                    IssueKind::Downgraded,
                    format!("`{name}` is in view but the window exposes no stable identity for it"),
                ));
            }
        }
        [] if renewed.walk_truncated => report.receipt.issues.push(Issue::new(
            IssueKind::Downgraded,
            format!(
                "the renewed tree was truncated, so `{name}` was not observed; the references \
                 from before the scroll expired"
            ),
        )),
        [] => report.receipt.issues.push(Issue::new(
            IssueKind::Expired,
            format!(
                "no node named `{name}` is in the renewed snapshot; the references from before \
                 the scroll expired"
            ),
        )),
        _ => report.receipt.issues.push(Issue::new(
            IssueKind::Ambiguous,
            format!("more than one node in the renewed snapshot is named `{name}`"),
        )),
    }
}

/// The node in `root` carrying the stable id `id`. A fallback id never addresses a node, so it
/// never identifies the container.
fn node_with_id<'a>(root: &'a driver::UiNode, id: &NodeId) -> Option<&'a driver::UiNode> {
    if !root.id_is_fallback && root.id.as_ref() == Some(id) {
        return Some(root);
    }
    root.children
        .iter()
        .find_map(|child| node_with_id(child, id))
}

/// Every descendant of `container` named `name` whose role matches `role` when one is given,
/// stopping at two: the caller only distinguishes none, one and several. Names are compared in
/// the form the snapshot renders, the same rule the driver searches by. The container itself is
/// not a candidate, matching the driver's descendant search.
fn descendants_named<'a>(
    container: &'a driver::UiNode,
    name: &str,
    role: Option<&str>,
) -> Vec<&'a driver::UiNode> {
    fn walk<'a>(
        node: &'a driver::UiNode,
        requested: &str,
        role: Option<&str>,
        found: &mut Vec<&'a driver::UiNode>,
    ) {
        if found.len() > 1 {
            return;
        }
        let named = node
            .name
            .as_deref()
            .is_some_and(|name| snapshot_name_matches(name, requested));
        let role_matches = role
            .is_none_or(|role| format!("{:?}", node.role) == role || node.platform_role == role);
        if named && role_matches {
            found.push(node);
        }
        for child in &node.children {
            walk(child, requested, role, found);
        }
    }
    let mut found = Vec::new();
    for child in &container.children {
        walk(child, name, role, &mut found);
    }
    found
}

impl ActTools {
    pub fn new(
        engines: Arc<Engines>,
        gate: ActionGate,
        snapshots: Arc<dyn SnapshotPublisher>,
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
        renewed: Option<Renewed>,
    ) -> ToolResult {
        let mut summary = ActionSummary::of(request, &report);
        summary.snapshot = renewed.as_ref().map(|renewed| renewed.id.clone());
        // A renewal is the same bounded tree `desktop.snapshot` returns, so the model can see the
        // content it just scrolled to instead of re-reading node by node.
        let renewed_truncated = renewed.as_ref().is_some_and(|renewed| renewed.truncated);
        let bundle = match renewed {
            Some(renewed) => ContextBundle {
                evidence: vec![evidence(
                    DESKTOP_ACT,
                    renewed.source.as_deref(),
                    renewed.text,
                    EvidenceHandle(format!("snapshot:{}", renewed.id.0)),
                    renewed.truncated,
                )],
                return_tail: None,
            },
            None => ContextBundle::default(),
        };
        // The panel records every outcome, so a granted action and a refusal are visible there
        // too; only a confirmation carries a ticket.
        if let Some(app) = self.gate.app_id().map(str::to_owned) {
            *self.offer.lock().unwrap_or_else(|error| error.into_inner()) = Some(ActionOffer {
                request: request.clone(),
                app,
                mode,
                report: report.clone(),
                irreversible: self.engines.is_irreversible(&request.verb),
                steps: Vec::new(),
            });
        }
        let mut issues = match &report.outcome {
            ActionOutcome::Done { .. } => report.receipt.issues.clone(),
            ActionOutcome::NeedsConfirmation(_) | ActionOutcome::NeedsAuthorization => Vec::new(),
            ActionOutcome::NotDone(issue) => std::iter::once(issue.clone())
                .chain(report.receipt.issues.iter().cloned())
                .collect(),
        };
        if renewed_truncated {
            issues.push(Issue::new(
                IssueKind::Downgraded,
                "the renewed accessibility tree was truncated; unlisted nodes cannot be read",
            ));
        }
        ToolResult {
            id: call.id.clone(),
            bundle,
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
            None,
        )
    }

    /// A model batch: every step is resolved and checked before the one card is offered, so a
    /// step that could never run refuses the whole call instead of confirming a partial preview.
    fn call_batch(
        &self,
        call: &ToolCall,
        steps: &[ActionRequest],
        mode: ActMode,
        cancel: &Cancel,
    ) -> ToolResult {
        if !(2..=contracts::MAX_ACTIONS_PER_RUN as usize).contains(&steps.len()) {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    format!(
                        "a batch runs 2 to {} actions; a single action uses its own call",
                        contracts::MAX_ACTIONS_PER_RUN
                    ),
                ),
            );
        }
        if cancel.is_cancelled() {
            return self.refused_batch(call, steps, mode, cancelled_issue());
        }
        // Batching is opt-in through the policy; the default limit of one refuses every batch
        // before a step is resolved, so one card can never cover more than the policy allows.
        let cap = self.engines.actions_per_run();
        if steps.len() as u32 > cap {
            return self.refused_batch(
                call,
                steps,
                mode,
                Issue::new(
                    IssueKind::PermissionDenied,
                    format!(
                        "the action policy allows at most {cap} action(s) per run; the batch of \
                         {} was not run",
                        steps.len()
                    ),
                ),
            );
        }
        let total = steps.len();
        for (index, request) in steps.iter().enumerate() {
            let Some(ActionTarget::Node(reference)) = &request.target else {
                return self.refused_batch(
                    call,
                    steps,
                    mode,
                    step_issue(
                        index,
                        total,
                        Issue::new(
                            IssueKind::Unsupported,
                            "each step needs a node target from the current desktop.snapshot",
                        ),
                    ),
                );
            };
            let resolved = match self.snapshots.resolve(reference) {
                NodeResolution::Found { snapshot, node } => (snapshot, node),
                NodeResolution::Expired(expiry) => {
                    return self.refused_batch(
                        call,
                        steps,
                        mode,
                        step_issue(
                            index,
                            total,
                            Issue::new(
                                IssueKind::Expired,
                                format!("the node reference expired: {expiry:?}"),
                            ),
                        ),
                    );
                }
                NodeResolution::Ambiguous => {
                    return self.refused_batch(
                        call,
                        steps,
                        mode,
                        step_issue(
                            index,
                            total,
                            Issue::new(
                                IssueKind::Ambiguous,
                                "the reference does not name one stable node, so it was not \
                                 mapped by position",
                            ),
                        ),
                    );
                }
            };
            let Some(verb) = NodeVerb::parse(&request.verb) else {
                return self.refused_batch(
                    call,
                    steps,
                    mode,
                    step_issue(
                        index,
                        total,
                        Issue::new(
                            IssueKind::Unsupported,
                            format!("`{}` is not a verb this tool can run", request.verb),
                        ),
                    ),
                );
            };
            if !verb.batchable() {
                return self.refused_batch(
                    call,
                    steps,
                    mode,
                    step_issue(
                        index,
                        total,
                        Issue::new(
                            IssueKind::Unsupported,
                            format!(
                                "`{}` cannot run in a batch; input verbs run one call at a time",
                                verb.as_str()
                            ),
                        ),
                    ),
                );
            }
            if mode == ActMode::Background && !verb.background_allowed() {
                return self.refused_batch(
                    call,
                    steps,
                    mode,
                    step_issue(
                        index,
                        total,
                        Issue::new(
                            IssueKind::Unsupported,
                            format!("`{}` runs only inline, in the foreground", verb.as_str()),
                        ),
                    ),
                );
            }
            if matches!(
                verb,
                NodeVerb::Scroll | NodeVerb::ScrollTo | NodeVerb::OpenMenu
            ) && index + 1 != total
            {
                return self.refused_batch(
                    call,
                    steps,
                    mode,
                    step_issue(
                        index,
                        total,
                        Issue::new(
                            IssueKind::Unsupported,
                            "a scroll, scroll-to or open-menu changes the tree every later \
                             reference names, so it must be the batch's last step",
                        ),
                    ),
                );
            }
            // The same argument rules the engine applies at dispatch: a step missing its
            // direction, name or value refuses the preview instead of failing after the card.
            if let Err(issue) = check_action_args(request) {
                return self.refused_batch(call, steps, mode, step_issue(index, total, issue));
            }
            if let Err(issue) = advertised(verb, &resolved.0, &resolved.1) {
                return self.refused_batch(call, steps, mode, step_issue(index, total, issue));
            }
        }
        // The checks a single action shares: a platform that cannot read a popup, the same
        // capture gates, the same stable app id, and a stop that landed during the work above.
        if steps
            .iter()
            .any(|request| NodeVerb::parse(&request.verb) == Some(NodeVerb::OpenMenu))
            && !self.gate.driver().supports_popup_tree()
        {
            return self.refused_batch(
                call,
                steps,
                mode,
                Issue::new(
                    IssueKind::Unsupported,
                    "this platform cannot read the menu window an action opens, so open-menu was \
                     not run",
                ),
            );
        }
        if let Err(issue) = self.gate.check(mode) {
            return self.refused_batch(call, steps, mode, issue);
        }
        let Some(app) = self.gate.app_id().map(str::to_owned) else {
            return self.refused_batch(
                call,
                steps,
                mode,
                Issue::new(
                    IssueKind::PermissionDenied,
                    "this conversation captured no app to act in",
                ),
            );
        };
        if cancel.is_cancelled() {
            return self.refused_batch(call, steps, mode, cancelled_issue());
        }
        // Refuse the card early when a last open-menu step's popup list cannot be sampled at
        // all. The press happens after the card, so the panel samples again just before it.
        if let Err(issue) = self.action_renewal().menu_baseline(&steps[total - 1], mode) {
            return self.refused_batch(call, steps, mode, issue);
        }
        // Guard asks for the batch's one confirmation; nothing runs until the panel confirms the
        // preview. The panel's own click renews the store afterwards, as it does for one action.
        let batch = self.engines.invoke_batch(steps, &app, mode);
        self.batch_result(call, steps, mode, batch)
    }

    /// The model-facing result of a batch and the one panel card it leaves.
    fn batch_result(
        &self,
        call: &ToolCall,
        steps: &[ActionRequest],
        mode: ActMode,
        batch: ActionBatchReport,
    ) -> ToolResult {
        let summary = ActionSummary::of_batch(steps, &batch);
        if let Some(app) = self.gate.app_id().map(str::to_owned) {
            *self.offer.lock().unwrap_or_else(|error| error.into_inner()) = Some(ActionOffer {
                request: steps[0].clone(),
                app,
                mode,
                report: batch_offer_report(steps, mode, &batch),
                irreversible: steps
                    .iter()
                    .any(|request| self.engines.is_irreversible(&request.verb)),
                steps: steps.to_vec(),
            });
        }
        let mut issues: Vec<Issue> = match &batch.outcome {
            ActionOutcome::NotDone(issue) => vec![issue.clone()],
            _ => Vec::new(),
        };
        issues.extend(
            batch
                .reports
                .iter()
                .flat_map(|report| report.receipt.issues.iter().cloned()),
        );
        ToolResult {
            id: call.id.clone(),
            bundle: ContextBundle::default(),
            issues,
            cached: false,
            action: Some(summary),
        }
    }

    fn refused_batch(
        &self,
        call: &ToolCall,
        steps: &[ActionRequest],
        mode: ActMode,
        issue: Issue,
    ) -> ToolResult {
        self.batch_result(
            call,
            steps,
            mode,
            ActionBatchReport {
                outcome: ActionOutcome::NotDone(issue),
                reports: Vec::new(),
                remaining: steps.len() as u32,
            },
        )
    }

    /// The store and gates a renewal needs, for the panel's confirmed and authorized clicks,
    /// which dispatch through the registry directly.
    pub fn action_renewal(&self) -> ActionRenewal {
        ActionRenewal {
            snapshots: Arc::clone(&self.snapshots),
            gate: self.gate.clone(),
        }
    }

    fn renew_after_scroll(&self, keep_tree: bool, mode: ActMode) -> Result<Renewed, Issue> {
        self.action_renewal().renew(keep_tree, mode)
    }

    fn renew_after_menu(
        &self,
        before: &[driver::WindowId],
        mode: ActMode,
    ) -> Result<Renewed, Issue> {
        ActionRenewal::renew_menu(&self.action_renewal(), before, mode)
    }

    /// The follow-up audit line for an action a renewal verified. A log gap is a note on a
    /// completed action, never a failure: the action ran and stays verified.
    fn record_verification(
        &self,
        report: &mut ActionReport,
        request: &ActionRequest,
        app: &str,
        mode: ActMode,
    ) {
        if let Err(issue) = self.engines.record_verification(request, app, mode) {
            report.receipt.issues.push(Issue::new(
                IssueKind::Downgraded,
                format!(
                    "the action ran and was verified, but its verification audit line could not \
                     be written: {}",
                    issue.message
                ),
            ));
        }
    }
}

/// Whether `root` or a descendant is a menu or menu item. A popup that carries none is not the
/// menu the action opened.
fn has_menu_role(root: &driver::UiNode) -> bool {
    matches!(root.role, driver::UiRole::Menu | driver::UiRole::MenuItem)
        || root.children.iter().any(has_menu_role)
}

/// Whether the target's recorded actions prove it supports `verb`. An empty set means unknown or
/// unprobed (another platform, a non-interactive role or a cut walk), so it falls through to the
/// driver's own pattern check instead of being read as "unsupported".
fn advertised(verb: NodeVerb, snapshot: &UiSnapshot, id: &NodeId) -> Result<(), Issue> {
    let Some(node) = snapshot.node(id) else {
        return Ok(());
    };
    if node.actions.is_empty() {
        return Ok(());
    }
    // A scroll-to is the scroll capability aimed at a named node, so the container must
    // advertise the same scrolling the page fallback needs. An open-menu presses the node
    // through its invoke pattern, so the node must advertise invoke. A paste writes the same
    // text a type does, just through the clipboard, so both need `text`. A key needs no
    // advertised action: any focusable control can receive Enter or Tab, and the driver proves
    // focusability before it sends.
    let declared_as = match verb {
        NodeVerb::ScrollTo => Some(NodeVerb::Scroll),
        NodeVerb::OpenMenu => Some(NodeVerb::Invoke),
        NodeVerb::Paste => Some(NodeVerb::Type),
        NodeVerb::Key => None,
        other => Some(other),
    };
    let Some(declared_as) = declared_as else {
        return Ok(());
    };
    if node
        .actions
        .iter()
        .filter_map(|kind| kind.verb())
        .any(|known| known == declared_as)
    {
        return Ok(());
    }
    Err(Issue::new(
        IssueKind::Unsupported,
        format!(
            "the node does not advertise `{}`, so nothing was run",
            declared_as.as_str()
        ),
    ))
}

fn cancelled_issue() -> Issue {
    Issue::new(
        IssueKind::Cancelled,
        "the run was cancelled before the act ran",
    )
}

/// A background call may only ask for a verb that does not depend on the foreground. The
/// allowlist is exhaustive: an unknown verb is refused too, never treated as background-safe.
fn background_refusal(request: &ActionRequest, mode: ActMode) -> Option<Issue> {
    (mode == ActMode::Background
        && !NodeVerb::parse(&request.verb).is_some_and(NodeVerb::background_allowed))
    .then(|| {
        Issue::new(
            IssueKind::Unsupported,
            format!("`{}` runs only inline, in the foreground", request.verb),
        )
    })
}

/// A batch step's failure, named by its position so the model can tell which action stopped it.
fn step_issue(index: usize, total: usize, issue: Issue) -> Issue {
    Issue::new(
        issue.kind,
        format!("step {} of {total}: {}", index + 1, issue.message),
    )
}

/// The single report the panel card reads for a batch. The batch's own outcome decides the card
/// (a ticket or an authorization); the receipt is the first step's when it ran, otherwise the
/// same empty receipt a refused single action carries.
fn batch_offer_report(
    steps: &[ActionRequest],
    mode: ActMode,
    batch: &ActionBatchReport,
) -> ActionReport {
    let receipt = match batch.reports.first() {
        Some(report) => report.receipt.clone(),
        None => ActionReceipt {
            rung: String::new(),
            mode,
            target: steps[0].target.clone(),
            dispatched: false,
            verified: false,
            observation: contracts::ActionObservation::default(),
            effects: ActionEffects::default(),
            issues: Vec::new(),
        },
    };
    ActionReport {
        outcome: batch.outcome.clone(),
        receipt,
    }
}

impl ToolDispatchPort for ActTools {
    fn call(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult {
        let (request, mode) = match &call.tool {
            TweakieTool::DesktopAct { request, mode } => (request, *mode),
            TweakieTool::DesktopActBatch { steps, mode } => {
                return self.call_batch(call, steps, *mode, cancel);
            }
            _ => {
                return ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Unsupported,
                        "the desktop.act dispatcher runs only desktop.act",
                    ),
                );
            }
        };
        if cancel.is_cancelled() {
            return self.refused(
                call,
                request,
                mode,
                Issue::new(
                    IssueKind::Cancelled,
                    "the run was cancelled before the act ran",
                ),
            );
        }
        if let Some(issue) = background_refusal(request, mode) {
            return self.refused(call, request, mode, issue);
        }
        let Some(ActionTarget::Node(reference)) = &request.target else {
            return self.refused(
                call,
                request,
                mode,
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
                    mode,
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
                    mode,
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
        // tried in the hope a pattern exists.
        if let Some(verb) = contracts::NodeVerb::parse(&request.verb)
            && let Err(issue) = advertised(verb, &resolved.0, &resolved.1)
        {
            return self.refused(call, request, mode, issue);
        }
        // A write runs only where a read would: the same allowlist, pause, process and window
        // checks, and, in inline mode, the same foreground rule. A revoked allowance or a locked
        // screen refuses the action before Guard is asked; a missing binding has no app to act
        // in.
        if let Err(issue) = self.gate.check(mode) {
            return self.refused(call, request, mode, issue);
        }
        let Some(app) = self.gate.app_id().map(str::to_owned) else {
            return self.refused(
                call,
                request,
                mode,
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
                mode,
                Issue::new(
                    IssueKind::Cancelled,
                    "the run was cancelled before the act ran",
                ),
            );
        }
        let verb = NodeVerb::parse(&request.verb);
        let input = matches!(verb, Some(NodeVerb::Type | NodeVerb::Paste | NodeVerb::Key));
        // A platform without input synthesis answers before the confirmation card: offering a
        // card for an action that cannot run would ask the user to authorize nothing.
        if input && !self.gate.driver().supports_input() {
            let name = verb.map(NodeVerb::as_str).unwrap_or("input");
            return self.refused(
                call,
                request,
                mode,
                Issue::new(
                    IssueKind::Unsupported,
                    format!(
                        "this platform cannot send input into the foreground window, so {name} \
                         was not run"
                    ),
                ),
            );
        }
        // A key is a closed set: a chord or an unknown name can never run, so it is refused
        // before the card. The message lists the allowed keys and never echoes the argument.
        if verb == Some(NodeVerb::Key)
            && request
                .args
                .get("key")
                .and_then(|key| key.as_str())
                .and_then(driver::NodeKey::parse)
                .is_none()
        {
            return self.refused(
                call,
                request,
                mode,
                Issue::new(
                    IssueKind::Failed,
                    "key needs one of enter, escape, tab, backspace, up, down, left or right",
                ),
            );
        }
        // The text bounds are checked before a card can name them: a missing, empty or oversized
        // argument can never run, so the user is never asked to confirm it. The message carries
        // no part of the text.
        if matches!(verb, Some(NodeVerb::Type | NodeVerb::Paste)) {
            let name = verb.map(NodeVerb::as_str).unwrap_or("input");
            let text = request.args.get("text").and_then(|text| text.as_str());
            if text.is_none_or(str::is_empty) {
                return self.refused(
                    call,
                    request,
                    mode,
                    Issue::new(
                        IssueKind::Failed,
                        format!("{name} needs a non-empty string `text` argument"),
                    ),
                );
            }
            if text.is_some_and(|text| text.chars().count() > driver::MAX_INPUT_TEXT_CHARS) {
                return self.refused(
                    call,
                    request,
                    mode,
                    Issue::new(
                        IssueKind::Failed,
                        format!(
                            "{name} accepts at most {} characters; nothing was sent",
                            driver::MAX_INPUT_TEXT_CHARS
                        ),
                    ),
                );
            }
            // The clipboard text is NUL-terminated and a NUL key has no keystroke, so such an
            // argument can never run; refuse it before the card like an oversized one.
            if text.is_some_and(|text| text.contains('\0')) {
                return self.refused(
                    call,
                    request,
                    mode,
                    Issue::new(
                        IssueKind::Failed,
                        format!("{name} refuses a NUL character in `text`; nothing was sent"),
                    ),
                );
            }
        }
        // A platform that cannot read a popup is refused before the press: pressing and then
        // reporting Unsupported would leave a menu open that nothing can address.
        if verb == Some(NodeVerb::OpenMenu) && !self.gate.driver().supports_popup_tree() {
            return self.refused(
                call,
                request,
                mode,
                Issue::new(
                    IssueKind::Unsupported,
                    "this platform cannot read the menu window an action opens, so open-menu was \
                     not run",
                ),
            );
        }
        // Sampled before the press; the read accepts only a window absent here.
        let menu_before = match self.action_renewal().menu_baseline(request, mode) {
            Ok(before) => before,
            Err(issue) => return self.refused(call, request, mode, issue),
        };
        // One quiet rung in the call's mode: the window the ask captured, never a window the
        // user did not show Tweakie.
        let mut report = self.engines.invoke(request, &app, mode);
        // Only a dispatched scroll or scroll-to can move the tree. A failed renewal is a note on
        // a completed action, never a failure: the old references are already expired.
        let scroll_to = verb == Some(NodeVerb::ScrollTo);
        let renewed = match verb {
            Some(NodeVerb::Scroll | NodeVerb::ScrollTo) if report.receipt.dispatched => {
                match self.renew_after_scroll(scroll_to, mode) {
                    Ok(renewed) => {
                        apply_scroll_to_match(request, &mut report, &renewed);
                        // The result audit was written at dispatch, before this read; one
                        // follow-up line carries the verdict the renewed snapshot decided.
                        if scroll_to && report.receipt.verified {
                            self.record_verification(&mut report, request, &app, mode);
                        }
                        Some(renewed)
                    }
                    Err(issue) => {
                        report.receipt.issues.push(Issue::new(
                            IssueKind::Downgraded,
                            format!(
                                "the scroll ran but the window was not re-read; earlier node \
                                 references expired: {}",
                                issue.message
                            ),
                        ));
                        None
                    }
                }
            }
            Some(NodeVerb::OpenMenu) if report.receipt.dispatched => {
                match self.renew_after_menu(&menu_before, mode) {
                    Ok(renewed) => {
                        mark_menu_verified(&mut report);
                        self.record_verification(&mut report, request, &app, mode);
                        Some(renewed)
                    }
                    Err(issue) => {
                        // The bound window's snapshot is still installed and still valid.
                        report.receipt.issues.push(Issue::new(
                            issue.kind,
                            format!(
                                "the menu was pressed but its window was not read; earlier node \
                                 references stay valid: {}",
                                issue.message
                            ),
                        ));
                        None
                    }
                }
            }
            _ => None,
        };
        self.report_result(call, request, mode, report, renewed)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use contracts::{
        ActionBudget, ActionGrant, ActionObservation, ActionPolicy, EvidenceContent, NodeId,
        NodeRef, SnapshotId, ToolCallId, TraceEvent,
    };
    use driver::{CapturePolicy, Expiry, OsDriver, Platform, SnapshotResolver, UiSnapshot};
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
            max_actions_per_run: 1,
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
            driver::NodeActionKind::Scroll,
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

    /// The snapshot `snapshot()` as an editable text field with the state a type compares
    /// against.
    fn text_snapshot(value: Option<&str>, focused: bool) -> Arc<UiSnapshot> {
        let mut snapshot = (*snapshot_with(vec![
            driver::NodeActionKind::Value,
            driver::NodeActionKind::Text,
        ]))
        .clone();
        snapshot.root.role = driver::UiRole::TextField;
        snapshot.root.state.value = value.map(str::to_owned);
        snapshot.root.focused = focused;
        Arc::new(snapshot)
    }

    fn found_in(snapshot: Arc<UiSnapshot>) -> NodeResolution {
        NodeResolution::Found {
            snapshot,
            node: NodeId("uia-rt:1.2".into()),
        }
    }

    fn type_request(text: &str) -> ActionRequest {
        ActionRequest {
            verb: "type".into(),
            target: Some(ActionTarget::Node(reference())),
            args: serde_json::json!({ "text": text }),
        }
    }

    fn paste_request(text: &str) -> ActionRequest {
        ActionRequest {
            verb: "paste".into(),
            target: Some(ActionTarget::Node(reference())),
            args: serde_json::json!({ "text": text }),
        }
    }

    fn key_request(key: &str) -> ActionRequest {
        ActionRequest {
            verb: "key".into(),
            target: Some(ActionTarget::Node(reference())),
            args: serde_json::json!({ "key": key }),
        }
    }

    /// A store that answers with a fixed verdict until a renewal replaces it, recording what the
    /// renewal installed.
    struct Fixed {
        resolution: Mutex<NodeResolution>,
        replacements: Mutex<Vec<SnapshotId>>,
        expired: AtomicUsize,
    }

    impl Fixed {
        fn new(resolution: NodeResolution) -> Self {
            Self {
                resolution: Mutex::new(resolution),
                replacements: Mutex::new(Vec::new()),
                expired: AtomicUsize::new(0),
            }
        }
    }

    impl SnapshotResolver for Fixed {
        fn resolve(&self, _: &NodeRef) -> NodeResolution {
            self.resolution.lock().unwrap().clone()
        }
    }

    impl SnapshotPublisher for Fixed {
        fn replace(&self, snapshot: UiSnapshot) {
            *self.resolution.lock().unwrap() = NodeResolution::Expired(Expiry::AnotherSnapshot);
            self.replacements.lock().unwrap().push(snapshot.id);
        }

        fn expire(&self) {
            *self.resolution.lock().unwrap() = NodeResolution::Expired(Expiry::NoSnapshot);
            self.expired.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// What a test flips: dispatch count, tree and popup reads, capture pause, the app in front
    /// and the capture allowlist the run was taken under.
    struct Control {
        calls: Arc<AtomicUsize>,
        tree_reads: Arc<AtomicUsize>,
        tree_fails: Arc<AtomicBool>,
        popup_reads: Arc<AtomicUsize>,
        /// `None` is a menu window that never appeared.
        popup: Arc<Mutex<Option<driver::PopupTree>>>,
        /// Whether the driver claims the popup read capability.
        popup_supported: Arc<AtomicBool>,
        /// Whether the driver claims it can send text.
        input_supported: Arc<AtomicBool>,
        /// Whether the driver claims it can act on a window in the background.
        background_supported: Arc<AtomicBool>,
        /// Popups visible before the press, the baseline the read must exclude.
        popup_before: Arc<Mutex<Vec<driver::WindowId>>>,
        /// The baseline the popup read was actually given.
        menu_before_seen: Arc<Mutex<Vec<driver::WindowId>>>,
        /// The window each node action was addressed to.
        act_windows: Arc<Mutex<Vec<Option<driver::WindowId>>>>,
        /// The text each `type` or `paste` action carried.
        typed: Arc<Mutex<Vec<String>>>,
        /// The key each `key` action carried.
        keys: Arc<Mutex<Vec<driver::NodeKey>>>,
        /// The result a `type` action returns, when a test needs an observation.
        type_result: Arc<Mutex<Option<driver::NodeActionResult>>>,
        paused: Arc<AtomicBool>,
        foreground: Arc<AtomicBool>,
        /// The tree the renewal read returns, so a scroll-to can find its target in it.
        tree: Arc<Mutex<driver::UiNode>>,
        /// How long since the last session input; `None` when the driver cannot tell.
        idle: Arc<Mutex<Option<std::time::Duration>>>,
        allowlist: CapturePolicy,
    }

    struct NoDriver {
        calls: Arc<AtomicUsize>,
        tree_reads: Arc<AtomicUsize>,
        tree_fails: Arc<AtomicBool>,
        popup_reads: Arc<AtomicUsize>,
        popup: Arc<Mutex<Option<driver::PopupTree>>>,
        popup_supported: Arc<AtomicBool>,
        input_supported: Arc<AtomicBool>,
        background_supported: Arc<AtomicBool>,
        popup_before: Arc<Mutex<Vec<driver::WindowId>>>,
        menu_before_seen: Arc<Mutex<Vec<driver::WindowId>>>,
        act_windows: Arc<Mutex<Vec<Option<driver::WindowId>>>>,
        typed: Arc<Mutex<Vec<String>>>,
        keys: Arc<Mutex<Vec<driver::NodeKey>>>,
        type_result: Arc<Mutex<Option<driver::NodeActionResult>>>,
        paused: Arc<AtomicBool>,
        foreground: Arc<AtomicBool>,
        tree: Arc<Mutex<driver::UiNode>>,
        idle: Arc<Mutex<Option<std::time::Duration>>>,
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
            Ok(*self.idle.lock().unwrap())
        }

        fn selected_text(&self, _: Option<&driver::FocusedApp>) -> driver::Result<Option<String>> {
            Ok(None)
        }

        fn browser_url(&self, _: &driver::FocusedApp) -> driver::Result<Option<String>> {
            Ok(None)
        }

        fn ui_tree(&self, _: &driver::UiTreeRequest) -> driver::Result<driver::UiNode> {
            self.tree_reads.fetch_add(1, Ordering::SeqCst);
            if self.tree_fails.load(Ordering::SeqCst) {
                return Err(driver::DriverError::Os {
                    operation: "ui_tree",
                    message: "the window could not be read".into(),
                });
            }
            Ok(self.tree.lock().unwrap().clone())
        }

        fn popup_tree(
            &self,
            request: &driver::PopupTreeRequest,
        ) -> driver::Result<driver::PopupTree> {
            self.popup_reads.fetch_add(1, Ordering::SeqCst);
            *self.menu_before_seen.lock().unwrap() = request.before.clone();
            self.popup
                .lock()
                .unwrap()
                .clone()
                .ok_or(driver::DriverError::Expired {
                    operation: "popup_tree",
                    message: "the app opened no menu window".into(),
                })
        }

        fn supports_popup_tree(&self) -> bool {
            self.popup_supported.load(Ordering::SeqCst)
        }

        fn supports_input(&self) -> bool {
            self.input_supported.load(Ordering::SeqCst)
        }

        fn supports_background_act(&self) -> bool {
            self.background_supported.load(Ordering::SeqCst)
        }

        fn popup_windows(
            &self,
            _: &driver::PopupWindowRequest,
        ) -> driver::Result<Vec<driver::WindowId>> {
            Ok(self.popup_before.lock().unwrap().clone())
        }

        fn perform(&self, _: &driver::InputAction) -> driver::Result<()> {
            Ok(())
        }

        fn act_on_node(
            &self,
            request: &driver::NodeActionRequest,
        ) -> driver::Result<driver::NodeActionResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.act_windows
                .lock()
                .unwrap()
                .push(request.expected_window);
            if let driver::NodeAction::Type(text) | driver::NodeAction::Paste(text) =
                &request.action
            {
                self.typed.lock().unwrap().push(text.clone());
                if let Some(result) = self.type_result.lock().unwrap().clone() {
                    return Ok(result);
                }
            }
            if let driver::NodeAction::Key(key) = &request.action {
                self.keys.lock().unwrap().push(*key);
            }
            Ok(driver::NodeActionResult {
                dispatched: true,
                observed_value: None,
                value_before: None,
                state: driver::NodeState::default(),
                observation: driver::NodeObservation::default(),
                clipboard: None,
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
        act_call_with(request, ActMode::Inline)
    }

    fn act_call_with(request: ActionRequest, mode: ActMode) -> ToolCall {
        ToolCall {
            id: ToolCallId("call-act".into()),
            tool: TweakieTool::DesktopAct { request, mode },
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

    fn tools_with_state(
        policy: ActionPolicy,
        resolution: NodeResolution,
        bound: Option<DesktopBinding>,
    ) -> (ActTools, Control, Arc<Fixed>) {
        let allowlist = CapturePolicy::default();
        allowlist.set(vec!["com.apple.TextEdit".into()]);
        let control = Control {
            calls: Arc::new(AtomicUsize::new(0)),
            tree_reads: Arc::new(AtomicUsize::new(0)),
            tree_fails: Arc::new(AtomicBool::new(false)),
            popup_reads: Arc::new(AtomicUsize::new(0)),
            popup: Arc::new(Mutex::new(None)),
            popup_supported: Arc::new(AtomicBool::new(true)),
            input_supported: Arc::new(AtomicBool::new(true)),
            background_supported: Arc::new(AtomicBool::new(true)),
            popup_before: Arc::new(Mutex::new(Vec::new())),
            menu_before_seen: Arc::new(Mutex::new(Vec::new())),
            act_windows: Arc::new(Mutex::new(Vec::new())),
            typed: Arc::new(Mutex::new(Vec::new())),
            keys: Arc::new(Mutex::new(Vec::new())),
            type_result: Arc::new(Mutex::new(None)),
            paused: Arc::new(AtomicBool::new(false)),
            foreground: Arc::new(AtomicBool::new(true)),
            tree: Arc::new(Mutex::new(driver::UiNode::default())),
            idle: Arc::new(Mutex::new(None)),
            allowlist,
        };
        let driver: Arc<dyn OsDriver> = Arc::new(NoDriver {
            calls: Arc::clone(&control.calls),
            tree_reads: Arc::clone(&control.tree_reads),
            tree_fails: Arc::clone(&control.tree_fails),
            popup_reads: Arc::clone(&control.popup_reads),
            popup: Arc::clone(&control.popup),
            popup_supported: Arc::clone(&control.popup_supported),
            input_supported: Arc::clone(&control.input_supported),
            background_supported: Arc::clone(&control.background_supported),
            popup_before: Arc::clone(&control.popup_before),
            menu_before_seen: Arc::clone(&control.menu_before_seen),
            act_windows: Arc::clone(&control.act_windows),
            typed: Arc::clone(&control.typed),
            keys: Arc::clone(&control.keys),
            type_result: Arc::clone(&control.type_result),
            paused: Arc::clone(&control.paused),
            foreground: Arc::clone(&control.foreground),
            tree: Arc::clone(&control.tree),
            idle: Arc::clone(&control.idle),
        });
        let snapshots = Arc::new(Fixed::new(resolution));
        let resolver: Arc<dyn SnapshotResolver> = snapshots.clone();
        let publisher: Arc<dyn SnapshotPublisher> = snapshots.clone();
        let gate = ActionGate::new(Arc::clone(&driver), control.allowlist.clone(), bound);
        let tools = ActTools::new(
            registry(policy, driver, resolver),
            gate,
            publisher,
            Arc::new(Mutex::new(None)),
        );
        (tools, control, snapshots)
    }

    fn tools_with(
        policy: ActionPolicy,
        resolution: NodeResolution,
        bound: Option<DesktopBinding>,
    ) -> (ActTools, Control) {
        let (tools, control, _) = tools_with_state(policy, resolution, bound);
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

    fn batch_policy(verbs: &[&str], max_actions_per_run: u32) -> ActionPolicy {
        ActionPolicy {
            max_actions_per_run,
            ..policy(verbs, &[])
        }
    }

    fn batch_call(steps: Vec<ActionRequest>) -> ToolCall {
        batch_call_with(steps, ActMode::Inline)
    }

    fn batch_call_with(steps: Vec<ActionRequest>, mode: ActMode) -> ToolCall {
        ToolCall {
            id: ToolCallId("call-batch".into()),
            tool: TweakieTool::DesktopActBatch { steps, mode },
        }
    }

    #[test]
    fn a_batch_offers_one_card_and_runs_nothing_before_it() {
        let (tools, control) = tools(batch_policy(&["invoke", "toggle"], 3), found());
        let result = tools.call(
            &batch_call(vec![node_request("invoke"), node_request("toggle")]),
            &Cancel::default(),
        );
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        assert!(result.issues.is_empty());
        let summary = result.action.expect("a batch result carries a summary");
        assert!(summary.needs_confirmation);
        assert!(!summary.dispatched);
        assert_eq!(summary.steps.len(), 2);
        // Nothing ran, so both steps are still unrun.
        assert_eq!(summary.remaining, 2);
        let offer = tools.take_offer().expect("the batch is offered");
        assert_eq!(offer.steps.len(), 2);
        assert!(matches!(
            offer.report.outcome,
            ActionOutcome::NeedsConfirmation(_)
        ));
    }

    #[test]
    fn a_batch_over_the_policy_limit_is_refused_before_any_step_runs() {
        // The default policy allows one action per run, so any batch is refused as a whole.
        let (tools, control) = tools(policy(&["invoke", "toggle"], &[]), found());
        let result = tools.call(
            &batch_call(vec![node_request("invoke"), node_request("toggle")]),
            &Cancel::default(),
        );
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        assert_eq!(result.issues[0].kind, IssueKind::PermissionDenied);
        assert!(result.issues[0].message.contains("at most 1 action(s)"));
        let summary = result.action.expect("a refused batch still has a summary");
        assert_eq!(summary.remaining, 2);
        // The panel still shows what was asked for.
        let offer = tools.take_offer().expect("the refused batch is visible");
        assert_eq!(offer.steps.len(), 2);
    }

    #[test]
    fn a_batch_refuses_an_input_step_and_a_renewal_that_is_not_last() {
        let (tools, control) = tools(batch_policy(&["invoke", "type", "scroll"], 4), found());
        let input = tools.call(
            &batch_call(vec![node_request("invoke"), node_request("type")]),
            &Cancel::default(),
        );
        assert_eq!(input.issues[0].kind, IssueKind::Unsupported);
        assert!(input.issues[0].message.contains("input verbs"));
        let renewal = tools.call(
            &batch_call(vec![node_request("scroll"), node_request("invoke")]),
            &Cancel::default(),
        );
        assert_eq!(renewal.issues[0].kind, IssueKind::Unsupported);
        assert!(renewal.issues[0].message.contains("last step"));
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_batch_with_a_step_that_cannot_resolve_names_that_step() {
        let resolution = NodeResolution::Expired(Expiry::AnotherSnapshot);
        let (tools, control) = tools(batch_policy(&["invoke"], 3), resolution);
        let result = tools.call(
            &batch_call(vec![node_request("invoke"), node_request("invoke")]),
            &Cancel::default(),
        );
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        assert_eq!(result.issues[0].kind, IssueKind::Expired);
        assert!(result.issues[0].message.starts_with("step 1 of 2:"));
    }

    #[test]
    fn a_batch_refuses_a_step_missing_its_arguments_before_the_card() {
        // The engine would refuse these at dispatch; the preview must fail before the user is
        // asked to confirm a run that cannot complete.
        let (scroll_tools, control) = tools(batch_policy(&["toggle", "scroll"], 3), found());
        let result = scroll_tools.call(
            &batch_call(vec![node_request("toggle"), node_request("scroll")]),
            &Cancel::default(),
        );
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        assert_eq!(result.issues[0].kind, IssueKind::Failed);
        assert!(
            result.issues[0].message.starts_with("step 2 of 2:"),
            "{}",
            result.issues[0].message
        );
        assert!(
            result.issues[0].message.contains("direction"),
            "{}",
            result.issues[0].message
        );

        let (value_tools, control) = tools(batch_policy(&["toggle", "set-value"], 3), found());
        let result = value_tools.call(
            &batch_call(vec![node_request("toggle"), node_request("set-value")]),
            &Cancel::default(),
        );
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        assert_eq!(result.issues[0].kind, IssueKind::Failed);
        assert!(
            result.issues[0].message.starts_with("step 2 of 2:"),
            "{}",
            result.issues[0].message
        );
        assert!(
            result.issues[0].message.contains("value"),
            "{}",
            result.issues[0].message
        );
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

    /// The snapshot `snapshot()` as bound to `window`, so an action can be checked to go to the
    /// window the snapshot names rather than the run's binding.
    fn snapshot_at(window: driver::WindowId) -> Arc<UiSnapshot> {
        Arc::new(UiSnapshot {
            window: Some(window),
            ..(*snapshot()).clone()
        })
    }

    fn menu_tree(window: driver::WindowId) -> driver::PopupTree {
        driver::PopupTree {
            window,
            root: driver::UiNode {
                role: driver::UiRole::Menu,
                name: Some("Menu".into()),
                children: vec![driver::UiNode {
                    role: driver::UiRole::MenuItem,
                    id: Some(NodeId("uia-rt:9.1".into())),
                    name: Some("Fixture item one".into()),
                    enabled: true,
                    actions: vec![driver::NodeActionKind::Invoke],
                    ..driver::UiNode::default()
                }],
                ..driver::UiNode::default()
            },
        }
    }

    #[test]
    fn open_menu_installs_the_menu_window_as_the_one_snapshot() {
        let (tools, control, snapshots) =
            tools_with_state(policy(&["open-menu"], &[]), found(), Some(binding()));
        *control.popup.lock().unwrap() = Some(menu_tree(driver::WindowId(8)));
        let result = tools.call(&act_call(node_request("open-menu")), &Cancel::default());
        assert_eq!(control.calls.load(Ordering::SeqCst), 1);
        assert_eq!(control.popup_reads.load(Ordering::SeqCst), 1);
        let summary = result.action.expect("an act result carries a summary");
        assert!(summary.dispatched);
        assert!(summary.verified);
        assert!(summary.effects.windows_changed);
        let id = summary.snapshot.expect("the menu is the new snapshot");
        // The menu's own tree is the evidence the model receives.
        let EvidenceContent::Text(text) = &result.bundle.evidence[0].content else {
            panic!("the menu tree is text evidence");
        };
        assert!(text.contains("Fixture item one"), "{text}");
        // The old reference is replaced, not expired first: the bound window's tree was not
        // what changed, the menu opened outside it.
        assert_eq!(snapshots.expired.load(Ordering::SeqCst), 0);
        assert_eq!(*snapshots.replacements.lock().unwrap(), vec![id]);
        assert_eq!(
            snapshots.resolve(&reference()),
            NodeResolution::Expired(Expiry::AnotherSnapshot)
        );
        let offer = tools.take_offer().expect("the panel records the action");
        assert!(offer.report.receipt.verified);
    }

    #[test]
    fn open_menu_whose_window_is_not_read_keeps_the_bound_snapshot() {
        let (tools, control, snapshots) =
            tools_with_state(policy(&["open-menu"], &[]), found(), Some(binding()));
        let result = tools.call(&act_call(node_request("open-menu")), &Cancel::default());
        assert_eq!(control.calls.load(Ordering::SeqCst), 1);
        assert_eq!(control.popup_reads.load(Ordering::SeqCst), 1);
        let summary = result.action.expect("an act result carries a summary");
        assert!(summary.dispatched);
        assert!(!summary.verified);
        assert!(summary.snapshot.is_none());
        // No menu window is an expired read, reported with the read's own kind, not a
        // `Downgraded` note.
        assert!(
            result
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Expired)
        );
        assert!(snapshots.replacements.lock().unwrap().is_empty());
        assert!(matches!(
            snapshots.resolve(&reference()),
            NodeResolution::Found { .. }
        ));
    }

    #[test]
    fn a_popup_without_a_menu_role_is_not_installed_as_the_menu() {
        let (tools, control, snapshots) =
            tools_with_state(policy(&["open-menu"], &[]), found(), Some(binding()));
        let mut popup = menu_tree(driver::WindowId(8));
        popup.root.role = driver::UiRole::Group;
        popup.root.children.clear();
        *control.popup.lock().unwrap() = Some(popup);
        let result = tools.call(&act_call(node_request("open-menu")), &Cancel::default());
        let summary = result.action.expect("an act result carries a summary");
        assert!(summary.dispatched);
        assert!(!summary.verified);
        assert!(summary.snapshot.is_none());
        assert!(
            result
                .issues
                .iter()
                .any(|issue| issue.message.contains("menu role")),
            "{:?}",
            result.issues
        );
        assert!(snapshots.replacements.lock().unwrap().is_empty());
    }

    #[test]
    fn a_truncated_popup_with_no_menu_role_is_an_unread_menu_not_unsupported() {
        let (tools, control, snapshots) =
            tools_with_state(policy(&["open-menu"], &[]), found(), Some(binding()));
        let mut popup = menu_tree(driver::WindowId(8));
        popup.root.role = driver::UiRole::Group;
        popup.root.children.clear();
        popup.root.truncated = true;
        *control.popup.lock().unwrap() = Some(popup);
        let result = tools.call(&act_call(node_request("open-menu")), &Cancel::default());
        let summary = result.action.expect("an act result carries a summary");
        assert!(summary.dispatched);
        assert!(!summary.verified);
        assert!(summary.snapshot.is_none());
        // A cut walk never reached a menu role; that is an unread menu, not a window that is
        // not a menu.
        assert!(
            result
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Expired
                    && issue.message.contains("read only in part")),
            "{:?}",
            result.issues
        );
        assert!(snapshots.replacements.lock().unwrap().is_empty());
    }

    #[test]
    fn open_menu_is_refused_before_press_when_the_driver_cannot_read_popups() {
        let (tools, control) = tools(policy(&["open-menu"], &[]), found());
        control.popup_supported.store(false, Ordering::SeqCst);
        let result = tools.call(&act_call(node_request("open-menu")), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(
            result.issues[0]
                .message
                .contains("cannot read the menu window")
        );
        // Nothing was pressed and no popup was read.
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        assert_eq!(control.popup_reads.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_background_action_without_a_background_grant_asks_for_authorization() {
        // Nothing grants the verb in the background, so the call reaches the card, not the
        // engine: a background grant is a separate authorization from an inline one.
        let (single, control) = tools(ActionPolicy::default(), found());
        let result = single.call(
            &act_call_with(node_request("invoke"), ActMode::Background),
            &Cancel::default(),
        );
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        let offer = single
            .take_offer()
            .expect("the background offer is visible");
        assert_eq!(offer.mode, ActMode::Background);
        assert!(matches!(
            offer.report.outcome,
            ActionOutcome::NeedsAuthorization
        ));

        // A batch carries the same one mode; every step needs a background grant, so the whole
        // batch is one authorization card.
        let no_grants = ActionPolicy {
            max_actions_per_run: 3,
            ..ActionPolicy::default()
        };
        let (batched, control) = tools(no_grants, found());
        let result = batched.call(
            &batch_call_with(
                vec![node_request("invoke"), node_request("toggle")],
                ActMode::Background,
            ),
            &Cancel::default(),
        );
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        let offer = batched.take_offer().expect("the refused batch is visible");
        assert_eq!(offer.mode, ActMode::Background);
        assert!(matches!(
            offer.report.outcome,
            ActionOutcome::NeedsAuthorization
        ));
    }

    #[test]
    fn a_background_call_refuses_a_verb_that_needs_the_foreground() {
        // Even with a would-be grant, an input verb or open-menu is refused before resolution,
        // authorization or dispatch: the background allowlist is exhaustive.
        for (verb, args) in [
            ("type", serde_json::json!({ "text": "hello" })),
            ("open-menu", serde_json::json!({})),
        ] {
            let (tools, control) = tools(policy(&["type", "open-menu"], &[]), found());
            let request = ActionRequest {
                verb: verb.into(),
                target: Some(ActionTarget::Node(reference())),
                args,
            };
            let result = tools.call(
                &act_call_with(request, ActMode::Background),
                &Cancel::default(),
            );
            assert_eq!(result.issues[0].kind, IssueKind::Unsupported, "{verb}");
            assert!(
                result.issues[0].message.contains("only inline"),
                "{}",
                result.issues[0].message
            );
            assert_eq!(control.calls.load(Ordering::SeqCst), 0, "{verb}");
        }
    }

    #[test]
    fn a_platform_without_background_act_answers_before_the_card() {
        let (tools, control) = tools(policy(&["toggle"], &[]), found());
        control.background_supported.store(false, Ordering::SeqCst);
        let result = tools.call(
            &act_call_with(node_request("toggle"), ActMode::Background),
            &Cancel::default(),
        );
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        // The refusal is recorded as an outcome, not as a card the user could authorize.
        let offer = tools.take_offer().expect("the refusal is recorded");
        assert!(matches!(
            offer.report.outcome,
            ActionOutcome::NotDone(ref issue) if issue.kind == IssueKind::Unsupported
        ));
    }

    #[test]
    fn a_background_renewal_is_not_refused_by_the_click_that_authorized_it() {
        let (tools, control) = tools(policy(&["scroll"], &[]), found());
        // The click that authorizes or confirms the action is itself the newest session input,
        // and the renewal follows it at once.
        *control.idle.lock().unwrap() = Some(std::time::Duration::from_millis(10));
        let renewed = tools
            .action_renewal()
            .renew(false, ActMode::Background)
            .expect("the renewal reads after the click");
        assert!(renewed.text.starts_with("snapshot "), "{}", renewed.text);
        assert_eq!(control.tree_reads.load(Ordering::SeqCst), 1);
        // The model's request still waits for the idle session.
        assert!(tools.gate.check(ActMode::Background).is_err());
    }

    #[test]
    fn the_menu_read_excludes_popups_that_were_open_before_the_press() {
        let (tools, control) = tools(policy(&["open-menu"], &[]), found());
        *control.popup_before.lock().unwrap() = vec![driver::WindowId(5), driver::WindowId(6)];
        *control.popup.lock().unwrap() = Some(menu_tree(driver::WindowId(8)));
        let result = tools.call(&act_call(node_request("open-menu")), &Cancel::default());
        assert!(result.action.expect("a summary").verified);
        assert_eq!(
            *control.menu_before_seen.lock().unwrap(),
            vec![driver::WindowId(5), driver::WindowId(6)]
        );
    }

    #[test]
    fn an_action_on_the_menu_snapshot_is_addressed_to_the_menu_window() {
        let resolution = NodeResolution::Found {
            snapshot: snapshot_at(driver::WindowId(8)),
            node: NodeId("uia-rt:1.2".into()),
        };
        let (tools, control) = tools(policy(&["invoke"], &[]), resolution);
        let result = tools.call(&act_call(node_request("invoke")), &Cancel::default());
        assert!(result.action.expect("a summary").dispatched);
        assert_eq!(
            *control.act_windows.lock().unwrap(),
            vec![Some(driver::WindowId(8))]
        );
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

    fn scroll_request() -> ActionRequest {
        ActionRequest {
            verb: "scroll".into(),
            target: Some(ActionTarget::Node(reference())),
            args: serde_json::json!({ "direction": "down" }),
        }
    }

    #[test]
    fn a_scroll_renews_the_snapshot_once_and_expires_every_old_reference() {
        let (tools, control, store) =
            tools_with_state(policy(&["scroll"], &[]), found(), Some(binding()));
        let result = tools.call(&act_call(scroll_request()), &Cancel::default());
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        let summary = result.action.expect("an act result carries a summary");
        assert!(summary.dispatched);
        // Exactly one re-read, and the old reference is gone: the store expired it before the
        // read and installed the one new snapshot.
        assert_eq!(control.tree_reads.load(Ordering::SeqCst), 1);
        assert_eq!(store.expired.load(Ordering::SeqCst), 1);
        let replacements = store.replacements.lock().unwrap();
        assert_eq!(replacements.len(), 1);
        assert_eq!(summary.snapshot.as_ref(), Some(&replacements[0]));
        assert_eq!(
            store.resolve(&reference()),
            NodeResolution::Expired(Expiry::AnotherSnapshot)
        );
        // The result carries the new snapshot's bounded tree, named by its id.
        let EvidenceContent::Text(text) = &result.bundle.evidence[0].content else {
            panic!("the renewal is text");
        };
        assert!(text.starts_with(&format!("snapshot {}", replacements[0].0)));
        assert_eq!(control.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_failed_renewal_still_expires_the_old_references() {
        let (tools, control, store) =
            tools_with_state(policy(&["scroll"], &[]), found(), Some(binding()));
        control.tree_fails.store(true, Ordering::SeqCst);
        let result = tools.call(&act_call(scroll_request()), &Cancel::default());
        let summary = result.action.expect("an act result carries a summary");
        // The scroll ran; only its renewal failed, and the result says so without claiming the
        // action failed.
        assert!(summary.dispatched);
        assert!(summary.snapshot.is_none());
        assert!(result.bundle.evidence.is_empty());
        assert_eq!(result.issues.len(), 1);
        assert_eq!(result.issues[0].kind, IssueKind::Downgraded);
        assert_eq!(control.tree_reads.load(Ordering::SeqCst), 1);
        assert_eq!(store.expired.load(Ordering::SeqCst), 1);
        assert!(store.replacements.lock().unwrap().is_empty());
        assert_eq!(
            store.resolve(&reference()),
            NodeResolution::Expired(Expiry::NoSnapshot)
        );
    }

    #[test]
    fn a_verb_that_leaves_the_tree_unchanged_never_renews() {
        let (tools, control, store) =
            tools_with_state(policy(&["invoke"], &[]), found(), Some(binding()));
        let result = tools.call(&act_call(node_request("invoke")), &Cancel::default());
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        assert_eq!(control.tree_reads.load(Ordering::SeqCst), 0);
        assert_eq!(store.expired.load(Ordering::SeqCst), 0);
        assert!(store.replacements.lock().unwrap().is_empty());
        assert!(result.action.unwrap().snapshot.is_none());
        assert!(result.bundle.evidence.is_empty());
    }

    fn dispatched_report(request: &ActionRequest) -> ActionReport {
        ActionReport {
            outcome: ActionOutcome::Done {
                rung: quiet_rung().into(),
                verified: false,
            },
            receipt: ActionReceipt {
                rung: quiet_rung().into(),
                mode: ActMode::Inline,
                target: request.target.clone(),
                dispatched: true,
                verified: false,
                observation: ActionObservation::default(),
                effects: ActionEffects::default(),
                issues: Vec::new(),
            },
        }
    }

    #[test]
    fn a_panel_scroll_renews_the_same_store_as_the_tool_path() {
        let (tools, control, store) =
            tools_with_state(policy(&["scroll"], &[]), found(), Some(binding()));
        let renewal = tools.action_renewal();
        let request = scroll_request();
        let mut report = dispatched_report(&request);
        // The panel's confirmed or authorized click runs the registry directly; it holds this
        // renewal so the old reference still expires and one new read is installed.
        renewal.renew_report(&request, &mut report, &[], ActMode::Inline);
        assert_eq!(control.tree_reads.load(Ordering::SeqCst), 1);
        assert_eq!(store.expired.load(Ordering::SeqCst), 1);
        assert_eq!(store.replacements.lock().unwrap().len(), 1);
        assert!(
            report.receipt.issues.is_empty(),
            "{:?}",
            report.receipt.issues
        );
        assert_eq!(
            store.resolve(&reference()),
            NodeResolution::Expired(Expiry::AnotherSnapshot)
        );
    }

    #[test]
    fn a_panel_open_menu_renews_the_same_store_as_the_tool_path() {
        let (tools, control, store) =
            tools_with_state(policy(&["open-menu"], &[]), found(), Some(binding()));
        *control.popup.lock().unwrap() = Some(menu_tree(driver::WindowId(8)));
        let renewal = tools.action_renewal();
        let request = node_request("open-menu");
        let mut report = dispatched_report(&request);
        renewal.renew_report(&request, &mut report, &[], ActMode::Inline);
        assert_eq!(control.popup_reads.load(Ordering::SeqCst), 1);
        assert_eq!(store.expired.load(Ordering::SeqCst), 0);
        assert_eq!(store.replacements.lock().unwrap().len(), 1);
        assert!(report.receipt.verified);
        assert!(report.receipt.effects.windows_changed);
        assert!(matches!(
            report.outcome,
            ActionOutcome::Done { verified: true, .. }
        ));
        assert_eq!(
            store.resolve(&reference()),
            NodeResolution::Expired(Expiry::AnotherSnapshot)
        );
    }

    #[test]
    fn a_panel_scroll_whose_renewal_fails_keeps_the_old_references_expired() {
        let (tools, control, store) =
            tools_with_state(policy(&["scroll"], &[]), found(), Some(binding()));
        control.tree_fails.store(true, Ordering::SeqCst);
        let renewal = tools.action_renewal();
        let request = scroll_request();
        let mut report = dispatched_report(&request);
        renewal.renew_report(&request, &mut report, &[], ActMode::Inline);
        assert_eq!(report.receipt.issues.len(), 1);
        assert_eq!(report.receipt.issues[0].kind, IssueKind::Downgraded);
        assert!(store.replacements.lock().unwrap().is_empty());
        assert_eq!(
            store.resolve(&reference()),
            NodeResolution::Expired(Expiry::NoSnapshot)
        );
    }

    #[test]
    fn a_renewal_refused_by_a_closed_gate_reads_nothing_and_leaves_the_references_expired() {
        let (tools, control, store) =
            tools_with_state(policy(&["scroll"], &[]), found(), Some(binding()));
        // The scroll itself passed the gate; the pause lands during the action, so only the
        // renewal read sees it.
        control.paused.store(true, Ordering::SeqCst);
        let renewal = tools.action_renewal();
        let request = scroll_request();
        let mut report = dispatched_report(&request);
        renewal.renew_report(&request, &mut report, &[], ActMode::Inline);
        assert_eq!(control.tree_reads.load(Ordering::SeqCst), 0);
        assert_eq!(store.expired.load(Ordering::SeqCst), 1);
        assert!(store.replacements.lock().unwrap().is_empty());
        assert_eq!(report.receipt.issues.len(), 1);
        assert_eq!(report.receipt.issues[0].kind, IssueKind::Downgraded);
        assert_eq!(
            store.resolve(&reference()),
            NodeResolution::Expired(Expiry::NoSnapshot)
        );
    }

    #[test]
    fn a_panel_report_that_ran_no_scroll_is_left_alone() {
        let (tools, control, store) =
            tools_with_state(policy(&["invoke", "scroll"], &[]), found(), Some(binding()));
        let renewal = tools.action_renewal();
        let invoke = node_request("invoke");
        let mut invoked = dispatched_report(&invoke);
        renewal.renew_report(&invoke, &mut invoked, &[], ActMode::Inline);
        let scroll = scroll_request();
        let mut unrun = dispatched_report(&scroll);
        unrun.receipt.dispatched = false;
        renewal.renew_report(&scroll, &mut unrun, &[], ActMode::Inline);
        assert_eq!(control.tree_reads.load(Ordering::SeqCst), 0);
        assert_eq!(store.expired.load(Ordering::SeqCst), 0);
        assert!(invoked.receipt.issues.is_empty() && unrun.receipt.issues.is_empty());
    }

    #[test]
    fn an_undeclared_scroll_is_refused_without_touching_the_store() {
        let resolution = NodeResolution::Found {
            snapshot: snapshot_with(vec![driver::NodeActionKind::Invoke]),
            node: NodeId("uia-rt:1.2".into()),
        };
        let (tools, control, store) =
            tools_with_state(policy(&["scroll"], &[]), resolution, Some(binding()));
        let result = tools.call(&act_call(scroll_request()), &Cancel::default());
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        assert_eq!(control.tree_reads.load(Ordering::SeqCst), 0);
        assert_eq!(store.expired.load(Ordering::SeqCst), 0);
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
    }

    fn scroll_to_request() -> ActionRequest {
        ActionRequest {
            verb: "scroll-to".into(),
            target: Some(ActionTarget::Node(reference())),
            args: serde_json::json!({
                "name": "Fixture target",
                "role": "ListItem",
                "direction": "down",
            }),
        }
    }

    fn named_list_item(name: &str, id: Option<&str>) -> driver::UiNode {
        driver::UiNode {
            role: driver::UiRole::ListItem,
            name: Some(name.into()),
            id: id.map(|id| NodeId(id.into())),
            enabled: true,
            ..driver::UiNode::default()
        }
    }

    fn tree_with(children: Vec<driver::UiNode>) -> driver::UiNode {
        driver::UiNode {
            role: driver::UiRole::Window,
            children,
            ..driver::UiNode::default()
        }
    }

    /// The renewed tree with the container `reference()` targets, so a scroll-to match can be
    /// scoped to it.
    fn tree_with_container(children: Vec<driver::UiNode>) -> driver::UiNode {
        driver::UiNode {
            role: driver::UiRole::List,
            id: Some(NodeId("uia-rt:1.2".into())),
            children,
            ..driver::UiNode::default()
        }
    }

    #[test]
    fn a_scroll_to_verifies_its_named_target_in_the_one_renewed_tree() {
        let (tools, control, store) =
            tools_with_state(policy(&["scroll-to"], &[]), found(), Some(binding()));
        *control.tree.lock().unwrap() =
            tree_with_container(vec![named_list_item("Fixture target", Some("uia-rt:2.15"))]);
        let result = tools.call(&act_call(scroll_to_request()), &Cancel::default());
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        let summary = result.action.expect("an act result carries a summary");
        assert!(summary.dispatched && summary.verified);
        assert!(summary.snapshot.is_some());
        assert_eq!(control.calls.load(Ordering::SeqCst), 1);
        assert_eq!(control.tree_reads.load(Ordering::SeqCst), 1);
        assert_eq!(store.expired.load(Ordering::SeqCst), 1);
        assert_eq!(
            store.resolve(&reference()),
            NodeResolution::Expired(Expiry::AnotherSnapshot)
        );
        let offer = tools.take_offer().expect("the panel records the action");
        assert!(matches!(
            offer.report.outcome,
            ActionOutcome::Done { verified: true, .. }
        ));
        assert_eq!(offer.report.receipt.observation.postcondition, Some(true));
    }

    #[test]
    fn a_scroll_to_verifies_the_padded_name_the_engine_trimmed() {
        let (tools, control, _) =
            tools_with_state(policy(&["scroll-to"], &[]), found(), Some(binding()));
        *control.tree.lock().unwrap() =
            tree_with_container(vec![named_list_item("Fixture target", Some("uia-rt:2.15"))]);
        let mut request = scroll_to_request();
        request.args = serde_json::json!({
            "name": " Fixture target ",
            "role": " ListItem ",
            "direction": "down",
        });
        let result = tools.call(&act_call(request), &Cancel::default());
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        assert!(result.action.unwrap().verified);
    }

    #[test]
    fn a_scroll_to_verifies_a_target_named_by_the_snapshot_prefix() {
        let (tools, control, _) =
            tools_with_state(policy(&["scroll-to"], &[]), found(), Some(binding()));
        let live = format!("{} tail", "中".repeat(driver::SNAPSHOT_NAME_CHARS + 40));
        let shown: String = live.chars().take(driver::SNAPSHOT_NAME_CHARS).collect();
        *control.tree.lock().unwrap() =
            tree_with_container(vec![named_list_item(&live, Some("uia-rt:2.15"))]);
        let mut request = scroll_to_request();
        request.args = serde_json::json!({
            "name": shown,
            "direction": "down",
        });
        let result = tools.call(&act_call(request), &Cancel::default());
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        assert!(result.action.unwrap().verified);
    }

    #[test]
    fn a_scroll_to_verifies_a_target_named_as_the_snapshot_escaped_it() {
        let (tools, control, _) =
            tools_with_state(policy(&["scroll-to"], &[]), found(), Some(binding()));
        *control.tree.lock().unwrap() =
            tree_with_container(vec![named_list_item("Say \"hi\"", Some("uia-rt:2.15"))]);
        let mut request = scroll_to_request();
        request.args = serde_json::json!({
            "name": "Say \\\"hi\\\"",
            "direction": "down",
        });
        let result = tools.call(&act_call(request), &Cancel::default());
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        assert!(result.action.unwrap().verified);
    }

    #[test]
    fn a_scroll_to_whose_target_is_absent_or_repeated_says_so_and_does_not_verify() {
        let (tools, control, _) =
            tools_with_state(policy(&["scroll-to"], &[]), found(), Some(binding()));
        *control.tree.lock().unwrap() =
            tree_with_container(vec![named_list_item("Something else", None)]);
        let result = tools.call(&act_call(scroll_to_request()), &Cancel::default());
        let summary = result.action.expect("an act result carries a summary");
        assert!(summary.dispatched);
        assert!(!summary.verified);
        assert_eq!(result.issues[0].kind, IssueKind::Expired);
        assert!(result.issues[0].message.contains("no node named"));
    }

    #[test]
    fn a_missing_scroll_to_target_is_expired_when_only_the_text_was_capped() {
        let request = scroll_to_request();
        let mut report = dispatched_report(&request);
        let renewed = Renewed {
            id: SnapshotId("snap-capped".into()),
            source: None,
            text: String::new(),
            truncated: true,
            walk_truncated: false,
            root: Some(tree_with_container(vec![named_list_item(
                "Something else",
                None,
            )])),
        };
        apply_scroll_to_match(&request, &mut report, &renewed);
        assert_eq!(report.receipt.issues[0].kind, IssueKind::Expired);
    }

    #[test]
    fn a_scroll_to_with_more_than_one_target_is_ambiguous_and_does_not_verify() {
        let (tools, control, _) =
            tools_with_state(policy(&["scroll-to"], &[]), found(), Some(binding()));
        *control.tree.lock().unwrap() = tree_with_container(vec![
            named_list_item("Fixture target", None),
            named_list_item("Fixture target", None),
        ]);
        let result = tools.call(&act_call(scroll_to_request()), &Cancel::default());
        let summary = result.action.expect("an act result carries a summary");
        assert!(summary.dispatched);
        assert!(!summary.verified);
        assert_eq!(result.issues[0].kind, IssueKind::Ambiguous);
    }

    #[test]
    fn a_scroll_to_match_outside_the_container_does_not_verify() {
        let (tools, control, _) =
            tools_with_state(policy(&["scroll-to"], &[]), found(), Some(binding()));
        *control.tree.lock().unwrap() = tree_with(vec![
            tree_with_container(vec![named_list_item("Something else", None)]),
            named_list_item("Fixture target", Some("uia-rt:3.1")),
        ]);
        let result = tools.call(&act_call(scroll_to_request()), &Cancel::default());
        let summary = result.action.expect("an act result carries a summary");
        assert!(summary.dispatched);
        assert!(!summary.verified);
        assert_eq!(result.issues[0].kind, IssueKind::Expired);
        assert!(result.issues[0].message.contains("no node named"));
    }

    #[test]
    fn a_scroll_to_whose_container_is_gone_does_not_verify() {
        let (tools, control, _) =
            tools_with_state(policy(&["scroll-to"], &[]), found(), Some(binding()));
        *control.tree.lock().unwrap() =
            tree_with(vec![named_list_item("Fixture target", Some("uia-rt:3.1"))]);
        let result = tools.call(&act_call(scroll_to_request()), &Cancel::default());
        let summary = result.action.expect("an act result carries a summary");
        assert!(summary.dispatched);
        assert!(!summary.verified);
        assert_eq!(result.issues[0].kind, IssueKind::Downgraded);
        assert!(result.issues[0].message.contains("container"));
    }

    #[test]
    fn a_scroll_to_does_not_verify_the_container_itself() {
        let (tools, control, _) =
            tools_with_state(policy(&["scroll-to"], &[]), found(), Some(binding()));
        let mut container = tree_with_container(vec![named_list_item("Something else", None)]);
        container.name = Some("Fixture target".into());
        *control.tree.lock().unwrap() = tree_with(vec![container]);
        let mut request = scroll_to_request();
        request.args = serde_json::json!({
            "name": "Fixture target",
            "direction": "down",
        });
        let result = tools.call(&act_call(request), &Cancel::default());
        let summary = result.action.expect("an act result carries a summary");
        assert!(summary.dispatched);
        assert!(!summary.verified);
        assert_eq!(result.issues[0].kind, IssueKind::Expired);
    }

    #[test]
    fn a_scroll_to_needs_the_container_to_advertise_scroll() {
        let resolution = NodeResolution::Found {
            snapshot: snapshot_with(vec![driver::NodeActionKind::Invoke]),
            node: NodeId("uia-rt:1.2".into()),
        };
        let (tools, control, store) =
            tools_with_state(policy(&["scroll-to"], &[]), resolution, Some(binding()));
        let result = tools.call(&act_call(scroll_to_request()), &Cancel::default());
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        assert_eq!(control.tree_reads.load(Ordering::SeqCst), 0);
        assert_eq!(store.expired.load(Ordering::SeqCst), 0);
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(result.issues[0].message.contains("`scroll`"));
    }

    #[test]
    fn a_panel_scroll_to_verifies_the_same_target_as_the_tool_path() {
        let (tools, control, _) =
            tools_with_state(policy(&["scroll-to"], &[]), found(), Some(binding()));
        *control.tree.lock().unwrap() =
            tree_with_container(vec![named_list_item("Fixture target", Some("uia-rt:2.15"))]);
        let renewal = tools.action_renewal();
        let request = scroll_to_request();
        let mut report = dispatched_report(&request);
        renewal.renew_report(&request, &mut report, &[], ActMode::Inline);
        assert!(
            report.receipt.issues.is_empty(),
            "{:?}",
            report.receipt.issues
        );
        assert!(report.receipt.verified);
        assert_eq!(report.receipt.observation.postcondition, Some(true));
        assert!(matches!(
            report.outcome,
            ActionOutcome::Done { verified: true, .. }
        ));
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

    #[test]
    fn a_type_is_refused_before_the_driver_when_the_node_does_not_advertise_text() {
        let (tools, control) = tools(
            policy(&["type"], &[]),
            found_in(snapshot_with(vec![driver::NodeActionKind::Invoke])),
        );
        let result = tools.call(&act_call(type_request("hello")), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(result.issues[0].message.contains("type"));
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_platform_without_input_synthesis_answers_before_the_card() {
        let (tools, control, _) = tools_with_state(
            policy(&["type"], &[]),
            found_in(text_snapshot(Some(""), false)),
            Some(binding()),
        );
        control.input_supported.store(false, Ordering::SeqCst);
        let result = tools.call(&act_call(type_request("hello")), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(result.issues[0].message.contains("type"));
        // The refusal is recorded, but it is not a card: nothing asks the user to authorize it.
        let offer = tools.take_offer().expect("the panel records the refusal");
        assert!(matches!(
            offer.report.outcome,
            ActionOutcome::NotDone(ref issue) if issue.kind == IssueKind::Unsupported
        ));
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_type_without_a_bounded_text_is_refused_before_the_card() {
        let oversized = "x".repeat(driver::MAX_INPUT_TEXT_CHARS + 1);
        for args in [
            serde_json::json!({}),
            serde_json::json!({ "text": "" }),
            serde_json::json!({ "text": oversized }),
            serde_json::json!({ "text": "a\0b" }),
        ] {
            let (tools, control, _) = tools_with_state(
                policy(&["type"], &[]),
                found_in(text_snapshot(Some(""), false)),
                Some(binding()),
            );
            let mut request = type_request("hello");
            request.args = args;
            let result = tools.call(&act_call(request), &Cancel::default());
            assert_eq!(result.issues[0].kind, IssueKind::Failed);
            assert!(
                !result.issues[0].message.contains("xxxx"),
                "the message carries no text"
            );
            // The refusal is recorded but is not a card, and nothing reached the driver.
            let offer = tools.take_offer().expect("the refusal is recorded");
            assert!(matches!(
                offer.report.outcome,
                ActionOutcome::NotDone(ref issue) if issue.kind == IssueKind::Failed
            ));
            assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn a_type_needs_a_confirmation_then_focuses_and_reports_its_effects() {
        let (tools, control, _) = tools_with_state(
            policy(&["type"], &[]),
            found_in(text_snapshot(Some(""), false)),
            Some(binding()),
        );
        *control.type_result.lock().unwrap() = Some(driver::NodeActionResult {
            dispatched: true,
            observed_value: Some("hello".into()),
            value_before: Some(String::new()),
            state: driver::NodeState {
                value: Some("hello".into()),
                ..driver::NodeState::default()
            },
            observation: driver::NodeObservation {
                target_present: Some(true),
                window_exists: Some(true),
                focused: Some(true),
                ..driver::NodeObservation::default()
            },
            clipboard: None,
        });

        let first = tools.call(&act_call(type_request("hello")), &Cancel::default());
        let summary = first
            .action
            .clone()
            .expect("an act result carries a summary");
        // Even with a grant, the input verb asks the user every time; nothing ran yet.
        assert!(summary.needs_confirmation);
        assert!(!summary.dispatched);
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        assert!(!serde_json::to_string(&summary).unwrap().contains("hello"));

        let offer = tools.take_offer().expect("the confirmation is offered");
        assert!(offer.irreversible);
        let ActionOutcome::NeedsConfirmation(ticket) = &offer.report.outcome else {
            panic!("the offer must carry a confirmation ticket");
        };
        let report =
            tools
                .engines()
                .invoke_confirmed(&offer.request, &offer.app, offer.mode, ticket);
        assert!(matches!(
            report.outcome,
            ActionOutcome::Done { verified: true, .. }
        ));
        assert!(report.receipt.dispatched);
        assert!(report.receipt.effects.focus_changed);
        assert!(report.receipt.effects.text_changed);
        assert!(!report.receipt.effects.clipboard_changed);
        assert_eq!(
            control.typed.lock().unwrap().as_slice(),
            ["hello".to_string()]
        );
        assert_eq!(control.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_paste_without_a_bounded_text_is_refused_before_the_card() {
        let oversized = "x".repeat(driver::MAX_INPUT_TEXT_CHARS + 1);
        for args in [
            serde_json::json!({}),
            serde_json::json!({ "text": "" }),
            serde_json::json!({ "text": oversized }),
            serde_json::json!({ "text": "a\0b" }),
        ] {
            let (tools, control, _) = tools_with_state(
                policy(&["paste"], &[]),
                found_in(text_snapshot(Some(""), false)),
                Some(binding()),
            );
            let mut request = paste_request("hello");
            request.args = args;
            let result = tools.call(&act_call(request), &Cancel::default());
            assert_eq!(result.issues[0].kind, IssueKind::Failed);
            assert!(result.issues[0].message.contains("paste"));
            assert!(
                !result.issues[0].message.contains("xxxx"),
                "the message carries no text"
            );
            // The refusal is recorded, but it is not a card and nothing reached the driver.
            let offer = tools.take_offer().expect("the refusal is recorded");
            assert!(matches!(
                offer.report.outcome,
                ActionOutcome::NotDone(ref issue) if issue.kind == IssueKind::Failed
            ));
            assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn a_paste_needs_a_confirmation_then_reports_its_clipboard_effect() {
        let (tools, control, _) = tools_with_state(
            policy(&["paste"], &[]),
            found_in(text_snapshot(Some(""), false)),
            Some(binding()),
        );
        *control.type_result.lock().unwrap() = Some(driver::NodeActionResult {
            dispatched: true,
            observed_value: Some("hello".into()),
            value_before: Some(String::new()),
            state: driver::NodeState {
                value: Some("hello".into()),
                ..driver::NodeState::default()
            },
            observation: driver::NodeObservation {
                target_present: Some(true),
                window_exists: Some(true),
                focused: Some(true),
                ..driver::NodeObservation::default()
            },
            clipboard: Some(driver::ClipboardOutcome {
                changed: true,
                restored: Some(true),
                left_for_target: false,
            }),
        });

        let first = tools.call(&act_call(paste_request("hello")), &Cancel::default());
        let summary = first
            .action
            .clone()
            .expect("an act result carries a summary");
        assert!(summary.needs_confirmation);
        assert!(!summary.dispatched);
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        assert!(!serde_json::to_string(&summary).unwrap().contains("hello"));

        let offer = tools.take_offer().expect("the confirmation is offered");
        assert!(offer.irreversible);
        let ActionOutcome::NeedsConfirmation(ticket) = &offer.report.outcome else {
            panic!("the offer must carry a confirmation ticket");
        };
        let report =
            tools
                .engines()
                .invoke_confirmed(&offer.request, &offer.app, offer.mode, ticket);
        assert!(matches!(
            report.outcome,
            ActionOutcome::Done { verified: true, .. }
        ));
        assert!(report.receipt.effects.clipboard_changed);
        assert!(report.receipt.effects.text_changed);
        assert_eq!(
            control.typed.lock().unwrap().as_slice(),
            ["hello".to_string()]
        );
        assert_eq!(control.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_key_outside_the_allowlist_is_refused_before_the_card() {
        for args in [
            serde_json::json!({}),
            serde_json::json!({ "key": "ctrl+a" }),
            serde_json::json!({ "key": "f1" }),
            serde_json::json!({ "key": "a" }),
        ] {
            let (tools, control, _) = tools_with_state(
                policy(&["key"], &[]),
                found_in(text_snapshot(Some(""), false)),
                Some(binding()),
            );
            let mut request = key_request("tab");
            request.args = args;
            let result = tools.call(&act_call(request), &Cancel::default());
            assert_eq!(result.issues[0].kind, IssueKind::Failed);
            assert!(result.issues[0].message.contains("key"));
            // The refusal is recorded, but it is not a card and nothing reached the driver.
            let offer = tools.take_offer().expect("the refusal is recorded");
            assert!(matches!(
                offer.report.outcome,
                ActionOutcome::NotDone(ref issue) if issue.kind == IssueKind::Failed
            ));
            assert_eq!(control.calls.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn a_key_needs_a_confirmation_then_dispatches_after_it() {
        let (tools, control, _) = tools_with_state(
            policy(&["key"], &[]),
            found_in(text_snapshot(Some(""), false)),
            Some(binding()),
        );

        let first = tools.call(&act_call(key_request("tab")), &Cancel::default());
        let summary = first
            .action
            .clone()
            .expect("an act result carries a summary");
        // Even with a grant, the input verb asks the user every time; nothing ran yet.
        assert!(summary.needs_confirmation);
        assert!(!summary.dispatched);
        assert_eq!(control.calls.load(Ordering::SeqCst), 0);

        let offer = tools.take_offer().expect("the confirmation is offered");
        assert!(offer.irreversible);
        let ActionOutcome::NeedsConfirmation(ticket) = &offer.report.outcome else {
            panic!("the offer must carry a confirmation ticket");
        };
        let report =
            tools
                .engines()
                .invoke_confirmed(&offer.request, &offer.app, offer.mode, ticket);
        // A key has no generic postcondition, so the receipt reports the dispatch without
        // claiming the application acted on it.
        assert!(matches!(
            report.outcome,
            ActionOutcome::Done {
                verified: false,
                ..
            }
        ));
        assert!(report.receipt.dispatched);
        assert!(!report.receipt.effects.text_changed);
        assert_eq!(
            control.keys.lock().unwrap().as_slice(),
            [driver::NodeKey::Tab]
        );
        assert!(control.typed.lock().unwrap().is_empty());
        assert_eq!(control.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_type_that_leaves_the_value_unchanged_is_not_verified() {
        let (tools, control, _) = tools_with_state(
            policy(&["type"], &[]),
            found_in(text_snapshot(Some("same"), true)),
            Some(binding()),
        );
        *control.type_result.lock().unwrap() = Some(driver::NodeActionResult {
            dispatched: true,
            observed_value: Some("same".into()),
            value_before: Some("same".into()),
            state: driver::NodeState {
                value: Some("same".into()),
                ..driver::NodeState::default()
            },
            observation: driver::NodeObservation {
                target_present: Some(true),
                window_exists: Some(true),
                focused: Some(true),
                ..driver::NodeObservation::default()
            },
            clipboard: None,
        });
        let offer = {
            tools.call(&act_call(type_request("x")), &Cancel::default());
            tools.take_offer().expect("the confirmation is offered")
        };
        let ActionOutcome::NeedsConfirmation(ticket) = &offer.report.outcome else {
            panic!("the offer must carry a confirmation ticket");
        };
        let report =
            tools
                .engines()
                .invoke_confirmed(&offer.request, &offer.app, offer.mode, ticket);
        assert!(report.receipt.dispatched);
        assert!(matches!(
            report.outcome,
            ActionOutcome::Done {
                verified: false,
                ..
            }
        ));
        assert!(!report.receipt.effects.text_changed);
        assert!(!report.receipt.effects.focus_changed);
    }
}
