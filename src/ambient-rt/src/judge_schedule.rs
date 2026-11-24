//! When the proactive look runs (context supply v2 §4.1, step S6-1).
//!
//! The schedule decides only *when* to spend a look and whether the interval is empty. What to
//! say is the model's call (spec §4.1.1): the output is `Option<Digest>`, never a `bool`, so no
//! local value judgment can creep into the signature.
//!
//! Baseline is "a look when the interval is due". Early triggers (`Dwell`, `SwitchBurst`,
//! `ContentChanged`, `IdleReturn`) may bring the look forward when something happened, but never
//! past the cost gates: [`MIN_LOOK_GAP`] between looks and `max-calls-per-hour` in a rolling
//! hour. The one local suppression is the empty update — no events, the same body hash, and no
//! idle return — and it applies to every trigger, Dwell included: sending it would buy a
//! "nothing changed" (spec §4.1.1), not because the model was not to see something interesting.
//!
//! The interval's facts stay in the event ring (0 tokens); [`Digest`] is the narrow projection
//! the judge call will carry. S6-2 fills it with episodes, spans, delta and history.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime};

use contracts::{AttentionEvent, AttentionEventKind};
use rules::ProactiveRules;

/// The six-per-hour hard cap as a spacing, for rules that do not set a tighter one. The cap's
/// real ceiling is `max-calls-per-hour`, checked over a rolling hour below.
pub const MIN_LOOK_GAP: Duration = Duration::from_secs(600);

/// A burst is this many focus switches (§4.1).
const SWITCH_BURST_SWITCHES: usize = 8;
/// ...within this window...
const SWITCH_BURST_WINDOW: Duration = Duration::from_secs(5 * 60);
/// ...between at most this many targets.
const SWITCH_BURST_TARGETS: usize = 2;

/// What the caller observed at this check.
#[derive(Debug, Clone, Copy, Default)]
pub struct LookSignals<'a> {
    /// The event ring's entries, oldest first. The schedule keeps only those inside its interval.
    pub events: &'a [AttentionEvent],
    /// The focused target's body hash, when a body was read. `None` means no body to compare.
    pub body_hash: Option<u64>,
    /// When the current target took focus, for the dwell trigger.
    pub focus_since: Option<SystemTime>,
    /// When the caller last saw any activity — the newest event, or the ask. `None` when
    /// nothing happened this session. The schedule compares it with `idle-return-mins`, so the
    /// threshold lives in the rules rather than in every caller (§2.6).
    pub last_activity_at: Option<SystemTime>,
}

/// Why a look is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookReason {
    /// The interval ran out.
    Interval,
    /// The body is not the one the last look saw.
    ContentChanged,
    /// Enough focus switches in a short window, between at most two targets.
    SwitchBurst,
    /// The same place was attended for 20 or 60 minutes.
    Dwell,
    /// The user came back after an idle stretch.
    IdleReturn,
}

/// The interval's facts, as the judge call will see them. The type exists now so the schedule's
/// signature is `Option<Digest>`; S6-2 adds the rendered episodes, spans, delta and history.
#[derive(Debug, Clone, PartialEq)]
pub struct Digest {
    /// When the look is taken.
    pub at: SystemTime,
    /// The interval's start: the previous look, or the schedule's start.
    pub since: SystemTime,
    /// Every event in `(since, at]`, oldest first, plus a switch exactly at `since`: the
    /// previous digest ends there and could not start a segment for it, so it names this
    /// interval's opening target. Other actions at that instant belong to the previous interval.
    pub events: Vec<AttentionEvent>,
    /// The body hash the interval ended with, when a body was read.
    pub body_hash: Option<u64>,
    /// Whether the interval ended with an idle return, including one latched while a cost gate
    /// was closed.
    pub idle_return: bool,
    /// What brought the look forward, or that the interval ran out.
    pub reason: LookReason,
}

