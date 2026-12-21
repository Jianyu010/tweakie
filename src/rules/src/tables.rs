//! The rule tables and their loading/validation. Every field is documented with the default the
//! built-in table ships; a data file overrides only what it names.

use std::fmt;

use serde::{Deserialize, Serialize};

use contracts::{
    DEFAULT_RECENT_ACTIVITY_TOKENS, DEFAULT_TEXT_FLOOR, DEFAULT_TEXT_SPAN_SENT,
    DEFAULT_TEXT_SPAN_TOKENS, ImageConsent, ProbeTrigger, TextBudget,
};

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
    /// Proactive looks and the text rings that feed them.
    pub proactive: ProactiveRules,
    /// How much the Persona voice may speak (and what it may never spend).
    pub persona: PersonaRules,
    /// The privacy gates every capture honours.
    pub privacy: PrivacyRules,
    /// Usage-ledger retention and the money the settings view shows.
    pub usage: UsageRules,
}

/// Settings removed by #417, grouped by the table they used to live in. A file saved before the
/// removal still carries them, and `deny_unknown_fields` would otherwise reject the whole file
/// and drop every other setting to its default; the loader strips them first.
const REMOVED_KEYS: &[(&str, &str)] = &[
    ("privacy", "denied-apps"),
    ("proactive", "dwell-first-mins"),
    ("proactive", "dwell-second-mins"),
    ("proactive", "idle-return-mins"),
    // #585 replaced the character-unit settings with estimated-token budgets. The old keys are
    // ignored, not converted: the document setting now means tokens, so carrying a character
    // number across would silently change its size.
    ("proactive", "body-chars"),
    ("proactive", "dialogue-body-chars"),
    ("proactive", "text-span-chars"),
    ("proactive", "digest-span-chars"),
    ("proactive", "text-floor"),
    // #625: no look ever carried past looks; the digest is the interval behind each look. A file
    // that still has the key keeps loading, and the value is dropped like the other removed keys.
    ("proactive", "history-looks"),
];

fn strip_removed_tables(value: &mut toml::Value) {
    let Some(root) = value.as_table_mut() else {
        return;
    };
    for (table, key) in REMOVED_KEYS {
        if let Some(toml::Value::Table(inner)) = root.get_mut(*table) {
            inner.remove(*key);
        }
    }
    // `[apps]` held only the removed `visual` list, so the table itself is gone.
    root.remove("apps");
}

fn strip_removed_json(value: &mut serde_json::Value) {
    let Some(root) = value.as_object_mut() else {
        return;
    };
    for (table, key) in REMOVED_KEYS {
        if let Some(serde_json::Value::Object(inner)) = root.get_mut(*table) {
            inner.remove(*key);
        }
    }
    root.remove("apps");
}

/// The old schema allowed a 60 s look interval; the schedule floor is now 600 s. A saved interval
/// in `60..600` is raised to the floor on load instead of rejecting the whole file and resetting
/// every other table. New saves are still rejected by [`RuleSet::violations`].
const LEGACY_LOOK_EVERY_MIN_SECS: u64 = 60;
const LOOK_EVERY_MIN_SECS: u64 = 600;

fn raise_legacy_look_every(secs: u64) -> u64 {
    if (LEGACY_LOOK_EVERY_MIN_SECS..LOOK_EVERY_MIN_SECS).contains(&secs) {
        LOOK_EVERY_MIN_SECS
    } else {
        secs
    }
}

fn migrate_legacy_look_every_toml(value: &mut toml::Value) {
    if let Some(toml::Value::Table(proactive)) = value.get_mut("proactive")
        && let Some(toml::Value::Integer(secs)) = proactive.get_mut("look-every-secs")
        && let Ok(n) = u64::try_from(*secs)
    {
        *secs = raise_legacy_look_every(n) as i64;
    }
}

fn migrate_legacy_look_every_json(value: &mut serde_json::Value) {
    if let Some(serde_json::Value::Object(proactive)) = value.get_mut("proactive")
        && let Some(serde_json::Value::Number(secs)) = proactive.get_mut("look-every-secs")
        && let Some(n) = secs.as_u64()
    {
        *secs = raise_legacy_look_every(n).into();
    }
}

