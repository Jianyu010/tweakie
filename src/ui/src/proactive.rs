//! The proactive judge's model port and worker (context supply v2 §4.3, #403).
//!
//! `ambient_rt::LookHost` decides when a look is due and what it may show. This module supplies
//! the two things it cannot own: the one-shot agent the connected provider exposes, and the
//! worker that makes the blocking call off the companion loop. The model call is the only
//! blocking part of a look, so it runs on its own thread and the loop keeps drawing.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ambient_rt::api::{
    AnalysisResult, Cancel, GateDecision, Judge, JudgePrompt, Look, LookHost, spoken_line,
};
use contracts::{Budget, Issue, OutputGrade, Verdict};
use inference::api::{JudgeInput, StructuredAgent, judge as judge_call};
use model_call::api::AgentProvider;
use tauri::{AppHandle, Manager};

use crate::companion::BubbleOrigin;
use crate::{App, lock};

/// Whether the connected agent can answer a look, and why not when it cannot. The reason is
/// Settings' copy: the toggle says a look is on, so it must also say what stops it rather than
/// leave an old "not connected in this build" note.
#[derive(Clone)]
pub enum JudgeStatus {
    Ready(Arc<dyn StructuredAgent>),
    /// Why there is no one-shot agent, in the words Settings shows.
    Unavailable(String),
}

impl JudgeStatus {
    /// Takes the agent the provider already built for [`AgentProvider::ask`], so both modes use
    /// one connection: the same endpoint, key, model and proxy. A provider without a one-shot
    /// endpoint (a Claude Code subscription login) reports its reason instead.
    pub fn from_provider(provider: Option<&dyn AgentProvider>) -> Self {
        let Some(provider) = provider else {
            return Self::Unavailable(
                "No agent is connected. Choose one in Settings to enable proactive looks.".into(),
            );
        };
        match provider.structured() {
            Ok(agent) => Self::Ready(agent),
            Err(issue) => Self::Unavailable(issue.message),
        }
    }

    /// Whether a look could make its call now.
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready(_))
    }

    /// Why a look cannot be answered, for Settings. `None` when it can.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Ready(_) => None,
            Self::Unavailable(reason) => Some(reason),
        }
    }
}

/// `inference::judge` behind the host's port, with the lane's budget.
struct InferenceJudge {
    agent: Arc<dyn StructuredAgent>,
    budget: Budget,
}

impl Judge for InferenceJudge {
    fn judge(&self, prompt: &JudgePrompt) -> Result<Verdict, Issue> {
        let input = JudgeInput {
            digest: &prompt.digest,
            said_recently: &prompt.said_recently,
        };
        judge_call(&*self.agent, &input, self.budget, Cancel::default())
    }

    fn model(&self) -> Option<String> {
        self.agent.model()
    }
}

/// Clears this look's slot in the one-look-at-a-time flag however the worker ends, including a
/// panic. The flag holds the running look's generation, so a worker that outlived the in-flight
/// window and reports late cannot clear a newer look's slot.
struct RunningFlag {
    running: Arc<AtomicU64>,
    generation: u64,
}

