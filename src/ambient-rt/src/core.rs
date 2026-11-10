//! TweakieCore's gate (RFC #198, issue #197): every incoming `ObservationEvent` is evaluated
//! against `rules::RuleSet` before anything reaches the lanes. The Core filters noise
//! (mechanical movement and normal playback never leave the gate; typing touches session state
//! only), deduplicates strong triggers by fingerprint (`debounce.strong-trigger-cooldown-ms`),
//! and enforces the per-theme-session token ceiling (`budgets.session-token-budget`). A session
//! over budget degrades with an `OverBudget` note and a zero-token budget — it never fails.
//!
//! Everything takes the caller's clock; the Core never reads the wall clock, so tests are
//! deterministic. The privacy table's `ambient-capture-enabled` switch is honoured here too:
//! while ambient capture is off, no ambient trigger reaches the lanes at all.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::{Duration, SystemTime};

use contracts::{Budget, Issue, IssueKind, ObservationEvent, ProbeTrigger, ThemeSessionId};
use rules::{ActivationResponse, RuleSet};

/// What the gate decides for one event. `Analyze` carries the fingerprint the WorkerRouter
/// deduplicates on and the budget the one-shot lane may spend.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum CoreDecision {
    /// No enabled activation rule names this trigger (or ambient capture is off): the event
    /// never reaches the lanes.
    #[default]
    Ignore,
    /// Movement or other noise: the BehaviorEngine may roam/dodge; zero model calls, zero
    /// capture beyond what already happened.
    Mechanical,
    /// Typing-level interest: keep or resume the theme session, maybe animate; no strong
    /// action and no model call.
    SessionOnly,
    /// Worth a look: run the ambient analysis lane, at most once per fingerprint per cooldown.
    Analyze { fingerprint: String, budget: Budget },
}

/// The decision plus the notes that explain a degradation; errors are notes, never hard fails.
#[derive(Debug, Clone, PartialEq)]
pub struct CoreOutcome {
    pub decision: CoreDecision,
    pub issues: Vec<Issue>,
}

/// The event gate. Owns the cooldown bookkeeping (fingerprint → last strong fire) and the
/// per-theme-session token spend, both clock-injected by the caller.
#[derive(Debug, Clone)]
pub struct Core {
    rules: RuleSet,
    last_strong_fire: HashMap<String, SystemTime>,
    session_spent: HashMap<String, u64>,
}

impl Core {
    pub fn new(rules: RuleSet) -> Self {
        Self {
            rules,
            last_strong_fire: HashMap::new(),
            session_spent: HashMap::new(),
        }
    }

    /// The rules the gate was built from, for a caller that must fit budgets consistently.
    pub fn rules(&self) -> &RuleSet {
        &self.rules
    }

    /// Tokens a session has spent so far, for a caller that reports or persists budgets.
    pub fn session_spent(&self, theme: &ThemeSessionId) -> u64 {
        self.session_spent.get(&theme.0).copied().unwrap_or(0)
    }

    /// Account `tokens` against a theme session's lifetime ceiling after a model call.
    pub fn record_spend(&mut self, theme: &ThemeSessionId, tokens: u64) {
        *self.session_spent.entry(theme.0.clone()).or_default() += tokens;
    }

    /// Drop a session's spend bookkeeping once the session is retired (the runtime calls
    /// this with the ids `ThemeRouter::reap` returned), so the map does not grow without
    /// bound over a long-lived ambient session.
    pub fn release_session(&mut self, theme: &ThemeSessionId) {
        self.session_spent.remove(&theme.0);
    }

    /// Drop cooldown entries whose window has passed, so the fingerprint map stays bounded
    /// however many distinct selections and errors a long session sees.
    pub fn prune(&mut self, now: SystemTime) {
        let cooldown = Duration::from_millis(self.rules.debounce.strong_trigger_cooldown_ms);
        self.last_strong_fire
            .retain(|_, last| now.duration_since(*last).is_ok_and(|age| age < cooldown));
    }