/// The `privacy.denied-apps` list a file from before #417 carried, read before the loader strips
/// it. The app turns those ids' allow switches off, because the deny list used to win over an
/// allow switch and removing it must not make an app the user chose never to capture capturable.
/// Call only after [`RuleSet::from_toml`] accepted the same text: a file the loader rejected never
/// had its list in effect either.
pub fn legacy_denied_apps(text: &str) -> Vec<String> {
    let Ok(value) = toml::from_str::<toml::Value>(text) else {
        return Vec::new();
    };
    value
        .get("privacy")
        .and_then(|privacy| privacy.get("denied-apps"))
        .and_then(toml::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

impl RuleSet {
    /// Parse a TOML data file; unmentioned fields keep the defaults. Fails on unknown fields
    /// (a typo'd key is a bug, not a preference) and on any table failing [`RuleSet::validate`].
    /// A legacy 60–599 `look-every-secs` is raised to 600 rather than failing the file.
    pub fn from_toml(text: &str) -> Result<Self, RuleError> {
        let mut value: toml::Value =
            toml::from_str(text).map_err(|e| RuleError::Parse(format!("toml: {e}")))?;
        strip_removed_tables(&mut value);
        migrate_legacy_look_every_toml(&mut value);
        let set: Self = value
            .try_into()
            .map_err(|e| RuleError::Parse(format!("toml: {e}")))?;
        set.checked()
    }

    /// Parse a JSON data file; same contract as [`RuleSet::from_toml`].
    pub fn from_json(text: &str) -> Result<Self, RuleError> {
        let mut value: serde_json::Value =
            serde_json::from_str(text).map_err(|e| RuleError::Parse(format!("json: {e}")))?;
        strip_removed_json(&mut value);
        migrate_legacy_look_every_json(&mut value);
        let set: Self =
            serde_json::from_value(value).map_err(|e| RuleError::Parse(format!("json: {e}")))?;
        set.checked()
    }

    /// Serialize as TOML for a data file (used by the round-trip tests and config tooling).
    pub fn to_toml(&self) -> Result<String, RuleError> {
        toml::to_string(self).map_err(|e| RuleError::Parse(format!("toml: {e}")))
    }

    /// Every violation found in the tables, with the field each one names; an empty vec means
    /// the set is usable. The Settings pages highlight the field by this key (§2.6).
    pub fn violations(&self) -> Vec<RuleViolation> {
        let mut v = Violations::default();
        if self.debounce.selection_stable_ms == 0 {
            v.push("debounce.selection-stable-ms", "must be > 0");
        }
        if self.debounce.strong_trigger_cooldown_ms == 0 {
            v.push("debounce.strong-trigger-cooldown-ms", "must be > 0");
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
                v.push(name, "must be > 0");
            }
        }
        if self.budgets.oneshot_model_max_tokens == 0 {
            v.push("budgets.oneshot-model-max-tokens", "must be > 0");
        }
        if self.budgets.session_token_budget == 0 {
            v.push("budgets.session-token-budget", "must be > 0");
        }
        validate_proactive(&self.proactive, &mut v);
        validate_usage(&self.usage, &mut v);
        if self
            .activation
            .rules
            .iter()
            .any(|rule| rule.id.trim().is_empty())
        {
            v.push("activation.rules", "entries need a non-empty id");
        }
        v.0
    }

    /// Every violation found in the tables; an empty vec means the set is usable. Kept for the
    /// file-loading path, which reports one error; new callers use [`Self::violations`].
    pub fn validate(&self) -> Vec<RuleError> {
        self.violations()
            .into_iter()
            .map(|violation| RuleError::Invalid(violation.to_string()))
            .collect()
    }

    fn checked(self) -> Result<Self, RuleError> {
        let violations = self.violations();
        match violations.len() {
            0 => Ok(self),
            1 => Err(RuleError::Invalid(violations[0].to_string())),
            _ => Err(RuleError::Invalid(
                violations
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; "),
            )),
        }
    }
}

/// One rejected value: which field, and why. `key` is the dotted path of the field, so the
/// Settings pages can highlight it instead of stacking every error at the top of the page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleViolation {
    /// Dotted key path, e.g. `proactive.body-chars`; empty when no single field is at fault.
    pub key: String,
    pub message: String,
}