/// The timer state: when the interval began, when the last look ran, and the baseline the body
/// hash is compared against.
#[derive(Debug, Clone)]
pub struct JudgeSchedule {
    look_every: Duration,
    min_gap: Duration,
    max_calls_per_hour: usize,
    /// The `[proactive]` dwell tiers in seconds, ascending.
    dwell_tiers: [u64; 2],
    /// `idle-return-mins`: quiet time after which coming back brings a look.
    idle_return: Duration,
    /// The interval's start. `None` until the first check; the first check only starts the clock.
    since: Option<SystemTime>,
    last_look: Option<SystemTime>,
    /// The hash the last look (or the schedule's start) saw. `None` is a real value: no body.
    last_body_hash: Option<u64>,
    /// The dwell tier last acted on, with the focus it belonged to: a new focus starts over.
    last_dwell: Option<(SystemTime, u64)>,
    /// A return seen while a cost gate was closed. It stays latched so the next look that may
    /// run reports it; unlike events there is no ring to carry it.
    pending_idle: bool,
    /// The newest activity time seen so far, so a return is an edge (activity after a quiet
    /// stretch), not a level that would spend a look every gap while the user stays away.
    last_activity: Option<SystemTime>,
    /// Sends inside the trailing hour, for the `max-calls-per-hour` gate.
    calls: VecDeque<SystemTime>,
}

impl JudgeSchedule {
    /// The schedule the `[proactive]` rules describe. A `look-every-secs` below the rule table's
    /// range or zero calls per hour still yields a schedule; zero simply never fires.
    pub fn new(rules: &ProactiveRules) -> Self {
        let max_calls = rules.max_calls_per_hour;
        // The rules may allow up to ten calls an hour, but the six-per-hour spacing is the hard
        // floor: a looser `max-calls-per-hour` must not compress looks below it.
        let min_gap = match max_calls {
            0 => Duration::MAX,
            calls => {
                let secs = 3_600u64.div_ceil(u64::try_from(calls).unwrap_or(u64::MAX));
                MIN_LOOK_GAP.max(Duration::from_secs(secs.max(1)))
            }
        };
        Self {
            look_every: Duration::from_secs(rules.look_every_secs),
            min_gap,
            max_calls_per_hour: max_calls,
            dwell_tiers: rules.dwell_tiers_secs(),
            idle_return: Duration::from_secs(rules.idle_return_secs()),
            since: None,
            last_look: None,
            last_body_hash: None,
            last_dwell: None,
            pending_idle: false,
            last_activity: None,
            calls: VecDeque::new(),
        }
    }

