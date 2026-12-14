//! The facade: everything other crates may use from `engines`.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::SystemTime;

use contracts::{
    ActMode, ActionBatchReport, ActionEffects, ActionObservation, ActionOutcome, ActionReceipt,
    ActionReport, ActionRequest, ActionTarget, ConfirmTicket, Issue, IssueKind, NodeVerb,
    TraceEvent,
};
use driver::{
    ExpandedState, NodeAction, NodeActionRequest, NodeExpectation, NodeResolution, NodeState,
    OsDriver, ScrollDirection, SnapshotResolver,
};
use guard::api::{AuthorizationScope, Guard, GuardVerdict, Subject};

/// The most characters one input verb sends. Input is injected one keystroke per unit, so a
/// bound keeps a mangled request from holding the desktop for an unbounded interval; it is the
/// driver's read window, so a request this engine accepts can be verified.
const MAX_TYPE_TEXT_CHARS: usize = driver::MAX_INPUT_TEXT_CHARS;

/// An engine the Tweaker can act through: one rung of its ladder.
pub trait ActionEngine: Send + Sync {
    fn name(&self) -> &str;

    fn invoke(&self, request: &ActionRequest, mode: ActMode) -> ActionReport;
}

/// The quiet accessibility rung (P6): acts on a node of the current snapshot through the OS
/// accessibility patterns (UI Automation on Windows, AX on macOS). A verb it does not handle stays
/// `Unsupported` so the ladder can fall through; otherwise it resolves the reference, so an expired
/// or ambiguous one is refused instead of mapped by position. The rung never moves the pointer;
/// `type` and `paste` are the input verbs that change focus and send text, run only inline, and
/// both go through their own confirmation. Verification is the verb's postcondition over the
/// target-only observation the driver returned: a `set-value` needs the re-read value below the
/// cap, an input verb's unchanged pair of reads disproves and a changed pair verifies only when it
/// contains the requested text, and `invoke` has no generic postcondition and is never verified.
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

    /// The verb's postcondition over what the driver observed. `None` means the verb has no
    /// generic postcondition (`invoke`) or the observation could not decide one; only
    /// `Some(true)` verifies. A toggle flip needs both sides known, and a value at the read cap
    /// proves nothing, so neither is guessed.
    fn postcondition(
        request: &ActionRequest,
        before: Option<&NodeState>,
        after: &NodeState,
        before_value: Option<&str>,
        observed_value: Option<&str>,
    ) -> Option<bool> {
        match NodeVerb::parse(&request.verb)? {
            NodeVerb::Invoke => None,
            NodeVerb::SetValue => {
                let requested = request.args.get("value").and_then(|value| value.as_str())?;
                let observed = observed_value?;
                // A read at the cap may be a prefix of a longer stored value, so equality with a
                // matching prefix is undecidable; a differing prefix already disproves it.
                if observed.chars().count() >= driver::ACTION_VALUE_READ_CAP {
                    (!requested.starts_with(observed)).then_some(false)
                } else {
                    Some(observed == requested)
                }
            }
            NodeVerb::Toggle => Some(before?.toggled? != after.toggled?),
            NodeVerb::Select => after.selected,
            NodeVerb::Expand => after
                .expanded
                .map(|state| state != ExpandedState::Collapsed),
            NodeVerb::Collapse => after
                .expanded
                .map(|state| state == ExpandedState::Collapsed),
            // A scroll has no generic postcondition: the viewport moved or the provider refused,
            // and neither is a state the target reports back. A scroll-to target is verified by
            // finding it in the renewed snapshot, which the handler does, not here.
            NodeVerb::Scroll | NodeVerb::ScrollTo => None,
            // The menu window is the postcondition, and the handler reads it.
            NodeVerb::OpenMenu => None,
            // A key has no generic postcondition: what Enter or Tab means belongs to the app,
            // and the receipt reports the dispatch rather than guessing an effect.
            NodeVerb::Key => None,
            // A type is verified only by the driver's own read of the value immediately before
            // and after the keys: a snapshot omits an empty value, so its before side cannot
            // tell an empty field from an unreadable one. An unreadable side leaves it
            // undecided, never guessed. A differing read proves a change; only a new occurrence
            // of the typed string proves the text landed, and an equal pair disproves a change
            // only when both reads are complete, because a read at the cap may stop before the
            // typed text.
            NodeVerb::Type | NodeVerb::Paste => {
                let typed = request.args.get("text").and_then(|text| text.as_str())?;
                let before = before_value?;
                let after = observed_value?;
                if after == before {
                    // Equal reads at the cap may hide a change past the read window.
                    if before.chars().count() >= driver::MAX_INPUT_TEXT_CHARS {
                        None
                    } else {
                        Some(false)
                    }
                } else if after.matches(typed).count() > before.matches(typed).count() {
                    // A new occurrence of the typed string is present: the common insert and
                    // the selection-replacing type both verify this way. Text the field already
                    // held does not verify a type that only partially landed.
                    Some(true)
                } else {
                    // Changed, but not by the requested text: an input filter, a length cap or
                    // an input method may have shortened or transformed it. Undecided, never a
                    // claim that the text landed.
                    None
                }
            }
        }
    }

    /// The bounded string an input verb sends, or the note refusing it. No part of the text
    /// enters a message or an issue.
    fn input_text(verb: NodeVerb, request: &ActionRequest) -> Result<String, Issue> {
        let text = request
            .args
            .get("text")
            .and_then(|text| text.as_str())
            .filter(|text| !text.is_empty())
            .ok_or_else(|| {
                Issue::new(
                    IssueKind::Failed,
                    format!("{} needs a non-empty string `text` argument", verb.as_str()),
                )
            })?;
        if text.chars().count() > MAX_TYPE_TEXT_CHARS {
            return Err(Issue::new(
                IssueKind::Failed,
                format!(
                    "{} accepts at most {MAX_TYPE_TEXT_CHARS} characters; nothing was sent",
                    verb.as_str()
                ),
            ));
        }
        // Neither a NUL keystroke nor a NUL-terminated clipboard text can carry U+0000.
        if text.contains('\0') {
            return Err(Issue::new(
                IssueKind::Failed,
                format!("{} refuses a NUL character in `text`", verb.as_str()),
            ));
        }
        Ok(text.to_string())
    }

    /// The action a verb names, or the note saying this rung does not handle it.
    fn node_action(request: &ActionRequest) -> Result<NodeAction, Issue> {
        let Some(verb) = NodeVerb::parse(&request.verb) else {
            return Err(Issue::new(
                IssueKind::Unsupported,
                format!("the quiet engine does not handle `{}`", request.verb),
            ));
        };
        match verb {
            // A menu button is pressed through the same invoke pattern; the runtime then reads
            // the popup window it opened.
            NodeVerb::Invoke | NodeVerb::OpenMenu => Ok(NodeAction::Invoke),
            NodeVerb::SetValue => request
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
            NodeVerb::Toggle => Ok(NodeAction::Toggle),
            NodeVerb::Select => Ok(NodeAction::Select),
            NodeVerb::Expand => Ok(NodeAction::Expand),
            NodeVerb::Collapse => Ok(NodeAction::Collapse),
            NodeVerb::Scroll => request
                .args
                .get("direction")
                .and_then(|direction| direction.as_str())
                .and_then(ScrollDirection::parse)
                .map(NodeAction::Scroll)
                .ok_or_else(|| {
                    Issue::new(
                        IssueKind::Failed,
                        "scroll needs a `direction` of up, down, left or right",
                    )
                }),
            NodeVerb::Type => Self::input_text(NodeVerb::Type, request).map(NodeAction::Type),
            NodeVerb::Paste => Self::input_text(NodeVerb::Paste, request).map(NodeAction::Paste),
            NodeVerb::Key => request
                .args
                .get("key")
                .and_then(|key| key.as_str())
                .and_then(driver::NodeKey::parse)
                .map(NodeAction::Key)
                .ok_or_else(|| {
                    Issue::new(
                        IssueKind::Failed,
                        "key needs one of enter, escape, tab, backspace, up, down, left or right",
                    )
                }),
            NodeVerb::ScrollTo => {
                let name = request
                    .args
                    .get("name")
                    .and_then(|name| name.as_str())
                    .map(str::trim)
                    .filter(|name| !name.is_empty());
                let Some(name) = name else {
                    return Err(Issue::new(
                        IssueKind::Failed,
                        "scroll-to needs a non-empty `name` of the node to bring into view",
                    ));
                };
                let role = match request.args.get("role") {
                    None => None,
                    Some(role) => {
                        let Some(role) = role.as_str().map(str::trim).filter(|r| !r.is_empty())
                        else {
                            return Err(Issue::new(
                                IssueKind::Failed,
                                "scroll-to's `role` must be a non-empty string when given",
                            ));
                        };
                        Some(role.to_string())
                    }
                };
                let direction = request
                    .args
                    .get("direction")
                    .and_then(|direction| direction.as_str())
                    .and_then(ScrollDirection::parse)
                    .ok_or_else(|| {
                        Issue::new(
                            IssueKind::Failed,
                            "scroll-to needs a `direction` of up, down, left or right",
                        )
                    })?;
                Ok(NodeAction::ScrollTo {
                    name: name.to_string(),
                    role,
                    direction,
                })
            }
        }
    }
}

