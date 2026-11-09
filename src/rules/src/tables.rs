//! The rule tables and their loading/validation. Every field is documented with the default the
//! built-in table ships; a data file overrides only what it names.

use std::fmt;

use serde::{Deserialize, Serialize};

use contracts::ProbeTrigger;

/// The whole `Rules (Data)` configuration: one table per concern.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct RuleSet {
    /// Which user events do what: mechanical-only, session/animation, or a strong trigger.
    pub activation: ActivationRules,
    /// Quiet windows and cooldowns that keep events from firing in bursts.
    pub debounce: DebounceRules,
    /// Token, time and cost ceilings per lane and per theme session.
    pub budgets: BudgetRules,
    /// How much the Persona voice may speak (and what it may never spend).
    pub persona: PersonaRules,
    /// The privacy gates every capture honours.
    pub privacy: PrivacyRules,
}

impl RuleSet {
    /// Parse a TOML data file; unmentioned fields keep the defaults. Fails on unknown fields
    /// (a typo'd key is a bug, not a preference) and on any table failing [`RuleSet::validate`].
    pub fn from_toml(text: &str) -> Result<Self, RuleError> {
        let set: Self = toml::from_str(text).map_err(|e| RuleError::Parse(format!("toml: {e}")))?;
        set.checked()
    }

    /// Parse a JSON data file; same contract as [`RuleSet::from_toml`].
    pub fn from_json(text: &str) -> Result<Self, RuleError> {
        let set: Self =
            serde_json::from_str(text).map_err(|e| RuleError::Parse(format!("json: {e}")))?;
        set.checked()
    }

    /// Serialize as TOML for a data file (used by the round-trip tests and config tooling).
    pub fn to_toml(&self) -> Result<String, RuleError> {
        toml::to_string(self).map_err(|e| RuleError::Parse(format!("toml: {e}")))
    }

    /// Every violation found in the tables; an empty vec means the set is usable.
    pub fn validate(&self) -> Vec<RuleError> {
        let mut errors = Vec::new();
        if self.debounce.selection_stable_ms == 0 {
            errors.push(RuleError::Invalid(
                "debounce.selection-stable-ms must be > 0".into(),
            ));
        }
        if self.debounce.strong_trigger_cooldown_ms == 0 {
            errors.push(RuleError::Invalid(
                "debounce.strong-trigger-cooldown-ms must be > 0".into(),
            ));
        }
        for (name, value) in [
            (
                "debounce.typing-start-quiet-ms",
                self.debounce.typing_start_quiet_ms,
            ),
            (
                "debounce.video-event-quiet-ms",
                self.debounce.video_event_quiet_ms,
            ),
            (
                "debounce.mouse-move-quiet-ms",
                self.debounce.mouse_move_quiet_ms,
            ),
            (
                "debounce.window-move-quiet-ms",
                self.debounce.window_move_quiet_ms,
            ),
        ] {
            if value == 0 {
                errors.push(RuleError::Invalid(format!("{name} must be > 0")));
            }
        }
        if self.budgets.oneshot_model_max_tokens == 0 {
            errors.push(RuleError::Invalid(
                "budgets.oneshot-model-max-tokens must be > 0".into(),
            ));
        }
        if self.budgets.session_token_budget == 0 {
            errors.push(RuleError::Invalid(
                "budgets.session-token-budget must be > 0".into(),
            ));
        }
        for app in &self.privacy.denied_apps {
            if app.trim().is_empty() {
                errors.push(RuleError::Invalid(
                    "privacy.denied-apps must not contain empty entries".into(),
                ));
            }
        }
        if self
            .activation
            .rules
            .iter()
            .any(|rule| rule.id.trim().is_empty())
        {
            errors.push(RuleError::Invalid(
                "activation.rules entries need a non-empty id".into(),
            ));
        }
        errors
    }

    fn checked(self) -> Result<Self, RuleError> {
        let errors = self.validate();
        match errors.first() {
            Some(first) if errors.len() == 1 => Err(first.clone()),
            Some(_) => Err(RuleError::Invalid(
                errors
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join("; "),
            )),
            None => Ok(self),
        }
    }
}

/// Why a rule file was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleError {
    /// The file did not parse (syntax, or a key the schema does not know).
    Parse(String),
    /// The file parsed but violates a table invariant.
    Invalid(String),
}

impl fmt::Display for RuleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RuleError::Parse(why) => write!(f, "rule parse error: {why}"),
            RuleError::Invalid(why) => write!(f, "invalid rules: {why}"),
        }
    }
}

impl std::error::Error for RuleError {}