    /// Whether a look is due at `now`, and the interval it would carry.
    ///
    /// The first check only starts the interval and records the body baseline, so a fresh start
    /// never spends a call on "nothing happened since launch". Every later due look advances the
    /// interval; a suppressed one leaves it open, so the next digest still covers the whole
    /// stretch (spec §4.1.1's continuous collection).
    pub fn due(&mut self, now: SystemTime, signals: LookSignals<'_>) -> Option<Digest> {
        let Some(since) = self.since else {
            self.since = Some(now);
            self.last_body_hash = signals.body_hash;
            self.last_dwell = signals
                .focus_since
                .map(|focus| (focus, self.dwell_tier(now, focus)));
            self.last_activity = signals.last_activity_at;
            return None;
        };
        self.prune_calls(now);

        // A first readable body becomes the baseline even when the look is suppressed: the
        // `None -> Some` transition is not a change, but comparing later bodies against `None`
        // would hide every later change for the session. The read that produced it is kept.
        if self.last_body_hash.is_none() {
            self.last_body_hash = signals.body_hash;
        }
        // A return inside a cost gap must survive it; the next look reports the interval that
        // contains it. Events wait in the ring, the body hash in the baseline; this fact has
        // nowhere else to live.
        // A return is an edge: activity resumed after at least `idle-return-mins` of quiet. A
        // level ("have been quiet this long") would spend a look at every gap while the user
        // stays away; `last_activity` only moves when the caller saw something new.
        let returned = match (self.last_activity, signals.last_activity_at) {
            (Some(seen), Some(current)) if current > seen => {
                current.duration_since(seen).unwrap_or_default() >= self.idle_return
            }
            _ => false,
        };
        if signals.last_activity_at > self.last_activity {
            self.last_activity = signals.last_activity_at;
        }
        self.pending_idle |= returned;

        // The cost gates: spacing and the rolling-hour cap. Neither is a judgment.
        if self
            .last_look
            .is_some_and(|last| now.duration_since(last).unwrap_or_default() < self.min_gap)
        {
            return None;
        }
        if self.calls.len() >= self.max_calls_per_hour {
            return None;
        }

        let events: Vec<AttentionEvent> = signals
            .events
            .iter()
            .filter(|event| event.at > since && event.at <= now)
            .cloned()
            .collect();
        // The digest carries a switch exactly at `since` in addition: the previous digest ends
        // there and cannot render a zero-length segment, so this is where it names the opening
        // target. The triggers above keep using `events`, so the boundary switch never counts as
        // new activity; it has no click/scroll counts of its own to double count.
        let digest_events: Vec<AttentionEvent> = signals
            .events
            .iter()
            .filter(|event| {
                event.at <= now
                    && (event.at > since
                        || (event.at == since
                            && matches!(&event.kind, AttentionEventKind::FocusChanged { .. })))
            })
            .cloned()
            .collect();
        // `None` is "no body to compare", not a hash value: a failed read must not look like a
        // change, and it keeps the last known hash as the baseline.
        let body_changed =
            matches!((self.last_body_hash, signals.body_hash), (Some(a), Some(b)) if a != b);
        let interval_due = now.duration_since(since).unwrap_or_default() >= self.look_every;
        let dwell = signals.focus_since.map(|focus| self.dwell_tier(now, focus));
        let dwell_crossed = match (signals.focus_since, dwell) {
            (Some(focus), Some(tier)) if tier > 0 => match self.last_dwell {
                Some((seen_focus, seen)) => seen_focus != focus || tier > seen,
                None => true,
            },
            _ => false,
        };
        let burst = switch_burst(&events, now);
        let idle_return = self.pending_idle;
        // The empty update: nothing happened, the body is the one last seen, and nobody came
        // back. This suppression is the only local one and applies to every trigger, Dwell
        // included: a look with nothing to carry would buy a "nothing changed" (spec §4.1.1).
        // The interval stays open, so the next change carries the whole stretch.
        let empty = events.is_empty() && !body_changed && !idle_return;
        if empty {
            return None;
        }
        let reason = if idle_return {
            LookReason::IdleReturn
        } else if burst {
            LookReason::SwitchBurst
        } else if dwell_crossed {
            LookReason::Dwell
        } else if body_changed {
            LookReason::ContentChanged
        } else if interval_due {
            LookReason::Interval
        } else {
            return None;
        };

        self.since = Some(now);
        self.last_look = Some(now);
        self.pending_idle = false;
        // Keep the last known hash across a failed read: a temporary None is not a baseline.
        if signals.body_hash.is_some() {
            self.last_body_hash = signals.body_hash;
        }
        self.last_dwell = signals.focus_since.zip(dwell);
        self.calls.push_back(now);
        Some(Digest {
            at: now,
            since,
            events: digest_events,
            body_hash: signals.body_hash,
            idle_return,
            reason,
        })
    }

    fn prune_calls(&mut self, now: SystemTime) {
        while let Some(call) = self.calls.front() {
            if now.duration_since(*call).unwrap_or_default() >= Duration::from_secs(3_600) {
                self.calls.pop_front();
            } else {
                break;
            }
        }
    }
}

impl JudgeSchedule {
    /// How many configured dwell tiers a focus has reached (0, 1 or 2).
    fn dwell_tier(&self, now: SystemTime, focus_since: SystemTime) -> u64 {
        let secs = now
            .duration_since(focus_since)
            .unwrap_or_default()
            .as_secs();
        self.dwell_tiers
            .iter()
            .filter(|tier| secs >= **tier)
            .count() as u64
    }
}