/// Checks the verb's required arguments without a snapshot or a dispatch. The runtime uses it
/// before it offers a batch card, so a step that could never run refuses the whole preview; the
/// engine applies the same rules when it dispatches. Issues name the argument in the engine's
/// own words and never carry its value.
pub fn check_action_args(request: &ActionRequest) -> Result<(), Issue> {
    QuietNodeEngine::node_action(request).map(|_| ())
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
                observation: ActionObservation::default(),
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
        // Typing reaches the real keyboard focus, which only exists in the user's foreground
        // window; a background write would have no focused element to land in.
        if matches!(
            NodeVerb::parse(&request.verb),
            Some(NodeVerb::Type | NodeVerb::Paste | NodeVerb::Key)
        ) && mode != ActMode::Inline
        {
            return not_done(Issue::new(
                IssueKind::Unsupported,
                "input verbs run only inline, in the foreground window",
            ));
        }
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
        // The snapshot's state for the target is the "before" a flip compares against; it was
        // already read under the capture, so this adds no provider call. Its focus flag is the
        // other half of the receipt's focus comparison.
        let before_node = snapshot.node(&node);
        let before = before_node.map(|node| node.state.clone());
        let before_focused = before_node.map(|node| node.focused);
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
            // A background decision is made without the window in front, so the driver must
            // confirm the target still matches what this snapshot recorded before it acts.
            expected: if mode == ActMode::Background {
                Some(NodeExpectation {
                    role: before_node.map(|node| node.role).unwrap_or_default(),
                    enabled: before_node.is_some_and(|node| node.enabled),
                    state: before.clone().unwrap_or_default(),
                })
            } else {
                None
            },
            expected_started_at: snapshot.started_at,
            background: mode == ActMode::Background,
        };
        match self.driver.act_on_node(&node_request) {
            Err(error) => not_done(error.issue()),
            Ok(result) => {
                let postcondition = Self::postcondition(
                    request,
                    before.as_ref(),
                    &result.state,
                    result.value_before.as_deref(),
                    result.observed_value.as_deref(),
                );
                let verified = postcondition == Some(true);
                let observation = ActionObservation {
                    target_present: result.observation.target_present,
                    window_exists: result.observation.window_exists,
                    focused: result.observation.focused,
                    value_now: result.observed_value.clone(),
                    postcondition,
                };
                let mut effects = ActionEffects::default();
                // Focus is claimed only when both sides were read and differ; a quiet action
                // that was not observed changing focus says so by staying false.
                if let (Some(before), Some(after)) = (before_focused, result.observation.focused) {
                    effects.focus_changed = before != after;
                }
                // Only a text write proves the text changed; a state verb must not claim it just
                // because its postcondition held.
                if verified
                    && matches!(
                        &action,
                        NodeAction::SetValue(_) | NodeAction::Type(_) | NodeAction::Paste(_)
                    )
                {
                    effects.text_changed = true;
                }
                let mut issues = Vec::new();
                if let Some(clipboard) = &result.clipboard {
                    effects.clipboard_changed = clipboard.changed;
                    // The paste completed, but the user's clipboard did not come back. Naming it
                    // as an issue keeps the receipt honest without undoing the action.
                    if clipboard.restored == Some(false) {
                        issues.push(Issue::new(
                            IssueKind::Failed,
                            if clipboard.left_for_target {
                                "the target had not read the pasted text yet, so the clipboard \
                                 was left holding it rather than restored under the target"
                            } else {
                                "the clipboard could not be restored to its previous content"
                            },
                        ));
                    }
                }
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
                        observation,
                        effects,
                        issues,
                    },
                }
            }
        }
    }
}

/// The quiet rung's name on this platform, shared by the ladder and its receipts.
pub const fn quiet_rung() -> &'static str {
    if cfg!(target_os = "windows") {
        "uia"
    } else {
        "ax"
    }
}

/// The engine registry. It holds the ladder's rungs in order and gives the first rung that
/// answers the request the call; a rung that does not handle a target or verb returns
/// `Unsupported` and the next rung is tried. Any other outcome is final: a refusal is never
/// silently escalated to another engine. Every invoke passes Guard first (P6, ADR-0004): the
/// registry is the only writer of actions, so no caller can skip the policy gate.
pub struct Engines {
    guard: Arc<Guard>,
    engines: Vec<Box<dyn ActionEngine>>,
}

impl Engines {
    pub fn new(guard: Arc<Guard>, engines: Vec<Box<dyn ActionEngine>>) -> Self {
        Self { guard, engines }
    }

    /// The model-facing invoke: Guard decides, the will-act line is audited, the ladder runs and
    /// the result is recorded. A refusal or an unwritable audit never reaches an engine.
    pub fn invoke(&self, request: &ActionRequest, app: &str, mode: ActMode) -> ActionReport {
        match self.guard.check(Subject::Action { request, app, mode }) {
            Ok(GuardVerdict::Allow) => self.run(request, app, mode),
            Ok(GuardVerdict::NeedsConfirmation(ticket)) => ActionReport {
                outcome: ActionOutcome::NeedsConfirmation(ticket),
                receipt: receipt(request, mode, ""),
            },
            Ok(GuardVerdict::NeedsAuthorization) => ActionReport {
                outcome: ActionOutcome::NeedsAuthorization,
                receipt: receipt(request, mode, ""),
            },
            Err(issue) => not_done(request, mode, issue),
        }
    }

    /// The effective per-run action limit from the active policy, capped by the contract.
    pub fn actions_per_run(&self) -> u32 {
        self.guard.policy().actions_per_run()
    }

    /// The model-facing batch invoke. Guard checks every step and asks for the batch's one
    /// confirmation; nothing runs until the panel confirms the preview. A failed step ends the
    /// call with the steps after it unrun and counted in `remaining`.
    pub fn invoke_batch(
        &self,
        requests: &[ActionRequest],
        app: &str,
        mode: ActMode,
    ) -> ActionBatchReport {
        match self.guard.check(Subject::Batch {
            requests,
            app,
            mode,
        }) {
            Ok(GuardVerdict::Allow) => self.run_batch(requests, app, mode, &mut |_, _| Ok(())),
            Ok(GuardVerdict::NeedsConfirmation(ticket)) => {
                batch_waiting(ActionOutcome::NeedsConfirmation(ticket), requests)
            }
            Ok(GuardVerdict::NeedsAuthorization) => {
                batch_waiting(ActionOutcome::NeedsAuthorization, requests)
            }
            Err(issue) => ActionBatchReport {
                outcome: ActionOutcome::NotDone(issue),
                reports: Vec::new(),
                remaining: requests.len() as u32,
            },
        }
    }

    /// The UI-only batch retry after the user confirmed the card. The batch ticket is consumed
    /// once; each executed step spends its own budget.
    pub fn invoke_batch_confirmed(
        &self,
        requests: &[ActionRequest],
        app: &str,
        mode: ActMode,
        ticket: &ConfirmTicket,
    ) -> ActionBatchReport {
        self.invoke_batch_confirmed_with(requests, app, mode, ticket, &mut |_, _| Ok(()))
    }

    /// [`Self::invoke_batch_confirmed`] with a hook that runs immediately before each step. The
    /// panel samples the popup baseline through it, so an earlier step that opens a popup is
    /// already visible when the last step's open-menu baseline is taken. A hook failure stops the
    /// batch at that step before any of its budget is spent.
    pub fn invoke_batch_confirmed_with(
        &self,
        requests: &[ActionRequest],
        app: &str,
        mode: ActMode,
        ticket: &ConfirmTicket,
        before_step: &mut dyn FnMut(usize, &ActionRequest) -> Result<(), Issue>,
    ) -> ActionBatchReport {
        match self.guard.check_confirmed(
            Subject::Batch {
                requests,
                app,
                mode,
            },
            ticket,
        ) {
            Ok(GuardVerdict::Allow) => self.run_batch(requests, app, mode, before_step),
            Ok(_) => ActionBatchReport {
                outcome: ActionOutcome::NotDone(Issue::new(
                    IssueKind::Failed,
                    "a confirmed batch cannot itself need confirmation",
                )),
                reports: Vec::new(),
                remaining: requests.len() as u32,
            },
            Err(issue) => ActionBatchReport {
                outcome: ActionOutcome::NotDone(issue),
                reports: Vec::new(),
                remaining: requests.len() as u32,
            },
        }
    }

    /// The UI-only path behind the batch's authorization card: one click grants every verb the
    /// preview names, then runs the batch. The click also consumes the batch's confirmation in
    /// the same call: the preview the user answered is the run's confirmation, so no scope leaves
    /// a card that cannot run. A standing grant still never confirms a later batch by itself.
    pub fn invoke_batch_authorized(
        &self,
        requests: &[ActionRequest],
        app: &str,
        mode: ActMode,
        scope: AuthorizationScope,
    ) -> ActionBatchReport {
        self.invoke_batch_authorized_in(requests, app, mode, scope, self.guard.session_generation())
    }

    /// [`Self::invoke_batch_authorized`] for a card offered in conversation `generation`.
    pub fn invoke_batch_authorized_in(
        &self,
        requests: &[ActionRequest],
        app: &str,
        mode: ActMode,
        scope: AuthorizationScope,
        generation: u64,
    ) -> ActionBatchReport {
        self.invoke_batch_authorized_in_with(requests, app, mode, scope, generation, &mut |_, _| {
            Ok(())
        })
    }

    /// [`Self::invoke_batch_authorized_in`] with the per-step hook of
    /// [`Self::invoke_batch_confirmed_with`].
    pub fn invoke_batch_authorized_in_with(
        &self,
        requests: &[ActionRequest],
        app: &str,
        mode: ActMode,
        scope: AuthorizationScope,
        generation: u64,
        before_step: &mut dyn FnMut(usize, &ActionRequest) -> Result<(), Issue>,
    ) -> ActionBatchReport {
        let verbs: Vec<String> = requests
            .iter()
            .map(|request| request.verb.clone())
            .collect();
        match self
            .guard
            .authorize_verbs_in(app, &verbs, mode, scope, generation)
        {
            Ok(_grant) => {
                let batch = self.invoke_batch(requests, app, mode);
                match &batch.outcome {
                    // Either scope's click is the whole decision for the preview it answered;
                    // leaving the ticket for a second card would strand an "always" click. A
                    // standing grant still never confirms an irreversible step on its own.
                    ActionOutcome::NeedsConfirmation(ticket)
                        if scope == AuthorizationScope::Session
                            || !requests
                                .iter()
                                .any(|request| self.is_irreversible(&request.verb)) =>
                    {
                        self.invoke_batch_confirmed_with(requests, app, mode, ticket, before_step)
                    }
                    _ => batch,
                }
            }
            Err(issue) => ActionBatchReport {
                outcome: ActionOutcome::NotDone(issue),
                reports: Vec::new(),
                remaining: requests.len() as u32,
            },
        }
    }

