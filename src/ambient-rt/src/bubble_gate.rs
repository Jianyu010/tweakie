//! The proactive bubble's output gate (spec §4.4, S6-5): consent, the daily cap, same-topic
//! dedup, and the ignore-rate cooling that keeps the cat from becoming noise.
//!
//! The judge decides *whether there is something worth saying*; this gate decides whether the
//! bubble may actually appear. It is deliberately local and counted, never a value judgement:
//! the model already made that call. Three rules are invariants, not settings:
//!
//! - **Default off, asked once.** The proactive path sends screen text to the model provider, so
//!   it stays off until [`BubbleGate::grant_consent`] records the user's answer to the first-run
//!   prompt ([`BubbleGate::consent_pending`]). Declining leaves it off.
//! - **Same topic stays quiet.** After a bubble about a topic, another about the same topic
//!   waits at least `dedup-topic-mins` (default 10 min).
//! - **Ignoring cools it down.** Over the last [`IGNORE_WINDOW`] bubbles, when more than half
//!   were ignored, the quiet window doubles; repeated ignoring doubles it again up to
//!   [`MAX_COOLING`]× (80 min with the default). Engagement does not shorten it: the factor is a
//!   user-protection invariant, not a tuning knob.
//!
//! Bubbles are capped per UTC day by `max-bubbles-per-day` (default 5); a cap of 0 keeps the
//! path silent. The gate is pure state: it reads no clock and shows nothing; the caller passes
//! the time and reports the outcome.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, SystemTime};

use rules::ProactiveRules;
use serde::{Deserialize, Serialize};

/// Bubbles the ignore rate looks at, newest last.
pub const IGNORE_WINDOW: usize = 10;

/// The largest cooling factor: 10 minutes × 8 = 80 minutes of quiet for one topic.
pub const MAX_COOLING: u8 = 8;

/// Ignored outcomes needed before a rate is meaningful. One ignored bubble is not "most";
/// without this a single miss would double the window on a rate of 1/1.
pub const MIN_IGNORE_SAMPLES: usize = 2;

const DAY_SECS: u64 = 86_400;

/// Whether the user was asked, and what they said, about sending screen text to the model
/// provider for proactive comments. Only `Granted` lets the gate speak; the default is
/// `Unasked`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Consent {
    #[default]
    Unasked,
    Granted,
    Declined,
}

/// What the user did with a bubble that was shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BubbleOutcome {
    /// The user opened it (the bubble's Expand path): the remark earned its interruption.
    Engaged,
    /// Dismissed, snoozed, or left to expire: the remark did not earn it.
    Ignored,
}

/// Why a candidate bubble is allowed or silenced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GateDecision {
    Allow,
    /// The proactive path is off, by its switch or by a declined first-run answer.
    Off,
    /// The first-run prompt has not been answered; ask before anything is sent.
    Consent,
    /// `max-bubbles-per-day` is spent for this UTC day.
    DailyCap,
    /// This topic spoke less than its quiet window ago.
    SameTopic {
        remaining: Duration,
    },
}

/// The bubble gate for one session.
#[derive(Debug, Clone)]
pub struct BubbleGate {
    rules: ProactiveRules,
    consent: Consent,
    /// The last [`IGNORE_WINDOW`] outcomes, newest last.
    recent: VecDeque<BubbleOutcome>,
    /// Quiet-window multiplier from ignoring, 1, 2, 4 or 8.
    cooling: u8,
    /// Bubbles shown on the UTC day `day`. `None` until the first `show`, so the cap is judged
    /// from the very first candidate (a cap of 0 permits nothing).
    shown_today: usize,
    day: Option<u64>,
    /// When each topic last spoke, so A–B–A still counts as the same topic.
    last_topic: HashMap<String, SystemTime>,
}

impl BubbleGate {
    /// A gate over `rules` that has not asked for consent yet. The built-in rules are off, so
    /// nothing speaks until [`Self::grant_consent`] or an explicit switch turns it on.
    pub fn new(rules: ProactiveRules) -> Self {
        Self {
            rules,
            consent: Consent::Unasked,
            recent: VecDeque::with_capacity(IGNORE_WINDOW),
            cooling: 1,
            shown_today: 0,
            day: None,
            last_topic: HashMap::new(),
        }
    }

