//! The proactive judge's model port and worker (context supply v2 §4.3, #403).
//!
//! `ambient_rt::LookHost` decides when a look is due and what it may show. This module supplies
//! the two things it cannot own: the concrete one-shot client built from Settings, and the
//! worker that makes the blocking call off the companion loop. The model call is the only
//! blocking part of a look, so it runs on its own thread and the loop keeps drawing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ambient_rt::api::{
    AnalysisResult, Cancel, GateDecision, Judge, JudgePrompt, Look, LookHost, spoken_line,
};
use contracts::{Budget, Issue, OutputGrade, Verdict};
use inference::api::{
    ANTHROPIC_DEFAULT_MODEL, Backend, Inference, InferenceConfig, JudgeInput, judge as judge_call,
};
use model_call::api::{AgentChoice, ModelConfig};
use tauri::{AppHandle, Manager};

use crate::companion::BubbleOrigin;
use crate::{App, lock};

/// The largest answer the judge client may return. The verdict is one short line, so this is a
/// guard against a runaway backend, not a payload budget.
const JUDGE_MAX_ANSWER_TOKENS: u32 = 1_024;

/// Everything the judge call needs from Settings: a one-shot client for an API endpoint, and the
/// model id for the usage record.
pub struct JudgeConfig {
    inference: Inference,
    model: Option<String>,
}

