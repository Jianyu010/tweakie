//! The ModelRouter (RFC #198, issue #197): picks the execution lane for a task that passed
//! the Core gate — a cheap structured one-shot call through `inference` for proactive
//! ambient observations (`SelectionStable`, `VideoPauseOrSeek`, `ErrorDialog`), or a full
//! agent session through `model-call` for explicit user questions from the Raised Chatbox
//! and multi-step investigations. The choice is `contracts::ModelRouteKind`; the budget is
//! fitted from `rules::BudgetRules` against what the theme session has already spent.
//!
//! Both lanes sit behind small port traits — the concrete wiring (the real `inference`
//! client, a Tokio runtime for `AgentProvider`) lands in a later wave. Unit tests inject
//! fakes and never call a real model or the network.

use std::time::Duration;

use common::Cancel;
use contracts::{
    Budget, ContextBundle, EvidenceContent, Issue, IssueKind, ModelCallOrigin, ModelMode,
    ModelRouteKind, ObservationEvent, ThemeSessionId,
};
use media_manager::api::ConversationTurn;
use model_call::api::{AnswerStream, AskRequest};
use rules::RuleSet;

use crate::harness::context_engine::ContextEngine;

/// The one-shot lane's answer: the structured value plus the usage the call actually
/// reported, so the caller accounts real spend against the session ceiling instead of the
/// cap it allowed (F14).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OneShotAnswer {
    pub value: serde_json::Value,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// The one-shot lane's seam: a structured small-model call (implemented by `inference` in a
/// later wave). `images` are JPEGs; the budget caps time and tokens; a pre-set `cancel` must
/// stop the call before it starts.
pub trait OneShotModelPort: Send + Sync {
    fn infer(
        &self,
        prompt: &str,
        images: &[Vec<u8>],
        budget: Budget,
        cancel: &Cancel,
    ) -> Result<OneShotAnswer, Issue>;
}

/// What an agent session answered: the collected text plus its reported usage.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentReply {
    pub text: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// An opened agent lane: the provider's stream plus the plan's degradation notes. `stream` is
/// `None` when the plan had no spend left; the caller must not wait for an answer then.
pub struct AgentOpen {
    pub stream: Option<AnswerStream>,
    pub issues: Vec<Issue>,
}

/// The agent lane's seam: a full `AgentProvider` session through `model-call` (implemented
/// by the runtime wiring, which owns the Tokio runtime the providers need).
pub trait AgentSessionPort: Send + Sync {
    /// Opens the provider's answer stream. Dropping it cancels the request. The port owns
    /// progress, usage and cancellation; the caller keeps accounting in `Session`.
    fn open(&self, request: AskRequest) -> Result<AnswerStream, Issue>;

    /// The blocking form the retired `run` path still uses, until #429 deletes it with
    /// `WorkflowManagement::explicit_ask`. Every port states it explicitly: a streaming-only
    /// adapter returns an error rather than inheriting a silent success.
    fn ask(
        &self,
        request: AskRequest,
        budget: Budget,
        cancel: &Cancel,
    ) -> Result<AgentReply, Issue>;
}

/// What is to be routed. `Ambient` is a proactive observation that passed the Core gate;
/// `Explicit` is the user's own question from the Raised Chatbox (or a direct call).
#[derive(Debug, Clone, PartialEq)]
pub enum ModelTask {
    Ambient {
        event: ObservationEvent,
    },
    Explicit {
        question: String,
        bundle: ContextBundle,
        history: Vec<ConversationTurn>,
        /// The execution shape the caller asks for. Static by design: the router never infers
        /// it and never decides it from the content (ADR-0011).
        mode: ModelMode,
    },
}

/// The routed call, ready to run: the lane, the fitted payload and the budget it may spend.
#[derive(Debug, Clone)]
pub struct LanePlan {
    pub kind: ModelRouteKind,
    /// Who initiated the call; with the requested/effective modes, the decision is observable
    /// without re-running it (ADR-0011).
    pub origin: ModelCallOrigin,
    pub requested_mode: ModelMode,
    pub effective_mode: ModelMode,
    /// The one-shot prompt; empty on the agent lane.
    pub prompt: String,
    /// JPEGs for the one-shot call, taken from the event's image evidence.
    pub images: Vec<Vec<u8>>,
    /// The agent request; `None` on the one-shot lane.
    pub request: Option<AskRequest>,
    pub budget: Budget,
    /// Notes for a degradation (a session with no budget left): the plan still exists, but
    /// the caller should expect zero spend.
    pub issues: Vec<Issue>,
}

/// The finished run: the structured one-shot value or the agent's text, plus what it spent
/// so the Core can account it against the session ceiling.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelRun {
    pub kind: ModelRouteKind,
    /// The one-shot lane's structured answer.
    pub value: Option<serde_json::Value>,
    /// The agent lane's collected answer text.
    pub text: String,
    pub tokens_spent: u64,
    pub issues: Vec<Issue>,
}