    /// Runs a confirmed batch. Each step spends its budget, writes its own will-run and result
    /// audit lines, and is dispatched through the same ladder a single action uses. The first
    /// step that is refused or not done stops the batch.
    fn run_batch(
        &self,
        requests: &[ActionRequest],
        app: &str,
        mode: ActMode,
        before_step: &mut dyn FnMut(usize, &ActionRequest) -> Result<(), Issue>,
    ) -> ActionBatchReport {
        let mut reports: Vec<ActionReport> = Vec::with_capacity(requests.len());
        for (index, request) in requests.iter().enumerate() {
            // The hook runs first: a refused sample stops the step before any of its budget is
            // spent, and it sees the state the earlier steps left.
            if let Err(issue) = before_step(index, request) {
                return batch_stopped(reports, index, requests.len(), index, issue);
            }
            // Spend the step's share before dispatch; a revoke or an exhausted budget after the
            // card was confirmed stops the batch here instead of spending through it.
            if let Err(issue) = self.guard.spend_batch_step(request, app, mode) {
                return batch_stopped(reports, index, requests.len(), index, issue);
            }
            if let Err(issue) = self.guard.preflight(&audit_event(request, app, mode, None)) {
                return batch_stopped(reports, index, requests.len(), index, issue);
            }
            let mut report = self.dispatch(request, mode);
            if let Err(issue) = self
                .guard
                .record(&audit_event(request, app, mode, Some(&report)))
            {
                report.receipt.issues.push(Issue::new(
                    IssueKind::Downgraded,
                    format!(
                        "the action ran, but its result audit line could not be written: {}",
                        issue.message
                    ),
                ));
            }
            let done = matches!(report.outcome, ActionOutcome::Done { .. });
            let failure = match &report.outcome {
                ActionOutcome::NotDone(issue) => Some(issue.clone()),
                _ => None,
            };
            reports.push(report);
            if !done {
                let issue = failure
                    .unwrap_or_else(|| Issue::new(IssueKind::Failed, "the step did not complete"));
                return batch_stopped(reports, index, requests.len(), index + 1, issue);
            }
        }
        let verified = reports.iter().all(|report| report.receipt.verified);
        ActionBatchReport {
            outcome: ActionOutcome::Done {
                rung: "batch".into(),
                verified,
            },
            reports,
            remaining: 0,
        }
    }

    /// Records the runtime's post-action verdict when an action is verified after [`Self::invoke`]
    /// returned, as a scroll-to is by the renewed snapshot. The result line keeps what the engine
    /// observed at dispatch; this line states the final verification, so the log and the summary
    /// agree. It carries no target or arguments, like every audit line.
    pub fn record_verification(
        &self,
        request: &ActionRequest,
        app: &str,
        mode: ActMode,
    ) -> Result<(), Issue> {
        let mode = match mode {
            ActMode::Inline => "inline",
            ActMode::Background => "background",
        };
        let message = sanitize(format!(
            "act `{}` in {app} ({mode}): verified by the renewed snapshot",
            request.verb
        ));
        self.guard.record(&TraceEvent {
            at: SystemTime::now(),
            source: "engines".into(),
            message,
        })
    }

    /// Whether the active policy always asks the user to confirm this verb, even when a grant
    /// covers it. The panel uses it to present an authorization and a confirmation as one card.
    pub fn is_irreversible(&self, verb: &str) -> bool {
        contracts::always_confirmed(verb)
            || self
                .guard
                .policy()
                .irreversible
                .iter()
                .any(|known| known == verb)
    }

    /// The UI-only path behind the authorization card: grant the app and verb for the chosen
    /// scope, then run the action. For a conversation grant, the user's one click is the whole
    /// decision: when the verb is irreversible, the ticket it issues is consumed in the same
    /// call, so the panel never shows an authorization card followed by a second confirmation
    /// card. A standing grant never confirms on its own; an irreversible verb reached that way
    /// keeps its ticket for the confirmation card. A failed authorization is reported and
    /// nothing runs.
    pub fn invoke_authorized(
        &self,
        request: &ActionRequest,
        app: &str,
        mode: ActMode,
        scope: AuthorizationScope,
    ) -> ActionReport {
        self.invoke_authorized_in(request, app, mode, scope, self.guard.session_generation())
    }

    /// [`Self::invoke_authorized`] for a card offered in conversation `generation`: a click that
    /// arrives after the conversation moved on is refused before anything is granted or run.
    pub fn invoke_authorized_in(
        &self,
        request: &ActionRequest,
        app: &str,
        mode: ActMode,
        scope: AuthorizationScope,
        generation: u64,
    ) -> ActionReport {
        match self
            .guard
            .authorize_in(app, &request.verb, mode, scope, generation)
        {
            Ok(_grant) => {
                let report = self.invoke(request, app, mode);
                match &report.outcome {
                    // The merged card is the conversation-scoped click. A standing grant never
                    // confirms an irreversible verb on its own: if the verb became irreversible
                    // after the card, the ticket is left for its own confirmation card.
                    ActionOutcome::NeedsConfirmation(ticket)
                        if scope == AuthorizationScope::Session =>
                    {
                        self.invoke_confirmed(request, app, mode, ticket)
                    }
                    _ => report,
                }
            }
            Err(issue) => not_done(request, mode, issue),
        }
    }

    /// The UI-only retry after the user confirmed a ticket. The model-facing `act` tool never
    /// carries a ticket and never reaches this path.
    pub fn invoke_confirmed(
        &self,
        request: &ActionRequest,
        app: &str,
        mode: ActMode,
        ticket: &ConfirmTicket,
    ) -> ActionReport {
        match self
            .guard
            .check_confirmed(Subject::Action { request, app, mode }, ticket)
        {
            Ok(GuardVerdict::Allow) => self.run(request, app, mode),
            Ok(GuardVerdict::NeedsConfirmation(_)) => not_done(
                request,
                mode,
                Issue::new(
                    IssueKind::Failed,
                    "a confirmed retry cannot itself need confirmation",
                ),
            ),
            Ok(GuardVerdict::NeedsAuthorization) => not_done(
                request,
                mode,
                Issue::new(
                    IssueKind::PermissionDenied,
                    "the grant covering this action was withdrawn",
                ),
            ),
            Err(issue) => not_done(request, mode, issue),
        }
    }

    fn run(&self, request: &ActionRequest, app: &str, mode: ActMode) -> ActionReport {
        if let Err(issue) = self.guard.preflight(&audit_event(request, app, mode, None)) {
            return not_done(request, mode, issue);
        }
        let mut report = self.dispatch(request, mode);
        if let Err(issue) = self
            .guard
            .record(&audit_event(request, app, mode, Some(&report)))
        {
            // The action already ran; a broken audit cannot undo it, and pretending nothing
            // happened would hide exactly the fact the log exists to keep.
            report.receipt.issues.push(Issue::new(
                IssueKind::Failed,
                format!(
                    "the action ran but its audit line could not be written: {}",
                    issue.message
                ),
            ));
        }
        report
    }

    /// The static ladder. An engine that panics is a failed rung, not a crashed worker.
    fn dispatch(&self, request: &ActionRequest, mode: ActMode) -> ActionReport {
        let mut last = None;
        for engine in &self.engines {
            let name = engine.name();
            let report = match catch_unwind(AssertUnwindSafe(|| engine.invoke(request, mode))) {
                Ok(report) => report,
                Err(_) => ActionReport {
                    outcome: ActionOutcome::NotDone(Issue::new(
                        IssueKind::Failed,
                        format!("the `{name}` engine panicked"),
                    )),
                    receipt: receipt(request, mode, name),
                },
            };
            let unsupported = matches!(
                &report.outcome,
                ActionOutcome::NotDone(issue) if issue.kind == IssueKind::Unsupported
            );
            if !unsupported {
                return report;
            }
            last = Some(report);
        }
        last.unwrap_or_else(|| {
            not_done(
                request,
                mode,
                Issue::new(IssueKind::Unsupported, "no action engine is registered"),
            )
        })
    }
}

fn receipt(request: &ActionRequest, mode: ActMode, rung: &str) -> ActionReceipt {
    ActionReceipt {
        rung: rung.into(),
        mode,
        target: request.target.clone(),
        dispatched: false,
        verified: false,
        observation: ActionObservation::default(),
        effects: ActionEffects::default(),
        issues: Vec::new(),
    }
}

fn not_done(request: &ActionRequest, mode: ActMode, issue: Issue) -> ActionReport {
    ActionReport {
        outcome: ActionOutcome::NotDone(issue),
        receipt: receipt(request, mode, ""),
    }
}

/// A batch that waits for the panel with none of its steps run.
fn batch_waiting(outcome: ActionOutcome, requests: &[ActionRequest]) -> ActionBatchReport {
    ActionBatchReport {
        outcome,
        reports: Vec::new(),
        remaining: requests.len() as u32,
    }
}

/// A batch that stopped at `index`; `unrun_from` is the first step that never ran, so a step
/// refused before dispatch counts itself as remaining and a dispatched step does not. The issue
/// names the failed step so the receipt does not need to.
fn batch_stopped(
    reports: Vec<ActionReport>,
    index: usize,
    total: usize,
    unrun_from: usize,
    issue: Issue,
) -> ActionBatchReport {
    ActionBatchReport {
        outcome: ActionOutcome::NotDone(Issue::new(
            issue.kind,
            format!("step {} of {total}: {}", index + 1, issue.message),
        )),
        reports,
        remaining: (total - unrun_from) as u32,
    }
}

/// The audit line for one action. It carries only the decision: app, verb, mode, rung,
/// dispatched/verified, the postcondition's verdict and the issue kind (or the changed effects).
/// The target, the arguments, the observed value and any screen content never enter it, and
/// control characters are flattened so a crafted verb cannot forge a line.
fn audit_event(
    request: &ActionRequest,
    app: &str,
    mode: ActMode,
    report: Option<&ActionReport>,
) -> TraceEvent {
    let mode = match mode {
        ActMode::Inline => "inline",
        ActMode::Background => "background",
    };
    let message = match report {
        None => format!("act `{}` in {app} ({mode}): will run", request.verb),
        Some(report) => {
            let outcome = match &report.outcome {
                ActionOutcome::Done { rung, verified } => format!(
                    "done via {rung}, dispatched, verified: {verified}, postcondition: {}{}",
                    match report.receipt.observation.postcondition {
                        Some(true) => "true",
                        Some(false) => "false",
                        None => "unknown",
                    },
                    changed_effects(&report.receipt.effects)
                ),
                ActionOutcome::NeedsConfirmation(_) => "needs confirmation".to_string(),
                ActionOutcome::NeedsAuthorization => "needs authorization".to_string(),
                ActionOutcome::NotDone(issue) => {
                    format!("not done ({:?})", issue.kind)
                }
            };
            format!("act `{}` in {app} ({mode}): {outcome}", request.verb)
        }
    };
    TraceEvent {
        at: SystemTime::now(),
        source: "engines".into(),
        message: sanitize(message),
    }
}