impl JudgeConfig {
    /// Builds the judge for the connected agent. The judge speaks a structured HTTP protocol, so
    /// a Claude Code subscription (which runs through the CLI) has none and degrades to silence;
    /// the two API-key choices and the OpenAI-compatible endpoint do.
    ///
    /// The key is the stored secret, or the environment variable the agent provider itself falls
    /// back to (Settings advertises that path); the judge must not be absent while the provider
    /// works. Claude Code with an API key keeps its stored-key-only contract, as the CLI owns the
    /// environment in that mode.
    pub fn build(choice: AgentChoice, key: Option<String>, config: &ModelConfig) -> Option<Self> {
        let (backend, api_key) = match choice {
            AgentChoice::AnthropicApi => {
                let key =
                    key.or_else(|| env_secret(&["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]))?;
                (Backend::Anthropic, Some(key))
            }
            AgentChoice::ClaudeCodeApiKey => (Backend::Anthropic, Some(key?)),
            AgentChoice::OpenAiCompatible => (
                Backend::OpenAiCompatible,
                key.or_else(|| env_secret(&["OPENAI_API_KEY"])),
            ),
            AgentChoice::ClaudeCode => return None,
        };
        let inference = Inference::new(InferenceConfig {
            backend,
            base_url: config.base_url().map(str::to_owned),
            model: config.model().map(str::to_owned),
            api_key,
            max_tokens: JUDGE_MAX_ANSWER_TOKENS,
        })
        .ok()?;
        let model = config.model().map(str::to_owned).or_else(|| {
            (backend == Backend::Anthropic).then(|| ANTHROPIC_DEFAULT_MODEL.to_owned())
        });
        Some(Self { inference, model })
    }
}

/// The first non-empty value among `names`, trimmed, exactly as the provider backends read the
/// same variables. A blank value is treated as unset rather than sent as an empty header.
fn env_secret(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

/// `inference::judge` behind the host's port, with the lane's budget.
struct InferenceJudge {
    config: Arc<JudgeConfig>,
    budget: Budget,
}

impl Judge for InferenceJudge {
    fn judge(&self, prompt: &JudgePrompt) -> Result<Verdict, Issue> {
        let input = JudgeInput {
            digest: &prompt.digest,
            said_recently: &prompt.said_recently,
        };
        judge_call(
            &self.config.inference,
            &input,
            self.budget,
            Cancel::default(),
        )
    }

    fn model(&self) -> Option<String> {
        self.config.model.clone()
    }
}

/// Clears the one-look-at-a-time flag however the worker ends, including a panic.
struct RunningFlag(Arc<AtomicBool>);

impl Drop for RunningFlag {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Whether the capture policy and pause state are still the ones the ring was copied under.
/// Settings publishes a change and starts a provider under `policy_change`; taking the same lock
/// orders this check with it, so a revocation that already landed cannot be crossed. A stopped
/// recorder holds capture.
fn capture_unchanged(state: &App, policy_revision: u64) -> bool {
    let _change = lock(&state.policy_change);
    state.driver.capture_policy_revision() == policy_revision && !state.recorder.capture_paused()
}

/// Whether the frontmost app is one the policy allows right now. The loop checked the geometry
/// snapshot's front at poll time; a blocking call gives the user time to switch away, and a
/// bubble over a private or unidentified app would speak about what they left. Tweakie's own
/// windows are never a look target, as the recorder excludes them.
fn front_allowed(state: &App) -> bool {
    common::counters::os_query();
    match state.driver.focused_app() {
        Ok(front) if front.pid != Some(std::process::id()) => front
            .id
            .or(front.name)
            .is_some_and(|id| state.capture_allows(&id)),
        _ => false,
    }
}

/// Makes the blocking judge call for `look` on a worker, places the line it returned, and settles
/// with whether the bubble actually appeared. `policy_revision` is the capture policy the ring
/// was copied under; the worker re-checks it (and the pause state) before sending and again
/// before showing. `running` is set by the caller before this is called; it is cleared here when
/// the worker ends.
pub fn spawn_look(
    app: &AppHandle,
    host: Arc<Mutex<LookHost>>,
    look: Look,
    policy_revision: u64,
    running: Arc<AtomicBool>,
) {
    let handle = app.clone();
    let flag = Arc::clone(&running);
    let spawned = std::thread::Builder::new()
        .name("proactive-judge".into())
        .spawn(move || {
            let _running = RunningFlag(flag);
            let state = handle.state::<App>();
            // The loop checks this before polling; a Settings change between the two is the only
            // way to get here without one, and then no call was made, so nothing is charged.
            let Some(config) = lock(&state.judge).clone() else {
                eprintln!("tweakie: proactive look skipped: no one-shot endpoint");
                return;
            };
            // The lane's budget is the decision table's (`[budgets]`), read per call so a rule
            // save applies to the next look.
            let budgets = lock(&state.rules).budgets.clone();
            let budget = Budget {
                time: Some(Duration::from_secs(budgets.oneshot_model_time_secs.max(1))),
                tokens: Some(budgets.oneshot_model_max_tokens.max(1)),
                ..Budget::default()
            };
            let judge = InferenceJudge {
                config: Arc::clone(&config),
                budget,
            };
            // The ring was valid when the loop copied it, but the worker may have waited behind
            // another look. A lock, Secure Input, a revocation, a stopped recorder or a switch to
            // an excluded app in that gap means the prompt's interval is gone: skip without a
            // call, so nothing is spent. The loop's `allowed` came from a geometry snapshot that
            // can be seconds old; this is the call-time front.
            if !capture_unchanged(&state, policy_revision) || !front_allowed(&state) {
                eprintln!(
                    "tweakie: proactive look skipped: capture or front changed before the call"
                );
                return;
            }
            let started = Instant::now();
            let result = judge.judge(&look.prompt);
            let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let model = judge.model();
            // Place the bubble first, then settle with what the user actually saw. Privacy and
            // the gate are re-checked here because the blocking call gave the user time to lock
            // the screen, revoke an app or switch to a private one; the companion may still
            // decline (a snoozed cat, a deferral), and `shown` is false then. The host's settle
            // then records silence rather than capping the day or muting the topic for a remark
            // nobody saw.
            let shown = match result.as_ref().ok().and_then(spoken_line) {
                Some(line) => {
                    let may_speak =
                        capture_unchanged(&state, policy_revision) && front_allowed(&state) && {
                            let gate = lock(&state.gate);
                            gate.allow(SystemTime::now(), &look.topic) == GateDecision::Allow
                        };
                    if may_speak {
                        let scene = lock(&state.companion).active_scene();
                        let mut bubble = AnalysisResult::of(&scene, OutputGrade::Bubble);
                        bubble.text = Some(line.clone());
                        let placed = crate::submit_companion_analysis(
                            &handle,
                            bubble,
                            None,
                            BubbleOrigin::Proactive,
                        );
                        if !placed {
                            // The coordinator can still hold a bubble whose window failed to
                            // show. Drop it so a later tick cannot display a remark already
                            // settled as silent, and its TTL cannot expire as an ignore the
                            // user never caused. A different (newer) bubble is left alone.
                            lock(&state.companion).discard_bubble(BubbleOrigin::Proactive, &line);
                        }
                        placed
                    } else {
                        false
                    }
                }
                None => false,
            };
            let outcome = {
                // Lock order is host → session → gate, as the loop's poll holds them.
                let mut host = lock(&host);
                let mut session = lock(&state.session);
                let mut gate = lock(&state.gate);
                host.settle(
                    &look,
                    ambient_rt::api::Settlement {
                        result,
                        model,
                        latency_ms,
                        ledger: session.ledger_mut(),
                        gate: &mut gate,
                        at: SystemTime::now(),
                        shown,
                    },
                )
            };
            if let Some(issue) = &outcome.issue {
                // Counts only: an issue names no prompt or page.
                eprintln!("tweakie: proactive look failed: {}", issue.message);
            }
        });
    if let Err(error) = spawned {
        running.store(false, Ordering::Release);
        eprintln!("tweakie: could not start the proactive judge: {error}");
    }
}