impl Default for ModelRun {
    fn default() -> Self {
        Self {
            kind: ModelRouteKind::OneShotModel,
            value: None,
            text: String::new(),
            tokens_spent: 0,
            issues: Vec::new(),
        }
    }
}

/// Routes tasks by kind and complexity. Stateless beyond the rules and the context engine;
/// budgets are fitted against the session spend the caller reports.
#[derive(Debug, Clone)]
pub struct ModelRouter {
    rules: RuleSet,
    engine: ContextEngine,
}

/// The outcome of the origin + mode decision: the lane, the mode that will actually run, and
/// the notes for any degradation. Pure data; the caller reports the notes.
#[derive(Debug, Clone, PartialEq)]
pub struct ModeResolution {
    pub origin: ModelCallOrigin,
    pub requested: ModelMode,
    pub effective: ModelMode,
    pub lane: ModelRouteKind,
    pub issues: Vec<Issue>,
}

impl ModelRouter {
    pub fn new(rules: RuleSet, engine: ContextEngine) -> Self {
        Self { rules, engine }
    }

    /// The single place that states the lane for every origin/mode pair (ADR-0011). Pure: no
    /// `self`, no I/O, no rules or provider dependency, so a caller can resolve before building
    /// a request. It degrades, never upgrades: an unsupported mode keeps a supported lane and
    /// carries an `Unsupported` note.
    pub fn resolve_mode(origin: ModelCallOrigin, requested: ModelMode) -> ModeResolution {
        let (lane, effective, issue) = match (origin, requested) {
            (ModelCallOrigin::Explicit, ModelMode::SingleTurn) => {
                (ModelRouteKind::AgentSession, ModelMode::SingleTurn, None)
            }
            (ModelCallOrigin::Explicit, ModelMode::AgentLoop) => (
                ModelRouteKind::AgentSession,
                ModelMode::SingleTurn,
                Some(Issue::new(
                    IssueKind::Unsupported,
                    "the agent loop is not built; answering single-turn",
                )),
            ),
            (ModelCallOrigin::Proactive, ModelMode::SingleTurn) => {
                (ModelRouteKind::OneShotModel, ModelMode::SingleTurn, None)
            }
            (ModelCallOrigin::Proactive, ModelMode::AgentLoop) => (
                ModelRouteKind::OneShotModel,
                ModelMode::SingleTurn,
                Some(Issue::new(
                    IssueKind::Unsupported,
                    "proactive calls are single-turn only",
                )),
            ),
        };
        ModeResolution {
            origin,
            requested,
            effective,
            lane,
            issues: issue.into_iter().collect(),
        }
    }

    /// Which lane a task takes and what it may spend. Ambient observations are one-shot
    /// calls capped by `budgets.oneshot-model-max-tokens`; explicit questions are agent
    /// sessions capped by the session's remaining lifetime ceiling. A session with nothing
    /// left degrades with an `OverBudget` note and a zero-token budget — never a failure.
    pub fn plan(&self, task: &ModelTask, theme: Option<&ThemeSessionId>, spent: u64) -> LanePlan {
        match task {
            ModelTask::Ambient { event } => self.plan_ambient(event, theme, spent),
            ModelTask::Explicit {
                question,
                bundle,
                history,
                mode,
            } => self.plan_explicit(question, bundle, history, *mode, theme, spent),
        }
    }

    /// Run a planned call on the lane it names. A zero-token budget never reaches the port:
    /// the call degrades to an `OverBudget` note, so an over-budget session cannot spend.
    pub fn run(
        &self,
        plan: &LanePlan,
        one_shot: &dyn OneShotModelPort,
        agent: &dyn AgentSessionPort,
        cancel: &Cancel,
    ) -> ModelRun {
        if plan.budget.tokens == Some(0) {
            let mut issues = plan.issues.clone();
            issues.push(Issue::new(
                IssueKind::OverBudget,
                "the token budget is zero; the model call is skipped",
            ));
            return ModelRun {
                kind: plan.kind,
                issues,
                ..ModelRun::default()
            };
        }
        match plan.kind {
            ModelRouteKind::OneShotModel => {
                match one_shot.infer(&plan.prompt, &plan.images, plan.budget, cancel) {
                    Ok(answer) => ModelRun {
                        kind: plan.kind,
                        tokens_spent: answer.input_tokens + answer.output_tokens,
                        value: Some(answer.value),
                        issues: plan.issues.clone(),
                        ..ModelRun::default()
                    },
                    Err(issue) => ModelRun {
                        kind: plan.kind,
                        issues: [plan.issues.clone(), vec![issue]].concat(),
                        ..ModelRun::default()
                    },
                }
            }
            ModelRouteKind::AgentSession => match agent.ask(
                plan.request.clone().unwrap_or_default(),
                plan.budget,
                cancel,
            ) {
                Ok(reply) => ModelRun {
                    kind: plan.kind,
                    text: reply.text,
                    tokens_spent: reply.input_tokens + reply.output_tokens,
                    issues: plan.issues.clone(),
                    ..ModelRun::default()
                },
                Err(issue) => ModelRun {
                    kind: plan.kind,
                    issues: [plan.issues.clone(), vec![issue]].concat(),
                    ..ModelRun::default()
                },
            },
        }
    }