impl Drop for RunningFlag {
    fn drop(&mut self) {
        let _ =
            self.running
                .compare_exchange(self.generation, 0, Ordering::Release, Ordering::Acquire);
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
/// before showing. `running` is set by the caller to `generation` before this is called; the
/// worker clears that slot, and only that slot, when it ends.
pub fn spawn_look(
    app: &AppHandle,
    host: Arc<Mutex<LookHost>>,
    look: Look,
    policy_revision: u64,
    generation: u64,
    running: Arc<AtomicU64>,
) {
    let handle = app.clone();
    let flag = Arc::clone(&running);
    let look_at = look.at;
    // Kept outside the worker so a failed spawn can still release the host's in-flight mark.
    let unstarted_host = Arc::clone(&host);
    let spawned = std::thread::Builder::new()
        .name("proactive-judge".into())
        .spawn(move || {
            let _running = RunningFlag {
                running: flag,
                generation,
            };
            let state = handle.state::<App>();
            // The loop checks this before polling; a Settings change between the two is the only
            // way to get here without one, and then no call was made, so nothing is charged.
            let agent = match lock(&state.judge).clone() {
                JudgeStatus::Ready(agent) => agent,
                JudgeStatus::Unavailable(reason) => {
                    eprintln!("tweakie: proactive look skipped: {reason}");
                    lock(&host).abandon(look_at);
                    return;
                }
            };
            // The lane's budget is the decision table's (`[budgets]`), read per call so a rule
            // save applies to the next look.
            let budgets = lock(&state.rules).budgets.clone();
            let budget = Budget {
                time: Some(Duration::from_secs(budgets.oneshot_model_time_secs.max(1))),
                tokens: Some(budgets.oneshot_model_max_tokens.max(1)),
                ..Budget::default()
            };
            let judge = InferenceJudge { agent, budget };
            // The ring was valid when the loop copied it, but the worker may have waited behind
            // another look. A lock, Secure Input, a revocation, a stopped recorder or a switch to
            // an excluded app in that gap means the prompt's interval is gone: skip without a
            // call, so nothing is spent. The loop's `allowed` came from a geometry snapshot that
            // can be seconds old; this is the call-time front.
            if !capture_unchanged(&state, policy_revision) || !front_allowed(&state) {
                eprintln!(
                    "tweakie: proactive look skipped: capture or front changed before the call"
                );
                lock(&host).abandon(look_at);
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
            //
            // One instant and one epoch for both the decision and the settlement. A switch
            // during placement cannot unsay a bubble that is already on screen, and a line
            // placed just before the packet deadline is not recorded Expired by a later clock
            // read. A packet already past its deadline is not placed at all.
            let at = SystemTime::now();
            let epoch = lock(&state.companion).attention_epoch();
            let shown = match result.as_ref().ok().and_then(spoken_line) {
                Some(line) => {
                    // A focus switch during the call makes the line about a window the user has
                    // left: settle would withhold it anyway, so it is not placed either.
                    // A question submitted during the call makes the ask the user's priority, so a
                    // remark waits rather than interleaves. The session lock alone keeps the
                    // host → session → gate order settle uses.
                    let may_speak = capture_unchanged(&state, policy_revision)
                        && front_allowed(&state)
                        && !lock(&state.session).is_busy()
                        && {
                            let gate = lock(&state.gate);
                            gate.allow(at, &look.topic) == GateDecision::Allow
                        }
                        && !look.expired(at)
                        && epoch == look.epoch;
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
                        at,
                        epoch,
                        // The proactive packet carries no content ref in this build; the version
                        // gate is the attention epoch.
                        target_version: None,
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
        let _ = running.compare_exchange(generation, 0, Ordering::Release, Ordering::Acquire);
        lock(&unstarted_host).abandon(look_at);
        eprintln!("tweakie: could not start the proactive judge: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use inference::api::Inference;

    #[test]
    fn no_agent_is_a_reported_reason() {
        let status = JudgeStatus::from_provider(None);
        assert!(!status.is_ready());
        let reason = status.reason();
        assert!(
            reason.is_some_and(|reason| reason.contains("No agent")),
            "{reason:?}"
        );
    }

    #[test]
    fn a_ready_agent_names_no_reason() {
        let status = JudgeStatus::Ready(Arc::new(Inference::default()));
        assert!(status.is_ready());
        assert_eq!(status.reason(), None);
    }

    #[test]
    fn a_stale_worker_does_not_clear_a_newer_run() {
        let running = Arc::new(AtomicU64::new(2));
        drop(RunningFlag {
            running: Arc::clone(&running),
            generation: 1,
        });
        assert_eq!(
            running.load(Ordering::Acquire),
            2,
            "the recovered look still holds its slot"
        );
        drop(RunningFlag {
            running: Arc::clone(&running),
            generation: 2,
        });
        assert_eq!(running.load(Ordering::Acquire), 0);
    }
}
