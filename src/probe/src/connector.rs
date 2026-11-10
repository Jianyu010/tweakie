//! The Connector: the capture lifecycle of every `Observe`/`Subscribe` request (#194).
//! It gates admission (debounce per trigger, hard deadline drop, observation-id dedup),
//! hands out the `Cancel` tokens a capture must honour, tracks heartbeat leases and records
//! completed observations so a redelivery is answered from cache, never re-captured.
//! Everything is checked against an injected `now`: no sleeps, no timers of its own.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

use common::Cancel;
use contracts::{
    CancelTarget, Heartbeat, Issue, IssueKind, ObservationEvent, ObservationId, ObserveRequest,
    ProbeSessionId, ProbeTrigger, RequestId,
};
use rules::DebounceRules;

/// Hard ceilings the Probe enforces on every request, whatever it asks for. Served in
/// [`crate::api::Capabilities`] and applied in [`Connector::admit`].
pub const MAX_VIDEO_DURATION_SECS: u32 = 60;
pub const MAX_SCREENSHOT_AGE_MINS: u32 = 10;

/// At most this many completed observations are remembered for redelivery dedup; the oldest
/// are evicted first so a long-running daemon's dedup cache stays bounded.
pub const COMPLETED_CAP: usize = 1024;

/// The shared result of an in-flight observation. A redelivery of the same observation id
/// while the first capture still runs waits on this slot instead of starting a second
/// capture; the first capture settles it with the final event.
#[derive(Debug, Default)]
pub struct InFlight {
    result: Mutex<Option<ObservationEvent>>,
    ready: Condvar,
}

impl InFlight {
    /// Block until the capture settles the slot, then return the event it produced.
    pub fn wait(&self) -> ObservationEvent {
        let mut result = self.result.lock().unwrap();
        while result.is_none() {
            result = self.ready.wait(result).unwrap();
        }
        result.clone().unwrap()
    }

    fn settle(&self, event: ObservationEvent) {
        let mut result = self.result.lock().unwrap();
        *result = Some(event);
        self.ready.notify_all();
    }
}

/// The gate's verdict on one `Observe` at one instant. `PartialEq` compares the verdict, not
/// the cancel token: two `Capture` decisions with different tokens are the same verdict.
#[derive(Debug, Clone)]
pub enum Decision {
    /// Proceed with capture. Carries the minted observation id, the cancel token this
    /// request's work must check, the slot to settle when the capture finishes and the token
    /// identity to pass to [`Connector::finish`]; a cancelled capture reports
    /// `IssueKind::Cancelled`, never a stale answer.
    Capture {
        observation_id: ObservationId,
        cancel: Cancel,
        slot: Arc<InFlight>,
        token_id: u64,
    },
    /// The same observation is being captured right now; wait on the slot for its result
    /// instead of re-capturing.
    InFlight(Arc<InFlight>),
    /// The same observation was already completed; answer with the cached event.
    Cached(Box<ObservationEvent>),
    /// The trigger's quiet window has not elapsed; the burst is dropped without capture.
    Debounced,
    /// The request's deadline passed at or before `now`. Dropped with the reason; the caller
    /// is told its ask went stale instead of being answered late.
    Expired(Issue),
}

impl PartialEq for Decision {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Decision::Capture { observation_id, .. },
                Decision::Capture {
                    observation_id: other_id,
                    ..
                },
            ) => observation_id == other_id,
            (Decision::Cached(a), Decision::Cached(b)) => a == b,
            (Decision::Debounced, Decision::Debounced) => true,
            (Decision::Expired(a), Decision::Expired(b)) => a == b,
            _ => false,
        }
    }
}

/// High-cost capture (video, OCR) is only allowed while the session's heartbeat lease is alive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HighCost {
    Allowed,
    /// The lease lapsed; high-cost capture is paused until the next heartbeat. Carries the
    /// issue to record on the observation.
    Paused(Issue),
}

