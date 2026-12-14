use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{EvidenceHandle, Issue, NodeRef};

/// The most actions one batch may carry. The policy may lower it (`max_actions_per_run`) and
/// defaults to one, but no policy can raise it past this ceiling.
pub const MAX_ACTIONS_PER_RUN: u32 = 5;

/// The default per-run action limit: one action, as before batches existed.
const DEFAULT_ACTIONS_PER_RUN: u32 = 1;

/// What the agent asks Tweakie's `act` tool to do (ADR-0004). The Tweaker's normalizer turns it
/// into the engine-neutral form its router reads.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionRequest {
    /// What to do, e.g. "click", "type", "set-value".
    pub verb: String,
    pub target: Option<ActionTarget>,
    pub args: serde_json::Value,
}

/// Replace every string leaf with a marker. The arguments carry the payload an input verb sends,
/// and a future argument shape or a misplaced key must not print it, so the redaction is by
/// value rather than by a list of key names.
fn redact_strings(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => *text = "<redacted>".into(),
        serde_json::Value::Array(items) => items.iter_mut().for_each(redact_strings),
        serde_json::Value::Object(map) => map.values_mut().for_each(redact_strings),
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

impl fmt::Debug for ActionRequest {
    /// Input text stays out of every debug log, including when the request sits inside an
    /// `ActionOffer`; the verb, target and the argument structure still print.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut args = self.args.clone();
        redact_strings(&mut args);
        f.debug_struct("ActionRequest")
            .field("verb", &self.verb)
            .field("target", &self.target)
            .field("args", &args)
            .finish()
    }
}

/// The verbs `desktop.act` accepts for a snapshot node. All but the input verbs act through the
/// node's accessibility pattern (UI Automation on Windows, AX on macOS) and never move the
/// pointer or write the clipboard. `type`, `paste` and `key` are the input verbs: they locate and
/// focus the node through accessibility, then send text as keystrokes or a paste, or one
/// allowlisted key. `paste` saves and restores the user's clipboard around the write. All three
/// run only inline. Key chords are a separate class and never these verbs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeVerb {
    Invoke,
    SetValue,
    Toggle,
    Select,
    Expand,
    Collapse,
    Scroll,
    ScrollTo,
    /// Press the node and address the menu it opens in its own window.
    OpenMenu,
    /// Focus the node and send it text as keystrokes. Writes no clipboard, runs only inline, and
    /// is confirmed every time rather than covered by a standing grant alone.
    Type,
    /// Focus the node and paste text into it, saving the user's clipboard first and restoring it
    /// after. Only a text-only clipboard is replaced; a clipboard holding anything else is
    /// refused untouched. Runs only inline and is confirmed every time, like `type`.
    Paste,
    /// Focus the node and send it one allowlisted key. Chords and macros are refused, so a key
    /// cannot become a shortcut or a text payload. Runs only inline and is confirmed every time.
    Key,
}

impl NodeVerb {
    /// Every semantic verb, in the order the tool schema lists them.
    pub const ALL: [Self; 12] = [
        Self::Invoke,
        Self::SetValue,
        Self::Toggle,
        Self::Select,
        Self::Expand,
        Self::Collapse,
        Self::OpenMenu,
        Self::Scroll,
        Self::ScrollTo,
        Self::Type,
        Self::Paste,
        Self::Key,
    ];

    /// The verb's model-facing name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Invoke => "invoke",
            Self::SetValue => "set-value",
            Self::Toggle => "toggle",
            Self::Select => "select",
            Self::Expand => "expand",
            Self::Collapse => "collapse",
            Self::Scroll => "scroll",
            Self::ScrollTo => "scroll-to",
            Self::OpenMenu => "open-menu",
            Self::Type => "type",
            Self::Paste => "paste",
            Self::Key => "key",
        }
    }

    /// The semantic verb `verb` names, or `None` when it names none of them.
    pub fn parse(verb: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|known| known.as_str() == verb)
    }

    /// Whether this verb needs the user's confirmation every time, whatever the policy says: an
    /// input verb changes content the user must see the moment it happens, so a standing grant
    /// authorizes the attempt, never the write. Guard and the panel both read this one rule.
    pub const fn needs_confirmation(self) -> bool {
        matches!(self, Self::Type | Self::Paste | Self::Key)
    }

    /// Whether this verb may appear in a batch. The input verbs focus the target and depend on
    /// the keyboard layout and the user's idle state, so they stay one action per call; every
    /// semantic verb acts through the node's own pattern and may be batched.
    pub const fn batchable(self) -> bool {
        !self.needs_confirmation()
    }

    /// Whether this verb may run while another window is in front. Only the pattern verbs that
    /// do not depend on focus qualify; text input stays inline, and a menu opens a new window
    /// the user has to see, so it stays inline too.
    pub const fn background_allowed(self) -> bool {
        matches!(
            self,
            Self::Invoke
                | Self::SetValue
                | Self::Toggle
                | Self::Select
                | Self::Expand
                | Self::Collapse
                | Self::Scroll
                | Self::ScrollTo
        )
    }
}

