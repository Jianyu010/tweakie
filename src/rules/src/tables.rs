//! The rule tables and their loading/validation. Every field is documented with the default the
//! built-in table ships; a data file overrides only what it names.

use std::fmt;

use serde::{Deserialize, Serialize};

use contracts::{DEFAULT_TEXT_FLOOR, ImageConsent, ProbeTrigger};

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
    /// How apps are classed for the image policy: the `Visual` list from the S4 gate.
    pub apps: AppRules,
    /// Usage-ledger retention and the money the settings view shows.
    pub usage: UsageRules,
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
        validate_apps(&self.apps, &mut v);
        validate_usage(&self.usage, &mut v);
        for app in &self.privacy.denied_apps {
            if app.trim().is_empty() {
                v.push("privacy.denied-apps", "must not contain empty entries");
            }
        }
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

/// The `[apps]` list: a maintained set of measured failures, so a blank or duplicated entry is a
/// data bug rather than a permissive default.
fn validate_apps(apps: &AppRules, v: &mut Violations) {
    if apps.visual.len() > 256 {
        v.push("apps.visual", "must hold at most 256 entries");
    }
    let mut seen = std::collections::HashSet::new();
    for entry in &apps.visual {
        let entry = entry.trim();
        if entry.is_empty() {
            v.push("apps.visual", "must not contain empty entries");
        } else if entry.chars().count() > 128 {
            v.push(
                "apps.visual",
                format!(
                    "entry `{}…` is longer than 128 characters",
                    entry.chars().take(24).collect::<String>()
                ),
            );
        } else if entry.chars().any(char::is_control) {
            v.push(
                "apps.visual",
                format!("entry `{entry}` contains a control character"),
            );
        } else if !seen.insert(entry.to_lowercase()) {
            v.push("apps.visual", format!("lists `{entry}` twice"));
        }
    }
}

