//! When the proactive look runs (context supply v2 §4.1, step S6-1).
//!
//! The schedule decides only *when* to spend a look and whether the interval is empty. What to
//! say is the model's call (spec §4.1.1): the output is `Option<Digest>`, never a `bool`, so no
//! local value judgment can creep into the signature.
//!
//! The one trigger is the interval: a look is due once `look-every-secs` has passed. The cost
//! gates still apply — [`MIN_LOOK_GAP`] between looks and `max-calls-per-hour` in a rolling hour —
//! and the one local suppression is the empty update: no events and the same body hash since the
//! last look carries nothing, so sending it would buy a "nothing changed" (spec §4.1.1). #417
//! removed the bring-forward triggers (`Dwell`, `SwitchBurst`, `ContentChanged`, `IdleReturn`);
//! an early look told the model the same interval earlier, never more.
//!
//! The interval's facts stay in the event ring (0 tokens); [`Digest`] is the narrow projection
//! the judge call will carry. S6-2 fills it with episodes, spans, delta and history.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime};

use contracts::AttentionEvent;
use rules::ProactiveRules;
use serde::{Deserialize, Serialize};

/// The six-per-hour hard cap as a spacing, for rules that do not set a tighter one. The cap's
/// real ceiling is `max-calls-per-hour`, checked over a rolling hour below.
pub const MIN_LOOK_GAP: Duration = Duration::from_secs(600);

/// Why the schedule did not produce a due interval (R1). The distinction is diagnostic only:
/// every variant leaves the interval open exactly as before, but "the look was not due" is not
/// an answer to "why was the cat silent" until the specific gate is named.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotDueReason {
    /// The first check only starts the clock; there is no interval yet.
    FirstCheck,
    /// The previous look is still inside [`MIN_LOOK_GAP`] (or the tighter spacing).
    MinGap,
    /// The schedule's own rolling-hour call cap is spent.
    HourlyCallCap,
    /// The interval has not reached `look-every-secs` yet.
    IntervalNotElapsed,
    /// The interval carried no event and no body change: nothing to send.
    EmptyUpdate,
}

/// What the caller observed at this check.
#[derive(Debug, Clone, Copy, Default)]
pub struct LookSignals<'a> {
    /// The event ring's entries, oldest first. The schedule keeps only those inside its interval.
    pub events: &'a [AttentionEvent],
    /// The focused target's body hash, when a body was read. `None` means no body to compare.
    pub body_hash: Option<u64>,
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
}