    pub fn rules(&self) -> &ProactiveRules {
        &self.rules
    }

    pub fn consent(&self) -> Consent {
        self.consent
    }

    /// Whether the first-run prompt still has to be shown. The caller owns the copy; this only
    /// says that an explicit answer is required before any screen text is sent.
    pub fn consent_pending(&self) -> bool {
        self.consent == Consent::Unasked
    }

    /// Record the user's yes to the first-run prompt and turn the proactive path on.
    pub fn grant_consent(&mut self) {
        self.consent = Consent::Granted;
        self.rules.enabled = true;
    }

    /// Record the user's no. The path stays off and is not asked again by this gate.
    pub fn decline_consent(&mut self) {
        self.consent = Consent::Declined;
        self.rules.enabled = false;
    }

    /// Re-open the first-run question: a user who declined (or never answered) can be asked
    /// again from Settings. Nothing speaks until the question is answered.
    pub fn ask_again(&mut self) {
        self.consent = Consent::Unasked;
        self.rules.enabled = false;
    }

    /// The user's later switch in Settings. It does not re-ask consent; turning it back on only
    /// works once consent was granted.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.rules.enabled = enabled && self.consent == Consent::Granted;
    }

    /// Swap the rule values after a Settings save. The consent answer, the switch and today's
    /// counters stay: they describe this session, not the numbers in the table. The switch is
    /// changed only through [`Self::set_enabled`] or an answer, so a form save cannot turn a
    /// declined user on or resurrect a switch the user turned off.
    pub fn set_rules(&mut self, mut rules: ProactiveRules) {
        rules.enabled = self.rules.enabled;
        self.rules = rules;
    }

    /// The current cooling factor (1, 2, 4 or 8).
    pub fn cooling(&self) -> u8 {
        self.cooling
    }

    /// Whether the proactive path may keep text in the tray: the switch is on and the user
    /// granted consent. The tray is not an interruption, so the daily cap and the topic's quiet
    /// window do not apply; a draft still never appears on its own.
    pub fn delivery_allowed(&self) -> bool {
        self.rules.enabled && self.consent == Consent::Granted
    }

    /// Whether a bubble about `topic` may be shown at `at`.
    pub fn allow(&self, at: SystemTime, topic: &str) -> GateDecision {
        if !self.rules.enabled || self.consent == Consent::Declined {
            return GateDecision::Off;
        }
        if self.consent != Consent::Granted {
            return GateDecision::Consent;
        }
        // A new UTC day starts fresh even before `show` moves the counter.
        let shown = if self.day == Some(self.day_index(at)) {
            self.shown_today
        } else {
            0
        };
        if shown >= self.rules.max_bubbles_per_day {
            return GateDecision::DailyCap;
        }
        if let Some(last) = self.last_topic.get(topic) {
            let quiet = self.quiet_window();
            // A wall clock that stepped backwards counts as "just shown": the topic stays
            // quiet rather than reopening on a clock change.
            let elapsed = at.duration_since(*last).unwrap_or_default();
            if elapsed < quiet {
                return GateDecision::SameTopic {
                    remaining: quiet.saturating_sub(elapsed),
                };
            }
        }
        GateDecision::Allow
    }

    /// Record that a bubble about `topic` was shown at `at`. Call once per allowed bubble,
    /// before its outcome is known.
    pub fn show(&mut self, at: SystemTime, topic: &str) {
        let day = self.day_index(at);
        if self.day == Some(day) {
            self.shown_today += 1;
        } else {
            self.day = Some(day);
            self.shown_today = 1;
        }
        self.last_topic.insert(topic.to_owned(), at);
        self.prune(at);
    }

    /// Record what the user did with the bubble shown last. Ignoring more than half of the recent
    /// bubbles doubles the quiet window, up to [`MAX_COOLING`]×.
    pub fn record(&mut self, outcome: BubbleOutcome) {
        if self.recent.len() == IGNORE_WINDOW {
            self.recent.pop_front();
        }
        self.recent.push_back(outcome);
        let shown = self.recent.len();
        let ignored = self
            .recent
            .iter()
            .filter(|outcome| **outcome == BubbleOutcome::Ignored)
            .count();
        // Only an ignored bubble adds cooling: engaging the newest bubble must never widen the
        // quiet window, even when older bubbles in the window are still counted as ignored.
        if outcome == BubbleOutcome::Ignored && shown >= MIN_IGNORE_SAMPLES && ignored * 2 > shown {
            self.cooling = self.cooling.saturating_mul(2).min(MAX_COOLING);
        }
    }

    /// The quiet window for one topic: `dedup-topic-mins` × the cooling factor.
    fn quiet_window(&self) -> Duration {
        Duration::from_secs(
            self.rules
                .dedup_topic_mins
                .saturating_mul(60)
                .saturating_mul(u64::from(self.cooling)),
        )
    }

    /// Forget topics older than the largest quiet window; the map cannot grow without bound.
    fn prune(&mut self, at: SystemTime) {
        let horizon = Duration::from_secs(
            self.rules
                .dedup_topic_mins
                .saturating_mul(60)
                .saturating_mul(u64::from(MAX_COOLING)),
        );
        self.last_topic
            .retain(|_, shown_at| match at.duration_since(*shown_at) {
                Ok(elapsed) => elapsed < horizon,
                // A step back keeps entries within the horizon (dedup stays closed); one further
                // back than the horizon is forgotten, so the map cannot grow with a broken clock.
                Err(behind) => behind.duration() < horizon,
            });
    }

    fn day_index(&self, at: SystemTime) -> u64 {
        at.duration_since(SystemTime::UNIX_EPOCH)
            .map(|since| since.as_secs() / DAY_SECS)
            .unwrap_or(0)
    }
}