/// The `[proactive]` ranges and both §4.2 products: the interval's own rate and the cap.
fn validate_proactive(p: &ProactiveRules, v: &mut Violations) {
    for (name, value, min, max) in [
        ("proactive.look-every-secs", p.look_every_secs, 60, 3600),
        ("proactive.body-chars", p.body_chars as u64, 200, 2000),
        (
            "proactive.dialogue-body-chars",
            p.dialogue_body_chars as u64,
            400,
            4000,
        ),
        (
            "proactive.text-span-chars",
            p.text_span_chars as u64,
            200,
            800,
        ),
        ("proactive.text-span-keep", p.text_span_keep as u64, 3, 12),
        (
            "proactive.text-span-settle-secs",
            p.text_span_settle_secs,
            2,
            30,
        ),
        (
            "proactive.digest-span-chars",
            p.digest_span_chars as u64,
            100,
            500,
        ),
        (
            "proactive.digest-spans-per-call",
            p.digest_spans_per_call as u64,
            0,
            4,
        ),
        ("proactive.history-looks", p.history_looks as u64, 0, 12),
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
        ("proactive.text-floor", p.text_floor as u64, 0, 600),
        ("proactive.dwell-first-mins", p.dwell_first_mins, 5, 120),
        ("proactive.dwell-second-mins", p.dwell_second_mins, 5, 120),
        ("proactive.idle-return-mins", p.idle_return_mins, 5, 120),
    ] {
        if !(min..=max).contains(&value) {
            v.push(name, format!("must be in {min}..={max} (got {value})"));
        }
    }
    // The second tier is "still here after a while longer"; the pair only makes sense ordered.
    if p.dwell_second_mins <= p.dwell_first_mins {
        v.push(
            "proactive.dwell-second-mins",
            format!(
                "must be greater than dwell-first-mins ({})",
                p.dwell_first_mins
            ),
        );
    }

    let per_call = p.estimated_tokens_per_call();
    if per_call == 0 {
        return;
    }
    // The settings view estimates from the interval (`looks_per_hour`); the cap is a second,
    // independent product. Either one can exceed the budget, so both are checked.
    if p.estimated_tokens_per_hour() > p.max_tokens_per_hour {
        if p.max_tokens_per_hour == 0 {
            v.push(
                "proactive.max-tokens-per-hour",
                "looks exceed max-tokens-per-hour 0; set a budget above 0",
            );
        } else {
            let fits = p.max_tokens_per_hour / per_call;
            let hint = if fits == 0 {
                "lower body-chars or raise max-tokens-per-hour".to_string()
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
    /// Seconds between routine looks. Default 900 (range 60–3600).
    pub look_every_secs: u64,
    /// Body characters one look sends. Default 400 (range 200–2000).
    pub body_chars: usize,
    /// Body characters a dialogue turn sends. Default 1500 (range 400–4000).
    pub dialogue_body_chars: usize,
    /// Characters stored per text-ring span. Default 400 (range 200–800).
    pub text_span_chars: usize,
    /// Spans kept in the ring; must cover one look interval. Default 6 (range 3–12).
    pub text_span_keep: usize,
    /// A window must stay stable this long before its body is read. Default 5 s (range 2–30).
    pub text_span_settle_secs: u64,
    /// Characters sent per digest span. Default 250 (range 100–500).
    pub digest_span_chars: usize,
    /// Digest spans sent per look. Default 2 (range 0–4).
    pub digest_spans_per_call: usize,
    /// Past looks kept for "what have I been up to". Default 6 (range 0–12).
    pub history_looks: usize,
    /// Look calls allowed per rolling hour, including early triggers. Default 6 (range 0–10).
    pub max_calls_per_hour: usize,
    /// Bubbles allowed per day. Default 5 (range 0–20).
    pub max_bubbles_per_day: usize,
    /// The same topic stays quiet this long. Default 10 min (range 0–60).
    pub dedup_topic_mins: u64,
    /// Rolling hourly token ceiling. Default 20 000.
    pub max_tokens_per_hour: usize,
    /// Below this body length the fallback image is attached. Default 200 (range 0–600).
    pub text_floor: usize,
    /// Whether an image may be sent, and when. Default fallback.
    pub image_consent: ImageConsent,
    /// First dwell tier: a focus held this long brings a look forward. Default 20 min (5–120).
    pub dwell_first_mins: u64,
    /// Second dwell tier; must exceed the first. Default 60 min (5–120).
    pub dwell_second_mins: u64,
    /// Quiet time after which coming back brings a look. Default 20 min (5–120).
    pub idle_return_mins: u64,
}

impl Default for ProactiveRules {
    fn default() -> Self {
        Self {
            enabled: false,
            look_every_secs: 900,
            body_chars: 400,
            dialogue_body_chars: 1500,
            text_span_chars: 400,
            text_span_keep: 6,
            text_span_settle_secs: 5,
            digest_span_chars: 250,
            digest_spans_per_call: 2,
            history_looks: 6,
            max_calls_per_hour: 6,
            max_bubbles_per_day: 5,
            dedup_topic_mins: 10,
            max_tokens_per_hour: 20_000,
            text_floor: DEFAULT_TEXT_FLOOR,
            image_consent: ImageConsent::Fallback,
            dwell_first_mins: 20,
            dwell_second_mins: 60,
            idle_return_mins: 20,
        }
    }
}

impl ProactiveRules {
    /// The §4.2 per-call estimate in tokens, before provider pricing.
    pub fn estimated_tokens_per_call(&self) -> usize {
        150usize
            .saturating_add(40)
            .saturating_add(250)
            .saturating_add(self.body_chars)
            .saturating_add(
                self.digest_spans_per_call
                    .saturating_mul(self.digest_span_chars),
            )
            .saturating_add(60)
            .saturating_add(33usize.saturating_mul(self.history_looks))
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

    /// The dwell tiers in seconds, as the judge schedule applies them.
    pub fn dwell_tiers_secs(&self) -> [u64; 2] {
        [
            self.dwell_first_mins.saturating_mul(60),
            self.dwell_second_mins.saturating_mul(60),
        ]
    }

    /// Quiet seconds after which a return counts as an idle return.
    pub fn idle_return_secs(&self) -> u64 {
        self.idle_return_mins.saturating_mul(60)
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

/// How an app reads for the image policy (spec §9). The gate never turns "whether the body is
/// enough" into a global threshold: an app whose text read fails it is classed `Visual`, and
/// every turn for that app keeps the screen beside the text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AppClass {
    /// The text read carries the answer; the image is only the below-floor fallback.
    #[default]
    Text,
    /// The text read does not carry the answer (a canvas, a game, a remote desktop, an Electron
    /// shell drawn by hand): the screen is always sent, whatever the body length.
    Visual,
}

/// The app-id list behind [`AppClass::Visual`] (spec §9). Entries are app ids (macOS bundle id,
/// Windows AppUserModelID or executable path) or app display names; a class is a maintained list
/// of measured failures, not a preference the user is asked to guess.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct AppRules {
    /// Apps whose text read failed the S4 gate; those apps always send the screen. Matching
    /// ignores case, and an executable path matches when its last component equals the entry, so
    /// `code.exe` covers `C:\Program Files\…\Code.exe`. Default empty: the built-in table names
    /// an app only after a gate run shows its text read failing.
    pub visual: Vec<String>,
}

impl AppRules {
    /// The class for one captured app. `app_id` is checked first, then the display name; `None`
    /// or an empty value never matches.
    pub fn classify(&self, app_id: Option<&str>, app_name: Option<&str>) -> AppClass {
        if self.matches(app_id) || self.matches(app_name) {
            AppClass::Visual
        } else {
            AppClass::Text
        }
    }

    /// Whether the captured app belongs in the `Visual` class.
    pub fn is_visual(&self, app_id: Option<&str>, app_name: Option<&str>) -> bool {
        self.classify(app_id, app_name) == AppClass::Visual
    }

    fn matches(&self, app: Option<&str>) -> bool {
        let Some(app) = app.map(str::trim).filter(|app| !app.is_empty()) else {
            return false;
        };
        // The configured entry and the captured value may each be a bare id or a full executable
        // path, so the last path components are compared as well: `slack.exe` and
        // `C:\Program Files\Slack\slack.exe` name the same app from either side.
        let last = last_component(app);
        self.visual.iter().any(|entry| {
            let entry = entry.trim();
            !entry.is_empty()
                && (eq_ignore_case(app, entry)
                    || eq_ignore_case(last, entry)
                    || eq_ignore_case(last, last_component(entry)))
        })
    }
}

fn last_component(value: &str) -> &str {
    value.rsplit(['/', '\\']).next().unwrap_or(value)
}

fn eq_ignore_case(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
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
        assert_eq!(set.apps, AppRules::default());
        assert_eq!(set.usage, UsageRules::default());
        assert!(set.validate().is_empty());
    }

    #[test]
    fn proactive_defaults_match_the_frozen_table() {
        let p = ProactiveRules::default();
        assert!(!p.enabled);
        assert_eq!(p.look_every_secs, 900);
        assert_eq!(p.body_chars, 400);
        assert_eq!(p.dialogue_body_chars, 1500);
        assert_eq!(p.text_span_chars, 400);
        assert_eq!(p.text_span_keep, 6);
        assert_eq!(p.text_span_settle_secs, 5);
        assert_eq!(p.digest_span_chars, 250);
        assert_eq!(p.digest_spans_per_call, 2);
        assert_eq!(p.history_looks, 6);
        assert_eq!(p.max_calls_per_hour, 6);
        assert_eq!(p.max_bubbles_per_day, 5);
        assert_eq!(p.dedup_topic_mins, 10);
        assert_eq!(p.max_tokens_per_hour, 20_000);
        assert_eq!(p.text_floor, 200);
        assert_eq!(p.image_consent, ImageConsent::Fallback);
        assert_eq!(p.dwell_first_mins, 20);
        assert_eq!(p.dwell_second_mins, 60);
        assert_eq!(p.idle_return_mins, 20);
        assert_eq!(p.dwell_tiers_secs(), [1_200, 3_600]);
        assert_eq!(p.event_window_secs(), 1_800, "30 min is the floor");
        let long = ProactiveRules {
            look_every_secs: 3_600,
            ..ProactiveRules::default()
        };
        assert_eq!(long.event_window_secs(), 5_400, "1.5 × the interval");
        // §4.2: fixed 150+40+250+60+60 + body 400 + spans 500 + history 198.
        assert_eq!(p.estimated_tokens_per_call(), 1_658);
        assert_eq!(p.looks_per_hour(), 4);
        assert_eq!(p.estimated_tokens_per_hour(), 6_632);
        assert_eq!(p.capped_tokens_per_hour(), 9_948);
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
    fn a_sixty_second_look_with_a_large_body_is_rejected_with_a_pairing_hint() {
        let err = RuleSet::from_toml("[proactive]\nlook-every-secs = 60\nbody-chars = 2000\n")
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("≈195480/h"), "{text}");
        assert!(text.contains("look-every-secs to ≥600"), "{text}");
    }

    #[test]
    fn the_hourly_cap_is_checked_independently_of_the_interval() {
        let err = RuleSet::from_toml("[proactive]\nbody-chars = 2000\nmax-calls-per-hour = 10\n")
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("lower max-calls-per-hour to ≤6"), "{text}");
    }

    #[test]
    fn proactive_ranges_are_enforced() {
        for (key, value) in [
            ("look-every-secs", "59"),
            ("body-chars", "199"),
            ("text-span-keep", "2"),
            ("digest-spans-per-call", "5"),
            ("text-floor", "601"),
        ] {
            let text = format!("[proactive]\n{key} = {value}\n");
            assert!(
                matches!(RuleSet::from_toml(&text), Err(RuleError::Invalid(_))),
                "{key}={value} should be rejected"
            );
        }
    }

    #[test]
    fn violations_name_the_field_that_is_wrong() {
        let mut set = RuleSet::default();
        set.proactive.body_chars = 199;
        set.usage.price_per_m_input = Some(-1.0);
        let violations = set.violations();
        assert_eq!(violations.len(), 2, "{violations:?}");
        assert_eq!(violations[0].key, "proactive.body-chars");
        assert!(violations[0].message.contains("200..=2000"));
        assert_eq!(violations[1].key, "usage.price-per-m-input");
        assert_eq!(
            set.validate()[0].to_string(),
            "invalid rules: proactive.body-chars: must be in 200..=2000 (got 199)"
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
    fn the_dwell_tiers_must_be_ordered_and_in_range() {
        let err =
            RuleSet::from_toml("[proactive]\ndwell-first-mins = 60\ndwell-second-mins = 20\n")
                .unwrap_err();
        assert!(
            matches!(err, RuleError::Invalid(ref e) if e.contains("dwell-second-mins")),
            "{err}"
        );
        let err = RuleSet::from_toml("[proactive]\nidle-return-mins = 4\n").unwrap_err();
        assert!(
            matches!(err, RuleError::Invalid(ref e) if e.contains("idle-return-mins: must be in 5..=120")),
            "{err}"
        );
        let set = RuleSet::from_toml(
            "[proactive]\ndwell-first-mins = 10\ndwell-second-mins = 90\nidle-return-mins = 30\n",
        )
        .unwrap();
        assert_eq!(set.proactive.dwell_tiers_secs(), [600, 5_400]);
        assert_eq!(set.proactive.idle_return_secs(), 1_800);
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
    fn the_visual_list_matches_ids_names_and_executable_paths() {
        let apps = AppRules {
            visual: vec!["com.example.canvas".into(), "WindowsTerminal.exe".into()],
        };
        assert_eq!(
            apps.classify(Some("com.example.canvas"), None),
            AppClass::Visual
        );
        assert_eq!(
            apps.classify(None, Some("windows terminal")),
            AppClass::Text
        );
        assert_eq!(
            apps.classify(
                Some(r"C:\Program Files\WindowsApps\WindowsTerminal.exe"),
                None
            ),
            AppClass::Visual,
            "an executable path matches its last component"
        );
        assert_eq!(
            apps.classify(Some("C:\\Apps\\COD.EXE"), Some("Code")),
            AppClass::Text,
            "the match is not a substring"
        );
        let paths = AppRules {
            visual: vec![r"C:\Program Files\Slack\slack.exe".into()],
        };
        assert_eq!(
            paths.classify(Some("slack.exe"), None),
            AppClass::Visual,
            "a full-path entry matches a bare id by its last component"
        );
        assert_eq!(
            paths.classify(Some("com.tinyspeck.slackpc"), None),
            AppClass::Text,
            "a bundle id is not an executable path"
        );
        assert_eq!(apps.classify(Some("  "), None), AppClass::Text);
        assert_eq!(
            AppRules::default().classify(Some("com.apple.Safari"), Some("Safari")),
            AppClass::Text,
            "the built-in list names no app until a gate run puts one there"
        );
    }

    #[test]
    fn a_visual_list_loads_and_rejects_blank_or_duplicate_entries() {
        let set = RuleSet::from_toml("[apps]\nvisual = [\"Notion.exe\", \"notion.exe\"]\n");
        assert!(
            matches!(set, Err(RuleError::Invalid(ref e)) if e.contains("twice")),
            "{set:?}"
        );
        let set = RuleSet::from_toml("[apps]\nvisual = [\"  \"]\n");
        assert!(matches!(set, Err(RuleError::Invalid(_))), "{set:?}");
        let set =
            RuleSet::from_toml("[apps]\nvisual = [\"Notion.exe\"]\n").expect("a measured app");
        assert_eq!(set.apps.visual, vec!["Notion.exe".to_string()]);
        assert!(set.apps.is_visual(Some("notion.exe"), None));
        assert_eq!(RuleSet::from_toml(&set.to_toml().unwrap()).unwrap(), set);
    }

    #[test]
    fn activation_rows_round_trip() {
        let rules = ActivationRules::default();
        let back: ActivationRules =
            serde_json::from_str(&serde_json::to_string(&rules).unwrap()).unwrap();
        assert_eq!(rules, back);
    }
}