impl fmt::Display for RuleViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.key.is_empty() {
            f.write_str(&self.message)
        } else {
            write!(f, "{}: {}", self.key, self.message)
        }
    }
}

#[derive(Default)]
struct Violations(Vec<RuleViolation>);

impl Violations {
    fn push(&mut self, key: &str, message: impl Into<String>) {
        self.0.push(RuleViolation {
            key: key.into(),
            message: message.into(),
        });
    }
}

/// The range of every estimated-token text setting, in field order. One row per setting, so a
/// new text limit is a new row rather than another number in the validation code.
const TEXT_LIMITS: &[(&str, usize, usize)] = &[
    ("proactive.body-tokens", 200, 2000),
    ("proactive.dialogue-body-tokens", 300, 6000),
    ("proactive.text-span-tokens", 200, 800),
    ("proactive.digest-span-tokens", 100, 500),
    ("proactive.text-floor-tokens", 0, 600),
    ("proactive.recent-activity-tokens", 100, 2000),
];

/// The `[proactive]` ranges and both §4.2 products: the interval's own rate and the cap.
fn validate_proactive(p: &ProactiveRules, v: &mut Violations) {
    for (name, value, min, max) in [
        (
            "proactive.look-every-secs",
            p.look_every_secs,
            LOOK_EVERY_MIN_SECS,
            3600,
        ),
        ("proactive.text-span-keep", p.text_span_keep as u64, 3, 12),
        ("proactive.text-span-send", p.text_span_send as u64, 0, 6),
        (
            "proactive.text-span-settle-secs",
            p.text_span_settle_secs,
            2,
            30,
        ),
        (
            "proactive.digest-spans-per-call",
            p.digest_spans_per_call as u64,
            0,
            4,
        ),
        (
            "proactive.max-calls-per-hour",
            p.max_calls_per_hour as u64,
            0,
            10,
        ),
        (
            "proactive.max-bubbles-per-day",
            p.max_bubbles_per_day as u64,
            0,
            20,
        ),
        ("proactive.dedup-topic-mins", p.dedup_topic_mins, 0, 60),
        ("proactive.look-refresh-ms", p.look_refresh_ms, 0, 10_000),
    ] {
        if !(min..=max).contains(&value) {
            v.push(name, format!("must be in {min}..={max} (got {value})"));
        }
    }
    if p.text_span_send > p.text_span_keep {
        v.push(
            "proactive.text-span-send",
            format!(
                "must not exceed proactive.text-span-keep {} (got {})",
                p.text_span_keep, p.text_span_send
            ),
        );
    }
    let text_values = [
        p.body_tokens.tokens() as u64,
        p.dialogue_body_tokens.tokens() as u64,
        p.text_span_tokens.tokens() as u64,
        p.digest_span_tokens.tokens() as u64,
        p.text_floor_tokens.tokens() as u64,
        p.recent_activity_tokens.tokens() as u64,
    ];
    for ((name, min, max), value) in TEXT_LIMITS.iter().zip(text_values) {
        let (min, max) = (*min as u64, *max as u64);
        if !(min..=max).contains(&value) {
            v.push(name, format!("must be in {min}..={max} (got {value})"));
        }
    }

    let per_call = p.estimated_tokens_per_call();
    // A zero hourly ceiling turns looks off, like zero calls per hour; there is no budget to
    // exceed then.
    if per_call == 0 || p.max_tokens_per_hour == 0 {
        return;
    }
    // The settings view estimates from the interval (`looks_per_hour`); the cap is a second,
    // independent product. Either one can exceed the budget, so both are checked.
    if p.estimated_tokens_per_hour() > p.max_tokens_per_hour {
        let fits = p.max_tokens_per_hour / per_call;
        let hint = if fits == 0 {
            "lower body-tokens or raise max-tokens-per-hour".to_string()
        } else {
            format!(
                "raise look-every-secs to ≥{}",
                3600u64.div_ceil(fits as u64)
            )
        };
        v.push(
            "proactive.max-tokens-per-hour",
            format!(
                "{} looks/h × ≈{per_call} tokens = ≈{}/h exceeds max-tokens-per-hour \
                 {}; {hint}",
                p.looks_per_hour(),
                p.estimated_tokens_per_hour(),
                p.max_tokens_per_hour
            ),
        );
    }
    if p.capped_tokens_per_hour() > p.max_tokens_per_hour {
        let fit = p.max_tokens_per_hour / per_call;
        v.push(
            "proactive.max-calls-per-hour",
            format!(
                "max-calls-per-hour {} × ≈{per_call} tokens/look = ≈{}/h exceeds \
                 max-tokens-per-hour {}; lower max-calls-per-hour to ≤{fit}",
                p.max_calls_per_hour,
                p.capped_tokens_per_hour(),
                p.max_tokens_per_hour
            ),
        );
    }
}