/// ≥8 focus switches in five minutes between at most two targets (§4.1). The same shape as
/// `working_set`'s ping-pong detector, at the "should I speak" scale rather than the attention
/// scale (spec §4.1.1: one detector, different thresholds).
fn switch_burst(events: &[AttentionEvent], now: SystemTime) -> bool {
    let cutoff = now
        .checked_sub(SWITCH_BURST_WINDOW)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut switches = 0usize;
    let mut targets: Vec<(&str, &str)> = Vec::new();
    for event in events {
        if event.at < cutoff {
            continue;
        }
        let AttentionEventKind::FocusChanged {
            app, window_title, ..
        } = &event.kind
        else {
            continue;
        };
        switches += 1;
        let target = (
            app.as_deref().unwrap_or(""),
            window_title.as_deref().unwrap_or(""),
        );
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    switches >= SWITCH_BURST_SWITCHES && targets.len() <= SWITCH_BURST_TARGETS
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use contracts::AttentionEventKind;

    use super::*;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn focus(app: &str, title: &str) -> AttentionEvent {
        AttentionEvent {
            at: SystemTime::UNIX_EPOCH,
            kind: AttentionEventKind::FocusChanged {
                display: None,
                display_since: None,
                app: Some(app.into()),
                window_title: Some(title.into()),
            },
        }
    }

    fn focus_at(secs: u64, app: &str, title: &str) -> AttentionEvent {
        let mut event = focus(app, title);
        event.at = at(secs);
        event
    }

    fn rules(look_every_secs: u64, max_calls_per_hour: usize) -> ProactiveRules {
        ProactiveRules {
            look_every_secs,
            max_calls_per_hour,
            ..ProactiveRules::default()
        }
    }

    /// A clock advancing a minute at a time for one day, with one event per check and a stable
    /// body: the schedule must stay inside both cost gates, and every gap must be at least the
    /// six-per-hour spacing.
    #[test]
    fn a_day_of_changes_stays_inside_the_cost_gates() {
        let mut schedule = JudgeSchedule::new(&rules(900, 6));
        let mut pending: Vec<AttentionEvent> = Vec::new();
        let mut looks: Vec<SystemTime> = Vec::new();
        for minute in 0..(24 * 60u64) {
            let now = at(minute * 60);
            pending.push(focus_at(minute * 60, "Safari", "Paper"));
            if let Some(digest) = schedule.due(
                now,
                LookSignals {
                    events: &pending,
                    body_hash: Some(7),
                    focus_since: Some(at(minute * 60)),
                    last_activity_at: None,
                },
            ) {
                assert!(
                    !digest.events.is_empty(),
                    "the interval is never empty here"
                );
                looks.push(digest.at);
                // The next check starts a fresh interval; the ring's window would hold only
                // what came after this look.
                pending.clear();
            }
        }
        assert!(looks.len() <= 144, "six an hour for a day: {}", looks.len());
        for pair in looks.windows(2) {
            assert!(
                pair[1].duration_since(pair[0]).unwrap() >= MIN_LOOK_GAP,
                "looks are at least ten minutes apart: {pair:?}"
            );
        }
        // At the 900 s interval a full day is 96 looks; the gates must not fire less than the
        // interval implies while there is something to send.
        assert!(
            looks.len() >= 95,
            "the interval drives the baseline: {}",
            looks.len()
        );
    }

    #[test]
    fn a_quiet_interval_sends_nothing() {
        let mut schedule = JudgeSchedule::new(&rules(900, 6));
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none(),
            "the first check only starts the interval"
        );
        assert!(
            schedule
                .due(
                    at(900),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none(),
            "no event, the same body: an empty update"
        );
        assert!(
            schedule
                .due(
                    at(86_400),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none(),
            "a whole quiet day still sends nothing"
        );
    }

    #[test]
    fn a_check_before_the_interval_with_nothing_new_sends_nothing() {
        let mut schedule = JudgeSchedule::new(&rules(900, 6));
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none()
        );
        assert!(
            schedule
                .due(
                    at(60),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none(),
            "the interval has not run out and nothing changed"
        );
    }

    #[test]
    fn an_unreadable_body_with_no_events_is_empty() {
        let mut schedule = JudgeSchedule::new(&rules(900, 6));
        assert!(schedule.due(at(0), LookSignals::default()).is_none());
        assert!(
            schedule.due(at(1_800), LookSignals::default()).is_none(),
            "no events and no body is not a change"
        );
    }

    #[test]
    fn a_quiet_stretch_keeps_its_start_for_the_next_change() {
        let mut schedule = JudgeSchedule::new(&rules(900, 6));
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none()
        );
        let event = focus_at(50_000, "Safari", "Paper");
        let digest = schedule
            .due(
                at(50_000),
                LookSignals {
                    events: std::slice::from_ref(&event),
                    body_hash: Some(7),
                    ..Default::default()
                },
            )
            .expect("an event after a quiet stretch is due");
        assert_eq!(digest.since, at(0), "the stretch is covered from the start");
        assert_eq!(digest.reason, LookReason::Interval);
        assert_eq!(digest.events, vec![event]);
    }

    #[test]
    fn a_content_change_brings_a_look_forward() {
        let mut schedule = JudgeSchedule::new(&rules(3_600, 6));
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none()
        );
        let digest = schedule
            .due(
                at(60),
                LookSignals {
                    body_hash: Some(8),
                    ..Default::default()
                },
            )
            .expect("a new body is a new topic candidate");
        assert_eq!(digest.reason, LookReason::ContentChanged);
        assert_eq!(digest.body_hash, Some(8));
    }

    #[test]
    fn a_switch_burst_brings_a_look_forward() {
        let mut schedule = JudgeSchedule::new(&rules(3_600, 6));
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none()
        );
        let events: Vec<AttentionEvent> = (0..8)
            .map(|index| {
                let (app, title) = if index % 2 == 0 {
                    ("Safari", "Paper")
                } else {
                    ("Xcode", "main.rs")
                };
                focus_at(120 + index * 10, app, title)
            })
            .collect();
        let digest = schedule
            .due(
                at(300),
                LookSignals {
                    events: &events,
                    body_hash: Some(7),
                    ..Default::default()
                },
            )
            .expect("switching between two windows eight times is a burst");
        assert_eq!(digest.reason, LookReason::SwitchBurst);
        assert_eq!(digest.events.len(), 8);
    }

    #[test]
    fn a_spread_of_targets_is_not_a_burst() {
        let mut schedule = JudgeSchedule::new(&rules(3_600, 6));
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none()
        );
        let events: Vec<AttentionEvent> = ["a", "b", "c"]
            .iter()
            .flat_map(|app| (0..4).map(move |index| focus_at(100 + index * 10, app, "same")))
            .collect();
        assert!(
            schedule
                .due(
                    at(300),
                    LookSignals {
                        events: &events,
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none(),
            "twelve switches across three targets are not the two-place burst"
        );
    }

    #[test]
    fn a_long_dwell_brings_a_look_forward_once_per_tier() {
        let mut schedule = JudgeSchedule::new(&rules(3_600, 6));
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        focus_since: Some(at(0)),
                        ..Default::default()
                    }
                )
                .is_none()
        );
        // The dwell is a timing trigger, not an exemption from the empty filter: something in
        // the interval must be worth carrying. A scroll is one such thing; a focus change would
        // reset the dwell.
        let scroll = |at_secs: u64| {
            let mut event = focus("Safari", "Paper");
            event.at = at(at_secs);
            event.kind = AttentionEventKind::Scroll { display: 1 };
            event
        };
        assert!(
            schedule
                .due(
                    at(1_199),
                    LookSignals {
                        events: std::slice::from_ref(&scroll(1_190)),
                        body_hash: Some(7),
                        focus_since: Some(at(0)),
                        ..Default::default()
                    }
                )
                .is_none(),
            "twenty minutes have not passed"
        );
        let first = schedule
            .due(
                at(1_200),
                LookSignals {
                    events: std::slice::from_ref(&scroll(1_190)),
                    body_hash: Some(7),
                    focus_since: Some(at(0)),
                    ..Default::default()
                },
            )
            .expect("twenty minutes at one place with activity is worth a look");
        assert_eq!(first.reason, LookReason::Dwell);
        // The next allowed check is the cost gap away; the 20-minute tier has been spent.
        assert!(
            schedule
                .due(
                    at(1_800),
                    LookSignals {
                        events: std::slice::from_ref(&scroll(1_190)),
                        body_hash: Some(7),
                        focus_since: Some(at(0)),
                        ..Default::default()
                    }
                )
                .is_none(),
            "the same tier does not fire twice"
        );
        let second = schedule
            .due(
                at(3_600),
                LookSignals {
                    events: std::slice::from_ref(&scroll(3_590)),
                    body_hash: Some(7),
                    focus_since: Some(at(0)),
                    ..Default::default()
                },
            )
            .expect("the sixty-minute tier fires once");
        assert_eq!(second.reason, LookReason::Dwell);
    }

    #[test]
    fn a_static_dwell_sends_nothing() {
        let mut schedule = JudgeSchedule::new(&rules(3_600, 6));
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        focus_since: Some(at(0)),
                        ..Default::default()
                    }
                )
                .is_none()
        );
        assert!(
            schedule
                .due(
                    at(1_200),
                    LookSignals {
                        body_hash: Some(7),
                        focus_since: Some(at(0)),
                        ..Default::default()
                    }
                )
                .is_none(),
            "a dwell with no event and the same body is still an empty update"
        );
        let digest = schedule
            .due(
                at(1_300),
                LookSignals {
                    events: &[focus_at(1_290, "Safari", "Paper")],
                    body_hash: Some(7),
                    focus_since: Some(at(0)),
                    ..Default::default()
                },
            )
            .expect("the change after a static dwell is a reason to look");
        assert_eq!(digest.reason, LookReason::Dwell);
    }

    #[test]
    fn the_dwell_tiers_come_from_the_rules() {
        let mut rules = rules(3_600, 6);
        rules.dwell_first_mins = 5;
        rules.dwell_second_mins = 10;
        let mut schedule = JudgeSchedule::new(&rules);
        let scroll = |at_secs: u64| {
            let mut event = focus_at(at_secs, "Safari", "Paper");
            event.kind = AttentionEventKind::Scroll { display: 1 };
            event
        };
        schedule.due(
            at(0),
            LookSignals {
                body_hash: Some(7),
                focus_since: Some(at(0)),
                ..Default::default()
            },
        );
        let first = schedule
            .due(
                at(300),
                LookSignals {
                    events: std::slice::from_ref(&scroll(290)),
                    body_hash: Some(7),
                    focus_since: Some(at(0)),
                    ..Default::default()
                },
            )
            .expect("the configured five-minute tier");
        assert_eq!(first.reason, LookReason::Dwell);
        assert!(
            schedule
                .due(
                    at(660),
                    LookSignals {
                        events: std::slice::from_ref(&scroll(650)),
                        body_hash: Some(7),
                        focus_since: Some(at(0)),
                        ..Default::default()
                    }
                )
                .is_none(),
            "the second tier waits for the spacing gate"
        );
        let second = schedule
            .due(
                at(910),
                LookSignals {
                    events: std::slice::from_ref(&scroll(900)),
                    body_hash: Some(7),
                    focus_since: Some(at(0)),
                    ..Default::default()
                },
            )
            .expect("the configured ten-minute tier");
        assert_eq!(second.reason, LookReason::Dwell);
    }

    #[test]
    fn a_digest_covers_events_after_the_previous_look_and_up_to_now() {
        let mut schedule = JudgeSchedule::new(&rules(900, 6));
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none()
        );
        let boundary = focus_at(900, "Safari", "Paper");
        let first = schedule
            .due(
                at(900),
                LookSignals {
                    events: std::slice::from_ref(&boundary),
                    body_hash: Some(7),
                    ..Default::default()
                },
            )
            .expect("the interval is due");
        assert_eq!(first.events, vec![boundary.clone()]);
        let later = focus_at(1_000, "Safari", "Paper");
        let future = focus_at(2_000, "Safari", "Paper");
        let second = schedule
            .due(
                at(1_800),
                LookSignals {
                    events: &[boundary.clone(), later.clone(), future],
                    body_hash: Some(7),
                    ..Default::default()
                },
            )
            .expect("the next interval is due");
        assert_eq!(
            second.events,
            vec![boundary, later],
            "the boundary switch names this interval's opening; the future one is new"
        );
    }

    #[test]
    fn an_unreadable_body_is_not_a_content_change() {
        let mut schedule = JudgeSchedule::new(&rules(3_600, 6));
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none()
        );
        assert!(
            schedule
                .due(
                    at(60),
                    LookSignals {
                        body_hash: None,
                        ..Default::default()
                    }
                )
                .is_none(),
            "a failed read is not a change"
        );
        assert!(
            schedule
                .due(
                    at(120),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none(),
            "the baseline survived the failed read"
        );
        let digest = schedule
            .due(
                at(180),
                LookSignals {
                    body_hash: Some(8),
                    ..Default::default()
                },
            )
            .expect("a different body is a change");
        assert_eq!(digest.reason, LookReason::ContentChanged);
    }

    #[test]
    fn a_loose_call_rule_still_keeps_the_ten_minute_floor() {
        let mut schedule = JudgeSchedule::new(&rules(60, 12));
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none()
        );
        assert!(
            schedule
                .due(
                    at(60),
                    LookSignals {
                        body_hash: Some(8),
                        ..Default::default()
                    }
                )
                .is_some()
        );
        assert!(
            schedule
                .due(
                    at(599),
                    LookSignals {
                        body_hash: Some(9),
                        ..Default::default()
                    }
                )
                .is_none(),
            "twelve calls an hour may not compress looks below ten minutes"
        );
        assert!(
            schedule
                .due(
                    at(660),
                    LookSignals {
                        body_hash: Some(9),
                        ..Default::default()
                    }
                )
                .is_some()
        );
    }

    #[test]
    fn an_idle_return_brings_a_look_forward() {
        let mut schedule = JudgeSchedule::new(&rules(3_600, 6));
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        last_activity_at: Some(at(0)),
                        ..Default::default()
                    }
                )
                .is_none()
        );
        let digest = schedule
            .due(
                at(1_260),
                LookSignals {
                    body_hash: Some(7),
                    // Nothing for the default `idle-return-mins` (20), then the user is back.
                    last_activity_at: Some(at(1_260)),
                    ..Default::default()
                },
            )
            .expect("coming back is the moment to speak");
        assert_eq!(digest.reason, LookReason::IdleReturn);
    }

    #[test]
    fn staying_away_is_not_a_return_at_every_check() {
        let mut schedule = JudgeSchedule::new(&rules(3_600, 6));
        schedule.due(
            at(0),
            LookSignals {
                body_hash: Some(7),
                last_activity_at: Some(at(0)),
                ..Default::default()
            },
        );
        // The same activity time across checks means the user has not come back.
        for now in [1_260u64, 2_000, 2_600] {
            assert!(
                schedule
                    .due(
                        at(now),
                        LookSignals {
                            body_hash: Some(7),
                            last_activity_at: Some(at(0)),
                            ..Default::default()
                        }
                    )
                    .is_none(),
                "idle at {now} is not a return"
            );
        }
    }

    #[test]
    fn a_shorter_idle_threshold_brings_the_return_sooner() {
        let mut rules = rules(3_600, 6);
        rules.idle_return_mins = 10;
        let mut schedule = JudgeSchedule::new(&rules);
        schedule.due(
            at(0),
            LookSignals {
                body_hash: Some(7),
                last_activity_at: Some(at(0)),
                ..Default::default()
            },
        );
        let digest = schedule
            .due(
                at(660),
                LookSignals {
                    body_hash: Some(7),
                    last_activity_at: Some(at(630)),
                    ..Default::default()
                },
            )
            .expect("ten quiet minutes are enough");
        assert_eq!(digest.reason, LookReason::IdleReturn);
    }

    #[test]
    fn a_first_read_after_an_unreadable_start_becomes_the_baseline() {
        let mut schedule = JudgeSchedule::new(&rules(3_600, 6));
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: None,
                        ..Default::default()
                    }
                )
                .is_none()
        );
        assert!(
            schedule
                .due(
                    at(60),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none(),
            "the first readable body is a baseline, not a change"
        );
        let digest = schedule
            .due(
                at(120),
                LookSignals {
                    body_hash: Some(8),
                    ..Default::default()
                },
            )
            .expect("a later body differs from the adopted baseline");
        assert_eq!(digest.reason, LookReason::ContentChanged);
    }

    #[test]
    fn an_idle_return_inside_a_cost_gap_is_carried_by_the_next_look() {
        let mut rules = rules(3_600, 6);
        rules.idle_return_mins = 5;
        let mut schedule = JudgeSchedule::new(&rules);
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        last_activity_at: Some(at(0)),
                        ..Default::default()
                    }
                )
                .is_none()
        );
        assert!(
            schedule
                .due(
                    at(60),
                    LookSignals {
                        body_hash: Some(8),
                        last_activity_at: Some(at(0)),
                        ..Default::default()
                    }
                )
                .is_some(),
            "the first look runs; its body baseline is 8"
        );
        assert!(
            schedule
                .due(
                    at(300),
                    LookSignals {
                        body_hash: Some(8),
                        // Five quiet minutes, then the user is back at 300 ...
                        last_activity_at: Some(at(300)),
                        ..Default::default()
                    }
                )
                .is_none(),
            "the return lands inside the ten-minute gap"
        );
        let digest = schedule
            .due(
                at(700),
                LookSignals {
                    body_hash: Some(8),
                    ..Default::default()
                },
            )
            .expect("the return is not lost to the gate");
        assert_eq!(digest.reason, LookReason::IdleReturn);
        assert!(digest.idle_return);
        assert_eq!(digest.since, at(60), "the interval covers the return");
        assert!(
            digest.events.is_empty(),
            "the return is the only fact to carry"
        );
        assert!(
            schedule
                .due(
                    at(1_300),
                    LookSignals {
                        body_hash: Some(8),
                        ..Default::default()
                    }
                )
                .is_none(),
            "the latched return is cleared by the look that carried it"
        );
    }

    #[test]
    fn the_cost_gates_bound_early_triggers_too() {
        let mut schedule = JudgeSchedule::new(&rules(3_600, 6));
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none()
        );
        assert!(
            schedule
                .due(
                    at(60),
                    LookSignals {
                        body_hash: Some(8),
                        ..Default::default()
                    }
                )
                .is_some()
        );
        assert!(
            schedule
                .due(
                    at(599),
                    LookSignals {
                        body_hash: Some(9),
                        ..Default::default()
                    }
                )
                .is_none(),
            "a second look inside ten minutes is refused even for a new body"
        );
        assert!(
            schedule
                .due(
                    at(660),
                    LookSignals {
                        body_hash: Some(9),
                        ..Default::default()
                    }
                )
                .is_some(),
            "the same change is due once the gap allows it"
        );
    }

    #[test]
    fn zero_calls_per_hour_never_fires() {
        let mut schedule = JudgeSchedule::new(&rules(900, 0));
        assert!(
            schedule
                .due(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_none()
        );
        assert!(
            schedule
                .due(
                    at(900),
                    LookSignals {
                        events: &[focus_at(899, "Safari", "Paper")],
                        body_hash: Some(8),
                        ..Default::default()
                    }
                )
                .is_none()
        );
    }
}