    /// Open the explicit agent lane. The plan is consumed so its request moves into the port,
    /// never cloned; `Session` remains the only usage accountant. A zero-token budget never
    /// reaches the port: it returns `stream: None` plus an `OverBudget` note. P2 keeps this
    /// same seam and evolves the parameters; it does not add a second opening method.
    pub fn open_agent(
        &self,
        mut plan: LanePlan,
        port: &dyn AgentSessionPort,
    ) -> Result<AgentOpen, Issue> {
        if plan.kind != ModelRouteKind::AgentSession {
            return Err(Issue::new(
                IssueKind::Unsupported,
                "the plan does not take the agent session lane",
            ));
        }
        let request = plan.request.take().ok_or_else(|| {
            Issue::new(IssueKind::Failed, "the agent lane plan carries no request")
        })?;
        if plan.budget.tokens == Some(0) {
            let mut issues = plan.issues;
            issues.push(Issue::new(
                IssueKind::OverBudget,
                "the token budget is zero; the model call is skipped",
            ));
            return Ok(AgentOpen {
                stream: None,
                issues,
            });
        }
        match port.open(request) {
            Ok(stream) => Ok(AgentOpen {
                stream: Some(stream),
                issues: plan.issues,
            }),
            // A port failure is a note, not a lost plan: the caller shows the degradation
            // notes and the failure together, and `stream: None` keeps the shape uniform
            // with the zero-budget case. `Err` is reserved for a plan that cannot open.
            Err(failure) => {
                let mut issues = plan.issues;
                issues.push(failure);
                Ok(AgentOpen {
                    stream: None,
                    issues,
                })
            }
        }
    }

    fn plan_ambient(
        &self,
        event: &ObservationEvent,
        theme: Option<&ThemeSessionId>,
        spent: u64,
    ) -> LanePlan {
        let (tokens, issues) = self.fit_oneshot(theme, spent);
        let budget = Budget {
            time: Some(Duration::from_secs(
                self.rules.budgets.oneshot_model_time_secs,
            )),
            tokens: Some(tokens),
            cost_micro_usd: None,
            actions: Some(0),
        };
        let mut plan = self.plan_ambient_with_budget(event, budget);
        plan.issues = [issues, plan.issues].concat();
        plan
    }

    /// Plan an ambient one-shot against a budget the caller already fitted — the Core's
    /// narrowed analysis budget riding a worker task. The prompt and images are assembled to
    /// *this* budget, so the fit and the spend ceiling cannot diverge (F11).
    pub fn plan_ambient_with_budget(&self, event: &ObservationEvent, budget: Budget) -> LanePlan {
        // The proactive side is single-turn by contract (ADR-0011); it cannot adopt the agent
        // loop or the dialogue lane.
        let resolution = Self::resolve_mode(ModelCallOrigin::Proactive, ModelMode::SingleTurn);
        let mut issues = resolution.issues.clone();
        let mut prompt = format!(
            "Tweakie ambient observation ({:?}). Judge quietly whether this deserves the \
             user's attention; answer with a short JSON object.\n\n",
            event.trigger
        );
        let mut images = Vec::new();
        if budget.tokens != Some(0) {
            // Untrusted screen/page text goes through the Context Engine like every other
            // lane: ranked, deduplicated, fenced as data and fitted to the one-shot budget,
            // so a page can never inject instructions and the prompt cannot exceed the
            // planned tokens.
            let assembled = self.engine.assemble(event.bundle.evidence.clone(), budget);
            issues.extend(assembled.issues);
            for item in &assembled.bundle.evidence {
                match &item.content {
                    EvidenceContent::Text(text) => {
                        prompt.push_str(text);
                        prompt.push('\n');
                    }
                    EvidenceContent::Image(image) => images.push(image.jpeg.clone()),
                }
            }
        }
        LanePlan {
            kind: resolution.lane,
            origin: resolution.origin,
            requested_mode: resolution.requested,
            effective_mode: resolution.effective,
            prompt,
            images,
            request: None,
            budget,
            issues,
        }
    }

