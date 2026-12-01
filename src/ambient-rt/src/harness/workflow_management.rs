//! Workflow Management (RFC #198, issue #197): the Harness's orchestration of the two
//! end-to-end flows.
//!
//! The **proactive ambient analysis** runs an `ObservationEvent` through the pipeline:
//! Core gate → ThemeRouter → WorkerRouter (the per-theme analysis runs on the pool; the
//! executor the pool was built with calls the ModelRouter's one-shot lane) → Presentation
//! Arbiter, with the observation recorded through `media-manager` as an
//! `MetadataRecord::Observation`.
//!
//! The **explicit ask** freezes the original scene *before* any Tweakie UI takes focus,
//! assembles the context, runs the ModelRouter's agent session through `model-call`, and
//! writes the turn's history through `media-manager`.
//!
//! Every external effect sits behind a small port trait — scene freeze, UI focus, the two
//! model lanes, metadata and history — so the flows are plain orchestration over the ports;
//! the concrete wiring (the real probe client, the real providers) lands in a later wave.
//! Errors are notes everywhere: a failed step degrades the flow with an `Issue`, it never
//! panics or fails hard.

use std::sync::Arc;
use std::time::SystemTime;

use common::Cancel;
use contracts::{
    Budget, ContextBundle, Issue, IssueKind, MediaRef, MetadataKind, MetadataRecord, ModelMode,
    ObservationEvent, PresentationCommand, RouteDecision, ThemeSessionId,
};
use media_manager::api::{CapturePolicy, Conversation, ConversationTurn};
use rules::ActivationResponse;

use crate::core::{Core, CoreDecision};
use crate::harness::context_engine::ContextEngine;
use crate::model_router::{AgentSessionPort, ModelRouter, ModelTask, OneShotModelPort};
use crate::presentation::{AnalysisResult, PresentationArbiter};
use crate::theme_router::{ThemeRouter, evidence_from_event};
use crate::worker_router::{TaskExecutor, TaskReport, WorkerRouter};

/// The scene frozen before any Tweakie UI takes focus: the context the user was looking at,
/// plus the media the Probe stored for it. Attention up to the hotkey is captured first
/// (spec §6); this port is the seam that guarantee rides on.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FrozenScene {
    pub bundle: ContextBundle,
    pub media: Vec<MediaRef>,
    /// The stable app id the scene belongs to, when the capture identifies it. This is the
    /// only value that may feed the metadata privacy gate's `frontmost_app`: a provenance
    /// source is a display label, not a stable id (F10).
    pub frontmost_app: Option<String>,
    /// Whether the scene's frontmost app is outside the Settings allowlist, decided by the
    /// capture that froze it (#417). An unidentified app is excluded. The metadata gate needs
    /// the decision here because neither this orchestrator nor the Core owns the allowlist.
    pub app_excluded: bool,
}

/// Captures the original scene. Implemented by the runtime wiring against the probe's
/// capture; faked in tests.
pub trait ScenePort: Send + Sync {
    fn freeze(&self) -> Result<FrozenScene, Issue>;
}

/// The moment Tweakie UI takes focus. Implemented by the runtime wiring; faked in tests so
/// the freeze-before-focus ordering is asserted, not assumed.
pub trait FocusPort: Send + Sync {
    fn take_focus(&self);
}

/// Writes one `MetadataRecord` through `media-manager` (`MediaManager::append_metadata`);
/// the policy comes from the rules, so the privacy gate lives in the data owner.
pub trait MetadataPort: Send {
    fn append(&mut self, record: MetadataRecord, policy: CapturePolicy) -> Vec<Issue>;
}

/// Saves a finished conversation through `media-manager` (`ConversationStore::save`).
pub trait HistoryPort: Send {
    fn save(&mut self, conversation: &Conversation) -> Vec<Issue>;
}

/// What one flow produced: the gate's decision, the presentation commands (ambient flow),
/// the answer (explicit flow), what the model calls spent, and every note the flow accrued.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FlowOutcome {
    pub decision: CoreDecision,
    pub commands: Vec<PresentationCommand>,
    pub answer: Option<String>,
    pub tokens_spent: u64,
    pub issues: Vec<Issue>,
}

/// One ambient analysis task as it rides the WorkerRouter's payload: the observation plus
/// the budget the Core fitted for it, so the executor plans and spends against the session's
/// remaining ceiling instead of re-planning with the full one-shot cap.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AmbientTask {
    pub event: ObservationEvent,
    pub budget: Budget,
}

/// What an ambient analysis hands back to the flow: the result to present, the tokens the
/// one-shot call actually spent, and the lane's notes (a truncated or dropped item, a
/// degraded budget), so the session is charged real usage and nothing is silently lost
/// (F14, F17).
#[derive(Debug, Clone, PartialEq)]
pub struct AmbientAnalysis {
    pub result: AnalysisResult,
    pub tokens_spent: u64,
    pub issues: Vec<Issue>,
}

/// Orchestrates both flows over the ports. Owns the gate, the routers the flows sequence
/// and the context engine; the model lanes, the scene/focus ports and the data ports are
/// injected, so tests drive everything with fakes.
pub struct WorkflowManagement {
    core: Core,
    theme_router: ThemeRouter,
    model_router: ModelRouter,
    arbiter: PresentationArbiter,
    engine: ContextEngine,
    scene: Arc<dyn ScenePort>,
    focus: Arc<dyn FocusPort>,
    one_shot: Arc<dyn OneShotModelPort>,
    agent: Arc<dyn AgentSessionPort>,
    metadata: Box<dyn MetadataPort>,
    history: Box<dyn HistoryPort>,
    next_metadata_id: u64,
}