/// The timer state: when the interval began, when the last look ran, and the baseline the body
/// hash is compared against.
#[derive(Debug, Clone)]
pub struct JudgeSchedule {
    look_every: Duration,
    min_gap: Duration,
    max_calls_per_hour: usize,
    /// The interval's start. `None` until the first check; the first check only starts the clock.
    since: Option<SystemTime>,
    last_look: Option<SystemTime>,
    /// The hash the last look (or the schedule's start) saw. `None` is a real value: no body.
    last_body_hash: Option<u64>,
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
            since: None,
            last_look: None,
            last_body_hash: None,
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
        self.check(now, signals).ok()
    }

    /// [`Self::due`], naming why no interval was produced. The state changes are the same on
    /// every path; the reason exists only so a caller can record which gate answered (R1).
    pub fn check(
        &mut self,
        now: SystemTime,
        signals: LookSignals<'_>,
    ) -> Result<Digest, NotDueReason> {
        let Some(since) = self.since else {
            self.since = Some(now);
            self.last_body_hash = signals.body_hash;
            return Err(NotDueReason::FirstCheck);
        };
        self.prune_calls(now);

        // A first readable body becomes the baseline even when the look is suppressed: the
        // `None -> Some` transition is not a change, but comparing later bodies against `None`
        // would hide every later change for the session. The read that produced it is kept.
        if self.last_body_hash.is_none() {
            self.last_body_hash = signals.body_hash;
        }

        // The cost gates: spacing and the rolling-hour cap. Neither is a judgment.
        if self
            .last_look
            .is_some_and(|last| now.duration_since(last).unwrap_or_default() < self.min_gap)
        {
            return Err(NotDueReason::MinGap);
        }
        if self.calls.len() >= self.max_calls_per_hour {
            return Err(NotDueReason::HourlyCallCap);
        }

        let interval_due = now.duration_since(since).unwrap_or_default() >= self.look_every;
        if !interval_due {
            return Err(NotDueReason::IntervalNotElapsed);
        }
        let events: Vec<AttentionEvent> = signals
            .events
            .iter()
            .filter(|event| event.at > since && event.at <= now)
            .cloned()
            .collect();
        // The digest carries a switch exactly at `since` in addition: the previous digest ends
        // there and cannot render a zero-length segment, so this is where it names the opening
        // target. The empty check above uses `events`, so the boundary switch never counts as
        // new activity; it has no click/scroll counts of its own to double count.
        let digest_events: Vec<AttentionEvent> = signals
            .events
            .iter()
            .filter(|event| {
                event.at <= now
                    && (event.at > since
                        || (event.at == since
                            && matches!(
                                &event.kind,
                                contracts::AttentionEventKind::FocusChanged { .. }
                            )))
            })
            .cloned()
            .collect();
        // `None` is "no body to compare", not a hash value: a failed read must not look like a
        // change, and it keeps the last known hash as the baseline.
        let body_changed =
            matches!((self.last_body_hash, signals.body_hash), (Some(a), Some(b)) if a != b);
        // The empty update: nothing happened and the body is the one last seen. The interval
        // stays open, so the next change carries the whole stretch.
        if events.is_empty() && !body_changed {
            return Err(NotDueReason::EmptyUpdate);
        }

        self.since = Some(now);
        self.last_look = Some(now);
        // Keep the last known hash across a failed read: a temporary None is not a baseline.
        if signals.body_hash.is_some() {
            self.last_body_hash = signals.body_hash;
        }
        self.calls.push_back(now);
        Ok(Digest {
            at: now,
            since,
            events: digest_events,
            body_hash: signals.body_hash,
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

    /// #417: a new body or a burst of switches no longer brings the look forward; the interval
    /// alone decides, and the same change is carried when it runs out.
    #[test]
    fn a_change_waits_for_the_interval() {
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
                        events: &[focus_at(60, "Safari", "Paper")],
                    }
                )
                .is_none(),
            "an early change does not spend a look"
        );
        let digest = schedule
            .due(
                at(3_600),
                LookSignals {
                    body_hash: Some(8),
                    events: &[focus_at(60, "Safari", "Paper")],
                },
            )
            .expect("the interval carries the change");
        assert_eq!(digest.since, at(0));
        assert_eq!(digest.body_hash, Some(8));
        assert_eq!(digest.events.len(), 1, "the early event is still carried");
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
                },
            )
            .expect("an event after a quiet stretch is due");
        assert_eq!(digest.since, at(0), "the stretch is covered from the start");
        assert_eq!(digest.events, vec![event]);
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
    fn an_unreadable_body_is_not_a_change() {
        let mut schedule = JudgeSchedule::new(&rules(600, 6));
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
            "a failed read is not a change, and the interval has not run out"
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
                at(600),
                LookSignals {
                    body_hash: Some(8),
                    ..Default::default()
                },
            )
            .expect("the interval carries the different body");
        assert_eq!(digest.body_hash, Some(8));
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
    fn a_first_read_after_an_unreadable_start_becomes_the_baseline() {
        let mut schedule = JudgeSchedule::new(&rules(600, 6));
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
                at(600),
                LookSignals {
                    body_hash: Some(8),
                    ..Default::default()
                },
            )
            .expect("a later body differs from the adopted baseline");
        assert_eq!(digest.body_hash, Some(8));
    }

    #[test]
    fn the_cost_gates_bound_the_interval() {
        let mut schedule = JudgeSchedule::new(&rules(60, 6));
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
            "a second look inside ten minutes is refused even with a new body"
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
            "the interval is due and the gap allows it"
        );
    }

    #[test]
    fn check_names_the_first_clock_start_and_the_unelapsed_interval() {
        let mut schedule = JudgeSchedule::new(&rules(900, 6));
        assert_eq!(
            schedule.check(
                at(0),
                LookSignals {
                    body_hash: Some(7),
                    ..Default::default()
                }
            ),
            Err(NotDueReason::FirstCheck)
        );
        assert_eq!(
            schedule.check(
                at(60),
                LookSignals {
                    body_hash: Some(7),
                    ..Default::default()
                }
            ),
            Err(NotDueReason::IntervalNotElapsed)
        );
    }

    #[test]
    fn check_names_an_empty_update() {
        let mut schedule = JudgeSchedule::new(&rules(900, 6));
        assert!(
            schedule
                .check(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_err()
        );
        assert_eq!(
            schedule.check(
                at(900),
                LookSignals {
                    body_hash: Some(7),
                    ..Default::default()
                }
            ),
            Err(NotDueReason::EmptyUpdate),
            "the interval elapsed with no event and the same body"
        );
    }

    #[test]
    fn check_names_the_minimum_gap() {
        // Three calls an hour space looks twelve minutes apart; the interval is shorter, so the
        // gap is what refuses the early check.
        let mut schedule = JudgeSchedule::new(&rules(60, 3));
        assert!(
            schedule
                .check(
                    at(0),
                    LookSignals {
                        body_hash: Some(7),
                        ..Default::default()
                    }
                )
                .is_err()
        );
        assert!(
            schedule
                .check(
                    at(60),
                    LookSignals {
                        body_hash: Some(8),
                        ..Default::default()
                    }
                )
                .is_ok()
        );
        assert_eq!(
            schedule.check(
                at(1_100),
                LookSignals {
                    body_hash: Some(9),
                    ..Default::default()
                }
            ),
            Err(NotDueReason::MinGap)
        );
        assert!(
            schedule
                .check(
                    at(1_260),
                    LookSignals {
                        body_hash: Some(10),
                        ..Default::default()
                    }
                )
                .is_ok()
        );
    }

    #[test]
    fn check_names_the_rolling_hour_cap() {
        // A zero cap is the one configuration the spacing cannot hide: the schedule is built,
        // the first check starts its clock, and every later check is refused by the cap.
        let mut schedule = JudgeSchedule::new(&rules(900, 0));
        assert_eq!(
            schedule.check(
                at(0),
                LookSignals {
                    body_hash: Some(7),
                    ..Default::default()
                }
            ),
            Err(NotDueReason::FirstCheck)
        );
        assert_eq!(
            schedule.check(
                at(900),
                LookSignals {
                    body_hash: Some(8),
                    ..Default::default()
                }
            ),
            Err(NotDueReason::HourlyCallCap)
        );
    }

    /// Acceptance: switches inside one interval neither spend a look nor get lost. Thirty
    /// switches across ten minutes are carried by the interval that finally expires.
    #[test]
    fn a_long_interval_carries_every_switch_it_waited_out() {
        let mut schedule = JudgeSchedule::new(&rules(3_600, 6));
        let mut events = vec![focus_at(0, "Safari", "Paper")];
        assert_eq!(
            schedule.check(
                at(0),
                LookSignals {
                    events: &events,
                    body_hash: Some(7),
                }
            ),
            Err(NotDueReason::FirstCheck)
        );
        for i in 1..=30u64 {
            events.push(focus_at(i * 20, "Safari", "Paper"));
            assert_eq!(
                schedule.check(
                    at(i * 20),
                    LookSignals {
                        events: &events,
                        body_hash: Some(7),
                    }
                ),
                Err(NotDueReason::IntervalNotElapsed),
                "switch {i} is not a trigger"
            );
        }
        let digest = schedule
            .due(
                at(3_600),
                LookSignals {
                    events: &events,
                    body_hash: Some(7),
                },
            )
            .expect("the interval expires");
        assert_eq!(
            digest
                .events
                .iter()
                .filter(|event| event.at > at(0))
                .count(),
            30,
            "every switch is carried, not dropped as an empty update"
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
                    }
                )
                .is_none()
        );
    }
}