    /// Evaluate one incoming observation. `theme` is the session the ThemeRouter assigned it
    /// to, when known; it scopes the budget check. `now` is the caller's clock.
    pub fn evaluate(
        &mut self,
        event: &ObservationEvent,
        theme: Option<&ThemeSessionId>,
        now: SystemTime,
    ) -> CoreOutcome {
        let trigger = event.trigger;
        // Ambient capture is opt-in like the Recorder: while it is off, no ambient trigger
        // reaches the lanes. The hotkey and direct calls are the user's own act and pass.
        if !self.rules.privacy.ambient_capture_enabled
            && !matches!(trigger, ProbeTrigger::Hotkey | ProbeTrigger::Explicit)
        {
            return CoreOutcome {
                decision: CoreDecision::Ignore,
                issues: vec![Issue::new(
                    IssueKind::PermissionDenied,
                    format!("ambient capture is off; {trigger:?} never reaches the lanes"),
                )],
            };
        }

        let Some(response) = self.rules.activation.response_for(trigger) else {
            return CoreOutcome {
                decision: CoreDecision::Ignore,
                issues: Vec::new(),
            };
        };
        match response {
            ActivationResponse::MechanicalOnly => CoreOutcome {
                decision: CoreDecision::Mechanical,
                issues: Vec::new(),
            },
            ActivationResponse::SessionOrAnimation => CoreOutcome {
                decision: CoreDecision::SessionOnly,
                issues: Vec::new(),
            },
            ActivationResponse::StrongTrigger => self.evaluate_strong(event, theme, now),
        }
    }

    /// A strong trigger: deduplicate by fingerprint within the cooldown, then fit the analysis
    /// budget against the session's remaining lifetime ceiling.
    fn evaluate_strong(
        &mut self,
        event: &ObservationEvent,
        theme: Option<&ThemeSessionId>,
        now: SystemTime,
    ) -> CoreOutcome {
        let fingerprint = strong_fingerprint(event, theme);
        let cooldown = Duration::from_millis(self.rules.debounce.strong_trigger_cooldown_ms);
        if let Some(last) = self.last_strong_fire.get(&fingerprint)
            && now.duration_since(*last).is_ok_and(|age| age < cooldown)
        {
            // The same fingerprint fired within the cooldown: the analysis lane saw it
            // already, so the event is dropped silently at the gate.
            return CoreOutcome {
                decision: CoreDecision::Ignore,
                issues: Vec::new(),
            };
        }
        self.prune(now);
        self.last_strong_fire.insert(fingerprint.clone(), now);

        let budget = Budget {
            time: Some(Duration::from_secs(
                self.rules.budgets.oneshot_model_time_secs,
            )),
            tokens: Some(self.rules.budgets.oneshot_model_max_tokens),
            cost_micro_usd: None,
            actions: Some(0),
        };
        let (budget, budget_issues) = self.cap_analysis_budget(theme, budget);
        CoreOutcome {
            decision: CoreDecision::Analyze {
                fingerprint,
                budget,
            },
            issues: budget_issues,
        }
    }

    /// Narrow an analysis budget to what a theme session has left under its lifetime ceiling
    /// (`budgets.session-token-budget`). A session with nothing left degrades to a zero-token
    /// budget with an `OverBudget` note — the caller records the event and skips the lanes;
    /// it never fails. Without a theme the rule's ceiling stands.
    pub fn cap_analysis_budget(
        &self,
        theme: Option<&ThemeSessionId>,
        budget: Budget,
    ) -> (Budget, Vec<Issue>) {
        let Some(theme) = theme else {
            return (budget, Vec::new());
        };
        let session_budget = self.rules.budgets.session_token_budget;
        let spent = self.session_spent(theme);
        if spent >= session_budget {
            return (
                Budget {
                    tokens: Some(0),
                    ..budget
                },
                vec![Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "theme session {} spent {spent} of its {session_budget} token budget; \
                         the analysis degrades to no model spend",
                        theme.0
                    ),
                )],
            );
        }
        let remaining = session_budget - spent;
        (
            Budget {
                tokens: Some(budget.tokens.unwrap_or(u64::MAX).min(remaining)),
                ..budget
            },
            Vec::new(),
        )
    }
}