impl WorkflowManagement {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        core: Core,
        theme_router: ThemeRouter,
        model_router: ModelRouter,
        arbiter: PresentationArbiter,
        engine: ContextEngine,
        scene: Arc<dyn ScenePort>,
        focus: Arc<dyn FocusPort>,
        one_shot: Arc<dyn OneShotModelPort>,
        agent: Arc<dyn AgentSessionPort>,
        metadata: Box<dyn MetadataPort>,
        history: Box<dyn HistoryPort>,
    ) -> Self {
        Self {
            core,
            theme_router,
            model_router,
            arbiter,
            engine,
            scene,
            focus,
            one_shot,
            agent,
            metadata,
            history,
            next_metadata_id: 0,
        }
    }

    /// The proactive ambient analysis flow: gate the event, route it to its theme session,
    /// schedule the analysis on the WorkerRouter (the pool's executor runs the one-shot
    /// lane through the ModelRouter), present what comes back, and record the observation.
    ///
    /// The pool's executor type is the caller's: the runtime builds it over the real
    /// one-shot port, tests build it over fakes — this function only sequences and collects.
    pub fn ambient_analysis<E: TaskExecutor<Output = AmbientAnalysis>>(
        &mut self,
        worker: &mut WorkerRouter<E>,
        event: &ObservationEvent,
        now: SystemTime,
        now_ms: u64,
    ) -> FlowOutcome {
        let mut outcome = FlowOutcome::default();

        // For a strong trigger the theme scopes the Core's fingerprint (F13), so it is
        // resolved before the gate; noise and typing still never touch the router, so they
        // cannot create a session. (Only when ambient capture is on can a strong trigger
        // reach the gate at all.)
        // The rules have one owner — the Core; the workflow reads them there so the pre-gate
        // check and the privacy gate can never diverge from the gate's table (F16).
        let rules = self.core.rules();
        let strong = rules.privacy.ambient_capture_enabled
            && matches!(
                rules.activation.response_for(event.trigger),
                Some(ActivationResponse::StrongTrigger)
            );
        let mut theme = None;
        if strong {
            let (resolved, route_issues) = self.resolve_theme(event, now);
            theme = resolved;
            outcome.issues.extend(route_issues);
        }

        let core = self.core.evaluate(event, theme.as_ref(), now);
        outcome.decision = core.decision.clone();
        outcome.issues.extend(core.issues);
        if matches!(
            core.decision,
            CoreDecision::Ignore | CoreDecision::Mechanical
        ) {
            return outcome;
        }

        if core.decision == CoreDecision::SessionOnly {
            // Typing-level interest: touch the session, record the transition, stop.
            if theme.is_none() {
                let (resolved, route_issues) = self.resolve_theme(event, now);
                theme = resolved;
                outcome.issues.extend(route_issues);
            }
            if let Some(theme) = &theme {
                outcome.issues.extend(self.record_metadata(
                    MetadataKind::SessionTransition,
                    theme.0.clone(),
                    now,
                    // The bundle carries display labels, not a stable app id (F10).
                    None,
                    // Unidentified: a sessions transition is stored regardless, but the policy
                    // never claims an app decision the orchestrator cannot make.
                    true,
                    serde_json::json!({"transition": "touched", "trigger": format!("{:?}", event.trigger)}),
                ));
            }
            return outcome;
        }

        let CoreDecision::Analyze {
            fingerprint,
            budget,
        } = core.decision
        else {
            unreachable!("the gate returned a decision the flow already handled");
        };
        let (budget, budget_issues) = self.core.cap_analysis_budget(theme.as_ref(), budget);
        outcome.issues.extend(budget_issues);
        // The reported decision carries the capped budget, not the gate's uncapped one (F12).
        outcome.decision = CoreDecision::Analyze {
            fingerprint: fingerprint.clone(),
            budget,
        };

        // A session over budget degrades here: the observation is recorded, the lanes see
        // nothing.
        if budget.tokens == Some(0) {
            outcome.issues.extend(self.record_observation(
                event,
                theme.as_ref(),
                &fingerprint,
                0,
                now,
            ));
            return outcome;
        }

        let Some(theme) = theme else {
            outcome.issues.push(Issue::new(
                IssueKind::Unsupported,
                "the theme route is pending; the observation waits for the ambiguity resolver",
            ));
            return outcome;
        };

        // The fitted budget rides the task (F3): the executor must plan and spend against
        // the session's remaining ceiling, not the full one-shot cap.
        let payload = serde_json::to_string(&AmbientTask {
            event: event.clone(),
            budget,
        })
        .unwrap_or_else(|_| "{}".into());
        let Ok(task_id) = worker.submit(theme.clone(), fingerprint.clone(), payload) else {
            outcome.issues.push(Issue::new(
                IssueKind::Failed,
                "the worker router is shut down; the observation is dropped",
            ));
            return outcome;
        };

        // The result channel is shared across themes, so the next report is not necessarily
        // ours (F6): wait until our task's report arrives, and present and record any other
        // theme's completion that surfaces on the way instead of mistaking it for a
        // superseded run or dropping it.
        loop {
            match worker.wait_result() {
                Some(TaskReport::Completed(done)) if done.task_id == task_id => {
                    // The session is charged what the call actually spent, not the cap (F14),
                    // and the lane's notes surface on the outcome (F17).
                    let tokens = done.output.tokens_spent;
                    self.core.record_spend(&theme, tokens);
                    outcome.tokens_spent = tokens;
                    outcome.issues.extend(done.output.issues.clone());
                    let rendered = self.arbiter.submit(now_ms, done.output.result, None);
                    outcome.commands.extend(rendered.commands);
                    outcome.issues.extend(rendered.issues);
                    outcome.issues.extend(self.record_observation(
                        event,
                        Some(&theme),
                        &fingerprint,
                        tokens,
                        now,
                    ));
                    break;
                }
                Some(TaskReport::Completed(other)) => {
                    // Another theme's analysis finished while we waited: present it, charge
                    // its session the actual spend (F15), and put it on record rather than
                    // silently losing it.
                    self.core
                        .record_spend(&other.theme, other.output.tokens_spent);
                    outcome.issues.extend(other.output.issues.clone());
                    let rendered = self.arbiter.submit(now_ms, other.output.result, None);
                    outcome.commands.extend(rendered.commands);
                    outcome.issues.extend(rendered.issues);
                    outcome.issues.extend(self.record_metadata(
                        MetadataKind::Observation,
                        other.theme.0.clone(),
                        now,
                        // The other task's stable app id is not in hand (F10).
                        None,
                        // With no stable app id the record cannot be attributed, so it fails
                        // closed rather than persisting for an app the allowlist excludes.
                        true,
                        serde_json::json!({
                            "kind": "ambient-analysis",
                            "task_id": other.task_id.0,
                            "fingerprint": other.fingerprint,
                        }),
                    ));
                }
                Some(TaskReport::Failed(failure)) if failure.task_id == task_id => {
                    outcome.issues.push(failure.issue);
                    outcome.issues.extend(self.record_observation(
                        event,
                        Some(&theme),
                        &fingerprint,
                        0,
                        now,
                    ));
                    break;
                }
                Some(TaskReport::Failed(failure)) => outcome.issues.push(failure.issue),
                None => {
                    outcome.issues.push(Issue::new(
                        IssueKind::Failed,
                        "the worker router closed before the analysis finished",
                    ));
                    break;
                }
            }
        }
        outcome
    }

    /// The explicit ask flow. The original scene is frozen *before* the Raised Chatbox takes
    /// focus — the pre-UI capture guarantee — then the context is assembled, the question runs
    /// on the agent lane, and the turn's observation and history are written through
    /// `media-manager`.
    pub fn explicit_ask(
        &mut self,
        question: &str,
        theme: Option<&ThemeSessionId>,
        history: Vec<ConversationTurn>,
        now: SystemTime,
    ) -> FlowOutcome {
        let mut outcome = FlowOutcome::default();

        // Freeze first: nothing of Tweakie's UI may leak into the scene the user was
        // looking at when they asked.
        let scene = match self.scene.freeze() {
            Ok(scene) => scene,
            Err(issue) => {
                outcome.issues.push(issue);
                // A scene the capture could not identify is excluded: the question must not be
                // persisted for an app the allowlist may not name.
                FrozenScene {
                    app_excluded: true,
                    ..FrozenScene::default()
                }
            }
        };
        let frontmost = scene.frontmost_app.clone();
        let app_excluded = scene.app_excluded;
        // Only now may the chatbox take focus.
        self.focus.take_focus();

        let mut plan = self.model_router.plan(
            &ModelTask::Explicit {
                question: question.to_owned(),
                bundle: scene.bundle.clone(),
                history: history.clone(),
                mode: ModelMode::SingleTurn,
            },
            theme,
            theme.map_or(0, |t| self.core.session_spent(t)),
        );
        // Fit the frozen evidence to what the lane may spend, then hand the bundle over.
        let assembled = self.engine.assemble(scene.bundle.evidence, plan.budget);
        outcome.issues.extend(assembled.issues);
        if let Some(request) = &mut plan.request {
            request.bundle = assembled.bundle.clone();
        }

        let run = self
            .model_router
            .run(&plan, &*self.one_shot, &*self.agent, &Cancel::default());
        outcome.issues.extend(run.issues);
        outcome.tokens_spent = run.tokens_spent;
        outcome.answer = if run.text.is_empty() {
            None
        } else {
            Some(run.text.clone())
        };
        if let Some(theme) = theme {
            self.core.record_spend(theme, run.tokens_spent);
        }

        outcome.issues.extend(self.record_metadata(
            MetadataKind::Observation,
            theme.map_or("explicit".into(), |t| t.0.clone()),
            now,
            frontmost,
            app_excluded,
            serde_json::json!({
                "kind": "explicit-ask",
                "question": question,
                "tokens": run.tokens_spent,
                "media": scene.media.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
            }),
        ));
        if !run.text.is_empty() {
            // F4: the saved conversation keeps the turns the agent saw — the earlier history
            // plus this one — so resume and replay see the whole exchange.
            let mut conversation = Conversation {
                allowed_apps: None,
                turns: history,
                ..Conversation::default()
            };
            conversation.turns.push(ConversationTurn {
                question: question.to_owned(),
                answer: run.text,
                context_description: format!(
                    "{} items, ~{} tokens",
                    assembled.bundle.evidence.len(),
                    assembled.tokens
                ),
                asked_at: now,
            });
            outcome.issues.extend(self.history.save(&conversation));
        }
        outcome
    }

    /// Route the event's evidence to its theme session; a new session resolves to the id the
    /// router just minted, a pending decision degrades to no theme with a note.
    fn resolve_theme(
        &mut self,
        event: &ObservationEvent,
        now: SystemTime,
    ) -> (Option<ThemeSessionId>, Vec<Issue>) {
        match self.theme_router.route(&evidence_from_event(event), now) {
            RouteDecision::Existing(id) => (Some(id), Vec::new()),
            RouteDecision::NewSession => (newest_session(&self.theme_router), Vec::new()),
            RouteDecision::Pending(_) => (
                None,
                vec![Issue::new(
                    IssueKind::Unsupported,
                    "the theme route is ambiguous; the observation waits for the resolver",
                )],
            ),
        }
    }

    /// Record one `MetadataRecord::Observation` for an event; `theme` scopes its session id.
    fn record_observation(
        &mut self,
        event: &ObservationEvent,
        theme: Option<&ThemeSessionId>,
        fingerprint: &str,
        tokens: u64,
        now: SystemTime,
    ) -> Vec<Issue> {
        self.record_metadata(
            MetadataKind::Observation,
            theme.map_or_else(|| event.session_id.clone(), |t| t.0.clone()),
            now,
            // An observation bundle carries display labels, not a stable app id (F10).
            None,
            // Unidentified: the record cannot be attributed to an allowlisted app, so it fails
            // closed instead of persisting for one the policy may exclude.
            true,
            serde_json::json!({
                "trigger": format!("{:?}", event.trigger),
                "observation_id": event.observation_id,
                "fingerprint": fingerprint,
                "tokens": tokens,
                "media": event.media.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
            }),
        )
    }

    /// Append one record through the metadata port under a fresh id, with the app decision the
    /// caller computed — the data owner applies the gate. `frontmost_app` must be a *stable app
    /// id* (never a provenance source, which is a display label). No allowlist reaches this
    /// orchestrator, so `app_excluded` is the capture's decision, carried in: `true` for a
    /// record that cannot be attributed to an allowlisted app, which fails closed (F10, #417).
    fn record_metadata(
        &mut self,
        kind: MetadataKind,
        session_id: String,
        now: SystemTime,
        frontmost_app: Option<String>,
        app_excluded: bool,
        payload: serde_json::Value,
    ) -> Vec<Issue> {
        self.next_metadata_id += 1;
        let record = MetadataRecord {
            id: format!("md-{}", self.next_metadata_id),
            session_id,
            kind,
            recorded_at: now,
            payload,
        };
        let policy = CapturePolicy {
            paused: false,
            app_excluded,
            frontmost_app: frontmost_app.as_deref(),
        };
        self.metadata.append(record, policy)
    }
}