/// Admission, cancellation, dedup and lease bookkeeping for the Probe's capture work.
/// One instance serves every connection; the server holds it behind a `Mutex`. Every cache
/// is bounded or swept so a daemon serving until SIGTERM does not grow without limit.
#[derive(Debug, Default)]
pub struct Connector {
    debounce: DebounceRules,
    last_admitted: Vec<(ProbeTrigger, SystemTime)>,
    completed: HashMap<ObservationId, ObservationEvent>,
    completed_order: VecDeque<ObservationId>,
    in_flight_observations: HashMap<ObservationId, Arc<InFlight>>,
    leases: HashMap<ProbeSessionId, SystemTime>,
    /// Every live token for one request id, each with its own identity: one Cancel names
    /// them all, but `finish` removes only the token of the capture that actually finished,
    /// so a concurrent capture sharing the request id is not orphaned from its Cancel.
    in_flight: HashMap<RequestId, (ProbeSessionId, Vec<(u64, Cancel)>)>,
    next_token: u64,
}

impl Connector {
    pub fn new(debounce: DebounceRules) -> Self {
        Self {
            debounce,
            ..Self::default()
        }
    }

    /// Gate one `Observe` at `now`.
    pub fn admit(&mut self, request: &ObserveRequest, now: SystemTime) -> Decision {
        // The deadline is checked first: a stale request is dropped even when a quiet window
        // would otherwise have suppressed it, so the caller always learns it went stale.
        if let Some(deadline) = request.deadline
            && now >= deadline
        {
            return Decision::Expired(Issue::new(
                IssueKind::Expired,
                format!(
                    "deadline passed before capture (deadline {:?}, now {now:?})",
                    request.deadline
                ),
            ));
        }
        let observation_id = mint_observation_id(request);
        if let Some(event) = self.completed.get(&observation_id) {
            return Decision::Cached(Box::new(event.clone()));
        }
        if let Some(slot) = self.in_flight_observations.get(&observation_id) {
            return Decision::InFlight(slot.clone());
        }
        // An explicit ask is always captured; the quiet windows only shape ambient triggers.
        if !matches!(
            request.trigger,
            ProbeTrigger::Hotkey | ProbeTrigger::Explicit
        ) {
            let quiet = self.quiet_window(request.trigger);
            let within_window = self
                .last_admitted
                .iter()
                .find(|(trigger, _)| *trigger == request.trigger)
                .is_some_and(|(_, last)| now.duration_since(*last).unwrap_or_default() < quiet);
            if within_window {
                return Decision::Debounced;
            }
        }
        match self
            .last_admitted
            .iter_mut()
            .find(|(trigger, _)| *trigger == request.trigger)
        {
            Some((_, last)) => *last = now,
            None => self.last_admitted.push((request.trigger, now)),
        }
        let cancel = Cancel::default();
        let token_id = self.next_token;
        self.next_token += 1;
        self.in_flight
            .entry(request.request_id.clone())
            .or_insert_with(|| (request.session_id.clone(), Vec::new()))
            .1
            .push((token_id, cancel.clone()));
        let slot = Arc::new(InFlight::default());
        self.in_flight_observations
            .insert(observation_id.clone(), slot.clone());
        Decision::Capture {
            observation_id,
            cancel,
            slot,
            token_id,
        }
    }

    /// Remove the finished capture's token from the in-flight set without cancelling it.
    /// Sibling captures under the same request id keep their tokens, so a later Cancel that
    /// names the id still reaches them.
    pub fn finish(&mut self, request_id: &RequestId, token_id: u64) {
        if let Some((_, tokens)) = self.in_flight.get_mut(request_id) {
            tokens.retain(|(id, _)| *id != token_id);
            if tokens.is_empty() {
                self.in_flight.remove(request_id);
            }
        }
    }