/// The dedup key for one strong trigger: the trigger, the session scope and a hash of the
/// *whole* bundle — every item's text or image bytes, not just the first item (F8) — so a
/// stable selection fires once while a different selection, a different image of the same
/// size, or the same content in another session is a different fingerprint. The content is
/// hashed, not embedded, so a long selection cannot bloat the map.
fn strong_fingerprint(event: &ObservationEvent, theme: Option<&ThemeSessionId>) -> String {
    let mut hasher = DefaultHasher::new();
    for item in &event.bundle.evidence {
        match &item.content {
            contracts::EvidenceContent::Text(text) => {
                0u8.hash(&mut hasher);
                text.hash(&mut hasher);
            }
            contracts::EvidenceContent::Image(image) => {
                1u8.hash(&mut hasher);
                image.jpeg.hash(&mut hasher);
            }
        }
    }
    let scope = theme
        .map(|theme| theme.0.as_str())
        .unwrap_or(event.session_id.as_str());
    if event.bundle.evidence.is_empty() {
        // No content to distinguish occurrences of this trigger: fall back to the trigger
        // and session alone, so all content-less occurrences in one session share one
        // cooldown window.
        return format!("{:?}:{scope}:no-content", event.trigger);
    }
    format!("{:?}:{scope}:{}", event.trigger, hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::{
        Budget, ContextBundle, Evidence, EvidenceContent, EvidenceHandle, Provenance, Redaction,
        Tier, Trust,
    };
    use rules::ActivationResponse;

    fn event(trigger: ProbeTrigger, text: Option<&str>) -> ObservationEvent {
        let evidence = text.map(|body| Evidence {
            handle: EvidenceHandle("h-1".into()),
            tier: Tier::Text,
            content: EvidenceContent::Text(body.into()),
            provenance: Provenance {
                tool: "screen".into(),
                source: None,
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
        });
        ObservationEvent {
            cursor: 1,
            observation_id: format!("obs-{trigger:?}"),
            session_id: "probe-session".into(),
            trigger,
            occurred_at: SystemTime::UNIX_EPOCH,
            deadline: None,
            bundle: ContextBundle {
                evidence: evidence.into_iter().collect(),
                return_tail: None,
            },
            media: vec![],
            issues: vec![],
        }
    }

    fn analyze(outcome: &CoreOutcome) -> (&str, Budget) {
        let CoreDecision::Analyze {
            fingerprint,
            budget,
        } = &outcome.decision
        else {
            panic!("expected Analyze, got {:?}", outcome.decision);
        };
        (fingerprint, *budget)
    }

    #[test]
    fn mechanical_and_session_triggers_never_reach_the_lanes() {
        let mut core = Core::new(ambient_rules());
        let theme = ThemeSessionId("theme-1".into());
        for trigger in [ProbeTrigger::MouseMove, ProbeTrigger::WindowMove] {
            let outcome =
                core.evaluate(&event(trigger, None), Some(&theme), SystemTime::UNIX_EPOCH);
            assert_eq!(outcome.decision, CoreDecision::Mechanical, "{trigger:?}");
        }
        let typing = core.evaluate(
            &event(ProbeTrigger::TypingStart, None),
            Some(&theme),
            SystemTime::UNIX_EPOCH,
        );
        assert_eq!(typing.decision, CoreDecision::SessionOnly);
        // None of them ever produced an Analyze decision: zero model-lane dispatches.
        assert!(core.last_strong_fire.is_empty());
    }

    #[test]
    fn a_disabled_rule_ignores_its_trigger_entirely() {
        let mut rules = ambient_rules();
        for rule in &mut rules.activation.rules {
            if rule.when == ProbeTrigger::ErrorDialog {
                rule.enabled = false;
            }
        }
        let mut core = Core::new(rules);
        let outcome = core.evaluate(
            &event(ProbeTrigger::ErrorDialog, Some("disk full")),
            None,
            SystemTime::UNIX_EPOCH,
        );
        assert_eq!(outcome.decision, CoreDecision::Ignore);
        assert!(outcome.issues.is_empty());
    }

    #[test]
    fn ambient_capture_off_ignores_ambient_triggers_but_not_the_hotkey() {
        let mut core = Core::new(RuleSet::default()); // ambient_capture_enabled stays false
        let denied = core.evaluate(
            &event(ProbeTrigger::SelectionStable, Some("hello")),
            None,
            SystemTime::UNIX_EPOCH,
        );
        assert_eq!(denied.decision, CoreDecision::Ignore);
        assert_eq!(denied.issues[0].kind, IssueKind::PermissionDenied);

        let hotkey = core.evaluate(
            &event(ProbeTrigger::Hotkey, Some("question")),
            None,
            SystemTime::UNIX_EPOCH,
        );
        // The hotkey has no activation row either, but it must not be silenced by the
        // privacy switch; the explicit flow bypasses the gate.
        assert_eq!(hotkey.decision, CoreDecision::Ignore);
        assert!(hotkey.issues.is_empty(), "no privacy note for the hotkey");
    }

    #[test]
    fn a_strong_trigger_fires_exactly_once_per_fingerprint_within_the_cooldown() {
        let mut core = Core::new(ambient_rules());
        let t0 = SystemTime::UNIX_EPOCH;
        let theme = ThemeSessionId("theme-1".into());

        let first = core.evaluate(
            &event(ProbeTrigger::SelectionStable, Some("stable selection")),
            Some(&theme),
            t0,
        );
        let (fp, budget) = analyze(&first);
        assert_eq!(fp, analyze(&first).0);
        assert_eq!(
            budget.tokens,
            Some(2048),
            "the full one-shot budget is available"
        );
        assert_eq!(budget.actions, Some(0), "ambient analysis never acts");

        // The same selection again immediately: inside the cooldown, dropped at the gate.
        let again = core.evaluate(
            &event(ProbeTrigger::SelectionStable, Some("stable selection")),
            Some(&theme),
            t0 + Duration::from_secs(1),
        );
        assert_eq!(again.decision, CoreDecision::Ignore);

        // A different selection is a different fingerprint: it fires at once.
        let other = core.evaluate(
            &event(ProbeTrigger::SelectionStable, Some("another selection")),
            Some(&theme),
            t0 + Duration::from_secs(1),
        );
        assert!(matches!(other.decision, CoreDecision::Analyze { .. }));

        // Past the cooldown the same fingerprint fires again.
        let cooldown = ambient_rules().debounce.strong_trigger_cooldown_ms;
        let later = core.evaluate(
            &event(ProbeTrigger::SelectionStable, Some("stable selection")),
            Some(&theme),
            t0 + Duration::from_millis(cooldown),
        );
        let (fp_later, _) = analyze(&later);
        assert_eq!(
            fp_later, fp,
            "the fingerprint is stable across the cooldown"
        );
    }

    #[test]
    fn a_session_over_budget_degrades_with_a_note_never_a_failure() {
        let rules = ambient_rules();
        let mut core = Core::new(rules.clone());
        let theme = ThemeSessionId("theme-1".into());
        core.record_spend(&theme, rules.budgets.session_token_budget);

        let outcome = core.evaluate(
            &event(ProbeTrigger::VideoPauseOrSeek, Some("paused at 3:12")),
            Some(&theme),
            SystemTime::UNIX_EPOCH,
        );
        let (_, budget) = analyze(&outcome);
        assert_eq!(
            budget.tokens,
            Some(0),
            "no model spend left for this session"
        );
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);
    }

    #[test]
    fn the_analysis_budget_is_capped_by_the_session_remaining_ceiling() {
        let rules = ambient_rules();
        let mut core = Core::new(rules.clone());
        let theme = ThemeSessionId("theme-1".into());
        let headroom = 500;
        core.record_spend(&theme, rules.budgets.session_token_budget - headroom);

        let outcome = core.evaluate(
            &event(ProbeTrigger::ErrorDialog, Some("build failed")),
            Some(&theme),
            SystemTime::UNIX_EPOCH,
        );
        let (_, budget) = analyze(&outcome);
        assert_eq!(budget.tokens, Some(headroom));
        assert_eq!(
            budget.time,
            Some(Duration::from_secs(rules.budgets.oneshot_model_time_secs))
        );
        assert!(outcome.issues.is_empty(), "a cap is not a degradation");
    }

    #[test]
    fn without_a_theme_the_full_one_shot_budget_applies() {
        let mut core = Core::new(ambient_rules());
        let outcome = core.evaluate(
            &event(ProbeTrigger::ErrorDialog, Some("build failed")),
            None,
            SystemTime::UNIX_EPOCH,
        );
        let (_, budget) = analyze(&outcome);
        assert_eq!(budget.tokens, Some(2048));
    }

    #[test]
    fn fingerprints_cover_the_whole_bundle_and_the_session() {
        // F8: the dedup key hashes every evidence item and the session scope, so a changed
        // second item, or the same content in another session, is a new fingerprint.
        fn two_item_event(first: &str, second: &str) -> ObservationEvent {
            let mut event = event(ProbeTrigger::SelectionStable, Some(first));
            event.bundle.evidence.push(Evidence {
                handle: EvidenceHandle("h-2".into()),
                tier: Tier::Text,
                content: EvidenceContent::Text(second.into()),
                provenance: Provenance {
                    tool: "screen".into(),
                    source: None,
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
            });
            event
        }
        let mut core = Core::new(ambient_rules());
        let t0 = SystemTime::UNIX_EPOCH;
        let theme_a = ThemeSessionId("theme-a".into());
        let theme_b = ThemeSessionId("theme-b".into());

        let first = core.evaluate(&two_item_event("same first", "one"), Some(&theme_a), t0);
        assert!(matches!(first.decision, CoreDecision::Analyze { .. }));
        let changed_second =
            core.evaluate(&two_item_event("same first", "two"), Some(&theme_a), t0);
        assert!(
            matches!(changed_second.decision, CoreDecision::Analyze { .. }),
            "a different second item is a different fingerprint"
        );
        let other_session = core.evaluate(&two_item_event("same first", "one"), Some(&theme_b), t0);
        assert!(
            matches!(other_session.decision, CoreDecision::Analyze { .. }),
            "the same content in another session is a different fingerprint"
        );
    }

    #[test]
    fn prune_bounds_the_cooldown_map_and_release_drops_a_retired_sessions_spend() {
        let mut core = Core::new(ambient_rules());
        let t0 = SystemTime::UNIX_EPOCH;
        let theme = ThemeSessionId("theme-1".into());
        let _ = core.evaluate(
            &event(ProbeTrigger::SelectionStable, Some("a selection")),
            Some(&theme),
            t0,
        );
        // The next strong fire past the cooldown prunes the expired fingerprint.
        let cooldown = ambient_rules().debounce.strong_trigger_cooldown_ms;
        let t1 = t0 + Duration::from_millis(cooldown + 1);
        let _ = core.evaluate(
            &event(ProbeTrigger::ErrorDialog, Some("an error")),
            Some(&theme),
            t1,
        );
        assert_eq!(core.last_strong_fire.len(), 1);

        // Retiring a session (ThemeRouter::reap) drops its spend bookkeeping.
        core.record_spend(&theme, 10);
        assert_eq!(core.session_spent(&theme), 10);
        core.release_session(&theme);
        assert_eq!(core.session_spent(&theme), 0);
        assert!(core.session_spent.is_empty());
    }

    /// A rule set with ambient capture on so the ambient triggers reach the gate.
    fn ambient_rules() -> RuleSet {
        let mut rules = RuleSet::default();
        rules.privacy.ambient_capture_enabled = true;
        rules
    }

    #[test]
    fn strong_triggers_are_strong_in_the_default_table() {
        // Guard the fixture's premise: the default activation table classifies the
        // triggers the tests rely on, including that normal playback has no row at all.
        let activation = rules::ActivationRules::default();
        assert_eq!(
            activation.response_for(ProbeTrigger::MouseMove),
            Some(ActivationResponse::MechanicalOnly)
        );
        assert_eq!(
            activation.response_for(ProbeTrigger::TypingStart),
            Some(ActivationResponse::SessionOrAnimation)
        );
        assert_eq!(
            activation.response_for(ProbeTrigger::SelectionStable),
            Some(ActivationResponse::StrongTrigger)
        );
        assert_eq!(activation.response_for(ProbeTrigger::Hotkey), None);
    }
}