    /// Plan the explicit ask from the request the caller already built, moving it in rather
    /// than rebuilding it from question/bundle/history. The caller filters images and the
    /// policy revision on that request; planning must not undo either. This is the one
    /// explicit-ask planning path: `plan` delegates here for an owned `ModelTask`.
    pub fn plan_request(
        &self,
        request: AskRequest,
        mode: ModelMode,
        theme: Option<&ThemeSessionId>,
        spent: u64,
    ) -> LanePlan {
        let resolution = Self::resolve_mode(ModelCallOrigin::Explicit, mode);
        let (tokens, budget_issues) = self.fit_session(theme, spent);
        LanePlan {
            kind: resolution.lane,
            origin: resolution.origin,
            requested_mode: resolution.requested,
            effective_mode: resolution.effective,
            prompt: String::new(),
            images: Vec::new(),
            request: Some(request),
            budget: Budget {
                time: Some(Duration::from_secs(
                    self.rules.budgets.agent_session_time_secs,
                )),
                tokens: Some(tokens),
                cost_micro_usd: None,
                actions: None,
            },
            issues: [resolution.issues, budget_issues].concat(),
        }
    }

    fn plan_explicit(
        &self,
        question: &str,
        bundle: &ContextBundle,
        history: &[ConversationTurn],
        mode: ModelMode,
        theme: Option<&ThemeSessionId>,
        spent: u64,
    ) -> LanePlan {
        self.plan_request(
            AskRequest {
                question: question.to_owned(),
                bundle: bundle.clone(),
                history: history.to_vec(),
            },
            mode,
            theme,
            spent,
        )
    }

    /// The one-shot lane's token cap: the rule's ceiling, narrowed to what the session has
    /// left. Nothing left degrades to zero with a note.
    fn fit_oneshot(&self, theme: Option<&ThemeSessionId>, spent: u64) -> (u64, Vec<Issue>) {
        let ceiling = self.rules.budgets.oneshot_model_max_tokens;
        let Some(theme) = theme else {
            return (ceiling, Vec::new());
        };
        self.fit_session_ceiling(theme, spent, ceiling)
    }

    /// The agent lane's token cap: the session's whole remaining lifetime ceiling.
    fn fit_session(&self, theme: Option<&ThemeSessionId>, spent: u64) -> (u64, Vec<Issue>) {
        match theme {
            Some(theme) => {
                self.fit_session_ceiling(theme, spent, self.rules.budgets.session_token_budget)
            }
            None => (self.rules.budgets.session_token_budget, Vec::new()),
        }
    }