fn validate_usage(u: &UsageRules, v: &mut Violations) {
    for (name, price) in [
        ("usage.price-per-m-input", u.price_per_m_input),
        ("usage.price-per-m-output", u.price_per_m_output),
    ] {
        if let Some(price) = price
            && (!price.is_finite() || price < 0.0)
        {
            v.push(
                name,
                format!("must be a finite non-negative number (got {price})"),
            );
        }
    }
    // The page offers 0..=3650 days and 0..=2000 records; a hand-edited file gets the same
    // bounds instead of applying whatever number it carries (F11).
    if u.retain_days > 3_650 {
        v.push(
            "usage.retain-days",
            format!("must be in 0..=3650 (got {})", u.retain_days),
        );
    }
    if u.detail_keep > 2_000 {
        v.push(
            "usage.detail-keep",
            format!("must be in 0..=2000 (got {})", u.detail_keep),
        );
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

/// The proactive look and text-ring settings (spec §2.6). Every key is a cost/experience
/// trade-off the user may change; [`RuleSet::validate`] checks the ranges and the §4.2 products.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct ProactiveRules {
    /// Whether the judge may look and send body text to the cloud. Default false.
    pub enabled: bool,
    /// Seconds between routine looks. Default 900 (range 600–3600: the schedule never looks more
    /// often than every 10 minutes).
    pub look_every_secs: u64,
    /// Estimated tokens one look's body may cost. Default 400 (range 200–2000).
    pub body_tokens: TextBudget,
    /// Estimated tokens a dialogue turn's body may cost. Default 3000 (range 300–6000).
    pub dialogue_body_tokens: TextBudget,
    /// Estimated tokens stored per text-ring span. Default 400 (range 200–800).
    pub text_span_tokens: TextBudget,
    /// Spans kept in the ring; must cover one look interval. Default 6 (range 3–12).
    pub text_span_keep: usize,
    /// Page spans sent with an ask's recorder text. Default 2 (range 0–6, at most `text-span-keep`).
    pub text_span_send: usize,
    /// A window must stay stable this long before its body is read. Default 5 s (range 2–30).
    pub text_span_settle_secs: u64,
    /// Estimated tokens sent per digest span. Default 250 (range 100–500).
    pub digest_span_tokens: TextBudget,
    /// Digest spans sent per look. Default 2 (range 0–4).
    pub digest_spans_per_call: usize,
    /// Look calls allowed per rolling hour, including early triggers. Default 6 (range 0–10).
    pub max_calls_per_hour: usize,
    /// Bubbles allowed per day. Default 5 (range 0–20).
    pub max_bubbles_per_day: usize,
    /// The same topic stays quiet this long. Default 10 min (range 0–60).
    pub dedup_topic_mins: u64,
    /// Rolling hourly token ceiling. Default 20 000.
    pub max_tokens_per_hour: usize,
    /// Below this estimated-token body cost the fallback image is attached. Default 200 (range
    /// 0–600).
    pub text_floor_tokens: TextBudget,
    /// Estimated tokens the ask timeline of recent activity may use. Default 300 (range
    /// 100–2000).
    pub recent_activity_tokens: TextBudget,
    /// Whether an image may be sent, and when. Default fallback.
    pub image_consent: ImageConsent,
    /// Shortest gap between look refreshes when focus returns to the open panel; 0 disables
    /// them. Default 500 ms (range 0–10 000).
    pub look_refresh_ms: u64,
}

impl Default for ProactiveRules {
    fn default() -> Self {
        Self {
            enabled: false,
            look_every_secs: 900,
            body_tokens: TextBudget::from_tokens(400),
            dialogue_body_tokens: TextBudget::from_tokens(3_000),
            text_span_tokens: DEFAULT_TEXT_SPAN_TOKENS,
            text_span_keep: 6,
            text_span_send: DEFAULT_TEXT_SPAN_SENT,
            text_span_settle_secs: 5,
            digest_span_tokens: TextBudget::from_tokens(250),
            digest_spans_per_call: 2,
            max_calls_per_hour: 6,
            max_bubbles_per_day: 5,
            dedup_topic_mins: 10,
            max_tokens_per_hour: 20_000,
            text_floor_tokens: DEFAULT_TEXT_FLOOR,
            recent_activity_tokens: DEFAULT_RECENT_ACTIVITY_TOKENS,
            image_consent: ImageConsent::Fallback,
            look_refresh_ms: 500,
        }
    }
}

impl ProactiveRules {
    /// The §4.2 per-call estimate in tokens, before provider pricing.
    pub fn estimated_tokens_per_call(&self) -> usize {
        150usize
            .saturating_add(40)
            .saturating_add(250)
            .saturating_add(self.body_tokens.tokens())
            .saturating_add(
                self.digest_spans_per_call
                    .saturating_mul(self.digest_span_tokens.tokens()),
            )
            .saturating_add(60)
            .saturating_add(60)
    }

    /// Looks per hour implied by the interval, rounded up: the settings view shows the estimate
    /// from this, and validation uses the same worst case.
    pub fn looks_per_hour(&self) -> usize {
        if self.look_every_secs == 0 {
            return 0;
        }
        usize::try_from(3600u64.div_ceil(self.look_every_secs)).unwrap_or(usize::MAX)
    }

    /// The hourly estimate the settings view shows: interval rate × per-call cost.
    pub fn estimated_tokens_per_hour(&self) -> usize {
        self.looks_per_hour()
            .saturating_mul(self.estimated_tokens_per_call())
    }

    /// The hard-cap product: `max-calls-per-hour` × per-call cost.
    pub fn capped_tokens_per_hour(&self) -> usize {
        self.max_calls_per_hour
            .saturating_mul(self.estimated_tokens_per_call())
    }

    /// The event ring's retention, derived rather than set (§5.1): at least 30 minutes, else
    /// 1.5 × the interval, so one look can always read the whole stretch behind it.
    pub fn event_window_secs(&self) -> u64 {
        1_800.max(self.look_every_secs.saturating_mul(3).div_ceil(2))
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
    /// Honour `capture_pause` (Secure Input, lock). Default true.
    pub respect_capture_pause: bool,
    /// Ambient capture is opt-in like the Recorder; off means no observation events at all.
    /// Default false.
    pub ambient_capture_enabled: bool,
}

impl Default for PrivacyRules {
    fn default() -> Self {
        Self {
            respect_capture_pause: true,
            ambient_capture_enabled: false,
        }
    }
}

/// Usage-ledger retention and display (spec §7.1). Only hourly buckets may be written to disk;
/// prices are user-supplied and `None` means the view does not price anything.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct UsageRules {
    /// Write the hourly buckets to disk so the hourly cap survives a restart. Default true.
    pub persist: bool,
    /// Days the hourly buckets are kept; 0 keeps today only. Default 30.
    pub retain_days: u64,
    /// Records kept in the in-memory detail ring. Default 200.
    pub detail_keep: usize,
    /// Show money in the usage view. Default true.
    pub show_cost: bool,
    /// Price per million input tokens, in the user's currency. Default `None`.
    pub price_per_m_input: Option<f64>,
    /// Price per million output tokens, in the user's currency. Default `None`.
    pub price_per_m_output: Option<f64>,
}

impl Default for UsageRules {
    fn default() -> Self {
        Self {
            persist: true,
            retain_days: 30,
            detail_keep: 200,
            show_cost: true,
            price_per_m_input: None,
            price_per_m_output: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ActivationResponse::*;
    use ProbeTrigger::*;
    use contracts::MAX_BODY_BUDGET;

    #[test]
    fn default_table_matches_the_documented_defaults() {
        let set = RuleSet::default();
        assert_eq!(set.debounce.selection_stable_ms, 1500);
        assert_eq!(set.debounce.strong_trigger_cooldown_ms, 30_000);
        assert_eq!(set.persona.bubble_comments_per_session, 1);
        assert!(!set.persona.persona_rewrite_requires_model);
        assert!(set.privacy.respect_capture_pause);
        assert!(!set.privacy.ambient_capture_enabled);
        assert_eq!(set.proactive, ProactiveRules::default());
        assert_eq!(set.usage, UsageRules::default());
        assert!(set.validate().is_empty());
    }

    #[test]
    fn look_refresh_ms_must_be_in_range() {
        let mut set = RuleSet::default();
        set.proactive.look_refresh_ms = 10_001;
        assert!(
            set.violations()
                .iter()
                .any(|violation| violation.key == "proactive.look-refresh-ms")
        );
        set.proactive.look_refresh_ms = 0;
        assert!(
            set.violations()
                .iter()
                .all(|violation| violation.key != "proactive.look-refresh-ms"),
            "0 disables the refresh and is valid"
        );
        assert!(set.violations().is_empty());
    }

    #[test]
    fn proactive_defaults_match_the_frozen_table() {
        let p = ProactiveRules::default();
        assert!(!p.enabled);
        assert_eq!(p.look_every_secs, 900);
        assert_eq!(p.body_tokens.tokens(), 400);
        assert_eq!(p.dialogue_body_tokens.tokens(), 3000);
        assert_eq!(p.text_span_tokens.tokens(), 400);
        assert_eq!(p.text_span_keep, 6);
        assert_eq!(p.text_span_send, 2);
        assert_eq!(p.text_span_settle_secs, 5);
        assert_eq!(p.digest_span_tokens.tokens(), 250);
        assert_eq!(p.digest_spans_per_call, 2);
        assert_eq!(p.max_calls_per_hour, 6);
        assert_eq!(p.max_bubbles_per_day, 5);
        assert_eq!(p.dedup_topic_mins, 10);
        assert_eq!(p.max_tokens_per_hour, 20_000);
        assert_eq!(p.text_floor_tokens.tokens(), 200);
        assert_eq!(p.recent_activity_tokens.tokens(), 300);
        assert_eq!(p.image_consent, ImageConsent::Fallback);
        assert_eq!(p.look_refresh_ms, 500);
        assert_eq!(p.event_window_secs(), 1_800, "30 min is the floor");
        let long = ProactiveRules {
            look_every_secs: 3_600,
            ..ProactiveRules::default()
        };
        assert_eq!(long.event_window_secs(), 5_400, "1.5 × the interval");
        // §4.2: fixed 150+40+250+60+60 + body 400 + spans 500.
        assert_eq!(p.estimated_tokens_per_call(), 1_460);
        assert_eq!(p.looks_per_hour(), 4);
        assert_eq!(p.estimated_tokens_per_hour(), 5_840);
        assert_eq!(p.capped_tokens_per_hour(), 8_760);
    }

    #[test]
    fn usage_defaults_match_the_frozen_table() {
        let u = UsageRules::default();
        assert!(u.persist);
        assert_eq!(u.retain_days, 30);
        assert_eq!(u.detail_keep, 200);
        assert!(u.show_cost);
        assert_eq!(u.price_per_m_input, None);
        assert_eq!(u.price_per_m_output, None);
    }

    #[test]
    fn a_fast_look_with_a_large_body_is_rejected_with_a_pairing_hint() {
        let err = RuleSet::from_toml(
            "[proactive]\nlook-every-secs = 600\nbody-tokens = 2000\ndigest-spans-per-call = 4\n",
        )
        .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("≈21360/h"), "{text}");
        assert!(text.contains("look-every-secs to ≥720"), "{text}");
    }

    #[test]
    fn a_legacy_look_interval_is_raised_instead_of_resetting_the_file() {
        for secs in ["60", "300", "599"] {
            let text = format!(
                "[proactive]\nlook-every-secs = {secs}\nbody-tokens = 600\n\
                 [budgets]\nsession-token-budget = 12345\n"
            );
            let set = RuleSet::from_toml(&text).expect("a legacy pace must not reject the file");
            assert_eq!(
                set.proactive.look_every_secs, 600,
                "{secs}s is raised to 600"
            );
            assert_eq!(
                set.proactive.body_tokens.tokens(),
                600,
                "other values survive"
            );
            assert_eq!(set.budgets.session_token_budget, 12345);
        }
        let json = r#"{"proactive":{"look-every-secs":300,"body-tokens":600}}"#;
        let set = RuleSet::from_json(json).unwrap();
        assert_eq!(set.proactive.look_every_secs, 600);
        assert_eq!(set.proactive.body_tokens.tokens(), 600);
    }

    #[test]
    fn a_new_look_interval_below_ten_minutes_is_rejected() {
        let mut set = RuleSet::default();
        for secs in [59, 60, 599] {
            set.proactive.look_every_secs = secs;
            assert!(
                set.violations()
                    .iter()
                    .any(|v| v.key == "proactive.look-every-secs"),
                "{secs}s must not be saved"
            );
        }
        set.proactive.look_every_secs = 600;
        assert!(set.validate().is_empty());
    }

    #[test]
    fn a_removed_history_looks_key_is_ignored() {
        let set = RuleSet::from_toml("[proactive]\nhistory-looks = 3\n").unwrap();
        assert!(set.validate().is_empty());
    }

    #[test]
    fn a_zero_hourly_ceiling_turns_looks_off() {
        let set = RuleSet::from_toml("[proactive]\nmax-tokens-per-hour = 0\n").unwrap();
        assert_eq!(set.proactive.max_tokens_per_hour, 0);
        assert!(set.validate().is_empty());
    }

    #[test]
    fn the_hourly_cap_is_checked_independently_of_the_interval() {
        let err = RuleSet::from_toml("[proactive]\nbody-tokens = 2000\nmax-calls-per-hour = 10\n")
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("lower max-calls-per-hour to ≤6"), "{text}");
    }

    #[test]
    fn proactive_ranges_are_enforced() {
        for (key, value) in [
            ("look-every-secs", "59"),
            ("body-tokens", "199"),
            ("text-span-keep", "2"),
            ("text-span-send", "7"),
            ("digest-spans-per-call", "5"),
            ("text-floor-tokens", "601"),
        ] {
            let text = format!("[proactive]\n{key} = {value}\n");
            assert!(
                matches!(RuleSet::from_toml(&text), Err(RuleError::Invalid(_))),
                "{key}={value} should be rejected"
            );
        }
    }

    #[test]
    fn sending_more_spans_than_kept_is_rejected() {
        let err = RuleSet::from_toml("[proactive]\ntext-span-keep = 3\ntext-span-send = 4\n")
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("proactive.text-span-send"), "{text}");
        assert!(text.contains("text-span-keep"), "{text}");
        assert!(
            RuleSet::from_toml("[proactive]\ntext-span-keep = 3\ntext-span-send = 3\n").is_ok()
        );
        assert!(RuleSet::from_toml("[proactive]\ntext-span-send = 0\n").is_ok());
    }

    #[test]
    fn violations_name_the_field_that_is_wrong() {
        let mut set = RuleSet::default();
        set.proactive.body_tokens = TextBudget::from_tokens(199);
        set.usage.price_per_m_input = Some(-1.0);
        let violations = set.violations();
        assert_eq!(violations.len(), 2, "{violations:?}");
        assert_eq!(violations[0].key, "proactive.body-tokens");
        assert!(violations[0].message.contains("200..=2000"));
        assert_eq!(violations[1].key, "usage.price-per-m-input");
        assert_eq!(
            set.validate()[0].to_string(),
            "invalid rules: proactive.body-tokens: must be in 200..=2000 (got 199)"
        );
        assert!(RuleSet::default().violations().is_empty());
    }

    #[test]
    fn the_usage_windows_have_bounds_too() {
        let mut set = RuleSet::default();
        set.usage.retain_days = 3_651;
        set.usage.detail_keep = 2_001;
        let violations = set.violations();
        assert_eq!(violations.len(), 2, "{violations:?}");
        assert_eq!(violations[0].key, "usage.retain-days");
        assert_eq!(violations[1].key, "usage.detail-keep");
        assert!(RuleSet::default().violations().is_empty());
    }

    #[test]
    fn a_file_from_before_417_keeps_the_settings_it_still_owns() {
        let text = "[debounce]\nselection-stable-ms = 900\n\
                    [privacy]\ndenied-apps = [\"BankApp\"]\nrespect-capture-pause = false\n\
                    [apps]\nvisual = [\"Notion.exe\"]\n\
                    [proactive]\ndwell-first-mins = 10\ndwell-second-mins = 90\n\
                    idle-return-mins = 30\nlook-every-secs = 600\n";
        let set = RuleSet::from_toml(text).expect("the removed keys are migrated, not rejected");
        assert_eq!(set.debounce.selection_stable_ms, 900);
        assert!(!set.privacy.respect_capture_pause);
        assert_eq!(set.proactive.look_every_secs, 600);
        assert_eq!(legacy_denied_apps(text), ["BankApp"]);
        assert!(legacy_denied_apps("not toml").is_empty());
        let rewritten = set.to_toml().unwrap();
        for removed in ["denied-apps", "dwell", "idle-return", "[apps]"] {
            assert!(
                !rewritten.contains(removed),
                "{removed} is gone:\n{rewritten}"
            );
        }
        assert_eq!(RuleSet::from_toml(&rewritten).unwrap(), set);

        let json = "{\"privacy\": {\"denied-apps\": [\"BankApp\"]},\
                    \"apps\": {\"visual\": [\"Notion.exe\"]},\
                    \"proactive\": {\"dwell-first-mins\": 10}}";
        let set = RuleSet::from_json(json).expect("the JSON file is migrated too");
        assert_eq!(set, RuleSet::default());
    }

    #[test]
    fn usage_prices_must_be_finite_and_non_negative() {
        assert!(matches!(
            RuleSet::from_json("{\"usage\": {\"price-per-m-input\": -1.0}}"),
            Err(RuleError::Invalid(_))
        ));
        let set = RuleSet::from_json(
            "{\"usage\": {\"price-per-m-input\": 3.0, \"price-per-m-output\": 15.0}}",
        )
        .unwrap();
        assert_eq!(set.usage.price_per_m_input, Some(3.0));
        assert_eq!(set.usage.price_per_m_output, Some(15.0));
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
            "[debounce]\nselection-stable-ms = 900\n[privacy]\nrespect-capture-pause = false\n",
        )
        .unwrap();
        assert_eq!(set.debounce.selection_stable_ms, 900);
        assert_eq!(set.debounce.typing_start_quiet_ms, 2000);
        assert!(!set.privacy.respect_capture_pause);
        assert!(set.validate().is_empty());
    }

    #[test]
    fn character_unit_settings_from_before_585_are_ignored_not_rejected() {
        let text = "[proactive]\nbody-chars = 900\ndialogue-body-chars = 5000\n\
                    text-span-chars = 700\ndigest-span-chars = 400\ntext-floor = 300\n\
                    look-every-secs = 600\n";
        let set = RuleSet::from_toml(text).expect("the removed keys are ignored, not rejected");
        assert_eq!(set.proactive.look_every_secs, 600);
        // No alias: the old value is a character count and must not become a token budget.
        assert_eq!(
            set.proactive.body_tokens,
            ProactiveRules::default().body_tokens
        );
        assert_eq!(
            set.proactive.dialogue_body_tokens,
            ProactiveRules::default().dialogue_body_tokens
        );
        let rewritten = set.to_toml().unwrap();
        assert!(!rewritten.contains("char"), "{rewritten}");
    }

    /// The shared physical reader cap is sized from this table: no configured body budget may
    /// outgrow `MAX_BODY_BUDGET` in estimated tokens.
    #[test]
    fn no_text_limit_outgrows_the_shared_body_cap() {
        for (name, _, max) in TEXT_LIMITS {
            assert!(
                *max <= MAX_BODY_BUDGET.tokens(),
                "{name} allows {max}, above the shared body cap"
            );
        }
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
            RuleSet::from_json("{\"proactive\": {\"body-tokens\": 199}}"),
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