/// A stable "same topic" key from the parts a look already has: the app plus the page host when
/// there is one, else the window title. Case and runs of whitespace are ignored; missing parts
/// are skipped, so `None` everywhere is the empty key.
pub fn topic_key(app: Option<&str>, host: Option<&str>, title: Option<&str>) -> String {
    // Normalize each part before choosing: an empty host (`file://`, `about:blank`) is no host,
    // so the title still separates distinct pages or documents.
    let app = app.map(normalize).filter(|part| !part.is_empty());
    let host = host.map(normalize).filter(|part| !part.is_empty());
    let title = title.map(normalize).filter(|part| !part.is_empty());
    [app, host.or(title)]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("|")
}

fn normalize(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn enabled() -> ProactiveRules {
        ProactiveRules {
            enabled: true,
            // These tests are about the quiet window, not the daily cap.
            max_bubbles_per_day: 20,
            ..ProactiveRules::default()
        }
    }

    fn granted(rules: ProactiveRules) -> BubbleGate {
        let mut gate = BubbleGate::new(rules);
        gate.grant_consent();
        gate
    }

    fn minutes(n: u64) -> Duration {
        Duration::from_secs(n * 60)
    }

    #[test]
    fn the_bubble_is_off_until_the_first_run_prompt_is_answered() {
        let gate = BubbleGate::new(ProactiveRules::default());
        assert!(gate.consent_pending());
        assert_eq!(gate.allow(at(0), "docs"), GateDecision::Off);

        let mut granted = BubbleGate::new(ProactiveRules::default());
        granted.grant_consent();
        assert!(!granted.consent_pending());
        assert_eq!(granted.allow(at(0), "docs"), GateDecision::Allow);

        let mut declined = BubbleGate::new(ProactiveRules::default());
        declined.decline_consent();
        assert_eq!(declined.consent(), Consent::Declined);
        assert_eq!(declined.allow(at(0), "docs"), GateDecision::Off);
        declined.set_enabled(true);
        assert!(
            !declined.rules().enabled,
            "a later switch cannot override a declined ask"
        );
        declined.ask_again();
        assert!(declined.consent_pending());
        assert_eq!(declined.allow(at(0), "docs"), GateDecision::Off);
        declined.grant_consent();
        assert_eq!(declined.allow(at(0), "docs"), GateDecision::Allow);
    }

    #[test]
    fn the_tray_needs_the_switch_and_consent_but_not_the_bubble_caps() {
        let mut gate = granted(ProactiveRules {
            enabled: true,
            max_bubbles_per_day: 0,
            ..ProactiveRules::default()
        });
        gate.show(at(0), "docs");
        assert_eq!(
            gate.allow(at(0), "docs"),
            GateDecision::DailyCap,
            "the bubble cap is spent"
        );
        assert!(
            gate.delivery_allowed(),
            "a tray draft is not an interruption, so the daily cap does not apply"
        );
        gate.set_enabled(false);
        assert!(!gate.delivery_allowed(), "the switch still stops the tray");
        let mut declined = BubbleGate::new(ProactiveRules::default());
        declined.decline_consent();
        declined.set_enabled(true);
        assert!(!declined.delivery_allowed(), "a declined answer stays off");
    }

    #[test]
    fn a_rule_save_keeps_the_consent_and_the_day_counts() {
        let mut gate = granted(enabled());
        gate.show(at(0), "docs");
        let mut rules = enabled();
        rules.body_tokens = contracts::TextBudget::from_tokens(500);
        gate.set_rules(rules);
        assert_eq!(gate.consent(), Consent::Granted);
        assert_eq!(gate.rules().body_tokens.tokens(), 500);
        assert_eq!(
            gate.allow(at(60), "other"),
            GateDecision::Allow,
            "the save did not reset the day or the consent"
        );

        let mut declined = BubbleGate::new(ProactiveRules::default());
        declined.decline_consent();
        declined.set_rules(enabled());
        assert!(
            !declined.rules().enabled,
            "a table edit cannot switch a declined ask on"
        );
        assert_eq!(declined.allow(at(0), "docs"), GateDecision::Off);

        let mut off = granted(enabled());
        off.set_enabled(false);
        let mut rules = enabled();
        rules.body_tokens = contracts::TextBudget::from_tokens(600);
        off.set_rules(rules);
        assert!(!off.rules().enabled, "the switch stays off across a save");
    }

    #[test]
    fn the_same_topic_stays_quiet_for_ten_minutes() {
        let mut gate = granted(enabled());
        assert_eq!(gate.allow(at(0), "docs"), GateDecision::Allow);
        gate.show(at(0), "docs");

        assert_eq!(
            gate.allow(at(9 * 60), "docs"),
            GateDecision::SameTopic {
                remaining: minutes(1)
            }
        );
        assert_eq!(gate.allow(at(10 * 60), "docs"), GateDecision::Allow);
        assert_eq!(
            gate.allow(at(10 * 60), "mail"),
            GateDecision::Allow,
            "a different topic is not deduped"
        );
        assert_eq!(
            gate.allow(at(10 * 60), "docs"),
            GateDecision::Allow,
            "A–B–A still counts A from its own last bubble"
        );
    }

    #[test]
    fn ignoring_more_than_half_doubles_the_quiet_window_up_to_eight_times() {
        let mut gate = granted(enabled());
        let mut minute = 0u64;
        let mut bubble = |gate: &mut BubbleGate, topic: &str, ignored: bool| {
            let now = at(minute * 60);
            assert_eq!(gate.allow(now, topic), GateDecision::Allow);
            gate.show(now, topic);
            gate.record(if ignored {
                BubbleOutcome::Ignored
            } else {
                BubbleOutcome::Engaged
            });
            minute += 1;
        };

        bubble(&mut gate, "a", true);
        assert_eq!(gate.cooling(), 1, "one outcome is not a rate");
        bubble(&mut gate, "b", true);
        assert_eq!(gate.cooling(), 2);
        bubble(&mut gate, "c", true);
        assert_eq!(gate.cooling(), 4);
        bubble(&mut gate, "d", true);
        assert_eq!(gate.cooling(), 8);
        bubble(&mut gate, "e", true);
        assert_eq!(gate.cooling(), 8, "the factor stops at 8×");

        // "e" spoke at minute 4; the cooled window is 80 minutes.
        assert_eq!(
            gate.allow(at(4 * 60 + 70 * 60), "e"),
            GateDecision::SameTopic {
                remaining: minutes(10)
            }
        );
        assert_eq!(gate.allow(at(4 * 60 + 81 * 60), "e"), GateDecision::Allow);
    }

    #[test]
    fn engaging_does_not_raise_the_cooling_factor() {
        let mut gate = granted(enabled());
        for minute in 0..6u64 {
            let topic = format!("topic-{minute}");
            assert_eq!(gate.allow(at(minute * 60), &topic), GateDecision::Allow);
            gate.show(at(minute * 60), &topic);
            gate.record(BubbleOutcome::Engaged);
        }
        assert_eq!(gate.cooling(), 1);
    }

    #[test]
    fn the_daily_cap_bounds_bubbles_and_the_next_utc_day_starts_fresh() {
        let mut gate = granted(ProactiveRules {
            enabled: true,
            max_bubbles_per_day: 5,
            ..ProactiveRules::default()
        });
        let cap = gate.rules().max_bubbles_per_day;
        for index in 0..cap {
            assert_eq!(
                gate.allow(at(0), &format!("topic-{index}")),
                GateDecision::Allow
            );
            gate.show(at(0), &format!("topic-{index}"));
        }
        assert_eq!(gate.allow(at(0), "one-more"), GateDecision::DailyCap);
        assert_eq!(gate.allow(at(DAY_SECS), "one-more"), GateDecision::Allow);
    }

    #[test]
    fn a_zero_daily_cap_permits_nothing() {
        let gate = granted(ProactiveRules {
            enabled: true,
            max_bubbles_per_day: 0,
            ..ProactiveRules::default()
        });
        assert_eq!(
            gate.allow(at(0), "docs"),
            GateDecision::DailyCap,
            "the cap applies before the first show moves the day counter"
        );
    }

    #[test]
    fn engaging_after_ignores_does_not_widen_the_window() {
        let mut gate = granted(enabled());
        gate.record(BubbleOutcome::Ignored);
        gate.record(BubbleOutcome::Ignored);
        assert_eq!(gate.cooling(), 2);
        gate.record(BubbleOutcome::Engaged);
        assert_eq!(
            gate.cooling(),
            2,
            "the window is still 2/3 ignored, but the newest bubble earned its interruption"
        );
    }

    #[test]
    fn a_backward_clock_keeps_the_topic_quiet() {
        let mut gate = granted(enabled());
        gate.show(at(10_000), "docs");
        assert_eq!(
            gate.allow(at(9_000), "docs"),
            GateDecision::SameTopic {
                remaining: minutes(10)
            },
            "a step back counts as just shown instead of reopening the topic"
        );
    }

    #[test]
    fn prune_keeps_a_near_step_back_and_forgets_a_far_one() {
        let mut gate = granted(enabled());
        gate.show(at(1_000_000), "docs");
        gate.prune(at(1_000_000 - 60));
        assert_eq!(
            gate.last_topic.len(),
            1,
            "an entry within the horizon survives a step back"
        );
        gate.prune(at(1));
        assert!(
            gate.last_topic.is_empty(),
            "an entry beyond the horizon is forgotten"
        );
    }

    #[test]
    fn the_topic_key_ignores_case_whitespace_and_falls_back_to_the_title() {
        assert_eq!(
            topic_key(Some("Safari"), Some("Example.COM"), Some("A page")),
            "safari|example.com"
        );
        assert_eq!(
            topic_key(Some(" Notes "), None, Some("  My   Plan ")),
            "notes|my plan"
        );
        assert_eq!(
            topic_key(Some("Notes"), Some(""), Some("My Plan")),
            "notes|my plan",
            "an empty host falls back to the title"
        );
        assert_eq!(
            topic_key(Some("Notes"), Some("  "), None),
            "notes",
            "an empty host with no title leaves just the app"
        );
        assert_eq!(topic_key(None, None, None), "");
    }
}