/// The id of the most recently created session: the router mints `theme-N` in order, so the
/// new session is the one with the highest numeric suffix.
fn newest_session(router: &ThemeRouter) -> Option<ThemeSessionId> {
    router
        .sessions()
        .into_iter()
        .filter_map(|id| {
            id.0.strip_prefix("theme-")
                .and_then(|suffix| suffix.parse::<u64>().ok())
                .map(|n| (n, id))
        })
        .max_by_key(|(n, _)| *n)
        .map(|(_, id)| id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Core;
    use crate::model_router::{AgentReply, OneShotAnswer};
    use crate::theme_router::AmbiguityResolver;
    use contracts::{
        Budget, Evidence, EvidenceContent, EvidenceHandle, OutputGrade, Provenance, Redaction,
        Tier, Trust,
    };
    use rules::RuleSet;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    /// A snapshot of the capture policy the metadata port was called with (`CapturePolicy`
    /// borrows, so the fake copies it): paused, excluded app, frontmost app.
    #[derive(Debug, Clone, PartialEq)]
    struct PolicySnapshot {
        paused: bool,
        app_excluded: bool,
        frontmost_app: Option<String>,
    }

    /// The shared log every fake writes its calls into, so a test reads the exact order the
    /// flow touched the world.
    #[derive(Debug, Clone, Default)]
    struct CallLog {
        calls: Arc<StdMutex<Vec<String>>>,
        metadata: Arc<StdMutex<Vec<MetadataRecord>>>,
        policies: Arc<StdMutex<Vec<PolicySnapshot>>>,
    }

    impl CallLog {
        fn push(&self, call: impl Into<String>) {
            self.calls.lock().unwrap().push(call.into());
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn metadata(&self) -> Vec<MetadataRecord> {
            self.metadata.lock().unwrap().clone()
        }
        fn policies(&self) -> Vec<PolicySnapshot> {
            self.policies.lock().unwrap().clone()
        }
    }

    struct FakeScene {
        log: CallLog,
        scene: FrozenScene,
    }

    impl ScenePort for FakeScene {
        fn freeze(&self) -> Result<FrozenScene, Issue> {
            self.log.push("freeze");
            Ok(self.scene.clone())
        }
    }

    struct FakeFocus {
        log: CallLog,
    }

    impl FocusPort for FakeFocus {
        fn take_focus(&self) {
            self.log.push("focus");
        }
    }

    struct FakeMetadata {
        log: CallLog,
    }

    impl MetadataPort for FakeMetadata {
        fn append(&mut self, record: MetadataRecord, policy: CapturePolicy) -> Vec<Issue> {
            self.log.push(format!("metadata:{}", record.id));
            self.log.metadata.lock().unwrap().push(record);
            self.log.policies.lock().unwrap().push(PolicySnapshot {
                paused: policy.paused,
                app_excluded: policy.app_excluded,
                frontmost_app: policy.frontmost_app.map(str::to_owned),
            });
            Vec::new()
        }
    }

    struct FakeHistory {
        log: CallLog,
        saved: Arc<StdMutex<Vec<Conversation>>>,
    }

    impl HistoryPort for FakeHistory {
        fn save(&mut self, conversation: &Conversation) -> Vec<Issue> {
            self.log.push("history");
            self.saved.lock().unwrap().push(conversation.clone());
            Vec::new()
        }
    }

    struct FakeOneShot {
        log: CallLog,
        answer: serde_json::Value,
    }

    impl OneShotModelPort for FakeOneShot {
        fn infer(
            &self,
            _prompt: &str,
            _images: &[Vec<u8>],
            budget: Budget,
            _cancel: &Cancel,
        ) -> Result<OneShotAnswer, Issue> {
            self.log
                .push(format!("one-shot:{}", budget.tokens.unwrap_or(0)));
            Ok(OneShotAnswer {
                value: self.answer.clone(),
                input_tokens: 8,
                output_tokens: 4,
            })
        }
    }

    struct FakeAgent {
        log: CallLog,
    }

    impl AgentSessionPort for FakeAgent {
        fn open(
            &self,
            request: model_call::api::AskRequest,
        ) -> Result<model_call::api::AnswerStream, Issue> {
            self.log.push(format!("agent:{}", request.question));
            Ok(model_call::api::AnswerStream::from_outputs([Ok(
                model_call::api::AgentOutput::Text("the agent's answer".into()),
            )]))
        }

        fn ask(
            &self,
            request: model_call::api::AskRequest,
            _budget: Budget,
            _cancel: &Cancel,
        ) -> Result<AgentReply, Issue> {
            self.log.push(format!("agent:{}", request.question));
            Ok(AgentReply {
                text: "the agent's answer".into(),
                input_tokens: 8,
                output_tokens: 4,
            })
        }
    }

    /// An executor that runs the real ModelRouter's one-shot lane over the fake port — the
    /// same adapter the runtime wiring will build, minus the real model. A theme named in
    /// `side_theme` short-circuits to a fixed side result, so a test can interleave another
    /// theme's completion with the one the flow is waiting for (F6).
    struct AnalyzingExecutor {
        router: ModelRouter,
        one_shot: Arc<dyn OneShotModelPort>,
        log: CallLog,
        side_theme: Option<Arc<String>>,
    }

    impl TaskExecutor for AnalyzingExecutor {
        type Output = AmbientAnalysis;

        fn run(
            &mut self,
            spec: &crate::worker_router::TaskSpec,
            _cancel: Cancel,
        ) -> Result<Self::Output, Issue> {
            if self
                .side_theme
                .as_ref()
                .is_some_and(|side| *side.as_str() == spec.theme.0)
            {
                self.log.push("side");
                let mut result = AnalysisResult::of("ambient", OutputGrade::Bubble);
                result.text = Some("side verdict".into());
                return Ok(AmbientAnalysis {
                    result,
                    tokens_spent: 7,
                    issues: Vec::new(),
                });
            }
            self.log.push("execute");
            // The payload carries the observation plus the budget the Core fitted; the
            // executor plans against the carried budget, not the full one-shot cap (F3).
            let Ok(task) = serde_json::from_str::<AmbientTask>(&spec.payload) else {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "ambient-analysis: the task payload did not parse",
                ));
            };
            let plan = self
                .router
                .plan_ambient_with_budget(&task.event, task.budget);
            assert_eq!(plan.kind, contracts::ModelRouteKind::OneShotModel);
            let run = self.router.run(
                &plan,
                &*self.one_shot,
                &FakeAgentSession,
                &Cancel::default(),
            );
            let Some(value) = run.value else {
                // The lane failed: surface the port's error — the last note, appended after
                // the plan's degradation notes — instead of fabricating a benign quiet
                // result (F17) or misreporting a plan note as the failure (F18).
                return Err(run.issues.into_iter().next_back().unwrap_or_else(|| {
                    Issue::new(
                        IssueKind::Failed,
                        "ambient-analysis: the one-shot lane failed",
                    )
                }));
            };
            let verdict = value
                .get("verdict")
                .and_then(|s| s.as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| "quiet".into());
            let grade = if verdict == "attention" {
                OutputGrade::Bubble
            } else {
                OutputGrade::Animation
            };
            let mut result = AnalysisResult::of("ambient", grade);
            result.text = Some(verdict);
            Ok(AmbientAnalysis {
                result,
                tokens_spent: run.tokens_spent,
                issues: run.issues,
            })
        }
    }

    struct FakeAgentSession;

    impl AgentSessionPort for FakeAgentSession {
        fn open(
            &self,
            _request: model_call::api::AskRequest,
        ) -> Result<model_call::api::AnswerStream, Issue> {
            Ok(model_call::api::AnswerStream::from_outputs([Ok(
                model_call::api::AgentOutput::Text(String::new()),
            )]))
        }

        fn ask(
            &self,
            _request: model_call::api::AskRequest,
            _budget: Budget,
            _cancel: &Cancel,
        ) -> Result<AgentReply, Issue> {
            Ok(AgentReply::default())
        }
    }

    struct NoResolver;

    impl AmbiguityResolver for NoResolver {
        fn resolve(
            &self,
            _evidence: &contracts::RoutingEvidence,
            _candidates: &[ThemeSessionId],
        ) -> Option<ThemeSessionId> {
            None
        }
    }

    fn text_item(handle: &str, body: &str) -> Evidence {
        Evidence {
            handle: EvidenceHandle(handle.into()),
            tier: Tier::Text,
            content: EvidenceContent::Text(body.into()),
            provenance: Provenance {
                tool: "screen".into(),
                source: Some("Safari".into()),
                at: SystemTime::UNIX_EPOCH,
                method: contracts::CaptureMethod::Sensor,
                confidence: contracts::Confidence::High,
            },
            trust: Trust::Untrusted,
            redaction: Redaction {
                status: contracts::RedactionStatus::None,
            },
            cost: Budget::default(),
            estimate_tokens: None,
        }
    }

    fn observation(trigger: contracts::ProbeTrigger, body: &str) -> ObservationEvent {
        ObservationEvent {
            cursor: 1,
            observation_id: format!("obs-{:?}-1", trigger),
            session_id: "probe-session".into(),
            trigger,
            occurred_at: SystemTime::UNIX_EPOCH,
            deadline: None,
            bundle: ContextBundle {
                evidence: vec![text_item("h-1", body)],
                return_tail: None,
            },
            media: vec![],
            issues: vec![],
        }
    }

    fn rules() -> RuleSet {
        let mut rules = RuleSet::default();
        rules.privacy.ambient_capture_enabled = true;
        rules
    }

    fn engine() -> ContextEngine {
        ContextEngine::new(contracts::TargetModel {
            supports_images: true,
            image_tokens: 1_600,
        })
    }

    struct Harness {
        workflow: WorkflowManagement,
        log: CallLog,
        history: Arc<StdMutex<Vec<Conversation>>>,
    }

    fn harness(answer: serde_json::Value) -> Harness {
        harness_with(rules(), answer)
    }

    fn harness_with(rules: RuleSet, answer: serde_json::Value) -> Harness {
        let log = CallLog::default();
        let history = Arc::new(StdMutex::new(Vec::new()));
        let engine = ContextEngine::new(contracts::TargetModel {
            supports_images: true,
            image_tokens: 1_600,
        });
        let workflow = WorkflowManagement::new(
            Core::new(rules.clone()),
            ThemeRouter::new(rules.clone(), Arc::new(NoResolver)),
            ModelRouter::new(rules.clone(), engine),
            PresentationArbiter::new(rules.persona.clone()),
            engine,
            Arc::new(FakeScene {
                log: log.clone(),
                scene: FrozenScene {
                    bundle: ContextBundle {
                        evidence: vec![text_item("h-scene", "the frozen scene")],
                        return_tail: None,
                    },
                    media: vec![],
                    frontmost_app: None,
                    // The fake capture identified no app, so the record fails closed.
                    app_excluded: true,
                },
            }),
            Arc::new(FakeFocus { log: log.clone() }),
            Arc::new(FakeOneShot {
                log: log.clone(),
                answer,
            }),
            Arc::new(FakeAgent { log: log.clone() }),
            Box::new(FakeMetadata { log: log.clone() }),
            Box::new(FakeHistory {
                log: log.clone(),
                saved: Arc::clone(&history),
            }),
        );
        Harness {
            workflow,
            log,
            history,
        }
    }

    fn worker(
        log: CallLog,
        one_shot: Arc<dyn OneShotModelPort>,
    ) -> WorkerRouter<AnalyzingExecutor> {
        WorkerRouter::new(crate::worker_router::WorkerConfig::default(), move || {
            AnalyzingExecutor {
                router: ModelRouter::new(rules(), engine()),
                one_shot: Arc::clone(&one_shot),
                log: log.clone(),
                side_theme: None,
            }
        })
    }

    #[test]
    fn mechanical_and_session_events_reach_no_lane_and_record_no_observation() {
        let mut h = harness(serde_json::json!({"verdict": "attention"}));
        let mut pool = worker(h.log.clone(), h.workflow.one_shot.clone());

        let moved = h.workflow.ambient_analysis(
            &mut pool,
            &observation(contracts::ProbeTrigger::MouseMove, "moved"),
            SystemTime::UNIX_EPOCH,
            0,
        );
        assert_eq!(moved.decision, CoreDecision::Mechanical);
        assert!(
            h.log.calls().is_empty(),
            "no port was touched: {:?}",
            h.log.calls()
        );
        assert!(h.log.metadata().is_empty());

        let typed = h.workflow.ambient_analysis(
            &mut pool,
            &observation(contracts::ProbeTrigger::TypingStart, "typing"),
            SystemTime::UNIX_EPOCH,
            0,
        );
        assert_eq!(typed.decision, CoreDecision::SessionOnly);
        // The session touch records a transition, but no observation and no model lane.
        let records = h.log.metadata();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, MetadataKind::SessionTransition);
        assert!(
            h.log.calls() == vec!["metadata:md-1"],
            "only the record ran: {:?}",
            h.log.calls()
        );
        pool.shutdown();
    }

    #[test]
    fn the_ambient_flow_runs_gate_route_worker_model_and_presents() {
        let mut h = harness(serde_json::json!({"verdict": "attention"}));
        let mut pool = worker(h.log.clone(), h.workflow.one_shot.clone());

        let outcome = h.workflow.ambient_analysis(
            &mut pool,
            &observation(
                contracts::ProbeTrigger::SelectionStable,
                "a stable selection",
            ),
            SystemTime::UNIX_EPOCH,
            1_000,
        );

        // The gate admitted a strong trigger; the flow touched the world in order.
        assert!(matches!(outcome.decision, CoreDecision::Analyze { .. }));
        // The world was touched in exactly this order: the pool's executor ran the one-shot
        // lane, then the flow recorded the observation.
        assert_eq!(
            h.log.calls(),
            vec!["execute", "one-shot:2048", "metadata:md-1"]
        );
        // The pool's executor ran the real ModelRouter against the fake one-shot port: the
        // lane was the one-shot model with the rules' ceiling as its budget cap, and the
        // session is charged the usage the port reported (F14), not the cap.
        assert_eq!(outcome.tokens_spent, 12);
        // The arbiter rendered the AnalysisResult the executor built from the model answer.
        assert_eq!(outcome.commands.len(), 1);
        assert!(outcome.issues.is_empty());

        // The observation was recorded as an Observation metadata record.
        let records = h.log.metadata();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].kind, MetadataKind::Observation);
        assert_eq!(records[0].payload["trigger"], "SelectionStable");
        assert_eq!(records[0].payload["tokens"], 12);
        assert!(matches!(records[0].session_id.as_str(), s if s.starts_with("theme-")));
        pool.shutdown();
    }

    #[test]
    fn an_over_budget_session_degrades_but_still_records_the_observation() {
        let mut h = harness(serde_json::json!({"verdict": "quiet"}));
        // The URL-bearing evidence gives the event a stable identity so the pre-route and
        // the flow's route both land on the same session.
        let event = observation(
            contracts::ProbeTrigger::VideoPauseOrSeek,
            "paused at https://v.test/watch?id=9",
        );
        // Create theme-1 and spend its whole budget before the event arrives.
        h.workflow
            .theme_router
            .route(&evidence_from_event(&event), SystemTime::UNIX_EPOCH);
        let theme = ThemeSessionId("theme-1".into());
        let budget = rules().budgets.session_token_budget;
        h.workflow.core.record_spend(&theme, budget);
        let mut pool = worker(h.log.clone(), h.workflow.one_shot.clone());

        let outcome = h
            .workflow
            .ambient_analysis(&mut pool, &event, SystemTime::UNIX_EPOCH, 0);

        let CoreDecision::Analyze { budget, .. } = &outcome.decision else {
            panic!("expected Analyze, got {:?}", outcome.decision);
        };
        assert_eq!(budget.tokens, Some(0));
        assert!(
            outcome
                .issues
                .iter()
                .any(|i| i.kind == IssueKind::OverBudget)
        );
        // No lane ran, but the observation is on record under the spent session.
        assert!(
            h.log.calls() == vec!["metadata:md-1"],
            "only the record ran: {:?}",
            h.log.calls()
        );
        assert_eq!(h.log.metadata()[0].kind, MetadataKind::Observation);
        assert_eq!(h.log.metadata()[0].session_id, "theme-1");
        pool.shutdown();
    }

    #[test]
    fn the_explicit_flow_freezes_before_focus_runs_the_agent_and_writes_history() {
        let mut h = harness(serde_json::json!({"verdict": "quiet"}));
        let theme = ThemeSessionId("theme-1".into());

        let outcome = h.workflow.explicit_ask(
            "what does this mean?",
            Some(&theme),
            Vec::new(),
            SystemTime::UNIX_EPOCH,
        );

        // The world was touched in exactly this order: freeze, focus, agent, record, save.
        assert_eq!(
            h.log.calls(),
            vec![
                "freeze",
                "focus",
                "agent:what does this mean?",
                "metadata:md-1",
                "history"
            ]
        );
        let freeze = h.log.calls().iter().position(|c| c == "freeze").unwrap();
        let focus = h.log.calls().iter().position(|c| c == "focus").unwrap();
        assert!(
            freeze < focus,
            "the scene is frozen before any UI takes focus"
        );
        let agent = h
            .log
            .calls()
            .iter()
            .position(|c| c.starts_with("agent:"))
            .unwrap();
        assert!(focus < agent, "focus precedes the agent call");

        assert_eq!(outcome.answer.as_deref(), Some("the agent's answer"));
        assert_eq!(outcome.tokens_spent, 12);
        assert_eq!(h.workflow.core.session_spent(&theme), 12);

        // The observation record and the saved history both exist.
        let records = h.log.metadata();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].payload["kind"], "explicit-ask");
        let saved = h.history.lock().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].turns.len(), 1);
        assert_eq!(saved[0].turns[0].question, "what does this mean?");
        assert_eq!(saved[0].turns[0].answer, "the agent's answer");
        assert!(saved[0].allowed_apps.is_none());
    }

    #[test]
    fn a_freeze_failure_degrades_with_a_note_but_the_flow_completes() {
        struct BrokenScene;
        impl ScenePort for BrokenScene {
            fn freeze(&self) -> Result<FrozenScene, Issue> {
                Err(Issue::new(
                    IssueKind::PermissionDenied,
                    "screen capture denied",
                ))
            }
        }
        let mut h = harness(serde_json::json!({"verdict": "quiet"}));
        h.workflow.scene = Arc::new(BrokenScene);

        let outcome = h
            .workflow
            .explicit_ask("anything", None, Vec::new(), SystemTime::UNIX_EPOCH);

        assert!(
            outcome
                .issues
                .iter()
                .any(|i| i.kind == IssueKind::PermissionDenied)
        );
        // Focus still followed the freeze attempt; the agent still answered; history saved.
        assert_eq!(
            h.log.calls(),
            vec!["focus", "agent:anything", "metadata:md-1", "history"]
        );
        assert_eq!(outcome.answer.as_deref(), Some("the agent's answer"));
    }

    #[test]
    fn the_plan_is_runnable_against_the_ports_the_workflow_holds() {
        // The workflow's own router plans what its own ports run: a small end-to-end
        // consistency check across the ModelRouter ports without a pool.
        let h = harness(serde_json::json!({"verdict": "quiet"}));
        let event = observation(contracts::ProbeTrigger::ErrorDialog, "build failed");
        let model_plan = h
            .workflow
            .model_router
            .plan(&ModelTask::Ambient { event }, None, 0);
        let run = h.workflow.model_router.run(
            &model_plan,
            &*h.workflow.one_shot,
            &*h.workflow.agent,
            &Cancel::default(),
        );
        assert_eq!(run.value, Some(serde_json::json!({"verdict": "quiet"})));
        assert!(h.log.calls().contains(&"one-shot:2048".to_string()));
    }

    #[test]
    fn new_session_routes_resolve_to_the_minted_theme_id() {
        let mut h = harness(serde_json::json!({"verdict": "quiet"}));
        let mut pool = worker(h.log.clone(), h.workflow.one_shot.clone());
        let first = h.workflow.ambient_analysis(
            &mut pool,
            &observation(contracts::ProbeTrigger::ErrorDialog, "error one"),
            SystemTime::UNIX_EPOCH,
            0,
        );
        let CoreDecision::Analyze { .. } = first.decision else {
            panic!("expected Analyze, got {:?}", first.decision);
        };
        // The first event created theme-1 and recorded under it.
        assert_eq!(h.log.metadata()[0].session_id, "theme-1");

        // A second, unrelated event creates theme-2; the new session resolves, not theme-1.
        let second = h.workflow.ambient_analysis(
            &mut pool,
            &observation(
                contracts::ProbeTrigger::ErrorDialog,
                "a different error entirely",
            ),
            SystemTime::UNIX_EPOCH + Duration::from_secs(5),
            0,
        );
        assert!(matches!(second.decision, CoreDecision::Analyze { .. }));
        assert_eq!(h.log.metadata()[1].session_id, "theme-2");
        pool.shutdown();
    }

    #[test]
    fn the_narrowed_budget_rides_the_task_to_the_executor() {
        // F3: a session with only part of its lifetime ceiling left must hand the narrowed
        // budget to the analysis, not the full one-shot cap.
        let mut h = harness(serde_json::json!({"verdict": "quiet"}));
        let event = observation(
            contracts::ProbeTrigger::VideoPauseOrSeek,
            "paused at https://v.test/watch?id=9",
        );
        h.workflow
            .theme_router
            .route(&evidence_from_event(&event), SystemTime::UNIX_EPOCH);
        let theme = ThemeSessionId("theme-1".into());
        let headroom = 100;
        h.workflow
            .core
            .record_spend(&theme, rules().budgets.session_token_budget - headroom);
        let mut pool = worker(h.log.clone(), h.workflow.one_shot.clone());

        let outcome = h
            .workflow
            .ambient_analysis(&mut pool, &event, SystemTime::UNIX_EPOCH, 0);

        // The narrowed cap is what reaches the port (F3); the session is charged the usage
        // the port reported, not the cap (F14).
        assert_eq!(outcome.tokens_spent, 12);
        assert_eq!(
            h.log.calls(),
            vec![
                "execute".to_string(),
                format!("one-shot:{headroom}"),
                "metadata:md-1".to_string()
            ]
        );
        assert_eq!(
            h.workflow.core.session_spent(&theme),
            rules().budgets.session_token_budget - headroom + 12,
            "the recorded spend is the actual usage under the narrowed cap"
        );
        pool.shutdown();
    }

    #[test]
    fn the_saved_conversation_keeps_the_history_the_agent_saw() {
        // F4: a follow-up persists the earlier turns too, not only its own.
        let mut h = harness(serde_json::json!({"verdict": "quiet"}));
        let history = vec![media_manager::api::ConversationTurn::new(
            "earlier question",
            "earlier answer",
            "earlier context",
        )];
        let outcome = h
            .workflow
            .explicit_ask("a follow-up", None, history, SystemTime::UNIX_EPOCH);
        assert_eq!(outcome.answer.as_deref(), Some("the agent's answer"));
        let saved = h.history.lock().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].turns.len(), 2, "history plus the new turn");
        assert_eq!(saved[0].turns[0].question, "earlier question");
        assert_eq!(saved[0].turns[1].question, "a follow-up");
    }

    #[test]
    fn the_metadata_policy_carries_the_stable_app_id_it_knows() {
        // F10: the privacy gate matches stable app ids, never provenance display labels. An
        // ambient observation has no stable id at hand, so its record carries none; the
        // explicit flow carries the scene's stable id for the item's provenance.
        let mut h = harness_with(rules(), serde_json::json!({"verdict": "quiet"}));
        let mut pool = worker(h.log.clone(), h.workflow.one_shot.clone());

        h.workflow.ambient_analysis(
            &mut pool,
            &observation(contracts::ProbeTrigger::ErrorDialog, "a plain error"),
            SystemTime::UNIX_EPOCH,
            0,
        );
        let ambient = h.log.policies()[0].clone();
        assert!(
            ambient.app_excluded,
            "an observation without a stable id fails closed instead of persisting for an app \
             the allowlist may exclude"
        );
        assert_eq!(
            ambient.frontmost_app, None,
            "no stable id on the observation"
        );

        // The frozen scene knows the stable app id and that the capture allowed it.
        h.workflow.scene = Arc::new(FakeScene {
            log: h.log.clone(),
            scene: FrozenScene {
                bundle: ContextBundle {
                    evidence: vec![text_item("h-x", "scene")],
                    return_tail: None,
                },
                media: vec![],
                frontmost_app: Some("com.apple.Safari".into()),
                app_excluded: false,
            },
        });
        h.workflow
            .explicit_ask("anything", None, Vec::new(), SystemTime::UNIX_EPOCH);
        let explicit = h.log.policies()[1].clone();
        assert!(!explicit.app_excluded);
        assert_eq!(explicit.frontmost_app.as_deref(), Some("com.apple.Safari"));

        // A scene the capture excluded keeps that decision: the question's record is refused.
        h.workflow.scene = Arc::new(FakeScene {
            log: h.log.clone(),
            scene: FrozenScene {
                bundle: ContextBundle::default(),
                media: vec![],
                frontmost_app: Some("com.bank.app".into()),
                app_excluded: true,
            },
        });
        h.workflow
            .explicit_ask("anything", None, Vec::new(), SystemTime::UNIX_EPOCH);
        let excluded = h.log.policies()[2].clone();
        assert!(excluded.app_excluded);
        assert_eq!(excluded.frontmost_app.as_deref(), Some("com.bank.app"));
        pool.shutdown();
    }

    #[test]
    fn another_themes_completion_is_presented_and_recorded_not_dropped() {
        // F6: the result channel is shared, so a completion from another theme can surface
        // while the flow waits for its own task; it must be presented and recorded, not
        // mistaken for a superseded run. One worker runs the side task to completion before
        // the flow's task, so the order is deterministic.
        let mut h = harness(serde_json::json!({"verdict": "attention"}));
        let log = h.log.clone();
        let one_shot = h.workflow.one_shot.clone();
        let side = Arc::new("a-other".to_string());
        let mut pool =
            WorkerRouter::new(crate::worker_router::WorkerConfig { max_concurrency: 1 }, {
                let side = Arc::clone(&side);
                move || AnalyzingExecutor {
                    router: ModelRouter::new(rules(), engine()),
                    one_shot: Arc::clone(&one_shot),
                    log: log.clone(),
                    side_theme: Some(Arc::clone(&side)),
                }
            });
        pool.submit(ThemeSessionId("a-other".into()), "side-fp", "ignored")
            .unwrap();

        let outcome = h.workflow.ambient_analysis(
            &mut pool,
            &observation(contracts::ProbeTrigger::ErrorDialog, "the main error"),
            SystemTime::UNIX_EPOCH,
            0,
        );

        // Both results rendered: the side completion first, then the flow's own.
        assert_eq!(
            outcome.commands.len(),
            2,
            "commands: {:?}",
            outcome.commands
        );
        assert_eq!(outcome.tokens_spent, 12);
        // Both observations are on record: the side one first, the flow's second.
        let records = h.log.metadata();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].session_id, "a-other");
        assert_eq!(records[1].session_id, "theme-1");
        // F15: the side theme's session is charged the spend its analysis reported.
        assert_eq!(
            h.workflow
                .core
                .session_spent(&ThemeSessionId("a-other".into())),
            7
        );
        pool.shutdown();
    }

    /// A one-shot port that always fails: the lane's error path, whatever the plan carried.
    struct FailingOneShot;

    impl OneShotModelPort for FailingOneShot {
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

    #[test]
    fn a_failed_one_shot_surfaces_as_a_note_not_a_quiet_result() {
        // F17: a port failure must reach the flow as a Failed note (and be recorded), not as
        // a fabricated quiet Animation with no note.
        let mut h = harness(serde_json::json!({"verdict": "quiet"}));
        let one_shot: Arc<dyn OneShotModelPort> = Arc::new(FailingOneShot);
        let mut pool = worker(h.log.clone(), one_shot);

        let outcome = h.workflow.ambient_analysis(
            &mut pool,
            &observation(contracts::ProbeTrigger::ErrorDialog, "an error"),
            SystemTime::UNIX_EPOCH,
            0,
        );

        assert!(
            outcome.commands.is_empty(),
            "nothing is presented on a failure: {:?}",
            outcome.commands
        );
        assert!(
            outcome.issues.iter().any(|i| i.kind == IssueKind::Failed),
            "the failure is a note on the outcome: {:?}",
            outcome.issues
        );
        // The failed observation is still on record, charged nothing.
        assert_eq!(h.log.metadata().len(), 1);
        assert_eq!(h.log.metadata()[0].payload["tokens"], 0);
        pool.shutdown();
    }

    #[test]
    fn a_port_failure_is_reported_as_failed_even_with_plan_notes() {
        // F18: when the plan itself carried notes (the screenshot dropped against a tight
        // one-shot budget), the port's Failed issue must still be the one that surfaces —
        // not the plan's first degradation note.
        let mut tight = rules();
        tight.budgets.oneshot_model_max_tokens = 20; // carries the text, not the screenshot
        let mut h = harness_with(tight, serde_json::json!({"verdict": "quiet"}));
        let one_shot: Arc<dyn OneShotModelPort> = Arc::new(FailingOneShot);
        let mut pool = worker(h.log.clone(), one_shot);

        let mut event = observation(contracts::ProbeTrigger::ErrorDialog, "an error");
        event.bundle.evidence.push(Evidence {
            handle: EvidenceHandle("h-img".into()),
            tier: Tier::Screenshot,
            content: EvidenceContent::Image(contracts::Image {
                jpeg: vec![1, 2, 3],
                width: 8,
                height: 6,
                display: None,
                region: contracts::ImageRegion::FullDisplay,
                cursor: None,
            }),
            ..text_item("h-img", "")
        });
        let outcome = h
            .workflow
            .ambient_analysis(&mut pool, &event, SystemTime::UNIX_EPOCH, 0);

        let failed = outcome
            .issues
            .iter()
            .find(|i| i.kind == IssueKind::Failed)
            .expect("the port failure surfaces as Failed");
        assert!(
            failed.message.contains("the small model is down"),
            "the port's error text survives, not a plan note: {:?}",
            outcome.issues
        );
        pool.shutdown();
    }
}