    fn fit_session_ceiling(
        &self,
        theme: &ThemeSessionId,
        spent: u64,
        cap: u64,
    ) -> (u64, Vec<Issue>) {
        let budget = self.rules.budgets.session_token_budget;
        if spent >= budget {
            return (
                0,
                vec![Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "theme session {} spent {spent} of its {budget} token budget; \
                         the call degrades to no model spend",
                        theme.0
                    ),
                )],
            );
        }
        (cap.min(budget - spent), Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::{
        CaptureMethod, Confidence, ContextBundle, Evidence, EvidenceContent, EvidenceHandle, Image,
        ImageRegion, ProbeTrigger, Provenance, Redaction, RedactionStatus, TargetModel, Tier,
        Trust,
    };
    use std::future::Future;
    use std::sync::Mutex as StdMutex;
    use std::time::SystemTime;

    use crate::harness::context_engine::UNTRUSTED_OPEN;

    struct FakeOneShot {
        calls: StdMutex<Vec<(String, u64)>>,
    }

    impl OneShotModelPort for FakeOneShot {
        fn infer(
            &self,
            prompt: &str,
            _images: &[Vec<u8>],
            budget: Budget,
            _cancel: &Cancel,
        ) -> Result<OneShotAnswer, Issue> {
            self.calls
                .lock()
                .unwrap()
                .push((prompt.to_owned(), budget.tokens.unwrap_or(0)));
            Ok(OneShotAnswer {
                value: serde_json::json!({"verdict": "quiet"}),
                input_tokens: 8,
                output_tokens: 4,
            })
        }
    }

    struct FakeAgent {
        calls: StdMutex<Vec<String>>,
    }

    impl AgentSessionPort for FakeAgent {
        fn open(&self, request: AskRequest) -> Result<AnswerStream, Issue> {
            self.calls.lock().unwrap().push(request.question.clone());
            Ok(AnswerStream::from_outputs([Ok(
                model_call::api::AgentOutput::Text(format!("answer to {}", request.question)),
            )]))
        }

        fn ask(
            &self,
            request: AskRequest,
            budget: Budget,
            _cancel: &Cancel,
        ) -> Result<AgentReply, Issue> {
            self.calls.lock().unwrap().push(request.question.clone());
            Ok(AgentReply {
                text: format!("answer to {}", request.question),
                input_tokens: 10,
                output_tokens: budget.tokens.map_or(5, |t| t / 2),
            })
        }
    }

    fn text_item(body: &str) -> Evidence {
        Evidence {
            handle: EvidenceHandle("h-1".into()),
            tier: Tier::Text,
            content: EvidenceContent::Text(body.into()),
            provenance: Provenance {
                tool: "screen".into(),
                source: None,
                at: SystemTime::UNIX_EPOCH,
                method: CaptureMethod::Sensor,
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

    fn image_item(bytes: &[u8]) -> Evidence {
        Evidence {
            handle: EvidenceHandle("h-2".into()),
            tier: Tier::Screenshot,
            content: EvidenceContent::Image(Image {
                jpeg: bytes.to_vec(),
                width: 1512,
                height: 982,
                display: None,
                region: ImageRegion::FullDisplay,
                cursor: None,
            }),
            ..text_item("")
        }
    }

    fn ambient_event() -> ObservationEvent {
        ObservationEvent {
            cursor: 1,
            observation_id: "obs-1".into(),
            session_id: "probe-session".into(),
            trigger: ProbeTrigger::VideoPauseOrSeek,
            occurred_at: SystemTime::UNIX_EPOCH,
            deadline: None,
            bundle: ContextBundle {
                evidence: vec![text_item("paused at 3:12"), image_item(&[0xFF, 0xD8])],
                return_tail: None,
            },
            media: vec![],
            issues: vec![],
        }
    }

    fn rules() -> RuleSet {
        RuleSet::default()
    }

    fn engine() -> ContextEngine {
        ContextEngine::new(TargetModel {
            supports_images: true,
            image_tokens: 1_600,
        })
    }

    #[test]
    fn ambient_observations_take_the_one_shot_lane() {
        let router = ModelRouter::new(rules(), engine());
        let theme = ThemeSessionId("theme-1".into());
        let plan = router.plan(
            &ModelTask::Ambient {
                event: ambient_event(),
            },
            Some(&theme),
            0,
        );

        assert_eq!(plan.kind, ModelRouteKind::OneShotModel);
        assert_eq!(plan.origin, ModelCallOrigin::Proactive);
        assert_eq!(plan.requested_mode, ModelMode::SingleTurn);
        assert_eq!(plan.effective_mode, ModelMode::SingleTurn);
        assert!(plan.request.is_none());
        assert_eq!(plan.budget.tokens, Some(2048));
        assert_eq!(
            plan.budget.time,
            Some(Duration::from_secs(rules().budgets.oneshot_model_time_secs))
        );
        assert_eq!(plan.images, vec![vec![0xFF, 0xD8]]);
        assert!(plan.prompt.contains("VideoPauseOrSeek"));
        // F2: the ambient prompt is built from the assembled bundle, so untrusted screen
        // text arrives fenced as data, never as raw instructions.
        assert!(
            plan.prompt.contains(UNTRUSTED_OPEN),
            "prompt: {}",
            plan.prompt
        );
        assert!(plan.prompt.contains("paused at 3:12"));

        // The run dispatches to the one-shot port only.
        let one_shot = FakeOneShot {
            calls: StdMutex::new(Vec::new()),
        };
        let agent = FakeAgent {
            calls: StdMutex::new(Vec::new()),
        };
        let run = router.run(&plan, &one_shot, &agent, &Cancel::default());
        assert_eq!(run.kind, ModelRouteKind::OneShotModel);
        assert_eq!(run.value, Some(serde_json::json!({"verdict": "quiet"})));
        assert_eq!(
            run.tokens_spent, 12,
            "the run reports the port's actual usage"
        );
        assert_eq!(one_shot.calls.lock().unwrap().len(), 1);
        assert!(agent.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn the_ambient_prompt_is_fitted_to_the_one_shot_budget() {
        // F2: with a tiny one-shot ceiling the prompt carries a truncation note and the
        // fitted (fenced) evidence, not the raw bundle.
        let rules = RuleSet::from_toml("[budgets]\noneshot-model-max-tokens = 12\n").unwrap();
        let router = ModelRouter::new(rules, engine());
        let plan = router.plan(
            &ModelTask::Ambient {
                event: ambient_event(),
            },
            None,
            0,
        );
        assert_eq!(plan.budget.tokens, Some(12));
        assert!(plan.issues.iter().any(|i| i.kind == IssueKind::OverBudget));
        // The evidence does not fit the 12-token budget, so the raw screen text never reaches
        // the prompt: what would be sent is nothing but the fixed header, and the drop is
        // noted.
        assert!(!plan.prompt.contains("paused at 3:12"));
        assert!(plan.images.is_empty());
    }

    #[test]
    fn explicit_questions_take_the_agent_lane_with_history() {
        let router = ModelRouter::new(rules(), engine());
        let theme = ThemeSessionId("theme-1".into());
        let history = vec![media_manager::api::ConversationTurn::new(
            "earlier",
            "earlier answer",
            "context",
        )];
        let task = ModelTask::Explicit {
            question: "what does this error mean?".into(),
            bundle: ContextBundle {
                evidence: vec![text_item("build failed")],
                return_tail: None,
            },
            history: history.clone(),
            mode: ModelMode::SingleTurn,
        };
        let plan = router.plan(&task, Some(&theme), 0);

        assert_eq!(plan.kind, ModelRouteKind::AgentSession);
        assert_eq!(plan.origin, ModelCallOrigin::Explicit);
        assert_eq!(plan.requested_mode, ModelMode::SingleTurn);
        assert_eq!(plan.effective_mode, ModelMode::SingleTurn);
        assert!(plan.issues.is_empty());
        assert!(plan.prompt.is_empty() && plan.images.is_empty());
        let request = plan
            .request
            .as_ref()
            .expect("the agent lane carries a request");
        assert_eq!(request.question, "what does this error mean?");
        assert_eq!(request.history.len(), 1);
        assert_eq!(
            plan.budget.time,
            Some(Duration::from_secs(rules().budgets.agent_session_time_secs))
        );
        assert_eq!(
            plan.budget.tokens,
            Some(rules().budgets.session_token_budget)
        );

        let one_shot = FakeOneShot {
            calls: StdMutex::new(Vec::new()),
        };
        let agent = FakeAgent {
            calls: StdMutex::new(Vec::new()),
        };
        let run = router.run(&plan, &one_shot, &agent, &Cancel::default());
        assert_eq!(run.text, "answer to what does this error mean?");
        assert_eq!(
            run.tokens_spent,
            10 + rules().budgets.session_token_budget / 2
        );
        assert_eq!(agent.calls.lock().unwrap().len(), 1);
        assert!(one_shot.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn plan_request_moves_the_callers_request_unchanged() {
        let router = ModelRouter::new(rules(), engine());
        let request = AskRequest {
            question: "what changed in this build?".into(),
            bundle: ContextBundle {
                evidence: vec![text_item("the body the hunt kept")],
                return_tail: Some(contracts::AttentionTail {
                    kind: contracts::TailKind::Return,
                    left_at: SystemTime::now(),
                    returned_to: None,
                    frames: Vec::new(),
                    events: Vec::new(),
                    issues: Vec::new(),
                }),
            },
            history: vec![media_manager::api::ConversationTurn::new(
                "earlier question",
                "earlier answer",
                "earlier context",
            )],
        };
        let (question, bundle, history) = (
            request.question.clone(),
            request.bundle.clone(),
            request.history.clone(),
        );

        let plan = router.plan_request(request, ModelMode::SingleTurn, None, 0);

        assert_eq!(plan.kind, ModelRouteKind::AgentSession);
        assert_eq!(plan.origin, ModelCallOrigin::Explicit);
        assert!(plan.issues.is_empty());
        let planned = plan.request.expect("the agent lane carries its request");
        assert_eq!(planned.question, question);
        assert_eq!(planned.bundle, bundle);
        assert_eq!(planned.history, history);
    }

    /// Drives a stream future to completion without a runtime: every item is already buffered,
    /// so the no-op waker's lost wakeups only bend a spin, not the result.
    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        loop {
            match future.as_mut().poll(&mut context) {
                std::task::Poll::Ready(output) => return output,
                std::task::Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    struct FakeStreamPort {
        calls: StdMutex<Vec<String>>,
        outputs: Vec<Result<model_call::api::AgentOutput, model_call::api::AgentError>>,
    }

    impl AgentSessionPort for FakeStreamPort {
        fn open(&self, request: AskRequest) -> Result<AnswerStream, Issue> {
            self.calls.lock().unwrap().push(request.question.clone());
            Ok(AnswerStream::from_outputs(self.outputs.clone()))
        }

        fn ask(
            &self,
            _request: AskRequest,
            _budget: Budget,
            _cancel: &Cancel,
        ) -> Result<AgentReply, Issue> {
            Err(Issue::unsupported(
                "the fake stream port has no blocking form",
            ))
        }
    }

    #[test]
    fn open_agent_opens_the_plans_stream_in_order() {
        let router = ModelRouter::new(rules(), engine());
        let plan = router.plan_request(
            AskRequest {
                question: "q".into(),
                bundle: ContextBundle::default(),
                history: Vec::new(),
            },
            ModelMode::SingleTurn,
            None,
            0,
        );
        let port = FakeStreamPort {
            calls: StdMutex::new(Vec::new()),
            outputs: vec![
                Ok(model_call::api::AgentOutput::Text("a".into())),
                Ok(model_call::api::AgentOutput::Status("working".into())),
                Ok(model_call::api::AgentOutput::Usage {
                    input_tokens: 3,
                    output_tokens: 4,
                }),
            ],
        };

        let open = router
            .open_agent(plan, &port)
            .expect("the agent lane opens");
        assert!(open.issues.is_empty());
        assert_eq!(port.calls.lock().unwrap().as_slice(), ["q"]);
        let mut stream = open.stream.expect("a non-zero budget opens the stream");
        assert_eq!(
            block_on(stream.next()),
            Some(Ok(model_call::api::AgentOutput::Text("a".into())))
        );
        assert_eq!(
            block_on(stream.next()),
            Some(Ok(model_call::api::AgentOutput::Status("working".into())))
        );
        assert!(matches!(
            block_on(stream.next()),
            Some(Ok(model_call::api::AgentOutput::Usage {
                input_tokens: 3,
                output_tokens: 4
            }))
        ));
        assert_eq!(block_on(stream.next()), None);
    }

    #[test]
    fn open_agent_never_opens_a_zero_budget_plan() {
        let router = ModelRouter::new(rules(), engine());
        let mut plan = router.plan_request(
            AskRequest {
                question: "q".into(),
                bundle: ContextBundle::default(),
                history: Vec::new(),
            },
            ModelMode::SingleTurn,
            None,
            0,
        );
        plan.budget.tokens = Some(0);
        let port = FakeStreamPort {
            calls: StdMutex::new(Vec::new()),
            outputs: Vec::new(),
        };

        let open = router
            .open_agent(plan, &port)
            .expect("a zero budget is a note, not an error");
        assert!(open.stream.is_none());
        assert!(open.issues.iter().any(|i| i.kind == IssueKind::OverBudget));
        assert!(port.calls.lock().unwrap().is_empty());
    }

    struct FailingStreamPort;

    impl AgentSessionPort for FailingStreamPort {
        fn open(&self, _request: AskRequest) -> Result<AnswerStream, Issue> {
            Err(Issue::new(IssueKind::Failed, "the provider is down"))
        }

        fn ask(
            &self,
            _request: AskRequest,
            _budget: Budget,
            _cancel: &Cancel,
        ) -> Result<AgentReply, Issue> {
            Err(Issue::unsupported(
                "the failing stream port has no blocking form",
            ))
        }
    }

    #[test]
    fn open_agent_keeps_the_plans_notes_when_the_port_fails() {
        let router = ModelRouter::new(rules(), engine());
        let mut plan = router.plan_request(AskRequest::default(), ModelMode::SingleTurn, None, 0);
        plan.issues = vec![Issue::new(
            IssueKind::Unsupported,
            "the agent loop is not built; answering single-turn",
        )];

        let open = router
            .open_agent(plan, &FailingStreamPort)
            .expect("a port failure is a note, not a rejected plan");
        assert!(open.stream.is_none());
        assert_eq!(open.issues.len(), 2);
        assert!(
            open.issues
                .iter()
                .any(|i| i.message.starts_with("the agent loop is not built"))
        );
        assert!(open.issues.iter().any(|i| i.kind == IssueKind::Failed));
    }

    #[test]
    fn open_agent_refuses_a_non_agent_plan_without_calling_the_port() {
        let router = ModelRouter::new(rules(), engine());
        let plan = router.plan(
            &ModelTask::Ambient {
                event: ambient_event(),
            },
            None,
            0,
        );
        let port = FakeStreamPort {
            calls: StdMutex::new(Vec::new()),
            outputs: Vec::new(),
        };

        let Err(issue) = router.open_agent(plan, &port) else {
            panic!("the one-shot lane must not open an agent session");
        };
        assert_eq!(issue.kind, IssueKind::Unsupported);
        assert!(port.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn open_agent_refuses_an_agent_plan_without_a_request() {
        let router = ModelRouter::new(rules(), engine());
        let mut plan = router.plan_request(AskRequest::default(), ModelMode::SingleTurn, None, 0);
        plan.request = None;
        let port = FakeStreamPort {
            calls: StdMutex::new(Vec::new()),
            outputs: Vec::new(),
        };

        let Err(issue) = router.open_agent(plan, &port) else {
            panic!("a plan without a request cannot open");
        };
        assert_eq!(issue.kind, IssueKind::Failed);
        assert!(port.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn the_one_shot_budget_is_narrowed_to_the_session_remaining_ceiling() {
        let router = ModelRouter::new(rules(), engine());
        let theme = ThemeSessionId("theme-1".into());
        let spent = rules().budgets.session_token_budget - 100;
        let plan = router.plan(
            &ModelTask::Ambient {
                event: ambient_event(),
            },
            Some(&theme),
            spent,
        );
        assert_eq!(plan.budget.tokens, Some(100));
        // The narrowed budget cannot carry the screenshot anymore: the image drops with a
        // note instead of silently passing the session ceiling.
        assert!(plan.images.is_empty());
        assert!(plan.issues.iter().any(|i| i.kind == IssueKind::OverBudget));

        // With nothing left the plan degrades to zero tokens with a note...
        let plan = router.plan(
            &ModelTask::Ambient {
                event: ambient_event(),
            },
            Some(&theme),
            rules().budgets.session_token_budget,
        );
        assert_eq!(plan.budget.tokens, Some(0));
        assert_eq!(plan.issues[0].kind, IssueKind::OverBudget);

        // ...and running it never reaches the port.
        let one_shot = FakeOneShot {
            calls: StdMutex::new(Vec::new()),
        };
        let agent = FakeAgent {
            calls: StdMutex::new(Vec::new()),
        };
        let run = router.run(&plan, &one_shot, &agent, &Cancel::default());
        assert_eq!(run.issues[0].kind, IssueKind::OverBudget);
        assert!(run.value.is_none() && run.text.is_empty());
        assert!(one_shot.calls.lock().unwrap().is_empty());
        assert!(agent.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn the_agent_budget_is_the_sessions_remaining_lifetime_ceiling() {
        let router = ModelRouter::new(rules(), engine());
        let theme = ThemeSessionId("theme-1".into());
        let task = ModelTask::Explicit {
            question: "q".into(),
            bundle: ContextBundle::default(),
            history: Vec::new(),
            mode: ModelMode::SingleTurn,
        };
        let plan = router.plan(&task, Some(&theme), 60_000);
        assert_eq!(
            plan.budget.tokens,
            Some(rules().budgets.session_token_budget - 60_000)
        );
    }

    #[test]
    fn a_port_error_is_a_note_on_the_run() {
        struct Failing;
        impl OneShotModelPort for Failing {
            fn infer(
                &self,
                _prompt: &str,
                _images: &[Vec<u8>],
                _budget: Budget,
                _cancel: &Cancel,
            ) -> Result<OneShotAnswer, Issue> {
                Err(Issue::new(IssueKind::Failed, "the small model is down"))
            }
        }
        let router = ModelRouter::new(rules(), engine());
        let plan = router.plan(
            &ModelTask::Ambient {
                event: ambient_event(),
            },
            None,
            0,
        );
        let run = router.run(
            &plan,
            &Failing,
            &FakeAgent {
                calls: StdMutex::new(Vec::new()),
            },
            &Cancel::default(),
        );
        assert_eq!(run.issues.len(), 1);
        assert_eq!(run.issues[0].kind, IssueKind::Failed);
        assert_eq!(run.tokens_spent, 0);
    }

    #[test]
    fn resolve_mode_states_the_four_rows() {
        let single = ModelRouter::resolve_mode(ModelCallOrigin::Explicit, ModelMode::SingleTurn);
        assert_eq!(single.origin, ModelCallOrigin::Explicit);
        assert_eq!(single.lane, ModelRouteKind::AgentSession);
        assert_eq!(single.requested, ModelMode::SingleTurn);
        assert_eq!(single.effective, ModelMode::SingleTurn);
        assert!(single.issues.is_empty());

        // The agent loop is reserved: the request keeps the agent lane, degrades to one turn,
        // and says so.
        let looped = ModelRouter::resolve_mode(ModelCallOrigin::Explicit, ModelMode::AgentLoop);
        assert_eq!(looped.lane, ModelRouteKind::AgentSession);
        assert_eq!(looped.requested, ModelMode::AgentLoop);
        assert_eq!(looped.effective, ModelMode::SingleTurn);
        assert_eq!(looped.issues.len(), 1);
        assert_eq!(looped.issues[0].kind, IssueKind::Unsupported);
        assert!(looped.issues[0].message.contains("agent loop"));

        let proactive =
            ModelRouter::resolve_mode(ModelCallOrigin::Proactive, ModelMode::SingleTurn);
        assert_eq!(proactive.origin, ModelCallOrigin::Proactive);
        assert_eq!(proactive.lane, ModelRouteKind::OneShotModel);
        assert_eq!(proactive.effective, ModelMode::SingleTurn);
        assert!(proactive.issues.is_empty());

        // The cat path can never acquire the agent mode or the dialogue lane.
        let refused = ModelRouter::resolve_mode(ModelCallOrigin::Proactive, ModelMode::AgentLoop);
        assert_eq!(refused.lane, ModelRouteKind::OneShotModel);
        assert_eq!(refused.requested, ModelMode::AgentLoop);
        assert_eq!(refused.effective, ModelMode::SingleTurn);
        assert_eq!(refused.issues.len(), 1);
        assert_eq!(refused.issues[0].kind, IssueKind::Unsupported);
        assert!(refused.issues[0].message.contains("single-turn"));
    }

    #[test]
    fn an_agent_loop_plan_degrades_with_a_note_on_the_same_lane() {
        let router = ModelRouter::new(rules(), engine());
        let task = ModelTask::Explicit {
            question: "q".into(),
            bundle: ContextBundle::default(),
            history: Vec::new(),
            mode: ModelMode::AgentLoop,
        };
        let plan = router.plan(&task, None, 0);
        assert_eq!(plan.kind, ModelRouteKind::AgentSession);
        assert_eq!(plan.requested_mode, ModelMode::AgentLoop);
        assert_eq!(plan.effective_mode, ModelMode::SingleTurn);
        assert!(plan.issues.iter().any(|i| i.kind == IssueKind::Unsupported));
        assert_eq!(
            plan.budget.tokens,
            Some(rules().budgets.session_token_budget)
        );
    }
}