    /// Apply a cancel request; returns the request ids whose capture tokens were tripped.
    /// A session or global cancel also drops that session's completed observations, so a
    /// cancelled conversation cannot be answered from a stale dedup cache.
    pub fn cancel(&mut self, target: &CancelTarget) -> Vec<RequestId> {
        let mut cancelled = Vec::new();
        self.in_flight.retain(|id, (session, tokens)| {
            let hit = match target {
                CancelTarget::Request(want) => want == id,
                CancelTarget::Session(want) => want == session,
                CancelTarget::All => true,
            };
            if hit {
                for (_, token) in tokens {
                    token.cancel();
                }
                cancelled.push(id.clone());
            }
            !hit
        });
        match target {
            CancelTarget::Session(session) => {
                self.completed
                    .retain(|_, event| event.session_id != *session);
                self.completed_order
                    .retain(|id| self.completed.contains_key(id));
            }
            CancelTarget::All => {
                self.completed.clear();
                self.completed_order.clear();
            }
            CancelTarget::Request(_) => {}
        }
        cancelled
    }

    /// Settle an in-flight observation with its final event: wake every redelivery waiter,
    /// drop the in-flight entry, and remember the event so later redeliveries answer from
    /// cache. The completed cache is FIFO-bounded.
    pub fn finish_capture(&mut self, observation_id: &ObservationId, event: &ObservationEvent) {
        if let Some(slot) = self.in_flight_observations.remove(observation_id) {
            slot.settle(event.clone());
        }
        self.completed.insert(observation_id.clone(), event.clone());
        self.completed_order.push_back(observation_id.clone());
        while self.completed.len() > COMPLETED_CAP {
            match self.completed_order.pop_front() {
                Some(oldest) => {
                    self.completed.remove(&oldest);
                }
                None => break,
            }
        }
    }

    /// Renew a session's lease; lapsed leases are swept so the table stays bounded.
    pub fn heartbeat(&mut self, beat: &Heartbeat) {
        let now = beat.sent_at;
        self.leases.retain(|_, expiry| *expiry > now);
        self.leases.insert(
            beat.session_id.clone(),
            beat.sent_at + Duration::from_secs(u64::from(beat.lease_secs)),
        );
    }

    /// Whether high-cost capture may run for `session` at `now`. Lapsed leases are swept.
    pub fn high_cost(&self, session: &ProbeSessionId, now: SystemTime) -> HighCost {
        match self.leases.get(session) {
            Some(expiry) if now < *expiry => HighCost::Allowed,
            _ => HighCost::Paused(Issue::new(
                IssueKind::Unsupported,
                format!("high-cost capture paused for session {session}: heartbeat lease expired"),
            )),
        }
    }

    /// Drop every lease expired at `now`; called by the daemon alongside its periodic work.
    pub fn sweep_leases(&mut self, now: SystemTime) {
        self.leases.retain(|_, expiry| *expiry > now);
    }

    /// The quiet window for an ambient trigger. `None` for explicit asks, which never wait.
    pub fn quiet_window(&self, trigger: ProbeTrigger) -> Duration {
        let ms = match trigger {
            ProbeTrigger::SelectionStable => self.debounce.selection_stable_ms,
            ProbeTrigger::VideoPauseOrSeek => self.debounce.video_event_quiet_ms,
            ProbeTrigger::ErrorDialog => self.debounce.error_dialog_quiet_ms,
            ProbeTrigger::MouseMove => self.debounce.mouse_move_quiet_ms,
            ProbeTrigger::WindowMove => self.debounce.window_move_quiet_ms,
            ProbeTrigger::TypingStart => self.debounce.typing_start_quiet_ms,
            ProbeTrigger::Hotkey | ProbeTrigger::Explicit => 0,
        };
        Duration::from_millis(ms)
    }
}