/// Whether `verb` always needs a fresh confirmation by contract rather than by policy. An
/// unknown verb is left to the policy; only a known input verb is unconditional.
pub fn always_confirmed(verb: &str) -> bool {
    NodeVerb::parse(verb).is_some_and(NodeVerb::needs_confirmation)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActionTarget {
    Evidence(EvidenceHandle),
    /// A P5 snapshot reference: the snapshot and stable node id the model read. The acting path
    /// re-resolves it first, so a reference to another or an old read expires instead of being
    /// mapped onto the current tree.
    Node(NodeRef),
    /// An accessibility path.
    AxPath(String),
    /// Fractions (0..=1) of the display, origin top-left.
    Point {
        x: f64,
        y: f64,
    },
}

/// Where an action runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActMode {
    /// The user's foreground window, with a visible cursor.
    #[default]
    Inline,
    /// Background windows, a headless browser or a virtual display.
    Background,
}

impl ActMode {
    /// The mode's wire name, as the tool argument and the audit line spell it.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Background => "background",
        }
    }

    /// The mode a tool argument names. An unknown value is `None`, never a guess.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "inline" => Some(Self::Inline),
            "background" => Some(Self::Background),
            _ => None,
        }
    }
}

/// Names an action waiting for the user's yes; the Runtime hands it back to `confirm`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConfirmTicket(pub String);

/// The user's standing permission for one app's actions (P6, ADR-0004). `app` is the stable id
/// the capture allowlist uses (bundle id on macOS, executable path on Windows), never a display
/// name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActionGrant {
    pub app: String,
    /// The verbs this grant covers. A verb not named here is denied.
    pub verbs: Vec<String>,
    /// `None` grants only `ActMode::Inline`; `Some(mode)` grants exactly that mode. A
    /// `Background` grant never silently accepts an `Inline` request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ActMode>,
    /// The grant's own action allowance. An authorization always carries one, so a
    /// zero policy-wide budget cannot refuse the grant it was given for. `None` (a hand-written
    /// grant) falls back to [`ActionPolicy::budget`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<ActionBudget>,
}

/// How many actions Guard allows before it refuses (P6). Zero means none.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActionBudget {
    pub per_session: u32,
    pub per_hour: u32,
}

/// The local action policy Guard reads (P6). It is a projection of the existing primitives (the
/// capture allowlist's stable ids, budgets, confirmation and the e-stop), not a new configuration
/// language. The default grants nothing and allows one action per run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActionPolicy {
    pub grants: Vec<ActionGrant>,
    pub budget: ActionBudget,
    /// Verbs that always need a fresh ticket, even when a grant covers them.
    #[serde(default)]
    pub irreversible: Vec<String>,
    /// The persisted e-stop. Guard refuses every action while this or its runtime flag is set,
    /// so a restart cannot clear the stop.
    #[serde(default)]
    pub stopped: bool,
    /// The most actions one batch may run. `1` (the default) refuses every batch, so batching is
    /// opt-in through policy. A larger value is capped at [`MAX_ACTIONS_PER_RUN`].
    #[serde(default)]
    pub max_actions_per_run: u32,
}

impl Default for ActionPolicy {
    fn default() -> Self {
        Self {
            grants: Vec::new(),
            budget: ActionBudget::default(),
            irreversible: Vec::new(),
            stopped: false,
            max_actions_per_run: DEFAULT_ACTIONS_PER_RUN,
        }
    }
}