/// The response class a trigger earns. `Core` (issue #197) maps these to budgets and lanes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActivationResponse {
    /// Movement and other noise: the BehaviorEngine may roam/dodge, nothing else.
    /// Zero model calls, zero capture.
    MechanicalOnly,
    /// Typing-level interest: keep/resume the theme session, maybe animate; no strong action.
    SessionOrAnimation,
    /// Worth a look: run the ambient analysis lane (one-shot model) at most once per fingerprint.
    StrongTrigger,
}

/// One row: when `when` fires, respond `response`. Data, not code: rows are edited in the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ActivationRule {
    pub id: String,
    pub when: ProbeTrigger,
    pub response: ActivationResponse,
    pub enabled: bool,
}

/// The built-in activation table (RFC #198): mouse/window move → mechanical only; typing start →
/// session/animation; selection stable 1–2 s, video pause/seek, error dialog → strong.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ActivationRules {
    pub rules: Vec<ActivationRule>,
}

impl Default for ActivationRules {
    fn default() -> Self {
        use ActivationResponse::*;
        use ProbeTrigger::*;
        let row = |id: &str, when: ProbeTrigger, response: ActivationResponse| ActivationRule {
            id: id.into(),
            when,
            response,
            enabled: true,
        };
        Self {
            rules: vec![
                row("mouse-move", MouseMove, MechanicalOnly),
                row("window-move", WindowMove, MechanicalOnly),
                row("typing-start", TypingStart, SessionOrAnimation),
                row("selection-stable", SelectionStable, StrongTrigger),
                row("video-pause-or-seek", VideoPauseOrSeek, StrongTrigger),
                row("error-dialog", ErrorDialog, StrongTrigger),
            ],
        }
    }
}

impl ActivationRules {
    /// The response class for a trigger; `None` when no enabled rule names it (the event is
    /// ignored entirely — it never reaches the lanes).
    pub fn response_for(&self, trigger: ProbeTrigger) -> Option<ActivationResponse> {
        self.rules
            .iter()
            .find(|rule| rule.enabled && rule.when == trigger)
            .map(|rule| rule.response)
    }
}

/// Quiet windows and cooldowns, in milliseconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct DebounceRules {
    /// A selection counts as stable after holding this long. Default 1500 (the 1–2 s band).
    pub selection_stable_ms: u64,
    /// After typing starts, nothing else fires for this long. Default 2000.
    pub typing_start_quiet_ms: u64,
    /// Video pause/seek events at most this often. Default 500.
    pub video_event_quiet_ms: u64,
    /// An error dialog re-fires at most this often. Default 3000.
    pub error_dialog_quiet_ms: u64,
    /// Mouse-move mechanical updates at most this often. Default 250.
    pub mouse_move_quiet_ms: u64,
    /// Window-move mechanical updates at most this often. Default 250.
    pub window_move_quiet_ms: u64,
    /// The same strong-trigger fingerprint fires at most this often. Default 30 000.
    pub strong_trigger_cooldown_ms: u64,
}

impl Default for DebounceRules {
    fn default() -> Self {
        Self {
            selection_stable_ms: 1500,
            typing_start_quiet_ms: 2000,
            video_event_quiet_ms: 500,
            error_dialog_quiet_ms: 3000,
            mouse_move_quiet_ms: 250,
            window_move_quiet_ms: 250,
            strong_trigger_cooldown_ms: 30_000,
        }
    }
}

/// Token, time and cost ceilings. `None` means unlimited on that axis.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct BudgetRules {
    /// Tokens one ambient one-shot call may spend. Default 2048.
    pub oneshot_model_max_tokens: u64,
    /// Wall time one ambient one-shot call may take. Default 20 s.
    pub oneshot_model_time_secs: u64,
    /// Wall time an explicit agent session may take. Default 300 s.
    pub agent_session_time_secs: u64,
    /// Tokens one theme session may spend across its lifetime. Default 100 000.
    pub session_token_budget: u64,
    /// A theme session goes quiet after this much wall time without a strong trigger.
    /// Default 1800 s.
    pub session_quiet_after_secs: u64,
}

impl Default for BudgetRules {
    fn default() -> Self {
        Self {
            oneshot_model_max_tokens: 2048,
            oneshot_model_time_secs: 20,
            agent_session_time_secs: 300,
            session_token_budget: 100_000,
            session_quiet_after_secs: 1800,
        }
    }
}

/// The Persona voice's limits: it may not chatter, and cuteness never costs an LLM call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct PersonaRules {
    /// Bubble comments per work session for low-info observations. Default 1.
    pub bubble_comments_per_session: u32,
    /// Persona rewrites must be template-based; an extra model call for flavour is forbidden.
    /// Default false.
    pub persona_rewrite_requires_model: bool,
}