/// The deterministic dedup key: the same session, trigger and instant is the same observation,
/// however many times it is delivered.
pub fn mint_observation_id(request: &ObserveRequest) -> ObservationId {
    let millis = request
        .occurred_at
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    format!("{}:{:?}:{millis}", request.session_id, request.trigger)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::UNIX_EPOCH;

    use contracts::{Budget, ObservationEvent, PrivacyPolicy};

    use super::*;

    fn t(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn observe(trigger: ProbeTrigger, session: &str, request_id: &str) -> ObserveRequest {
        ObserveRequest {
            request_id: request_id.into(),
            session_id: session.into(),
            trigger,
            occurred_at: t(1),
            deadline: None,
            budget: Budget::default(),
            privacy_policy: PrivacyPolicy::default(),
            video_enabled: false,
            video_duration_secs: 0,
            screenshot_duration_mins: 10,
        }
    }

    fn event_for(request: &ObserveRequest) -> ObservationEvent {
        ObservationEvent {
            cursor: 0,
            observation_id: mint_observation_id(request),
            session_id: request.session_id.clone(),
            trigger: request.trigger,
            occurred_at: request.occurred_at,
            deadline: request.deadline,
            bundle: Default::default(),
            media: vec![],
            issues: vec![],
        }
    }

    #[test]
    fn explicit_asks_always_admit_and_bypass_quiet_windows() {
        let mut connector = Connector::new(DebounceRules::default());
        let mut first = observe(ProbeTrigger::Explicit, "s", "r1");
        first.occurred_at = t(1);
        assert!(matches!(
            connector.admit(&first, t(1)),
            Decision::Capture { .. }
        ));
        let mut second = observe(ProbeTrigger::Explicit, "s", "r2");
        second.occurred_at = t(2);
        assert!(
            matches!(connector.admit(&second, t(2)), Decision::Capture { .. }),
            "explicit asks are never debounced"
        );
    }

    #[test]
    fn ambient_triggers_wait_out_the_quiet_window() {
        let mut connector = Connector::new(DebounceRules::default());
        let first = observe(ProbeTrigger::VideoPauseOrSeek, "s", "r1");
        assert!(matches!(
            connector.admit(&first, t(1)),
            Decision::Capture { .. }
        ));
        let mut burst = observe(ProbeTrigger::VideoPauseOrSeek, "s", "r2");
        burst.occurred_at = t(2);
        assert_eq!(
            connector.admit(&burst, t(1) + Duration::from_millis(300)),
            Decision::Debounced
        );
        // Past the 500 ms video quiet window a new pause is a new observation.
        let mut later = observe(ProbeTrigger::VideoPauseOrSeek, "s", "r3");
        later.occurred_at = t(3);
        assert!(matches!(
            connector.admit(&later, t(1) + Duration::from_millis(600)),
            Decision::Capture { .. }
        ));
    }

    #[test]
    fn a_passed_deadline_is_dropped_with_an_issue_never_answered_stale() {
        let mut connector = Connector::new(DebounceRules::default());
        let mut late = observe(ProbeTrigger::Hotkey, "s", "r1");
        late.deadline = Some(t(10));
        match connector.admit(&late, t(11)) {
            Decision::Expired(issue) => assert_eq!(issue.kind, IssueKind::Expired),
            other => panic!("expected Expired, got {other:?}"),
        }
        // A deadline still in the future admits normally.
        let mut ok = observe(ProbeTrigger::Hotkey, "s", "r2");
        ok.deadline = Some(t(20));
        assert!(matches!(
            connector.admit(&ok, t(11)),
            Decision::Capture { .. }
        ));
    }

    #[test]
    fn a_redelivered_observation_is_answered_from_cache() {
        let mut connector = Connector::new(DebounceRules::default());
        let request = observe(ProbeTrigger::SelectionStable, "s", "r1");
        let Decision::Capture { observation_id, .. } = connector.admit(&request, t(1)) else {
            panic!("first delivery admits");
        };
        let mut event = event_for(&request);
        event.observation_id = observation_id.clone();
        connector.finish_capture(&observation_id, &event);

        let redelivery = observe(ProbeTrigger::SelectionStable, "s", "r2");
        match connector.admit(&redelivery, t(5)) {
            Decision::Cached(cached) => assert_eq!(cached.observation_id, observation_id),
            other => panic!("expected Cached, got {other:?}"),
        }
    }

    #[test]
    fn a_redelivery_while_the_first_capture_runs_waits_instead_of_re_capturing() {
        let mut connector = Connector::new(DebounceRules::default());
        let request = observe(ProbeTrigger::Hotkey, "s", "r1");
        let Decision::Capture {
            observation_id,
            slot,
            ..
        } = connector.admit(&request, t(1))
        else {
            panic!("first delivery admits");
        };
        let retry = observe(ProbeTrigger::Hotkey, "s", "r2");
        let Decision::InFlight(waiting) = connector.admit(&retry, t(2)) else {
            panic!("the retry must wait on the in-flight capture");
        };
        assert!(Arc::ptr_eq(&slot, &waiting));

        let mut event = event_for(&request);
        event.observation_id = observation_id.clone();
        connector.finish_capture(&observation_id, &event);
        assert_eq!(
            waiting.wait(),
            event,
            "the waiter gets the capture's result"
        );
        // And a later redelivery answers from the completed cache.
        let later = observe(ProbeTrigger::Hotkey, "s", "r3");
        assert!(matches!(connector.admit(&later, t(3)), Decision::Cached(_)));
    }

    #[test]
    fn the_completed_cache_is_bounded_and_the_oldest_are_evicted() {
        let mut connector = Connector::new(DebounceRules::default());
        let mut first_id = String::new();
        for n in 0..(COMPLETED_CAP + 5) {
            let mut request = observe(ProbeTrigger::Hotkey, "s", &format!("r{n}"));
            request.occurred_at = t(1_000 + n as u64);
            let id = mint_observation_id(&request);
            if n == 0 {
                first_id = id.clone();
            }
            connector.finish_capture(&id, &event_for(&request));
        }
        assert_eq!(connector.completed.len(), COMPLETED_CAP);
        let mut old = observe(ProbeTrigger::Hotkey, "s", "r0");
        old.occurred_at = t(1_000);
        assert!(
            matches!(connector.admit(&old, t(2_000)), Decision::Capture { .. }),
            "the evicted observation is captured again, not answered from a stale cache"
        );
        assert!(!first_id.is_empty());
    }

    #[test]
    fn a_session_cancel_drops_that_sessions_completed_observations() {
        let mut connector = Connector::new(DebounceRules::default());
        let request = observe(ProbeTrigger::Hotkey, "s1", "r1");
        let Decision::Capture { observation_id, .. } = connector.admit(&request, t(1)) else {
            panic!();
        };
        connector.finish_capture(&observation_id, &event_for(&request));
        assert_eq!(connector.completed.len(), 1);

        connector.cancel(&CancelTarget::Session("s1".into()));
        assert!(connector.completed.is_empty());
        assert!(
            matches!(connector.admit(&request, t(2)), Decision::Capture { .. }),
            "a cancelled session is not answered from a stale dedup cache"
        );
    }

    #[test]
    fn heartbeats_sweep_lapsed_leases_so_the_table_stays_bounded() {
        let mut connector = Connector::new(DebounceRules::default());
        connector.heartbeat(&Heartbeat {
            request_id: "hb1".into(),
            session_id: "s1".into(),
            sent_at: t(1),
            lease_secs: 5,
        });
        connector.heartbeat(&Heartbeat {
            request_id: "hb2".into(),
            session_id: "s2".into(),
            sent_at: t(10),
            lease_secs: 5,
        });
        assert_eq!(connector.leases.len(), 1, "the lapsed s1 lease is swept");
        assert!(connector.leases.contains_key("s2"));
    }

    #[test]
    fn cancel_targets_trip_the_right_tokens() {
        let mut connector = Connector::new(DebounceRules::default());
        let mut a = observe(ProbeTrigger::Hotkey, "s1", "ra");
        a.occurred_at = t(1);
        let mut b = observe(ProbeTrigger::Hotkey, "s2", "rb");
        b.occurred_at = t(2);
        let Decision::Capture { cancel: ca, .. } = connector.admit(&a, t(1)) else {
            panic!();
        };
        let Decision::Capture { cancel: cb, .. } = connector.admit(&b, t(1)) else {
            panic!();
        };

        let cancelled = connector.cancel(&CancelTarget::Session("s1".into()));
        assert_eq!(cancelled, vec!["ra".to_string()]);
        assert!(ca.is_cancelled());
        assert!(!cb.is_cancelled(), "the other session keeps capturing");

        // A new observation for the surviving session (a fresh occurred_at) admits again.
        let mut b2 = b.clone();
        b2.occurred_at = t(3);
        let Decision::Capture { cancel: cb2, .. } = connector.admit(&b2, t(2)) else {
            panic!();
        };
        let cancelled = connector.cancel(&CancelTarget::All);
        assert_eq!(cancelled.len(), 1);
        assert!(cb2.is_cancelled());
    }

    #[test]
    fn a_finished_request_leaves_the_in_flight_set() {
        let mut connector = Connector::new(DebounceRules::default());
        let request = observe(ProbeTrigger::Hotkey, "s", "r1");
        let Decision::Capture { token_id, .. } = connector.admit(&request, t(1)) else {
            panic!();
        };
        connector.finish(&request.request_id, token_id);
        assert!(connector.cancel(&CancelTarget::All).is_empty());
    }

    #[test]
    fn finishing_one_capture_keeps_a_sibling_sharing_the_request_id_cancellable() {
        let mut connector = Connector::new(DebounceRules::default());
        let mut first = observe(ProbeTrigger::Hotkey, "s", "shared");
        first.occurred_at = t(1);
        let Decision::Capture {
            cancel: first_cancel,
            token_id: first_token,
            ..
        } = connector.admit(&first, t(1))
        else {
            panic!();
        };
        // A retry under the same request id, but a new observation: a second capture.
        let mut retry = first.clone();
        retry.occurred_at = t(2);
        let Decision::Capture {
            cancel: retry_cancel,
            ..
        } = connector.admit(&retry, t(1))
        else {
            panic!();
        };
        connector.finish(&"shared".to_string(), first_token);
        let cancelled = connector.cancel(&CancelTarget::Request("shared".into()));
        assert_eq!(cancelled.len(), 1);
        assert!(!first_cancel.is_cancelled(), "the finished capture is gone");
        assert!(
            retry_cancel.is_cancelled(),
            "the sibling capture's token survived the other's finish"
        );
    }

    #[test]
    fn lease_expiry_pauses_high_cost_until_a_heartbeat_resumes_it() {
        let mut connector = Connector::new(DebounceRules::default());
        assert!(
            matches!(
                connector.high_cost(&"s".to_string(), t(1)),
                HighCost::Paused(_)
            ),
            "no heartbeat yet: high-cost capture stays paused"
        );
        connector.heartbeat(&Heartbeat {
            request_id: "hb".into(),
            session_id: "s".into(),
            sent_at: t(1),
            lease_secs: 5,
        });
        assert_eq!(
            connector.high_cost(&"s".to_string(), t(5)),
            HighCost::Allowed
        );
        // The lease expires at sent_at + lease_secs, like a TtlPolicy: at the expiry instant
        // exactly, high-cost capture is paused.
        assert!(
            matches!(
                connector.high_cost(&"s".to_string(), t(6)),
                HighCost::Paused(_)
            ),
            "at the expiry instant the lease is spent"
        );
        assert!(
            matches!(
                connector.high_cost(&"s".to_string(), t(7)),
                HighCost::Paused(_)
            ),
            "past sent_at + lease_secs: paused"
        );
        connector.heartbeat(&Heartbeat {
            request_id: "hb2".into(),
            session_id: "s".into(),
            sent_at: t(8),
            lease_secs: 5,
        });
        assert_eq!(
            connector.high_cost(&"s".to_string(), t(9)),
            HighCost::Allowed,
            "a fresh heartbeat resumes"
        );
    }
}