impl ActionPolicy {
    /// The effective per-run limit. A policy file that omits the field, or a hand-built value,
    /// cannot remove the ceiling: the result is always at least one and at most
    /// [`MAX_ACTIONS_PER_RUN`].
    pub fn actions_per_run(&self) -> u32 {
        self.max_actions_per_run.clamp(1, MAX_ACTIONS_PER_RUN)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActionOutcome {
    /// It ran. `rung` is the engine ladder rung used; `verified` whether the Verifier saw the
    /// effect.
    Done { rung: String, verified: bool },
    /// Irreversible or outside a grant: the user must confirm first.
    NeedsConfirmation(ConfirmTicket),
    /// No grant covers the action: the panel offers the user a session or always authorization.
    /// Nothing ran and no budget was spent.
    NeedsAuthorization,
    /// Nothing changed, and why.
    NotDone(Issue),
}

/// The effects one action may have had, derived cheaply by the engine rather than sampled from
/// pixels. A quiet accessibility action changes no focus, cursor, clipboard or window by design.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActionEffects {
    pub focus_changed: bool,
    pub cursor_moved: bool,
    pub clipboard_changed: bool,
    pub windows_changed: bool,
    pub text_changed: bool,
}

/// What a verifier observed about the target after an action ran. It is UI and audit evidence
/// only: the model-facing [`ActionSummary`] never carries it. A facet the observation could not
/// decide stays `None`, and an unknown facet never verifies anything.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActionObservation {
    /// The target was still present when it was re-read. `None` when the re-read failed or ran
    /// out of budget, which is not evidence that the node disappeared.
    pub target_present: Option<bool>,
    /// The bound window still existed when the observation ran.
    pub window_exists: Option<bool>,
    /// The target held keyboard focus after the action; `None` when unread.
    pub focused: Option<bool>,
    /// The target's value after the action, bounded by the driver's read cap. `None` is unknown,
    /// never an empty value.
    pub value_now: Option<String>,
    /// The verb's postcondition as the observation decided it. `None` when the verb has no
    /// generic postcondition (`invoke`) or the observation could not decide it; only `Some(true)`
    /// verifies the action.
    pub postcondition: Option<bool>,
}

/// What one engine call did, as the UI shows it. `dispatched` and `verified` stay separate: an
/// accepted call whose effect was not observed is dispatched but not verified, never "done".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionReceipt {
    /// The engine ladder rung that handled the call.
    pub rung: String,
    pub mode: ActMode,
    pub target: Option<ActionTarget>,
    /// The engine was asked to act and the OS accepted the call.
    pub dispatched: bool,
    /// A verifier observed the intended effect, not merely "no error".
    pub verified: bool,
    /// The target facts the verifier observed, for the UI and the audit trail.
    #[serde(default)]
    pub observation: ActionObservation,
    #[serde(default)]
    pub effects: ActionEffects,
    #[serde(default)]
    pub issues: Vec<Issue>,
}

/// One action's outcome plus the receipt. The UI receives this; the model only ever receives a
/// ticket-free summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionReport {
    pub outcome: ActionOutcome,
    pub receipt: ActionReceipt,
}

/// One batch's outcome plus every executed step's report. The UI shows the card and the failed
/// step; the model gets the ticket-free [`ActionSummary`].
#[derive(Debug, Clone, PartialEq)]
pub struct ActionBatchReport {
    pub outcome: ActionOutcome,
    /// One report per step that ran, in order. A step after the failing one has no report.
    pub reports: Vec<ActionReport>,
    /// Steps that did not run after the batch stopped at its first failure.
    pub remaining: u32,
}

/// The model-facing view of one batch step. Like [`ActionSummary`] it never carries the target or
/// the arguments; `issue` is the action's own message, which never holds input text either.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionStepSummary {
    pub verb: String,
    /// The step ran to a completed action.
    #[serde(default)]
    pub done: bool,
    pub dispatched: bool,
    pub verified: bool,
    #[serde(default)]
    pub effects: ActionEffects,
    /// Present when the step did not complete; the batch stopped after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<Issue>,
}