/// Flattens control characters and caps the length, so a crafted verb or app cannot forge or
/// inflate an audit line.
fn sanitize(message: String) -> String {
    message
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(512)
        .collect()
}

fn changed_effects(effects: &ActionEffects) -> String {
    let names: Vec<&str> = [
        ("focus", effects.focus_changed),
        ("cursor", effects.cursor_moved),
        ("clipboard", effects.clipboard_changed),
        ("windows", effects.windows_changed),
        ("text", effects.text_changed),
    ]
    .into_iter()
    .filter(|(_, changed)| *changed)
    .map(|(name, _)| name)
    .collect();
    if names.is_empty() {
        String::new()
    } else {
        format!("; changed: {}", names.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use contracts::{ActionOutcome, ActionRequest, ActionTarget, NodeId, NodeRef, SnapshotId};
    use driver::{
        DriverError, Expiry, NodeActionResult, NodeResolution, Platform, ToggleState, UiSnapshot,
    };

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
                    value_before: None,
                    state: Default::default(),
                    observation: driver::NodeObservation {
                        target_present: Some(true),
                        window_exists: Some(true),
                        focused: Some(false),
                        ..driver::NodeObservation::default()
                    },
                    clipboard: None,
                }),
            }
        }

        fn observed(value: String) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                result: Ok(NodeActionResult {
                    dispatched: true,
                    observed_value: Some(value),
                    value_before: None,
                    state: Default::default(),
                    observation: driver::NodeObservation {
                        target_present: Some(true),
                        window_exists: Some(true),
                        focused: Some(false),
                        ..driver::NodeObservation::default()
                    },
                    clipboard: None,
                }),
            }
        }

        fn failing(error: DriverError) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                result: Err(error),
            }
        }

        fn with(result: NodeActionResult) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                result: Ok(result),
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
    fn a_node_action_carries_the_stable_id_and_the_snapshot_walk_bounds() {
        let driver = Arc::new(FakeDriver::ok(None));
        let engine = QuietNodeEngine::new(driver.clone(), Arc::new(FakeSnapshots(found())), "uia");
        let request = request(
            "invoke",
            serde_json::json!({}),
            Some(ActionTarget::Node(reference())),
        );
        let report = engine.invoke(&request, ActMode::Inline);
        assert!(matches!(report.outcome, ActionOutcome::Done { .. }));

        // The driver re-locates this stable id in the live tree under the same bounds the
        // snapshot was read with, so the action walk visits exactly the nodes the read labelled.
        let calls = driver.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.reference, reference());
        assert_eq!(call.expected_pid, 42);
        assert_eq!(call.expected_window, Some(driver::WindowId(7)));
        assert_eq!(call.max_depth, 12);
        assert_eq!(call.max_nodes, 2_000);
    }

    #[test]
    fn a_background_action_carries_the_snapshot_expectation_and_started_at() {
        let mut root = node(driver::UiRole::CheckBox);
        root.id = Some(NodeId("uia-rt:1.2".into()));
        root.enabled = true;
        root.actions = vec![driver::NodeActionKind::Toggle];
        root.state.toggled = Some(driver::ToggleState::On);
        let found = || NodeResolution::Found {
            snapshot: Arc::new(UiSnapshot {
                root: root.clone(),
                started_at: Some(1_000),
                ..(*snapshot()).clone()
            }),
            node: NodeId("uia-rt:1.2".into()),
        };
        let toggle = || {
            request(
                "toggle",
                serde_json::json!({}),
                Some(ActionTarget::Node(reference())),
            )
        };

        // A background decision was made from the snapshot, so the driver receives the target
        // facts to re-check after locating the node, plus the process creation stamp.
        let driver = Arc::new(FakeDriver::ok(None));
        let engine = QuietNodeEngine::new(driver.clone(), Arc::new(FakeSnapshots(found())), "uia");
        let report = engine.invoke(&toggle(), ActMode::Background);
        assert!(matches!(report.outcome, ActionOutcome::Done { .. }));
        let calls = driver.calls.lock().unwrap();
        let call = &calls[0];
        assert!(call.background);
        assert_eq!(call.expected_started_at, Some(1_000));
        let expected = call
            .expected
            .as_ref()
            .expect("a background call carries the expectation");
        assert!(expected.enabled);
        assert_eq!(expected.state.toggled, Some(driver::ToggleState::On));

        // Inline was decided against the live tree and records no expectation.
        let inline_driver = Arc::new(FakeDriver::ok(None));
        let engine = QuietNodeEngine::new(
            inline_driver.clone(),
            Arc::new(FakeSnapshots(found())),
            "uia",
        );
        engine.invoke(&toggle(), ActMode::Inline);
        let calls = inline_driver.calls.lock().unwrap();
        assert!(!calls[0].background);
        assert!(calls[0].expected.is_none());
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
        // The receipt keeps what was observed; the summary (asserted in contracts) never does.
        assert_eq!(
            report.receipt.observation.value_now.as_deref(),
            Some("hello")
        );
        assert_eq!(report.receipt.observation.postcondition, Some(true));
        assert_eq!(report.receipt.observation.target_present, Some(true));
        assert_eq!(report.receipt.observation.window_exists, Some(true));
        assert_eq!(report.receipt.observation.focused, Some(false));
    }

    fn text_found(before: Option<&str>, focused: bool) -> NodeResolution {
        let mut root = node(driver::UiRole::TextField);
        root.id = Some(NodeId("uia-rt:1.2".into()));
        root.state.value = before.map(str::to_owned);
        root.focused = focused;
        NodeResolution::Found {
            snapshot: Arc::new(UiSnapshot {
                root,
                ..(*snapshot()).clone()
            }),
            node: NodeId("uia-rt:1.2".into()),
        }
    }

    fn type_result(before: &str, observed: &str, focused: bool) -> NodeActionResult {
        NodeActionResult {
            dispatched: true,
            observed_value: Some(observed.into()),
            value_before: Some(before.into()),
            state: NodeState {
                value: Some(observed.into()),
                ..NodeState::default()
            },
            observation: driver::NodeObservation {
                target_present: Some(true),
                window_exists: Some(true),
                focused: Some(focused),
                ..driver::NodeObservation::default()
            },
            clipboard: None,
        }
    }

    #[test]
    fn a_type_focuses_the_field_and_a_changed_value_verifies_it() {
        let driver = Arc::new(FakeDriver::with(type_result("", "hello", true)));
        let engine = QuietNodeEngine::new(
            driver.clone(),
            Arc::new(FakeSnapshots(text_found(Some(""), false))),
            "uia",
        );
        let request = request(
            "type",
            serde_json::json!({ "text": "hello" }),
            Some(ActionTarget::Node(reference())),
        );
        let report = engine.invoke(&request, ActMode::Inline);
        assert_eq!(
            report.outcome,
            ActionOutcome::Done {
                rung: "uia".into(),
                verified: true
            }
        );
        assert!(report.receipt.effects.focus_changed);
        assert!(report.receipt.effects.text_changed);
        assert!(!report.receipt.effects.clipboard_changed);
        assert_eq!(
            driver.calls.lock().unwrap()[0].action,
            NodeAction::Type("hello".into())
        );
    }

    #[test]
    fn a_type_is_never_verified_without_a_changed_value_or_outside_inline_mode() {
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::with(type_result("same", "same", true))),
            Arc::new(FakeSnapshots(text_found(Some("same"), true))),
            "uia",
        );
        let request = request(
            "type",
            serde_json::json!({ "text": "same" }),
            Some(ActionTarget::Node(reference())),
        );
        let report = engine.invoke(&request, ActMode::Inline);
        assert!(matches!(
            report.outcome,
            ActionOutcome::Done {
                verified: false,
                ..
            }
        ));
        assert!(!report.receipt.effects.text_changed);
        assert!(!report.receipt.effects.focus_changed);

        let driver = Arc::new(FakeDriver::ok(None));
        let engine = QuietNodeEngine::new(
            driver.clone(),
            Arc::new(FakeSnapshots(text_found(Some(""), false))),
            "uia",
        );
        let report = engine.invoke(&request, ActMode::Background);
        assert!(matches!(
            &report.outcome,
            ActionOutcome::NotDone(issue) if issue.kind == IssueKind::Unsupported
        ));
        assert!(driver.calls.lock().unwrap().is_empty());
    }

    fn paste_result(before: &str, observed: &str, restored: Option<bool>) -> NodeActionResult {
        let mut result = type_result(before, observed, true);
        result.clipboard = Some(driver::ClipboardOutcome {
            changed: true,
            restored,
            left_for_target: false,
        });
        result
    }

    #[test]
    fn a_paste_reports_the_clipboard_and_verifies_the_changed_value() {
        let driver = Arc::new(FakeDriver::with(paste_result("", "hello", Some(true))));
        let engine = QuietNodeEngine::new(
            driver.clone(),
            Arc::new(FakeSnapshots(text_found(Some(""), false))),
            "uia",
        );
        let report = engine.invoke(
            &request(
                "paste",
                serde_json::json!({ "text": "hello" }),
                Some(ActionTarget::Node(reference())),
            ),
            ActMode::Inline,
        );
        assert_eq!(
            report.outcome,
            ActionOutcome::Done {
                rung: "uia".into(),
                verified: true
            }
        );
        assert!(report.receipt.effects.clipboard_changed);
        assert!(report.receipt.effects.text_changed);
        assert!(report.receipt.issues.is_empty());
        assert_eq!(
            driver.calls.lock().unwrap()[0].action,
            NodeAction::Paste("hello".into())
        );
    }

    #[test]
    fn a_paste_that_could_not_restore_says_so_on_a_completed_action() {
        // The text landed, so the outcome stays Done; the unrecovered clipboard is a named issue
        // rather than a silent success.
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::with(paste_result("", "hello", Some(false)))),
            Arc::new(FakeSnapshots(text_found(Some(""), false))),
            "uia",
        );
        let report = engine.invoke(
            &request(
                "paste",
                serde_json::json!({ "text": "hello" }),
                Some(ActionTarget::Node(reference())),
            ),
            ActMode::Inline,
        );
        assert!(matches!(
            report.outcome,
            ActionOutcome::Done { verified: true, .. }
        ));
        assert!(report.receipt.effects.clipboard_changed);
        assert!(report.receipt.issues.iter().any(|issue| {
            issue.kind == IssueKind::Failed && issue.message.contains("clipboard")
        }));
        for issue in &report.receipt.issues {
            assert!(!issue.message.contains("hello"));
        }
    }

    #[test]
    fn a_paste_that_left_the_clipboard_for_the_target_names_that_reason() {
        // The target had not reported the pasted text in time, so the clipboard still holds it.
        // The issue says why the restore was skipped instead of implying it failed.
        let mut result = paste_result("", "hello", Some(false));
        result.clipboard = Some(driver::ClipboardOutcome {
            changed: true,
            restored: Some(false),
            left_for_target: true,
        });
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::with(result)),
            Arc::new(FakeSnapshots(text_found(Some(""), false))),
            "uia",
        );
        let report = engine.invoke(
            &request(
                "paste",
                serde_json::json!({ "text": "hello" }),
                Some(ActionTarget::Node(reference())),
            ),
            ActMode::Inline,
        );
        assert!(report.receipt.effects.clipboard_changed);
        assert!(
            report
                .receipt
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Failed
                    && issue.message.contains("left holding it"))
        );
    }

    #[test]
    fn a_paste_needs_its_text_and_runs_only_inline() {
        let driver = Arc::new(FakeDriver::ok(None));
        let engine = QuietNodeEngine::new(
            driver.clone(),
            Arc::new(FakeSnapshots(text_found(Some(""), false))),
            "uia",
        );
        let report = engine.invoke(
            &request(
                "paste",
                serde_json::json!({}),
                Some(ActionTarget::Node(reference())),
            ),
            ActMode::Inline,
        );
        assert!(matches!(
            &report.outcome,
            ActionOutcome::NotDone(issue)
                if issue.kind == IssueKind::Failed && issue.message.contains("paste needs")
        ));
        let report = engine.invoke(
            &request(
                "paste",
                serde_json::json!({ "text": "hello" }),
                Some(ActionTarget::Node(reference())),
            ),
            ActMode::Background,
        );
        assert!(matches!(
            &report.outcome,
            ActionOutcome::NotDone(issue) if issue.kind == IssueKind::Unsupported
        ));
        assert!(driver.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_key_dispatches_the_allowlisted_key_and_claims_no_text_change() {
        let driver = Arc::new(FakeDriver::ok(None));
        let engine = QuietNodeEngine::new(
            driver.clone(),
            Arc::new(FakeSnapshots(text_found(Some(""), false))),
            "uia",
        );
        let report = engine.invoke(
            &request(
                "key",
                serde_json::json!({ "key": "tab" }),
                Some(ActionTarget::Node(reference())),
            ),
            ActMode::Inline,
        );
        // No generic postcondition exists for a key, so the honest receipt is a dispatch that is
        // not verified; focus was not observed moving.
        assert!(matches!(
            report.outcome,
            ActionOutcome::Done {
                verified: false,
                ..
            }
        ));
        assert!(report.receipt.dispatched);
        assert!(!report.receipt.effects.text_changed);
        assert!(!report.receipt.effects.focus_changed);
        assert!(!report.receipt.effects.clipboard_changed);
        assert_eq!(
            driver.calls.lock().unwrap()[0].action,
            NodeAction::Key(driver::NodeKey::Tab)
        );
    }

    #[test]
    fn a_key_needs_an_allowlisted_name_and_runs_only_inline() {
        let driver = Arc::new(FakeDriver::ok(None));
        let engine = QuietNodeEngine::new(
            driver.clone(),
            Arc::new(FakeSnapshots(text_found(Some(""), true))),
            "uia",
        );
        for args in [
            serde_json::json!({}),
            serde_json::json!({ "key": "ctrl+a" }),
            serde_json::json!({ "key": "f1" }),
        ] {
            let report = engine.invoke(
                &request("key", args, Some(ActionTarget::Node(reference()))),
                ActMode::Inline,
            );
            assert!(matches!(
                &report.outcome,
                ActionOutcome::NotDone(issue)
                    if issue.kind == IssueKind::Failed && issue.message.contains("key needs")
            ));
        }
        let report = engine.invoke(
            &request(
                "key",
                serde_json::json!({ "key": "enter" }),
                Some(ActionTarget::Node(reference())),
            ),
            ActMode::Background,
        );
        assert!(matches!(
            report.outcome,
            ActionOutcome::NotDone(issue) if issue.kind == IssueKind::Unsupported
        ));
        assert!(driver.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_type_whose_reads_both_reach_the_cap_is_not_decided() {
        // Equal prefixes at the cap may hide a change past the read window, so the receipt says
        // unverified instead of unchanged.
        let cap = "a".repeat(driver::MAX_INPUT_TEXT_CHARS);
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::with(type_result(&cap, &cap, true))),
            Arc::new(FakeSnapshots(text_found(Some("same"), true))),
            "uia",
        );
        let report = engine.invoke(
            &request(
                "type",
                serde_json::json!({ "text": "a" }),
                Some(ActionTarget::Node(reference())),
            ),
            ActMode::Inline,
        );
        assert!(matches!(
            report.outcome,
            ActionOutcome::Done {
                verified: false,
                ..
            }
        ));
        assert_eq!(report.receipt.observation.postcondition, None);
        assert!(!report.receipt.effects.text_changed);
    }

    #[test]
    fn a_type_longer_than_the_value_read_cap_can_still_verify() {
        // The verification window is the input bound, not the shorter value-write cap: a type
        // that fits the field is found in the after read instead of staying unverifiable by
        // construction.
        let typed = "b".repeat(driver::ACTION_VALUE_READ_CAP + 1);
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::with(type_result("", &typed, true))),
            Arc::new(FakeSnapshots(text_found(Some(""), true))),
            "uia",
        );
        let report = engine.invoke(
            &request(
                "type",
                serde_json::json!({ "text": typed }),
                Some(ActionTarget::Node(reference())),
            ),
            ActMode::Inline,
        );
        assert!(matches!(
            report.outcome,
            ActionOutcome::Done { verified: true, .. }
        ));
        assert_eq!(report.receipt.observation.postcondition, Some(true));
    }

    #[test]
    fn a_type_whose_text_was_already_present_needs_a_new_occurrence() {
        // The field already held the text and accepted only one more character: a substring hit
        // from the old value must not verify the type.
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::with(type_result("hello", "helloh", true))),
            Arc::new(FakeSnapshots(text_found(Some("hello"), true))),
            "uia",
        );
        let report = engine.invoke(
            &request(
                "type",
                serde_json::json!({ "text": "hello" }),
                Some(ActionTarget::Node(reference())),
            ),
            ActMode::Inline,
        );
        assert!(matches!(
            report.outcome,
            ActionOutcome::Done {
                verified: false,
                ..
            }
        ));
        assert_eq!(report.receipt.observation.postcondition, None);
        assert!(!report.receipt.effects.text_changed);
    }

    #[test]
    fn a_type_that_lands_only_part_of_the_text_is_not_verified() {
        // The target transformed or shortened the input: the value changed, but the requested
        // text is not present, so the receipt stays unverified.
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::with(type_result("abc", "ab", true))),
            Arc::new(FakeSnapshots(text_found(Some("abc"), true))),
            "uia",
        );
        let report = engine.invoke(
            &request(
                "type",
                serde_json::json!({ "text": "xyz" }),
                Some(ActionTarget::Node(reference())),
            ),
            ActMode::Inline,
        );
        assert!(matches!(
            report.outcome,
            ActionOutcome::Done {
                verified: false,
                ..
            }
        ));
        assert_eq!(report.receipt.observation.postcondition, None);
        assert!(!report.receipt.effects.text_changed);
    }

    #[test]
    fn a_type_needs_a_bounded_non_empty_text_argument() {
        let engine = QuietNodeEngine::new(
            Arc::new(FakeDriver::ok(None)),
            Arc::new(FakeSnapshots(text_found(Some(""), false))),
            "uia",
        );
        for args in [serde_json::json!({}), serde_json::json!({ "text": "" })] {
            let report = engine.invoke(
                &request("type", args, Some(ActionTarget::Node(reference()))),
                ActMode::Inline,
            );
            assert!(matches!(
                &report.outcome,
                ActionOutcome::NotDone(issue) if issue.kind == IssueKind::Failed
            ));
        }
        // The refusal names the cap but never echoes the text.
        let long = "x".repeat(MAX_TYPE_TEXT_CHARS + 1);
        let report = engine.invoke(
            &request(
                "type",
                serde_json::json!({ "text": long }),
                Some(ActionTarget::Node(reference())),
            ),
            ActMode::Inline,
        );
        let ActionOutcome::NotDone(issue) = &report.outcome else {
            panic!("an oversized type must be refused");
        };
        assert!(issue.message.contains("4096"));
        assert!(!issue.message.contains("xxxx"));
    }

    #[test]
    fn the_audit_line_of_a_type_carries_no_text() {
        let request = request(
            "type",
            serde_json::json!({ "text": "private words" }),
            Some(ActionTarget::Node(reference())),
        );
        for report in [
            None,
            Some(not_done(
                &request,
                ActMode::Inline,
                Issue::new(IssueKind::Failed, "x"),
            )),
        ] {
            let event = audit_event(
                &request,
                "com.apple.TextEdit",
                ActMode::Inline,
                report.as_ref(),
            );
            assert!(!event.message.contains("private"), "{}", event.message);
            assert!(event.message.contains("`type`"));
        }
    }

    #[test]
    fn the_input_verb_is_irreversible_by_contract() {
        let guard = Arc::new(Guard::new(
            Arc::new(TestPolicy(Mutex::new(contracts::ActionPolicy::default()))),
            Arc::new(TestAudit::default()) as Arc<dyn guard::api::AuditPort>,
        ));
        let engines = Engines::new(guard, Vec::new());
        assert!(engines.is_irreversible("type"));
        assert!(!engines.is_irreversible("invoke"));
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
        // An invoke has no generic postcondition, but the observation it did make is kept.
        assert_eq!(report.receipt.observation.postcondition, None);
        assert_eq!(report.receipt.observation.target_present, Some(true));
        assert_eq!(report.receipt.observation.value_now, None);
    }

    #[test]
    fn each_verb_has_its_own_postcondition_and_unknown_stays_undecided() {
        fn state(
            toggled: Option<ToggleState>,
            selected: Option<bool>,
            expanded: Option<ExpandedState>,
        ) -> NodeState {
            NodeState {
                toggled,
                selected,
                expanded,
                value: None,
            }
        }
        fn post(
            verb: &str,
            before: Option<&NodeState>,
            after: &NodeState,
            observed: Option<&str>,
        ) -> Option<bool> {
            let request = request(verb, serde_json::json!({}), None);
            QuietNodeEngine::postcondition(&request, before, after, None, observed)
        }
        let on = NodeState {
            toggled: Some(ToggleState::On),
            ..NodeState::default()
        };
        let off = NodeState {
            toggled: Some(ToggleState::Off),
            ..NodeState::default()
        };
        assert_eq!(post("invoke", None, &NodeState::default(), None), None);
        assert_eq!(
            post(
                "toggle",
                Some(&on),
                &state(Some(ToggleState::Off), None, None),
                None
            ),
            Some(true)
        );
        assert_eq!(
            post(
                "toggle",
                Some(&on),
                &state(Some(ToggleState::On), None, None),
                None
            ),
            Some(false)
        );
        assert_eq!(
            post(
                "toggle",
                None,
                &state(Some(ToggleState::Off), None, None),
                None
            ),
            None,
            "a flip with no before state is undecided"
        );
        assert_eq!(
            post("select", None, &state(None, Some(true), None), None),
            Some(true)
        );
        assert_eq!(
            post("select", None, &state(None, Some(false), None), None),
            Some(false)
        );
        assert_eq!(post("select", None, &NodeState::default(), None), None);
        assert_eq!(
            post(
                "expand",
                None,
                &state(None, None, Some(ExpandedState::Expanded)),
                None
            ),
            Some(true)
        );
        assert_eq!(
            post(
                "expand",
                None,
                &state(None, None, Some(ExpandedState::PartiallyExpanded)),
                None
            ),
            Some(true)
        );
        assert_eq!(
            post(
                "expand",
                None,
                &state(None, None, Some(ExpandedState::Collapsed)),
                None
            ),
            Some(false)
        );
        assert_eq!(
            post(
                "collapse",
                None,
                &state(None, None, Some(ExpandedState::Collapsed)),
                None
            ),
            Some(true)
        );
        assert_eq!(
            post(
                "collapse",
                None,
                &state(None, None, Some(ExpandedState::Expanded)),
                None
            ),
            Some(false)
        );
        let set = |value: &str| request("set-value", serde_json::json!({ "value": value }), None);
        let post_set = |request: &ActionRequest, observed: Option<&str>| {
            QuietNodeEngine::postcondition(request, None, &NodeState::default(), None, observed)
        };
        assert_eq!(post_set(&set("hello"), Some("hello")), Some(true));
        assert_eq!(post_set(&set("hello"), Some("other")), Some(false));
        assert_eq!(post_set(&set("hello"), None), None, "unread is undecided");
        let capped = "a".repeat(driver::ACTION_VALUE_READ_CAP);
        assert_eq!(
            post_set(&set(&capped), Some(capped.as_str())),
            None,
            "a read at the cap may be a prefix, so equality is undecided, not false"
        );
        // A request longer than the cap whose capped prefix matches is equally undecidable.
        let longer = "a".repeat(driver::ACTION_VALUE_READ_CAP + 10);
        assert_eq!(post_set(&set(&longer), Some(capped.as_str())), None);
        // A differing first cap characters disprove the equality even at the cap.
        let mut other = capped.clone();
        other.replace_range(..1, "b");
        assert_eq!(post_set(&set(&capped), Some(other.as_str())), Some(false));
        assert_eq!(post("unknown-verb", None, &off, None), None);
    }

    #[test]
    fn a_state_verb_is_verified_by_its_observation_and_focus_is_compared() {
        // The snapshot read the checkbox as on and focused; the toggle flips it off and the
        // observation saw the focus move away. Every claim then comes from the two reads.
        let mut checkbox = node(driver::UiRole::CheckBox);
        checkbox.id = Some(NodeId("uia-rt:1.2".into()));
        checkbox.focused = true;
        checkbox.state = NodeState {
            toggled: Some(ToggleState::On),
            ..NodeState::default()
        };
        let snapshot = Arc::new(UiSnapshot {
            id: SnapshotId("s-1".into()),
            window: Some(driver::WindowId(7)),
            pid: 42,
            started_at: None,
            captured_at: std::time::UNIX_EPOCH,
            root: checkbox,
            truncated: false,
            issues: Vec::new(),
            max_depth: 12,
            max_nodes: 2_000,
        });
        let driver = Arc::new(FakeDriver::with(NodeActionResult {
            dispatched: true,
            observed_value: None,
            value_before: None,
            state: NodeState {
                toggled: Some(ToggleState::Off),
                ..NodeState::default()
            },
            observation: driver::NodeObservation {
                target_present: Some(true),
                window_exists: Some(true),
                focused: Some(false),
                toggled: Some(ToggleState::Off),
                ..driver::NodeObservation::default()
            },
            clipboard: None,
        }));
        let engine = QuietNodeEngine::new(
            driver.clone(),
            Arc::new(FakeSnapshots(NodeResolution::Found {
                snapshot,
                node: NodeId("uia-rt:1.2".into()),
            })),
            "uia",
        );
        let request = request(
            "toggle",
            serde_json::json!({}),
            Some(ActionTarget::Node(reference())),
        );
        let report = engine.invoke(&request, ActMode::Inline);
        assert_eq!(
            report.outcome,
            ActionOutcome::Done {
                rung: "uia".into(),
                verified: true
            }
        );
        assert_eq!(report.receipt.observation.postcondition, Some(true));
        assert!(report.receipt.effects.focus_changed, "the two reads differ");
        assert!(
            !report.receipt.effects.text_changed,
            "a toggle writes no text"
        );
        assert_eq!(
            driver.calls.lock().unwrap()[0].action,
            NodeAction::Toggle,
            "the verb reaches the driver as its semantic action"
        );

        // A quiet action whose focus was not observed changing claims none.
        let driver = Arc::new(FakeDriver::with(NodeActionResult {
            dispatched: true,
            observed_value: None,
            value_before: None,
            state: NodeState {
                toggled: Some(ToggleState::Off),
                ..NodeState::default()
            },
            observation: driver::NodeObservation {
                target_present: Some(true),
                window_exists: Some(true),
                focused: Some(true),
                toggled: Some(ToggleState::Off),
                ..driver::NodeObservation::default()
            },
            clipboard: None,
        }));
        let mut checkbox = node(driver::UiRole::CheckBox);
        checkbox.id = Some(NodeId("uia-rt:1.2".into()));
        checkbox.focused = true;
        checkbox.state = NodeState {
            toggled: Some(ToggleState::On),
            ..NodeState::default()
        };
        let engine = QuietNodeEngine::new(
            driver,
            Arc::new(FakeSnapshots(NodeResolution::Found {
                snapshot: Arc::new(UiSnapshot {
                    id: SnapshotId("s-1".into()),
                    window: Some(driver::WindowId(7)),
                    pid: 42,
                    started_at: None,
                    captured_at: std::time::UNIX_EPOCH,
                    root: checkbox,
                    truncated: false,
                    issues: Vec::new(),
                    max_depth: 12,
                    max_nodes: 2_000,
                }),
                node: NodeId("uia-rt:1.2".into()),
            })),
            "uia",
        );
        let report = engine.invoke(&request, ActMode::Inline);
        assert!(report.receipt.verified);
        assert!(!report.receipt.effects.focus_changed);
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
    fn a_scroll_carries_its_direction_and_has_no_postcondition() {
        let driver = Arc::new(FakeDriver::ok(None));
        let engine = QuietNodeEngine::new(driver.clone(), Arc::new(FakeSnapshots(found())), "uia");
        let request = request(
            "scroll",
            serde_json::json!({ "direction": "down" }),
            Some(ActionTarget::Node(reference())),
        );
        let report = engine.invoke(&request, ActMode::Inline);
        assert_eq!(
            report.outcome,
            ActionOutcome::Done {
                rung: "uia".into(),
                verified: false
            }
        );
        assert!(report.receipt.dispatched);
        assert_eq!(
            driver.calls.lock().unwrap()[0].action,
            NodeAction::Scroll(driver::ScrollDirection::Down)
        );
        assert_eq!(report.receipt.observation.postcondition, None);
        assert_eq!(report.receipt.effects, ActionEffects::default());
    }

    #[test]
    fn a_scroll_without_a_known_direction_is_refused_before_the_driver() {
        let driver = Arc::new(FakeDriver::ok(None));
        let engine = QuietNodeEngine::new(driver.clone(), Arc::new(FakeSnapshots(found())), "uia");
        for args in [
            serde_json::json!({}),
            serde_json::json!({ "direction": "diagonal" }),
            serde_json::json!({ "direction": 3 }),
        ] {
            let request = request("scroll", args, Some(ActionTarget::Node(reference())));
            let report = engine.invoke(&request, ActMode::Inline);
            assert!(matches!(
                report.outcome,
                ActionOutcome::NotDone(Issue {
                    kind: IssueKind::Failed,
                    ..
                })
            ));
        }
        assert!(driver.calls.lock().unwrap().is_empty());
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

    struct TestPolicy(Mutex<contracts::ActionPolicy>);

    impl guard::api::ActionPolicyPort for TestPolicy {
        fn policy(&self) -> contracts::ActionPolicy {
            self.0.lock().unwrap().clone()
        }

        fn set_stopped(&self, stopped: bool) -> Result<(), Issue> {
            self.0.lock().unwrap().stopped = stopped;
            Ok(())
        }

        fn set_grant(&self, grant: &contracts::ActionGrant) -> Result<(), Issue> {
            self.0.lock().unwrap().grants.push(grant.clone());
            Ok(())
        }
    }

    #[derive(Default)]
    struct TestAudit {
        events: Mutex<Vec<TraceEvent>>,
        fail_after: Mutex<Option<usize>>,
        appended: Mutex<usize>,
    }

    impl guard::api::AuditPort for TestAudit {
        fn append(&self, event: TraceEvent) -> Result<(), Issue> {
            let mut appended = self.appended.lock().unwrap();
            *appended += 1;
            if self
                .fail_after
                .lock()
                .unwrap()
                .is_some_and(|limit| *appended > limit)
            {
                return Err(Issue::new(IssueKind::Failed, "the audit log is unwritable"));
            }
            self.events.lock().unwrap().push(event);
            Ok(())
        }
    }

    fn policy(verbs: &[&str], irreversible: &[&str]) -> contracts::ActionPolicy {
        contracts::ActionPolicy {
            grants: vec![contracts::ActionGrant {
                app: "com.apple.TextEdit".into(),
                verbs: verbs.iter().map(|verb| (*verb).into()).collect(),
                mode: None,
                budget: None,
            }],
            budget: contracts::ActionBudget {
                per_session: 5,
                per_hour: 5,
            },
            irreversible: irreversible.iter().map(|verb| (*verb).into()).collect(),
            stopped: false,
            max_actions_per_run: 1,
        }
    }

    fn guarded(
        policy: contracts::ActionPolicy,
        engines: Vec<Box<dyn ActionEngine>>,
    ) -> (Engines, Arc<TestAudit>) {
        let audit = Arc::new(TestAudit::default());
        let guard = Arc::new(Guard::new(
            Arc::new(TestPolicy(Mutex::new(policy))),
            Arc::clone(&audit) as Arc<dyn guard::api::AuditPort>,
        ));
        (Engines::new(guard, engines), audit)
    }

    /// An engine that counts how often the ladder reached it.
    struct Counting {
        calls: std::sync::atomic::AtomicUsize,
        outcome: ActionOutcome,
    }

    impl Counting {
        fn done() -> Self {
            Self {
                calls: Default::default(),
                outcome: ActionOutcome::Done {
                    rung: "fake".into(),
                    verified: true,
                },
            }
        }

        fn unsupported() -> Self {
            Self {
                calls: Default::default(),
                outcome: ActionOutcome::NotDone(Issue::new(IssueKind::Unsupported, "not here")),
            }
        }
    }

    impl ActionEngine for Counting {
        fn name(&self) -> &str {
            "fake"
        }

        fn invoke(&self, request: &ActionRequest, mode: ActMode) -> ActionReport {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ActionReport {
                outcome: self.outcome.clone(),
                receipt: ActionReceipt {
                    rung: "fake".into(),
                    mode,
                    target: request.target.clone(),
                    dispatched: true,
                    verified: true,
                    observation: ActionObservation::default(),
                    effects: ActionEffects::default(),
                    issues: Vec::new(),
                },
            }
        }
    }

    /// The ladder owns its engines; this shares one counter with the test.
    struct Shared(Arc<Counting>);

    impl ActionEngine for Shared {
        fn name(&self) -> &str {
            self.0.name()
        }

        fn invoke(&self, request: &ActionRequest, mode: ActMode) -> ActionReport {
            self.0.invoke(request, mode)
        }
    }

    struct Panicking;

    impl ActionEngine for Panicking {
        fn name(&self) -> &str {
            "panicky"
        }

        fn invoke(&self, _: &ActionRequest, _: ActMode) -> ActionReport {
            panic!("engine bug")
        }
    }

    fn click() -> ActionRequest {
        request("invoke", serde_json::json!({}), None)
    }

    #[test]
    fn an_ungranted_action_asks_for_authorization_and_never_reaches_the_engine() {
        let engine = Arc::new(Counting::done());
        let (engines, _) = guarded(
            contracts::ActionPolicy::default(),
            vec![Box::new(Shared(Arc::clone(&engine)))],
        );
        let report = engines.invoke(&click(), "com.apple.TextEdit", ActMode::Inline);
        assert_eq!(report.outcome, ActionOutcome::NeedsAuthorization);
        assert!(!report.receipt.dispatched);
        assert_eq!(engine.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn an_authorization_runs_the_first_write_despite_the_zero_policy_budget() {
        let engine = Arc::new(Counting::done());
        let (engines, _) = guarded(
            contracts::ActionPolicy::default(),
            vec![Box::new(Shared(Arc::clone(&engine)))],
        );
        let report = engines.invoke_authorized(
            &click(),
            "com.apple.TextEdit",
            ActMode::Inline,
            AuthorizationScope::Session,
        );
        assert!(matches!(report.outcome, ActionOutcome::Done { .. }));
        assert!(report.receipt.dispatched);
        assert_eq!(engine.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        // The same grant now lets a plain invoke through; the zero policy budget no longer
        // applies to it.
        let second = engines.invoke(&click(), "com.apple.TextEdit", ActMode::Inline);
        assert!(matches!(second.outcome, ActionOutcome::Done { .. }));
    }

    #[test]
    fn an_authorization_also_confirms_an_irreversible_verb_in_one_click() {
        let engine = Arc::new(Counting::done());
        let (engines, _) = guarded(
            contracts::ActionPolicy {
                irreversible: vec!["delete".into()],
                ..contracts::ActionPolicy::default()
            },
            vec![Box::new(Shared(Arc::clone(&engine)))],
        );
        let delete = request("delete", serde_json::json!({}), None);
        // One card decision: the grant and the confirmation are consumed together.
        let report = engines.invoke_authorized(
            &delete,
            "com.apple.TextEdit",
            ActMode::Inline,
            AuthorizationScope::Session,
        );
        assert!(
            matches!(report.outcome, ActionOutcome::Done { .. }),
            "{:?}",
            report.outcome
        );
        assert!(report.receipt.dispatched);
        assert_eq!(engine.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        // The standing grant does not skip the confirmation for the next one.
        let second = engines.invoke(&delete, "com.apple.TextEdit", ActMode::Inline);
        assert!(matches!(
            second.outcome,
            ActionOutcome::NeedsConfirmation(_)
        ));
        assert_eq!(engine.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn a_standing_authorization_never_confirms_an_irreversible_verb_by_itself() {
        // If the verb became irreversible after the card, an "always" click must not consume the
        // ticket: the confirmation card is the only way the action runs.
        let engine = Arc::new(Counting::done());
        let (engines, _) = guarded(
            contracts::ActionPolicy {
                irreversible: vec!["delete".into()],
                ..contracts::ActionPolicy::default()
            },
            vec![Box::new(Shared(Arc::clone(&engine)))],
        );
        let delete = request("delete", serde_json::json!({}), None);
        let report = engines.invoke_authorized(
            &delete,
            "com.apple.TextEdit",
            ActMode::Inline,
            AuthorizationScope::Always,
        );
        assert!(
            matches!(report.outcome, ActionOutcome::NeedsConfirmation(_)),
            "{:?}",
            report.outcome
        );
        assert_eq!(engine.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn an_always_batch_authorization_runs_the_batch_it_previewed() {
        // An "always" click answers the same preview as a conversation click; a batch always
        // needs confirmation, so the click must consume that ticket or the card can never run.
        let engine = Arc::new(Counting::done());
        let (engines, _) = guarded(
            contracts::ActionPolicy {
                budget: contracts::ActionBudget {
                    per_session: 10,
                    per_hour: 10,
                },
                max_actions_per_run: contracts::MAX_ACTIONS_PER_RUN,
                ..contracts::ActionPolicy::default()
            },
            vec![Box::new(Shared(Arc::clone(&engine)))],
        );
        let requests = [
            request("toggle", serde_json::json!({}), None),
            request("select", serde_json::json!({}), None),
        ];
        let batch = engines.invoke_batch_authorized(
            &requests,
            "com.apple.TextEdit",
            ActMode::Inline,
            AuthorizationScope::Always,
        );
        assert!(
            matches!(batch.outcome, ActionOutcome::Done { .. }),
            "{:?}",
            batch.outcome
        );
        assert_eq!(batch.reports.len(), 2);
        assert_eq!(engine.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        // The standing grant covers the next batch's verbs, but every batch still asks.
        let second = engines.invoke_batch(&requests, "com.apple.TextEdit", ActMode::Inline);
        assert!(
            matches!(second.outcome, ActionOutcome::NeedsConfirmation(_)),
            "{:?}",
            second.outcome
        );
        assert_eq!(engine.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn an_always_batch_authorization_never_confirms_an_irreversible_step() {
        // The merged click is a conversation decision. A standing grant must not confirm a step
        // the policy marks irreversible, even when the click answered its authorization card.
        let engine = Arc::new(Counting::done());
        let (engines, _) = guarded(
            contracts::ActionPolicy {
                budget: contracts::ActionBudget {
                    per_session: 10,
                    per_hour: 10,
                },
                irreversible: vec!["select".into()],
                max_actions_per_run: contracts::MAX_ACTIONS_PER_RUN,
                ..contracts::ActionPolicy::default()
            },
            vec![Box::new(Shared(Arc::clone(&engine)))],
        );
        let requests = [
            request("toggle", serde_json::json!({}), None),
            request("select", serde_json::json!({}), None),
        ];
        let batch = engines.invoke_batch_authorized(
            &requests,
            "com.apple.TextEdit",
            ActMode::Inline,
            AuthorizationScope::Always,
        );
        assert!(
            matches!(batch.outcome, ActionOutcome::NeedsConfirmation(_)),
            "{:?}",
            batch.outcome
        );
        assert_eq!(engine.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn the_gate_refuses_a_batch_over_the_current_policy_cap() {
        // The tool checks the cap before offering, but a direct caller or a card offered under
        // a higher cap must meet the gate's own re-read: the limit is policy, not a UI rule.
        let engine = Arc::new(Counting::done());
        let (engines, _) = guarded(
            contracts::ActionPolicy {
                budget: contracts::ActionBudget {
                    per_session: 10,
                    per_hour: 10,
                },
                ..policy(&["toggle", "select"], &[])
            },
            vec![Box::new(Shared(Arc::clone(&engine)))],
        );
        let requests = [
            request("toggle", serde_json::json!({}), None),
            request("select", serde_json::json!({}), None),
        ];
        let batch = engines.invoke_batch(&requests, "com.apple.TextEdit", ActMode::Inline);
        let ActionOutcome::NotDone(issue) = batch.outcome else {
            panic!("a batch over the cap must be refused: {batch:?}");
        };
        assert_eq!(issue.kind, IssueKind::PermissionDenied);
        assert!(issue.message.contains("at most 1"), "{}", issue.message);
        assert_eq!(batch.remaining, 2);
        assert_eq!(engine.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn a_batch_samples_each_step_after_the_earlier_ones_ran() {
        // The panel samples the popup baseline through this hook. It has to run immediately
        // before the step it belongs to: for a last open-menu, the popup an earlier step opened
        // must already be visible in the baseline, or it would be read as the menu that opened.
        let engine = Arc::new(Counting::done());
        let (engines, _) = guarded(
            contracts::ActionPolicy {
                budget: contracts::ActionBudget {
                    per_session: 10,
                    per_hour: 10,
                },
                max_actions_per_run: contracts::MAX_ACTIONS_PER_RUN,
                ..policy(&["toggle", "select"], &[])
            },
            vec![Box::new(Shared(Arc::clone(&engine)))],
        );
        let requests = [
            request("toggle", serde_json::json!({}), None),
            request("select", serde_json::json!({}), None),
        ];
        let waiting = engines.invoke_batch(&requests, "com.apple.TextEdit", ActMode::Inline);
        let ActionOutcome::NeedsConfirmation(ticket) = waiting.outcome else {
            panic!("a batch must ask before it runs: {:?}", waiting.outcome);
        };
        let calls = Arc::clone(&engine);
        let mut seen = Vec::new();
        let mut before = |index: usize, request: &ActionRequest| {
            seen.push((
                index,
                request.verb.clone(),
                calls.calls.load(std::sync::atomic::Ordering::SeqCst),
            ));
            Ok(())
        };
        let batch = engines.invoke_batch_confirmed_with(
            &requests,
            "com.apple.TextEdit",
            ActMode::Inline,
            &ticket,
            &mut before,
        );
        assert!(
            matches!(batch.outcome, ActionOutcome::Done { .. }),
            "{:?}",
            batch.outcome
        );
        assert_eq!(
            seen,
            vec![(0, "toggle".to_string(), 0), (1, "select".to_string(), 1)]
        );
    }

    #[test]
    fn a_batch_hook_refusal_stops_the_step_before_it_runs() {
        // A baseline that cannot be sampled refuses that step only: the earlier reports stay,
        // the refused step keeps its budget, and the card names it.
        let engine = Arc::new(Counting::done());
        let (engines, _) = guarded(
            contracts::ActionPolicy {
                budget: contracts::ActionBudget {
                    per_session: 10,
                    per_hour: 10,
                },
                max_actions_per_run: contracts::MAX_ACTIONS_PER_RUN,
                ..policy(&["toggle", "select"], &[])
            },
            vec![Box::new(Shared(Arc::clone(&engine)))],
        );
        let requests = [
            request("toggle", serde_json::json!({}), None),
            request("select", serde_json::json!({}), None),
        ];
        let waiting = engines.invoke_batch(&requests, "com.apple.TextEdit", ActMode::Inline);
        let ActionOutcome::NeedsConfirmation(ticket) = waiting.outcome else {
            panic!("a batch must ask before it runs: {:?}", waiting.outcome);
        };
        let mut before = |index: usize, _: &ActionRequest| {
            if index == 1 {
                Err(Issue::new(IssueKind::Expired, "no popup baseline"))
            } else {
                Ok(())
            }
        };
        let batch = engines.invoke_batch_confirmed_with(
            &requests,
            "com.apple.TextEdit",
            ActMode::Inline,
            &ticket,
            &mut before,
        );
        let ActionOutcome::NotDone(issue) = batch.outcome else {
            panic!("a refused step stops the batch: {:?}", batch);
        };
        assert!(issue.message.contains("step 2 of 2"), "{}", issue.message);
        assert_eq!(batch.reports.len(), 1);
        assert_eq!(batch.remaining, 1);
        assert_eq!(engine.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn an_irreversible_verb_needs_confirmation_and_never_dispatches() {
        let engine = Arc::new(Counting::done());
        let (engines, _) = guarded(
            policy(&["delete"], &["delete"]),
            vec![Box::new(Shared(Arc::clone(&engine)))],
        );
        let delete = request("delete", serde_json::json!({}), None);
        let report = engines.invoke(&delete, "com.apple.TextEdit", ActMode::Inline);
        let ActionOutcome::NeedsConfirmation(ticket) = report.outcome.clone() else {
            panic!(
                "an irreversible verb must need confirmation: {:?}",
                report.outcome
            );
        };
        assert!(!report.receipt.dispatched);
        assert_eq!(
            engine.calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the engine never saw an unconfirmed action"
        );

        // The UI-only confirmed retry spends the ticket and reaches the engine once.
        let confirmed =
            engines.invoke_confirmed(&delete, "com.apple.TextEdit", ActMode::Inline, &ticket);
        assert!(matches!(confirmed.outcome, ActionOutcome::Done { .. }));
        assert_eq!(engine.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let replay =
            engines.invoke_confirmed(&delete, "com.apple.TextEdit", ActMode::Inline, &ticket);
        assert!(matches!(
            replay.outcome,
            ActionOutcome::NotDone(Issue {
                kind: IssueKind::PermissionDenied,
                ..
            })
        ));
        assert_eq!(engine.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn an_unwritable_audit_refuses_before_dispatch() {
        let engine = Arc::new(Counting::done());
        let audit = Arc::new(TestAudit::default());
        *audit.fail_after.lock().unwrap() = Some(0);
        let guard = Arc::new(Guard::new(
            Arc::new(TestPolicy(Mutex::new(policy(&["invoke"], &[])))),
            Arc::clone(&audit) as Arc<dyn guard::api::AuditPort>,
        ));
        let engines = Engines::new(guard, vec![Box::new(Shared(Arc::clone(&engine)))]);
        let report = engines.invoke(&click(), "com.apple.TextEdit", ActMode::Inline);
        assert!(matches!(
            report.outcome,
            ActionOutcome::NotDone(Issue {
                kind: IssueKind::Failed,
                ..
            })
        ));
        assert!(!report.receipt.dispatched);
        assert_eq!(engine.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn an_audit_failure_after_the_run_stays_visible_in_the_report() {
        let engine = Arc::new(Counting::done());
        let audit = Arc::new(TestAudit::default());
        *audit.fail_after.lock().unwrap() = Some(1);
        let guard = Arc::new(Guard::new(
            Arc::new(TestPolicy(Mutex::new(policy(&["invoke"], &[])))),
            Arc::clone(&audit) as Arc<dyn guard::api::AuditPort>,
        ));
        let engines = Engines::new(guard, vec![Box::new(Shared(Arc::clone(&engine)))]);
        let report = engines.invoke(&click(), "com.apple.TextEdit", ActMode::Inline);
        assert!(matches!(report.outcome, ActionOutcome::Done { .. }));
        assert!(report.receipt.dispatched);
        assert_eq!(report.receipt.issues.len(), 1);
        assert_eq!(report.receipt.issues[0].kind, IssueKind::Failed);
        assert_eq!(engine.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn the_ladder_skips_unsupported_rungs_and_stops_on_any_other_answer() {
        let unsupported = Arc::new(Counting::unsupported());
        let done = Arc::new(Counting::done());
        let (engines, _) = guarded(
            policy(&["invoke"], &[]),
            vec![
                Box::new(Shared(Arc::clone(&unsupported))),
                Box::new(Shared(Arc::clone(&done))),
            ],
        );
        let report = engines.invoke(&click(), "com.apple.TextEdit", ActMode::Inline);
        assert!(matches!(report.outcome, ActionOutcome::Done { .. }));
        assert_eq!(
            unsupported.calls.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert_eq!(done.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn a_panicking_engine_is_a_failed_rung_not_a_crash() {
        let (engines, _) = guarded(policy(&["invoke"], &[]), vec![Box::new(Panicking)]);
        let report = engines.invoke(&click(), "com.apple.TextEdit", ActMode::Inline);
        assert!(matches!(
            report.outcome,
            ActionOutcome::NotDone(Issue {
                kind: IssueKind::Failed,
                ..
            })
        ));
        assert!(!report.receipt.dispatched);
    }

    #[test]
    fn an_unregistered_ladder_answers_unsupported() {
        let (engines, _) = guarded(policy(&["invoke"], &[]), Vec::new());
        let report = engines.invoke(&click(), "com.apple.TextEdit", ActMode::Inline);
        assert!(matches!(
            report.outcome,
            ActionOutcome::NotDone(Issue {
                kind: IssueKind::Unsupported,
                ..
            })
        ));
    }

    #[test]
    fn the_audit_lines_carry_the_decision_but_never_the_target_or_value() {
        let value = "a secret value";
        let (engines, audit) = guarded(
            policy(&["set-value"], &[]),
            vec![Box::new(QuietNodeEngine::new(
                Arc::new(FakeDriver::ok(Some(value))),
                Arc::new(FakeSnapshots(found())),
                "uia",
            ))],
        );
        let request = request(
            "set-value",
            serde_json::json!({ "value": value }),
            Some(ActionTarget::Node(reference())),
        );
        let report = engines.invoke(&request, "com.apple.TextEdit", ActMode::Inline);
        assert!(matches!(report.outcome, ActionOutcome::Done { .. }));
        let events = audit.events.lock().unwrap();
        assert_eq!(events.len(), 2, "will-act and result");
        for event in events.iter() {
            assert_eq!(event.source, "engines");
            assert!(
                event.message.contains("com.apple.TextEdit"),
                "{}",
                event.message
            );
            assert!(!event.message.contains(value), "{}", event.message);
            assert!(!event.message.contains("uia-rt:1.2"), "{}", event.message);
        }
    }

    #[test]
    fn a_verification_decided_after_dispatch_gets_its_own_audit_line() {
        let (engines, audit) = guarded(
            policy(&["scroll-to"], &[]),
            vec![Box::new(Counting::done())],
        );
        let request = request("scroll-to", serde_json::json!({}), None);
        let report = engines.invoke(&request, "com.apple.TextEdit", ActMode::Inline);
        assert!(matches!(report.outcome, ActionOutcome::Done { .. }));
        engines
            .record_verification(&request, "com.apple.TextEdit", ActMode::Inline)
            .expect("the audit line is writable");
        let events = audit.events.lock().unwrap();
        assert_eq!(events.len(), 3, "will-act, result and verification lines");
        assert_eq!(events[2].source, "engines");
        assert!(
            events[2]
                .message
                .contains("verified by the renewed snapshot"),
            "{}",
            events[2].message
        );
    }

    #[test]
    fn a_newline_in_a_verb_cannot_forge_an_audit_line() {
        let (engines, audit) = guarded(
            policy(&["invoke\nforged"], &[]),
            vec![Box::new(Counting::done())],
        );
        let request = request("invoke\nforged", serde_json::json!({}), None);
        let _ = engines.invoke(&request, "com.apple.TextEdit", ActMode::Inline);
        let events = audit.events.lock().unwrap();
        assert!(events.iter().all(|event| !event.message.contains('\n')));
    }
}