impl Default for PersonaRules {
    fn default() -> Self {
        Self {
            bubble_comments_per_session: 1,
            persona_rewrite_requires_model: false,
        }
    }
}

/// The privacy gates. Mirrors `contracts::PrivacyPolicy`; capture honours the stricter of the two.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct PrivacyRules {
    /// Apps whose windows, titles and text are never captured.
    pub denied_apps: Vec<String>,
    /// Honour `capture_pause` (Secure Input, lock). Default true.
    pub respect_capture_pause: bool,
    /// Ambient capture is opt-in like the Recorder; off means no observation events at all.
    /// Default false.
    pub ambient_capture_enabled: bool,
}

impl Default for PrivacyRules {
    fn default() -> Self {
        Self {
            denied_apps: Vec::new(),
            respect_capture_pause: true,
            ambient_capture_enabled: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ActivationResponse::*;
    use ProbeTrigger::*;

    #[test]
    fn default_table_matches_the_documented_defaults() {
        let set = RuleSet::default();
        assert_eq!(set.debounce.selection_stable_ms, 1500);
        assert_eq!(set.debounce.strong_trigger_cooldown_ms, 30_000);
        assert_eq!(set.persona.bubble_comments_per_session, 1);
        assert!(!set.persona.persona_rewrite_requires_model);
        assert!(set.privacy.respect_capture_pause);
        assert!(!set.privacy.ambient_capture_enabled);
        assert!(set.validate().is_empty());
    }

    #[test]
    fn default_activation_rows_cover_the_rfc_triggers() {
        let activation = ActivationRules::default();
        assert_eq!(activation.response_for(MouseMove), Some(MechanicalOnly));
        assert_eq!(activation.response_for(WindowMove), Some(MechanicalOnly));
        assert_eq!(
            activation.response_for(TypingStart),
            Some(SessionOrAnimation)
        );
        assert_eq!(
            activation.response_for(SelectionStable),
            Some(StrongTrigger)
        );
        assert_eq!(
            activation.response_for(VideoPauseOrSeek),
            Some(StrongTrigger)
        );
        assert_eq!(activation.response_for(ErrorDialog), Some(StrongTrigger));
        assert_eq!(activation.response_for(Hotkey), None);
    }

    #[test]
    fn disabled_rules_are_ignored() {
        let mut activation = ActivationRules::default();
        for rule in &mut activation.rules {
            rule.enabled = rule.when == MouseMove;
        }
        assert_eq!(activation.response_for(MouseMove), Some(MechanicalOnly));
        assert_eq!(activation.response_for(WindowMove), None);
    }

    #[test]
    fn default_rules_round_trip_through_toml_and_json() {
        let set = RuleSet::default();
        let toml_text = set.to_toml().unwrap();
        assert_eq!(RuleSet::from_toml(&toml_text).unwrap(), set);
        let json_text = serde_json::to_string(&set).unwrap();
        assert_eq!(RuleSet::from_json(&json_text).unwrap(), set);
    }

    #[test]
    fn partial_files_keep_the_defaults() {
        let set = RuleSet::from_toml(
            "[debounce]\nselection-stable-ms = 900\n[privacy]\ndenied-apps = [\"BankApp\"]\n",
        )
        .unwrap();
        assert_eq!(set.debounce.selection_stable_ms, 900);
        assert_eq!(set.debounce.typing_start_quiet_ms, 2000);
        assert_eq!(set.privacy.denied_apps, vec!["BankApp".to_string()]);
        assert!(set.validate().is_empty());
    }

    #[test]
    fn unknown_keys_are_rejected_not_ignored() {
        assert!(matches!(
            RuleSet::from_toml("[debounce]\nselection-stable = 900\n"),
            Err(RuleError::Parse(_))
        ));
    }

    #[test]
    fn invalid_values_fail_validation() {
        assert!(matches!(
            RuleSet::from_toml("[debounce]\nselection-stable-ms = 0\n"),
            Err(RuleError::Invalid(_))
        ));
        assert!(matches!(
            RuleSet::from_json("{\"privacy\": {\"denied-apps\": [\"  \"]}}"),
            Err(RuleError::Invalid(_))
        ));
    }

    #[test]
    fn activation_rows_round_trip() {
        let rules = ActivationRules::default();
        let back: ActivationRules =
            serde_json::from_str(&serde_json::to_string(&rules).unwrap()).unwrap();
        assert_eq!(rules, back);
    }
}