/// The model-facing view of one action: what ran, through which rung, and whether its effect was
/// observed. It never carries the target, the arguments or the confirmation ticket; a pending
/// confirmation is reduced to [`Self::needs_confirmation`]. A batch uses the same shape with one
/// [`ActionStepSummary`] per step and `remaining` naming the steps a failure left unrun.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionSummary {
    pub verb: String,
    /// The ladder rung that handled the call; `None` when no engine ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rung: Option<String>,
    pub dispatched: bool,
    pub verified: bool,
    #[serde(default)]
    pub effects: ActionEffects,
    /// The action is waiting for the user's confirmation in the panel; nothing ran yet.
    #[serde(default)]
    pub needs_confirmation: bool,
    /// The action is waiting for the user's authorization in the panel; nothing ran yet.
    #[serde(default)]
    pub needs_authorization: bool,
    /// The snapshot the window — or the menu it opened — was re-read as after a scroll,
    /// scroll-to or open-menu; every earlier reference expired. `None` for a verb that leaves
    /// what is addressable unchanged or a renewal that failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<crate::SnapshotId>,
    /// A batch's steps, in order. Empty for a single action.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<ActionStepSummary>,
    /// Steps the batch did not run because it stopped at its first failure. Zero for a single
    /// action and for a batch that ran every step.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub remaining: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl ActionSummary {
    /// The summary of `report` for `request`. A ticket is mapped to `needs_confirmation` and is
    /// never copied out.
    pub fn of(request: &ActionRequest, report: &ActionReport) -> Self {
        let rung = (!report.receipt.rung.is_empty()).then(|| report.receipt.rung.clone());
        Self {
            verb: request.verb.clone(),
            rung,
            dispatched: report.receipt.dispatched,
            verified: report.receipt.verified,
            effects: report.receipt.effects,
            needs_confirmation: matches!(report.outcome, ActionOutcome::NeedsConfirmation(_)),
            needs_authorization: matches!(report.outcome, ActionOutcome::NeedsAuthorization),
            snapshot: None,
            steps: Vec::new(),
            remaining: 0,
        }
    }

    /// The summary of `batch` for `requests`. A step without a report did not run; its issue is
    /// the failure that stopped the batch. The batch is verified only when every step ran and
    /// verified.
    pub fn of_batch(requests: &[ActionRequest], batch: &ActionBatchReport) -> Self {
        let steps: Vec<ActionStepSummary> = requests
            .iter()
            .enumerate()
            .map(|(index, request)| match batch.reports.get(index) {
                Some(report) => ActionStepSummary {
                    verb: request.verb.clone(),
                    done: matches!(report.outcome, ActionOutcome::Done { .. }),
                    dispatched: report.receipt.dispatched,
                    verified: report.receipt.verified,
                    effects: report.receipt.effects,
                    issue: match &report.outcome {
                        ActionOutcome::NotDone(issue) => Some(issue.clone()),
                        _ => None,
                    },
                },
                None => ActionStepSummary {
                    verb: request.verb.clone(),
                    done: false,
                    dispatched: false,
                    verified: false,
                    effects: ActionEffects::default(),
                    issue: None,
                },
            })
            .collect();
        let mut effects = ActionEffects::default();
        for step in &steps {
            effects.focus_changed |= step.effects.focus_changed;
            effects.cursor_moved |= step.effects.cursor_moved;
            effects.clipboard_changed |= step.effects.clipboard_changed;
            effects.windows_changed |= step.effects.windows_changed;
            effects.text_changed |= step.effects.text_changed;
        }
        Self {
            verb: "batch".into(),
            rung: None,
            dispatched: steps.iter().any(|step| step.dispatched),
            verified: batch.remaining == 0
                && !steps.is_empty()
                && steps.iter().all(|step| step.done && step.verified),
            effects,
            needs_confirmation: matches!(batch.outcome, ActionOutcome::NeedsConfirmation(_)),
            needs_authorization: matches!(batch.outcome, ActionOutcome::NeedsAuthorization),
            snapshot: None,
            steps,
            remaining: batch.remaining,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_semantic_verb_round_trips_its_name() {
        for verb in NodeVerb::ALL {
            assert_eq!(NodeVerb::parse(verb.as_str()), Some(verb));
        }
        assert_eq!(NodeVerb::parse("click"), None);
        assert_eq!(NodeVerb::parse(""), None);
    }

    #[test]
    fn only_focus_independent_verbs_may_run_in_the_background() {
        let allowed: Vec<_> = NodeVerb::ALL
            .into_iter()
            .filter(|verb| verb.background_allowed())
            .collect();
        assert_eq!(
            allowed,
            [
                NodeVerb::Invoke,
                NodeVerb::SetValue,
                NodeVerb::Toggle,
                NodeVerb::Select,
                NodeVerb::Expand,
                NodeVerb::Collapse,
                NodeVerb::Scroll,
                NodeVerb::ScrollTo,
            ]
        );
        for verb in [
            NodeVerb::OpenMenu,
            NodeVerb::Type,
            NodeVerb::Paste,
            NodeVerb::Key,
        ] {
            assert!(!verb.background_allowed(), "{}", verb.as_str());
        }
    }

    #[test]
    fn the_request_debug_never_carries_input_text() {
        let request = ActionRequest {
            verb: "type".into(),
            target: None,
            args: serde_json::json!({
                "text": "a secret note",
                "count": 2,
                "nested": {"input": {"text": "a nested secret"}},
                "list": ["a listed secret"]
            }),
        };
        let rendered = format!("{request:?}");
        for secret in ["a secret note", "a nested secret", "a listed secret"] {
            assert!(!rendered.contains(secret), "{rendered}");
        }
        assert!(rendered.contains("<redacted>"), "{rendered}");
        assert!(rendered.contains("count"), "{rendered}");
    }

    #[test]
    fn only_an_input_verb_is_confirmed_by_contract() {
        assert!(always_confirmed("type"));
        assert!(always_confirmed("paste"));
        assert!(always_confirmed("key"));
        for verb in NodeVerb::ALL
            .into_iter()
            .filter(|verb| !verb.needs_confirmation())
        {
            assert!(!always_confirmed(verb.as_str()), "{}", verb.as_str());
        }
        assert!(!always_confirmed("click"));
    }

    #[test]
    fn the_default_policy_grants_nothing() {
        let policy = ActionPolicy::default();
        assert!(policy.grants.is_empty());
        assert_eq!(policy.budget, ActionBudget::default());
        assert_eq!(policy.budget.per_session, 0);
        assert_eq!(policy.budget.per_hour, 0);
        assert!(!policy.stopped);
    }

    #[test]
    fn a_grant_without_a_mode_leaves_it_out_and_round_trips() {
        let policy = ActionPolicy {
            grants: vec![ActionGrant {
                app: "com.apple.TextEdit".into(),
                verbs: vec!["click".into(), "type".into()],
                mode: None,
                budget: None,
            }],
            budget: ActionBudget {
                per_session: 3,
                per_hour: 10,
            },
            irreversible: vec!["delete".into()],
            stopped: false,
            max_actions_per_run: 1,
        };
        let json = serde_json::to_string(&policy).unwrap();
        assert!(!json.contains("\"mode\""), "{json}");
        assert_eq!(serde_json::from_str::<ActionPolicy>(&json).unwrap(), policy);
    }

    #[test]
    fn a_grant_budget_round_trips_and_is_omitted_when_absent() {
        let mut grant = ActionGrant {
            app: "com.apple.TextEdit".into(),
            verbs: vec!["click".into()],
            mode: None,
            budget: None,
        };
        let json = serde_json::to_string(&grant).unwrap();
        assert!(!json.contains("\"budget\""), "{json}");
        assert_eq!(serde_json::from_str::<ActionGrant>(&json).unwrap(), grant);

        grant.budget = Some(ActionBudget {
            per_session: 3,
            per_hour: 15,
        });
        let json = serde_json::to_string(&grant).unwrap();
        assert_eq!(serde_json::from_str::<ActionGrant>(&json).unwrap(), grant);
    }

    #[test]
    fn an_authorization_is_summarized_without_a_ticket() {
        let request = ActionRequest {
            verb: "invoke".into(),
            target: None,
            args: serde_json::Value::Null,
        };
        let report = ActionReport {
            outcome: ActionOutcome::NeedsAuthorization,
            receipt: ActionReceipt {
                rung: String::new(),
                mode: ActMode::Inline,
                target: None,
                dispatched: false,
                verified: false,
                observation: ActionObservation::default(),
                effects: ActionEffects::default(),
                issues: Vec::new(),
            },
        };
        let summary = ActionSummary::of(&request, &report);
        assert!(summary.needs_authorization);
        assert!(!summary.needs_confirmation);
        assert!(!summary.dispatched);
    }

    #[test]
    fn a_partial_stored_policy_stays_default_deny() {
        let partial: ActionPolicy = serde_json::from_str(r#"{"stopped":true}"#).unwrap();
        assert!(partial.stopped);
        assert!(partial.grants.is_empty());
        assert_eq!(partial.budget.per_session, 0);
        assert_eq!(partial.budget.per_hour, 0);

        // A hand-edited budget or grant missing fields loads with the missing parts at their
        // default (zero budget, empty verb list), never as an error and never as an allowance.
        let edited: ActionPolicy = serde_json::from_str(
            r#"{"grants":[{"app":"com.example"}],"budget":{"per_session":5}}"#,
        )
        .unwrap();
        assert_eq!(edited.grants.len(), 1);
        assert!(edited.grants[0].verbs.is_empty());
        assert_eq!(edited.grants[0].mode, None);
        assert_eq!(edited.budget.per_session, 5);
        assert_eq!(edited.budget.per_hour, 0);
    }

    #[test]
    fn a_node_target_round_trips_as_its_snapshot_and_node() {
        use crate::{NodeId, SnapshotId};

        let target = ActionTarget::Node(NodeRef {
            snapshot: SnapshotId("s-1".into()),
            node: NodeId("uia-rt:1.2".into()),
        });
        let json = serde_json::to_string(&target).unwrap();
        assert_eq!(json, r#"{"node":{"snapshot":"s-1","node":"uia-rt:1.2"}}"#);
        assert_eq!(serde_json::from_str::<ActionTarget>(&json).unwrap(), target);
    }

    #[test]
    fn the_summary_never_carries_the_ticket_or_the_arguments() {
        let request = ActionRequest {
            verb: "delete".into(),
            target: Some(ActionTarget::Point { x: 0.5, y: 0.25 }),
            args: serde_json::json!({ "body": "a secret page body" }),
        };
        let report = ActionReport {
            outcome: ActionOutcome::NeedsConfirmation(ConfirmTicket("t-secret".into())),
            receipt: ActionReceipt {
                rung: String::new(),
                mode: ActMode::Inline,
                target: request.target.clone(),
                dispatched: false,
                verified: false,
                observation: ActionObservation {
                    target_present: Some(true),
                    value_now: Some("a secret page body".into()),
                    ..ActionObservation::default()
                },
                effects: ActionEffects::default(),
                issues: Vec::new(),
            },
        };
        let summary = ActionSummary::of(&request, &report);
        assert!(summary.needs_confirmation);
        assert!(!summary.dispatched);
        assert_eq!(summary.verb, "delete");
        assert_eq!(summary.rung, None);
        let json = serde_json::to_string(&summary).unwrap();
        assert!(!json.contains("t-secret"), "{json}");
        assert!(!json.contains("secret page body"), "{json}");
        assert!(!json.contains("0.5"), "{json}");
        assert!(!json.contains("observation"), "{json}");
        assert!(!json.contains("postcondition"), "{json}");
    }

    #[test]
    fn a_receipt_keeps_dispatch_and_verification_separate() {
        let receipt = ActionReceipt {
            rung: "uia".into(),
            mode: ActMode::Background,
            target: None,
            dispatched: true,
            verified: false,
            observation: ActionObservation {
                target_present: Some(true),
                window_exists: Some(true),
                focused: Some(false),
                value_now: Some("a secret page body".into()),
                postcondition: Some(false),
            },
            effects: ActionEffects::default(),
            issues: Vec::new(),
        };
        let report = ActionReport {
            outcome: ActionOutcome::Done {
                rung: "uia".into(),
                verified: false,
            },
            receipt,
        };
        let json = serde_json::to_string(&report).unwrap();
        let back: ActionReport = serde_json::from_str(&json).unwrap();
        assert!(back.receipt.dispatched);
        assert!(!back.receipt.verified);
        assert_eq!(back.receipt.effects, ActionEffects::default());
        assert_eq!(
            back.outcome,
            ActionOutcome::Done {
                rung: "uia".into(),
                verified: false
            }
        );
    }
}
