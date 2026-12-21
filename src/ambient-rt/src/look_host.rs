//! The proactive look's host: from a due interval to a gated verdict (context supply v2 §4,
//! step S6-6).
//!
//! The pieces below it exist on their own — [`JudgeSchedule`] decides when, [`IntervalDigest`]
//! projects the interval, [`Ledger`] caps the spending, [`BubbleGate`] decides whether a remark
//! may appear, and the judge itself is an injected port. This module is the only place that
//! composes them, so "why did the cat stay quiet" has one answer instead of one per caller.
//!
//! It runs in two steps because the model call blocks for seconds: [`LookHost::poll`] is cheap
//! (schedule, gate, budget) and returns a [`Look`] when one is due; the caller makes the judge
//! call on a worker thread and hands the result to [`LookHost::settle`] with the ledger and the
//! gate. Nothing here touches the clock, the OS, or a real model: time is passed in and the
//! judge is a trait, so every path is testable with a fake.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime};

use contracts::{
    AttentionEvent, AttentionEventKind, Issue, IssueKind, TargetVersion, TextSpan, UsageMode,
    UsageOutcome, UsageRecord, UsageTrigger, Verdict,
};
use rules::ProactiveRules;

use crate::bubble_gate::{BubbleGate, GateDecision, topic_key};
use crate::digest::IntervalDigest;
use crate::judge_schedule::{JudgeSchedule, LookSignals};
use crate::ledger::{Ledger, Reservation};
use crate::look_diagnostics::{
    BubbleDelivery, JudgeAnswer, LookBudget, LookDiagnostics, LookStop, PacketObservation,
    PollReason,
};

/// How many spoken lines the judge is told it said. The spec's `said_recently` row (§4.2): the
/// last three remarks, so a repetition is recognizable without carrying the conversation.
pub const SAID_RECENTLY: usize = 3;

/// The short judge system prompt's estimated size (§4.2), counted into the hourly token bucket
/// because the ledger sees no provider usage for this call.
pub const SYSTEM_TOKENS: u64 = 150;

/// How long the user must have been idle before a look runs. Typing, clicking and scrolling are
/// exactly the moments a remark about the current page is unwelcome; a look waits them out.
pub const MIN_IDLE: Duration = Duration::from_secs(5);

/// How long a newly focused workspace must settle before it can be looked at, so a look reads the
/// target the user arrived at rather than the one they left.
pub const WORKSPACE_SETTLE: Duration = Duration::from_secs(5);

/// How old a due look's packet may be at settle. A blocked model or a stalled worker leaves an
/// answer that describes a page the user has long left; it is withheld, though still charged.
pub const LOOK_PACKET_TTL: Duration = Duration::from_secs(30);

/// The longest a look may hold the in-flight mark. Past this the worker is presumed lost and the
/// next check may run; without it one stuck call would silence every later look.
pub const MAX_IN_FLIGHT: Duration = Duration::from_secs(120);

/// One structured one-shot call, as the host needs it. The UI implements this over
/// `inference::judge`; tests implement it with canned verdicts. The prompt is plain data, so the
/// port has no dependency on the inference crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JudgePrompt {
    /// The rendered interval digest (§4.2).
    pub digest: String,
    /// The last remarks, oldest first.
    pub said_recently: Vec<String>,
}

/// The judge port. A caller's error is an [`Issue`], never a panic: a failed look is silence.
pub trait Judge {
    fn judge(&self, prompt: &JudgePrompt) -> Result<Verdict, Issue>;

    /// The provider/model id, for the usage record (a name, never a prompt).
    fn model(&self) -> Option<String> {
        None
    }
}

/// What the caller observed at one check.
#[derive(Debug, Clone, Copy)]
pub struct LookInput<'a> {
    pub now: SystemTime,
    pub signals: LookSignals<'a>,
    /// The text ring's excerpts, newest last (the clip's `spans`).
    pub spans: &'a [TextSpan],
    /// The recorder's own oldest event instant (`Recorder::ring_since`).
    pub ring_since: SystemTime,
    /// The live `[proactive]` rules: the ledger caps are the table's, not the ledger's constants.
    pub rules: &'a ProactiveRules,
    /// Capture pause, Secure Input or the lock screen: nothing is judged from a paused ring.
    pub paused: bool,
    /// Whether the frontmost app may be captured. An excluded app is never read, so its prior
    /// context is not a reason to look either.
    pub allowed: bool,
    /// The session's idle time; `None` when the platform cannot report it, which is no signal
    /// rather than "active". Below [`MIN_IDLE`] the user is mid-action and the look waits.
    pub idle: Option<Duration>,
    /// When the current focus episode began. Too recent means the workspace is still settling.
    pub focus_since: Option<SystemTime>,
    /// An ask is running: the user is waiting on an answer and a remark would interleave.
    pub explicit_busy: bool,
    /// The attention epoch the caller observed; the look carries it so a settle after a focus
    /// switch can recognize the packet as superseded.
    pub epoch: u64,
    /// The target slice's version at poll time, when a bounded read issued one.
    pub target_version: Option<&'a TargetVersion>,
}

/// Why no look happened, or the one that may.
#[derive(Debug, Clone, PartialEq)]
pub enum Poll {
    /// The schedule is not due, or the interval carried nothing new.
    NotDue,
    Paused,
    /// The frontmost app is excluded or unidentified.
    Excluded,
    /// A look was issued and has not settled yet; one at a time.
    InFlight,
    /// An explicit ask is being answered.
    ExplicitBusy,
    /// The user is still acting; the look waits for [`MIN_IDLE`].
    Idle,
    /// The current workspace took focus less than [`WORKSPACE_SETTLE`] ago.
    Settling,
    /// The bubble gate would not let a remark through (off, consent, daily cap, same topic).
    /// Checked before the model call so a look that cannot speak spends nothing.
    Gated(GateDecision),
    /// The proactive bucket is at its call or token cap for this hour.
    OverBudget,
    /// One look is due; make the judge call and hand it to [`LookHost::settle`]. Boxed: a look
    /// carries its packet's version and reservation, which would otherwise dwarf every other
    /// variant of the result.
    Due(Box<Look>),
}

/// A due look, with everything the judge call and its record need.
#[derive(Debug, Clone, PartialEq)]
pub struct Look {
    pub at: SystemTime,
    pub topic: String,
    pub prompt: JudgePrompt,
    /// Characters of digest text the call carries, for the usage record's `body_chars`.
    pub input_chars: u64,
    /// The attention epoch the look was made under.
    pub epoch: u64,
    /// The target slice's version at poll time, when a bounded read issued one.
    pub target_version: Option<TargetVersion>,
    /// The ledger reservation the caller took before the call, released at settle. `None` until
    /// the worker has built the packet and reserved for it.
    pub reservation: Option<Reservation>,
    /// Past this instant the answer describes a page the user has left.
    pub deadline: SystemTime,
}

impl Look {
    /// Whether the answer arrived too late to be about what the user is looking at now.
    pub fn expired(&self, at: SystemTime) -> bool {
        at > self.deadline
    }
}

/// The answer and the accounts one look settles against.
pub struct Settlement<'a> {
    pub result: Result<Verdict, Issue>,
    /// The provider/model id for the usage record.
    pub model: Option<String>,
    pub latency_ms: u64,
    pub ledger: &'a mut Ledger,
    pub gate: &'a mut BubbleGate,
    /// When the answer arrived.
    pub at: SystemTime,
    /// The attention epoch at settle time. A different epoch means the user switched focus
    /// during the call, so the line is withheld.
    pub epoch: u64,
    /// The target slice's version at settle time, when the caller could read one.
    pub target_version: Option<TargetVersion>,
    /// The reservation taken before the call; settling releases it before charging, so only the
    /// actual usage counts against the hour.
    pub reservation: Option<Reservation>,
    /// Where the caller actually put the text, if anywhere. The coordinator or the arbiter may
    /// still decline the bubble (a snoozed cat, a deferral), and a remark the user never saw must
    /// not spend the daily cap, mute its topic or enter the next prompt as something already
    /// said. A look delivers once, so this names one surface at most.
    pub delivery: Delivered,
}

/// Where a settled look's text went. One look has at most one destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivered {
    /// Nothing was placed: silence, a withheld answer, or a surface that declined.
    None,
    /// One short bubble on screen.
    Bubble,
    /// Bounded text kept in the tray, anchored to the workspace it was about.
    Tray,
}

/// What one settled look did.
#[derive(Debug, Clone, PartialEq)]
pub struct LookOutcome {
    pub topic: String,
    /// The verdict, when the judge answered at all.
    pub verdict: Option<Verdict>,
    /// The bubble line, when the verdict spoke and the gate allowed it.
    pub line: Option<String>,
    /// The judge's failure, for the caller's log. A failed look is never a hard failure.
    pub issue: Option<Issue>,
}

impl LookOutcome {
    /// Whether a bubble line was released for presentation.
    pub fn spoke(&self) -> bool {
        self.line.is_some()
    }
}

/// The host state: the schedule, the last spoken lines and the retained diagnostic timeline.
/// No thread, no clock, no I/O.
#[derive(Debug, Clone)]
pub struct LookHost {
    schedule: JudgeSchedule,
    said_recently: VecDeque<String>,
    diagnostics: LookDiagnostics,
    /// When the look now in flight was issued; `None` when none is.
    in_flight_since: Option<SystemTime>,
}

impl LookHost {
    pub fn new(rules: &ProactiveRules) -> Self {
        Self {
            schedule: JudgeSchedule::new(rules),
            said_recently: VecDeque::new(),
            diagnostics: LookDiagnostics::new(),
            in_flight_since: None,
        }
    }

    /// A rule save restarts the interval clock: the new numbers are the promise, and carrying
    /// timers across a change would judge the old interval under the new rules. The spoken lines
    /// stay, because they are what the judge already said, not a timer.
    pub fn set_rules(&mut self, rules: &ProactiveRules) {
        self.schedule = JudgeSchedule::new(rules);
    }

    /// The lines the next prompt carries, oldest first.
    pub fn said_recently(&self) -> Vec<String> {
        self.said_recently.iter().cloned().collect()
    }

    /// The retained, metadata-only timeline of why each check did or did not look (R1).
    pub fn diagnostics(&self) -> &LookDiagnostics {
        &self.diagnostics
    }

    /// Drops the retained timeline; the schedule and the spoken lines are untouched.
    pub fn clear_diagnostics(&mut self) {
        self.diagnostics.clear();
    }

    /// Records a check the caller skipped before calling [`Self::poll`] (switch, consent, no
    /// judge, recording stopped, no ring). The caller owns those checks, so it must report them
    /// here for "why silent" to have an answer; this changes no state and runs no decision.
    pub fn note_skip(
        &mut self,
        now: SystemTime,
        reason: PollReason,
        ledger: &Ledger,
        rules: &ProactiveRules,
    ) {
        self.diagnostics
            .record_poll(now, reason, budget_state(ledger, now, rules), None);
    }

    /// The look will never settle (the worker skipped before making its call, or could not
    /// start): drop its in-flight mark so the next check is not refused as busy. A worker that
    /// outlived [`MAX_IN_FLIGHT`] may report after the loop recovered with a newer look; only
    /// the mark that still belongs to `look_at` is dropped.
    pub fn abandon(&mut self, look_at: SystemTime) {
        if self.in_flight_since == Some(look_at) {
            self.in_flight_since = None;
        }
    }

    /// Records why the due look stopped in the worker and drops its in-flight mark. A stale
    /// worker reporting after the loop moved on records nothing: the line would attach to a
    /// newer check. This is a stage on the due poll, not a second poll.
    pub fn stop_look(&mut self, look_at: SystemTime, stop: LookStop) {
        if self.in_flight_since == Some(look_at) {
            self.diagnostics.record_stopped(SystemTime::now(), stop);
            self.in_flight_since = None;
        }
    }

    /// Records the packet a due look is about to send, for the "what did the last look cost"
    /// line. Sizes, a hash and the reservation only; the text never reaches the timeline. A
    /// worker that outlived [`MAX_IN_FLIGHT`] may report after the loop recovered with a newer
    /// look; only a packet that still owns the in-flight mark is recorded, so it cannot be
    /// attached to the newer check. Returns whether the packet was recorded.
    pub fn note_packet(
        &mut self,
        look_at: SystemTime,
        at: SystemTime,
        packet: PacketObservation,
    ) -> bool {
        if self.in_flight_since != Some(look_at) {
            return false;
        }
        self.diagnostics.record_packet(at, packet);
        true
    }

    /// Cheap check: pause/exclusion, then the bubble gate, the hourly bucket and the schedule.
    /// The gate is consulted before the schedule so a look that cannot speak does not consume a
    /// call, and the topic is the one the bubble would be deduplicated against. Every path
    /// records its reason in the diagnostics timeline.
    pub fn poll(&mut self, ledger: &Ledger, gate: &BubbleGate, input: LookInput<'_>) -> Poll {
        let budget = budget_state(ledger, input.now, input.rules);
        let workspace = workspace_of(input.signals.events);
        if input.paused {
            self.diagnostics.record_poll(
                input.now,
                PollReason::Paused,
                budget,
                workspace.as_deref(),
            );
            return Poll::Paused;
        }
        if !input.allowed {
            self.diagnostics.record_poll(
                input.now,
                PollReason::Excluded,
                budget,
                workspace.as_deref(),
            );
            return Poll::Excluded;
        }
        if let Some(since) = self.in_flight_since {
            // A worker that dies or skips without settling would otherwise hold this mark
            // forever; past MAX_IN_FLIGHT the mark is presumed lost and the check may run. An
            // unprovable age (a backward clock step) stays busy: dropping the mark then would
            // let a second call overlap the first.
            let timed_out = input
                .now
                .duration_since(since)
                .is_ok_and(|age| age >= MAX_IN_FLIGHT);
            if !timed_out {
                self.diagnostics.record_poll(
                    input.now,
                    PollReason::Busy,
                    budget,
                    workspace.as_deref(),
                );
                return Poll::InFlight;
            }
            self.in_flight_since = None;
        }
        if input.explicit_busy {
            self.diagnostics
                .record_poll(input.now, PollReason::Busy, budget, workspace.as_deref());
            return Poll::ExplicitBusy;
        }
        // The user must have stopped acting, and the workspace must have settled: a look is
        // about what they were looking at, not what they were leaving.
        if input.idle.is_some_and(|idle| idle < MIN_IDLE) {
            self.diagnostics
                .record_poll(input.now, PollReason::Idle, budget, workspace.as_deref());
            return Poll::Idle;
        }
        if input.focus_since.is_some_and(|focus| {
            input
                .now
                .duration_since(focus)
                .is_ok_and(|age| age < WORKSPACE_SETTLE)
        }) {
            self.diagnostics.record_poll(
                input.now,
                PollReason::Settling,
                budget,
                workspace.as_deref(),
            );
            return Poll::Settling;
        }
        let topic = look_topic(input.signals.events);
        match gate.allow(input.now, &topic) {
            GateDecision::Allow => {}
            decision => {
                self.diagnostics.record_poll(
                    input.now,
                    PollReason::Gated(decision),
                    budget,
                    workspace.as_deref(),
                );
                return Poll::Gated(decision);
            }
        }
        if !within_rules_budget(ledger, input.now, input.rules) {
            self.diagnostics.record_poll(
                input.now,
                PollReason::OverBudget,
                budget,
                workspace.as_deref(),
            );
            return Poll::OverBudget;
        }
        match self.schedule.check(input.now, input.signals) {
            Err(reason) => {
                self.diagnostics.record_poll(
                    input.now,
                    PollReason::NotDue(reason),
                    budget,
                    workspace.as_deref(),
                );
                Poll::NotDue
            }
            Ok(digest) => {
                let limits = crate::digest::DigestLimits {
                    max_spans: input.rules.digest_spans_per_call,
                    span_tokens: input.rules.digest_span_tokens,
                };
                let interval = digest.digest(input.ring_since, input.spans, limits);
                self.diagnostics.record_poll(
                    input.now,
                    PollReason::Due,
                    budget,
                    workspace.as_deref(),
                );
                let look = look_from(
                    input.now,
                    interval,
                    topic,
                    &self.said_recently,
                    input.epoch,
                    input.target_version.cloned(),
                );
                self.in_flight_since = Some(input.now);
                Poll::Due(Box::new(look))
            }
        }
    }

    /// Record the judge's answer: charge the proactive bucket, and release the line through the
    /// gate only when the caller placed the bubble and the gate still allows its topic (the
    /// switch may have moved while the call was in flight). A caller that kept the text in the
    /// tray, or could not place it at all, still charges the call: the tokens were spent, but
    /// nothing was spoken. Never panics on a judge error.
    pub fn settle(&mut self, look: &Look, settlement: Settlement<'_>) -> LookOutcome {
        let Settlement {
            result,
            model,
            latency_ms,
            ledger,
            gate,
            at,
            epoch,
            target_version,
            reservation,
            delivery,
        } = settlement;
        // A worker that outlived MAX_IN_FLIGHT may settle after the loop recovered and started
        // a newer look; releasing that look's mark here would allow a third concurrent call.
        // Its answer also no longer belongs to the check the timeline now holds, so the judge
        // and bubble lines are not recorded: attaching them to the newer check would credit it
        // with an answer it never produced.
        let current = self.in_flight_since == Some(look.at);
        if current {
            self.in_flight_since = None;
        }
        let shown = delivery == Delivered::Bubble;
        let trayed = delivery == Delivered::Tray;
        if let Some(reservation) = reservation {
            ledger.release_reservation(reservation);
        }
        // The answer describes what the user was looking at when the look was issued. If the
        // packet is past its TTL, a focus switch moved the epoch, or the target slice changed,
        // the line is no longer about anything on screen and is withheld — but the tokens were
        // spent, so the call still charges.
        let superseded = epoch != look.epoch
            || look.expired(at)
            || target_moved(look.target_version.as_ref(), target_version.as_ref());
        let (verdict, candidate, judge_issue) = match result {
            Ok(verdict) => {
                let candidate = spoken_line(&verdict);
                (Some(verdict), candidate, None)
            }
            Err(issue) => (None, None, Some(issue)),
        };
        let wanted = candidate.is_some();
        let drafted = verdict.as_ref().is_some_and(|verdict| {
            crate::delivery::route(verdict) == crate::delivery::Route::Draft
        });
        // The diagnostic answer is taken before the release below mutates the gate: a line the
        // judge wanted but the user did not see is still "wanted", and why it was withheld is
        // what the timeline must keep.
        let answer = if judge_issue.is_some() {
            JudgeAnswer::Error
        } else if wanted {
            JudgeAnswer::Spoke
        } else if drafted {
            JudgeAnswer::Drafted
        } else {
            JudgeAnswer::Silent
        };
        let record = if trayed {
            Some(BubbleDelivery::Tray)
        } else if candidate.is_some() {
            Some(if superseded {
                BubbleDelivery::Expired
            } else if !shown {
                BubbleDelivery::Unplaced
            } else if gate.allow(at, &look.topic) == GateDecision::Allow {
                BubbleDelivery::Shown
            } else {
                BubbleDelivery::Gated
            })
        } else if drafted {
            // A draft the caller did not keep: the packet had already expired, or the proactive
            // switch/capture changed under the call.
            Some(if superseded {
                BubbleDelivery::Expired
            } else {
                BubbleDelivery::Unplaced
            })
        } else {
            None
        };
        // A line is released only if it still describes the current target, the UI placed it,
        // and the gate still allows this topic now; a switch turned off during the call wins
        // over the answer it bought.
        let line = match candidate {
            Some(line)
                if !superseded && shown && gate.allow(at, &look.topic) == GateDecision::Allow =>
            {
                gate.show(at, &look.topic);
                self.said_recently.push_back(line.clone());
                while self.said_recently.len() > SAID_RECENTLY {
                    self.said_recently.pop_front();
                }
                Some(line)
            }
            _ => None,
        };
        // From the user's point of view a look the gate dropped ended in silence, even though
        // the model answered; an error stays an error. A superseded answer is silence too: the
        // call succeeded and its tokens count.
        let outcome = match (&judge_issue, line.is_some()) {
            (Some(_), _) => UsageOutcome::Error,
            (None, true) => UsageOutcome::Spoke,
            (None, false) => UsageOutcome::Silent,
        };
        let (input_tokens, output_tokens) = match outcome {
            // No provider usage reaches this layer; the estimate is the probe's long-standing
            // 4-characters-per-token convention over everything the prompt carries (the digest
            // and the said-recently lines), plus the judge's short system prompt. An error spent
            // an unknown amount, so it counts no tokens, as the dialogue side does.
            UsageOutcome::Spoke | UsageOutcome::Silent => {
                let said_chars: u64 = look
                    .prompt
                    .said_recently
                    .iter()
                    .map(|line| line.chars().count() as u64)
                    .sum();
                (
                    (look.input_chars + said_chars) / 4 + SYSTEM_TOKENS,
                    verdict.as_ref().map_or(0, |verdict| {
                        // The draft is output too, even when the tray kept it rather than the
                        // bubble: the provider charged for those tokens.
                        let draft = &verdict.draft;
                        let chars = verdict.line.trim().chars().count()
                            + draft.body.trim().chars().count()
                            + draft.subject.trim().chars().count()
                            + draft.recipient.trim().chars().count()
                            + draft.context.trim().chars().count()
                            + draft.source.trim().chars().count()
                            + draft.commentary.trim().chars().count();
                        chars as u64 / 4
                    }),
                )
            }
            _ => (0, 0),
        };
        let charged = input_tokens.saturating_add(output_tokens);
        ledger.charge(UsageRecord {
            at,
            mode: UsageMode::Proactive,
            trigger: UsageTrigger::Baseline,
            model,
            input_tokens,
            output_tokens,
            cached_tokens: 0,
            images: 0,
            body_chars: look.input_chars,
            outcome,
            latency_ms,
        });
        if current {
            self.diagnostics
                .record_judge(at, answer, latency_ms, charged);
            if let Some(outcome) = record {
                self.diagnostics.record_bubble(at, outcome);
            }
        }
        let issue = judge_issue.or_else(|| {
            (superseded && wanted && delivery != Delivered::Tray).then(|| {
                Issue::new(
                    IssueKind::Downgraded,
                    "the look's answer arrived after its packet expired or the target changed; \
                     it was not shown",
                )
            })
        });
        LookOutcome {
            topic: look.topic.clone(),
            verdict,
            line,
            issue,
        }
    }
}

/// Whether the target slice moved between the look and its settle. An expected version with no
/// current one names a workspace that is gone, which is a move too. Shared with the UI worker so
/// its pre-placement check and the settle's withholding rule cannot drift apart.
pub fn target_moved(expected: Option<&TargetVersion>, current: Option<&TargetVersion>) -> bool {
    match (expected, current) {
        (None, _) => false,
        (Some(expected), Some(current)) => !expected.matches(current),
        (Some(_), None) => true,
    }
}

/// The workspace kind of the ring's newest focus event, for the timeline only. The app id
/// itself is not kept: the mapping returns a bounded label ("word") or nothing.
fn workspace_of(events: &[AttentionEvent]) -> Option<String> {
    for event in events.iter().rev() {
        if let AttentionEventKind::FocusChanged { app, .. } = &event.kind {
            return app.as_deref().and_then(crate::work_packet::workspace_kind);
        }
    }
    None
}

/// The topic a look would speak about: the newest focus change's app and title. With none in
/// the ring the gate's fallback key applies, so all looks deduplicate against each other rather
/// than against a guess.
pub fn look_topic(events: &[AttentionEvent]) -> String {
    let mut app = None;
    let mut title = None;
    for event in events.iter().rev() {
        if let AttentionEventKind::FocusChanged {
            app: event_app,
            window_title,
            ..
        } = &event.kind
        {
            app = event_app.as_deref();
            title = window_title.as_deref();
            break;
        }
    }
    topic_key(app, None, title)
}

/// When the current target took focus, from the newest focus change in the ring.
pub fn focus_started_at(events: &[AttentionEvent]) -> Option<SystemTime> {
    events.iter().rev().find_map(|event| {
        matches!(event.kind, AttentionEventKind::FocusChanged { .. }).then_some(event.at)
    })
}

/// The body hash of what the user is looking at now: the newest ring body read after this focus
/// began. `None` means no body was read for the current target, which the schedule treats as a
/// real value (no change to compare), not as a change.
pub fn current_body_hash(spans: &[TextSpan], focus_since: Option<SystemTime>) -> Option<u64> {
    spans
        .iter()
        .rev()
        .find(|span| focus_since.is_none_or(|focus| span.at >= focus))
        .map(|span| span.hash)
}

/// The proactive hour's spend and the `[proactive]` caps, for the diagnostics timeline. A cap of
/// zero is recorded as zero (the rules refuse the look before the schedule sees it).
fn budget_state(ledger: &Ledger, at: SystemTime, rules: &ProactiveRules) -> LookBudget {
    let totals = ledger.hour_totals_for(at, UsageMode::Proactive);
    LookBudget {
        calls: totals.calls,
        tokens: totals.tokens,
        max_calls: u64::try_from(rules.max_calls_per_hour).unwrap_or(u64::MAX),
        max_tokens: u64::try_from(rules.max_tokens_per_hour).unwrap_or(u64::MAX),
    }
}

/// The `[proactive]` call and token caps for the current UTC hour. The ledger keeps the shared
/// buckets; the limits are the table's, so a Settings change applies without a restart.
fn within_rules_budget(ledger: &Ledger, at: SystemTime, rules: &ProactiveRules) -> bool {
    if rules.max_calls_per_hour == 0 || rules.max_tokens_per_hour == 0 {
        return false;
    }
    let totals = ledger.hour_totals_for(at, UsageMode::Proactive);
    totals.calls < rules.max_calls_per_hour as u64
        && totals.tokens < rules.max_tokens_per_hour as u64
}

fn look_from(
    at: SystemTime,
    interval: IntervalDigest,
    topic: String,
    said_recently: &VecDeque<String>,
    epoch: u64,
    target_version: Option<TargetVersion>,
) -> Look {
    let rendered = interval.render();
    Look {
        at,
        topic,
        prompt: JudgePrompt {
            digest: rendered.clone(),
            said_recently: said_recently.iter().cloned().collect(),
        },
        input_chars: rendered.chars().count() as u64,
        epoch,
        target_version,
        reservation: None,
        deadline: at + LOOK_PACKET_TTL,
    }
}

/// A verdict's line when it speaks, trimmed and non-empty; silence otherwise. The UI uses it to
/// place the bubble before [`LookHost::settle`] learns whether the user actually saw it.
pub fn spoken_line(verdict: &Verdict) -> Option<String> {
    if !verdict.speak {
        return None;
    }
    let line = verdict.line.trim();
    (!line.is_empty()).then(|| line.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, UNIX_EPOCH};

    use contracts::{
        AttentionEventKind, BodyAnchor, DocumentId, DraftPayload, IssueKind, TargetAnchor,
        TargetHash, TargetKey, WorkspaceId,
    };
    use rules::ProactiveRules;

    use crate::judge_schedule::NotDueReason;
    use crate::ledger::hour_start;
    use crate::look_diagnostics::{JudgeObservation, LookStage};

    /// Test time inside the current UTC hour: the ledger prunes older hours when it charges, so
    /// an epoch-based fixture would lose every record.
    fn at(secs: u64) -> SystemTime {
        let hour = hour_start(SystemTime::now());
        UNIX_EPOCH + Duration::from_secs(hour + secs)
    }

    fn focus(at: SystemTime, app: &str, title: &str) -> AttentionEvent {
        AttentionEvent {
            at,
            kind: AttentionEventKind::FocusChanged {
                display: Some(1),
                display_since: Some(at),
                app: Some(app.into()),
                window_title: Some(title.into()),
            },
        }
    }

    fn click(at: SystemTime) -> AttentionEvent {
        AttentionEvent {
            at,
            kind: AttentionEventKind::Click {
                display: 1,
                x: 0.5,
                y: 0.5,
                element: None,
            },
        }
    }

    fn span(at: SystemTime, hash: u64) -> TextSpan {
        TextSpan {
            at,
            target: TargetKey {
                app_id: Some("app".into()),
                app_name: None,
                host: Some("example.com".into()),
                document: None,
            },
            text: "body".into(),
            total_chars: 4,
            anchor: BodyAnchor::Head,
            hash,
        }
    }

    fn rules() -> ProactiveRules {
        ProactiveRules {
            enabled: true,
            look_every_secs: 900,
            ..ProactiveRules::default()
        }
    }

    fn open_gate(rules: &ProactiveRules) -> BubbleGate {
        let mut gate = BubbleGate::new(rules.clone());
        gate.grant_consent();
        gate
    }

    #[derive(Default)]
    struct FakeJudge {
        calls: AtomicUsize,
        answers: Mutex<Vec<Result<Verdict, Issue>>>,
    }

    impl FakeJudge {
        fn speaking(line: &str) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                answers: Mutex::new(vec![Ok(Verdict {
                    speak: true,
                    line: line.into(),
                    why: "test".into(),
                    draft: DraftPayload::default(),
                })]),
            }
        }

        fn drafting(draft: &str) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                answers: Mutex::new(vec![Ok(Verdict {
                    speak: false,
                    line: String::new(),
                    why: "a draft is more useful later".into(),
                    draft: DraftPayload {
                        body: draft.into(),
                        ..DraftPayload::default()
                    },
                })]),
            }
        }

        fn silent() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                answers: Mutex::new(vec![Ok(Verdict {
                    speak: false,
                    line: String::new(),
                    why: "quiet".into(),
                    draft: DraftPayload::default(),
                })]),
            }
        }

        fn failing() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                answers: Mutex::new(vec![Err(Issue::new(IssueKind::Failed, "no answer"))]),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::Relaxed)
        }
    }

    impl Judge for FakeJudge {
        fn judge(&self, _prompt: &JudgePrompt) -> Result<Verdict, Issue> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let mut answers = self.answers.lock().unwrap();
            if answers.is_empty() {
                Ok(Verdict {
                    speak: false,
                    line: String::new(),
                    why: "empty".into(),
                    draft: DraftPayload::default(),
                })
            } else {
                answers.remove(0)
            }
        }

        fn model(&self) -> Option<String> {
            Some("mock-model".into())
        }
    }

    fn check<'a>(
        host: &mut LookHost,
        ledger: &Ledger,
        gate: &BubbleGate,
        rules: &'a ProactiveRules,
        now: SystemTime,
        events: &'a [AttentionEvent],
        spans: &'a [TextSpan],
    ) -> Poll {
        host.poll(
            ledger,
            gate,
            LookInput {
                now,
                signals: LookSignals {
                    events,
                    body_hash: current_body_hash(spans, focus_started_at(events)),
                },
                spans,
                ring_since: at(0),
                rules,
                paused: false,
                allowed: true,
                idle: Some(Duration::from_secs(30)),
                focus_since: None,
                explicit_busy: false,
                epoch: 1,
                target_version: None,
            },
        )
    }

    /// The newest retained diagnostic stage, for the "why was that check silent" assertions.
    fn last_stage(host: &LookHost) -> &LookStage {
        &host.diagnostics().last().expect("a retained line").stage
    }

    /// The schedule's first check only starts the clock; the second, one interval later, is due
    /// because the interval carries a click.
    fn due_look(
        host: &mut LookHost,
        ledger: &Ledger,
        gate: &BubbleGate,
        rules: &ProactiveRules,
    ) -> Look {
        let start = [focus(at(0), "com.apple.Safari", "Docs")];
        assert_eq!(
            check(host, ledger, gate, rules, at(0), &start, &[]),
            Poll::NotDue
        );
        let interval = [focus(at(0), "com.apple.Safari", "Docs"), click(at(800))];
        match check(host, ledger, gate, rules, at(900), &interval, &[]) {
            Poll::Due(look) => *look,
            other => panic!("expected a due look, got {other:?}"),
        }
    }

    #[test]
    fn a_due_look_calls_once_and_charges_only_the_proactive_bucket() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let judge = FakeJudge::speaking("you have been on this page a while");

        let look = due_look(&mut host, &ledger, &gate, &rules);
        assert!(look.prompt.said_recently.is_empty());
        assert!(look.input_chars > 0, "the rendered digest is what is sent");
        let result = judge.judge(&look.prompt);
        let outcome = host.settle(
            &look,
            Settlement {
                result,
                model: judge.model(),
                latency_ms: 12,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: look.epoch,
                target_version: look.target_version.clone(),
                reservation: None,
                at: at(901),
                delivery: Delivered::Bubble,
            },
        );

        assert_eq!(judge.calls(), 1);
        assert!(outcome.spoke());
        assert_eq!(
            outcome.line.as_deref(),
            Some("you have been on this page a while")
        );
        let proactive = ledger.hour_totals_for(at(901), UsageMode::Proactive);
        assert_eq!(proactive.calls, 1);
        assert!(proactive.tokens > SYSTEM_TOKENS, "the estimate is counted");
        let dialogue = ledger.hour_totals_for(at(901), UsageMode::Dialogue);
        assert_eq!(dialogue.calls, 0, "the ask's bucket is untouched");
        assert_eq!(
            host.said_recently(),
            vec!["you have been on this page a while"]
        );
    }

    #[test]
    fn settling_releases_the_reservation_before_it_charges() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let mut look = due_look(&mut host, &ledger, &gate, &rules);
        let reservation = ledger
            .try_reserve(at(900), UsageMode::Proactive, 3_500, 20_000)
            .expect("the hour is empty");
        look.reservation = Some(reservation);
        assert_eq!(
            ledger.reserved_tokens(hour_start(at(900)), UsageMode::Proactive),
            3_500
        );

        host.settle(
            &look,
            Settlement {
                result: Ok(Verdict {
                    speak: false,
                    line: String::new(),
                    why: "quiet".into(),
                    draft: DraftPayload::default(),
                }),
                model: None,
                latency_ms: 1,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: look.epoch,
                target_version: look.target_version.clone(),
                reservation: look.reservation,
                at: at(901),
                delivery: Delivered::Bubble,
            },
        );
        assert_eq!(
            ledger.reserved_tokens(hour_start(at(901)), UsageMode::Proactive),
            0,
            "settle gives the hold back"
        );
        assert!(
            ledger.hour_totals_for(at(901), UsageMode::Proactive).tokens > 0,
            "and charges only what was actually spent"
        );
    }

    #[test]
    fn the_next_prompt_carries_what_was_just_said() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);

        let first = due_look(&mut host, &ledger, &gate, &rules);
        host.settle(
            &first,
            Settlement {
                result: Ok(Verdict {
                    speak: true,
                    line: "first remark".into(),
                    why: "test".into(),
                    draft: DraftPayload::default(),
                }),
                model: Some("mock-model".into()),
                latency_ms: 1,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: first.epoch,
                target_version: first.target_version.clone(),
                reservation: None,
                at: at(901),
                delivery: Delivered::Bubble,
            },
        );

        // Fifteen minutes later the topic is out of its ten-minute quiet window.
        let interval = [focus(at(0), "com.apple.Safari", "Docs"), click(at(1_700))];
        let second = match check(&mut host, &ledger, &gate, &rules, at(1_800), &interval, &[]) {
            Poll::Due(look) => *look,
            other => panic!("expected a second look, got {other:?}"),
        };
        assert_eq!(second.prompt.said_recently, vec!["first remark"]);
    }

    #[test]
    fn a_bubble_the_ui_could_not_place_is_silent_and_mutes_nothing() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let judge = FakeJudge::speaking("the build finished");

        let look = due_look(&mut host, &ledger, &gate, &rules);
        let outcome = host.settle(
            &look,
            Settlement {
                result: judge.judge(&look.prompt),
                model: judge.model(),
                latency_ms: 4,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: look.epoch,
                target_version: look.target_version.clone(),
                reservation: None,
                at: at(901),
                delivery: Delivered::None,
            },
        );

        assert_eq!(judge.calls(), 1, "the model was already asked");
        assert!(!outcome.spoke(), "a remark the user did not see is silence");
        assert_eq!(outcome.line, None);
        assert!(
            host.said_recently().is_empty(),
            "nothing was said to remember"
        );
        assert_eq!(
            gate.allow(at(902), &look.topic),
            GateDecision::Allow,
            "an unplaced remark does not mute its topic"
        );
        assert_eq!(
            ledger.hour_totals_for(at(901), UsageMode::Proactive).calls,
            1,
            "the call is still charged"
        );
        assert_eq!(
            ledger.last().map(|record| record.outcome),
            Some(UsageOutcome::Silent),
            "and recorded as silent, not spoken"
        );
    }

    #[test]
    fn a_silent_verdict_is_charged_but_never_shown() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let judge = FakeJudge::silent();

        let look = due_look(&mut host, &ledger, &gate, &rules);
        let outcome = host.settle(
            &look,
            Settlement {
                result: judge.judge(&look.prompt),
                model: judge.model(),
                latency_ms: 3,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: look.epoch,
                target_version: look.target_version.clone(),
                reservation: None,
                at: at(901),
                delivery: Delivered::Bubble,
            },
        );

        assert_eq!(judge.calls(), 1);
        assert!(!outcome.spoke());
        assert_eq!(outcome.line, None);
        assert!(outcome.issue.is_none());
        let bucket = ledger.bucket(hour_start(at(901)), UsageMode::Proactive);
        assert_eq!(bucket.calls, 1);
        assert_eq!(bucket.silent, 1);
        assert!(host.said_recently().is_empty(), "silence says nothing new");
    }

    #[test]
    fn a_judge_error_is_a_charged_error_and_not_a_bubble() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let judge = FakeJudge::failing();

        let look = due_look(&mut host, &ledger, &gate, &rules);
        let outcome = host.settle(
            &look,
            Settlement {
                result: judge.judge(&look.prompt),
                model: judge.model(),
                latency_ms: 5,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: look.epoch,
                target_version: look.target_version.clone(),
                reservation: None,
                at: at(901),
                delivery: Delivered::Bubble,
            },
        );

        assert_eq!(judge.calls(), 1);
        assert!(!outcome.spoke());
        assert!(outcome.issue.is_some());
        let bucket = ledger.bucket(hour_start(at(901)), UsageMode::Proactive);
        assert_eq!(bucket.calls, 1);
        assert_eq!(bucket.errors, 1);
        assert_eq!(bucket.total_tokens(), 0, "an error counts no tokens");
        assert!(host.said_recently().is_empty());
    }

    #[test]
    fn the_switch_consent_pause_and_exclusion_all_silence_without_a_call() {
        let rules = rules();
        let start = [focus(at(0), "com.apple.Safari", "Docs")];
        let ledger = Ledger::memory();

        // The switch is off: the gate refuses before the schedule, so nothing is charged or
        // advanced.
        let off = BubbleGate::new(ProactiveRules {
            enabled: false,
            ..rules.clone()
        });
        let mut host = LookHost::new(&rules);
        assert_eq!(
            check(&mut host, &ledger, &off, &rules, at(0), &start, &[]),
            Poll::Gated(GateDecision::Off)
        );

        // The first-run prompt is unanswered.
        let unasked = BubbleGate::new(rules.clone());
        let mut host = LookHost::new(&rules);
        assert_eq!(
            check(&mut host, &ledger, &unasked, &rules, at(900), &start, &[]),
            Poll::Gated(GateDecision::Consent)
        );

        // A paused ring or an excluded frontmost app never reaches the schedule.
        let gate = open_gate(&rules);
        let mut host = LookHost::new(&rules);
        let mut paused = LookInput {
            now: at(0),
            signals: LookSignals {
                events: &start,
                body_hash: None,
            },
            spans: &[],
            ring_since: at(0),
            rules: &rules,
            paused: true,
            allowed: true,
            idle: Some(Duration::from_secs(30)),
            focus_since: None,
            explicit_busy: false,
            epoch: 1,
            target_version: None,
        };
        assert_eq!(host.poll(&ledger, &gate, paused), Poll::Paused);
        paused.paused = false;
        paused.allowed = false;
        assert_eq!(host.poll(&ledger, &gate, paused), Poll::Excluded);
    }

    #[test]
    fn the_rule_caps_stop_the_look_before_the_schedule_spends_one() {
        let rules = ProactiveRules {
            max_calls_per_hour: 6,
            max_tokens_per_hour: 20_000,
            ..rules()
        };
        let gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        for _ in 0..6 {
            ledger.charge(UsageRecord {
                at: at(900),
                mode: UsageMode::Proactive,
                trigger: UsageTrigger::Baseline,
                input_tokens: 10,
                output_tokens: 1,
                outcome: UsageOutcome::Silent,
                ..UsageRecord::default()
            });
        }
        assert_eq!(
            ledger.hour_totals_for(at(900), UsageMode::Proactive).calls,
            6
        );
        let interval = [focus(at(0), "com.apple.Safari", "Docs"), click(at(800))];
        let mut host = LookHost::new(&rules);
        assert_eq!(
            check(&mut host, &ledger, &gate, &rules, at(900), &interval, &[]),
            Poll::OverBudget
        );

        // A zero cap silences even with an empty ledger.
        let zero = ProactiveRules {
            max_calls_per_hour: 0,
            ..rules
        };
        let gate = open_gate(&zero);
        let mut host = LookHost::new(&zero);
        assert_eq!(
            check(
                &mut host,
                &Ledger::memory(),
                &gate,
                &zero,
                at(900),
                &interval,
                &[]
            ),
            Poll::OverBudget
        );
    }

    #[test]
    fn a_topic_still_in_its_quiet_window_costs_no_call() {
        let rules = ProactiveRules {
            dedup_topic_mins: 60,
            ..rules()
        };
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);

        let first = due_look(&mut host, &ledger, &gate, &rules);
        host.settle(
            &first,
            Settlement {
                result: Ok(Verdict {
                    speak: true,
                    line: "first remark".into(),
                    why: "test".into(),
                    draft: DraftPayload::default(),
                }),
                model: Some("mock-model".into()),
                latency_ms: 1,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: first.epoch,
                target_version: first.target_version.clone(),
                reservation: None,
                at: at(901),
                delivery: Delivered::Bubble,
            },
        );

        // Fifteen minutes later the same topic is still inside its one-hour quiet window.
        let interval = [focus(at(0), "com.apple.Safari", "Docs"), click(at(1_700))];
        assert!(matches!(
            check(&mut host, &ledger, &gate, &rules, at(1_800), &interval, &[]),
            Poll::Gated(GateDecision::SameTopic { .. })
        ));
        assert_eq!(
            ledger
                .hour_totals_for(at(1_800), UsageMode::Proactive)
                .calls,
            1,
            "only the first look was charged"
        );
    }

    #[test]
    fn poll_retains_the_schedule_reason() {
        let rules = rules();
        let ledger = Ledger::memory();
        let gate = open_gate(&rules);
        let mut host = LookHost::new(&rules);
        let start = [focus(at(0), "com.apple.Safari", "Docs")];

        assert_eq!(
            check(&mut host, &ledger, &gate, &rules, at(0), &start, &[]),
            Poll::NotDue
        );
        assert!(matches!(
            last_stage(&host),
            LookStage::Poll(PollReason::NotDue(NotDueReason::FirstCheck))
        ));

        assert_eq!(
            check(&mut host, &ledger, &gate, &rules, at(60), &start, &[]),
            Poll::NotDue
        );
        assert!(matches!(
            last_stage(&host),
            LookStage::Poll(PollReason::NotDue(NotDueReason::IntervalNotElapsed))
        ));

        assert_eq!(
            check(&mut host, &ledger, &gate, &rules, at(900), &start, &[]),
            Poll::NotDue
        );
        assert!(matches!(
            last_stage(&host),
            LookStage::Poll(PollReason::NotDue(NotDueReason::EmptyUpdate))
        ));

        let interval = [focus(at(0), "com.apple.Safari", "Docs"), click(at(800))];
        assert!(matches!(
            check(&mut host, &ledger, &gate, &rules, at(900), &interval, &[]),
            Poll::Due(_)
        ));
        assert!(matches!(
            last_stage(&host),
            LookStage::Poll(PollReason::Due)
        ));
        let counts = host.diagnostics().counts();
        assert_eq!((counts.polls, counts.not_due, counts.due), (4, 3, 1));
    }

    #[test]
    fn poll_retains_the_outer_gate_reasons() {
        let rules = rules();
        let ledger = Ledger::memory();
        let start = [focus(at(0), "com.apple.Safari", "Docs")];
        let mut host = LookHost::new(&rules);

        let off = BubbleGate::new(ProactiveRules {
            enabled: false,
            ..rules.clone()
        });
        assert!(matches!(
            check(&mut host, &ledger, &off, &rules, at(0), &start, &[]),
            Poll::Gated(GateDecision::Off)
        ));
        assert!(matches!(
            last_stage(&host),
            LookStage::Poll(PollReason::Gated(GateDecision::Off))
        ));

        let gate = open_gate(&rules);
        let input = |paused, allowed| LookInput {
            now: at(0),
            signals: LookSignals {
                events: &start,
                body_hash: None,
            },
            spans: &[],
            ring_since: at(0),
            rules: &rules,
            paused,
            allowed,
            idle: Some(Duration::from_secs(30)),
            focus_since: None,
            explicit_busy: false,
            epoch: 1,
            target_version: None,
        };
        assert_eq!(host.poll(&ledger, &gate, input(true, true)), Poll::Paused);
        assert!(matches!(
            last_stage(&host),
            LookStage::Poll(PollReason::Paused)
        ));
        assert_eq!(
            host.poll(&ledger, &gate, input(false, false)),
            Poll::Excluded
        );
        assert!(matches!(
            last_stage(&host),
            LookStage::Poll(PollReason::Excluded)
        ));

        let zero = ProactiveRules {
            max_calls_per_hour: 0,
            ..rules.clone()
        };
        let zero_gate = open_gate(&zero);
        let mut zero_host = LookHost::new(&zero);
        assert_eq!(
            check(
                &mut zero_host,
                &Ledger::memory(),
                &zero_gate,
                &zero,
                at(900),
                &start,
                &[]
            ),
            Poll::OverBudget
        );
        assert!(matches!(
            last_stage(&zero_host),
            LookStage::Poll(PollReason::OverBudget)
        ));
    }

    #[test]
    fn a_caller_skip_is_retained_with_the_budget() {
        let rules = rules();
        let ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        host.note_skip(at(0), PollReason::JudgeUnavailable, &ledger, &rules);

        let last = host.diagnostics().last().unwrap();
        assert!(matches!(
            &last.stage,
            LookStage::Poll(PollReason::JudgeUnavailable)
        ));
        assert_eq!(
            last.budget,
            Some(LookBudget {
                calls: 0,
                tokens: 0,
                max_calls: 6,
                max_tokens: 20_000,
            })
        );

        host.note_skip(at(1), PollReason::RecordingOff, &ledger, &rules);
        host.note_skip(at(2), PollReason::NoInterval, &ledger, &rules);
        assert_eq!(host.diagnostics().counts().skipped, 3);
        host.clear_diagnostics();
        assert!(host.diagnostics().last().is_none());
    }

    #[test]
    fn settle_retains_the_judge_and_bubble_layers() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let judge = FakeJudge::speaking("look here");

        let look = due_look(&mut host, &ledger, &gate, &rules);
        let outcome = host.settle(
            &look,
            Settlement {
                result: judge.judge(&look.prompt),
                model: judge.model(),
                latency_ms: 9,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: look.epoch,
                target_version: look.target_version.clone(),
                reservation: None,
                at: at(901),
                delivery: Delivered::Bubble,
            },
        );
        assert!(outcome.spoke());

        let observations: Vec<_> = host
            .diagnostics()
            .observations()
            .iter()
            .rev()
            .take(2)
            .collect();
        // Newest first: the bubble line follows the judge line, so observations[0] is the bubble.
        assert_eq!(
            observations[0].stage,
            LookStage::Bubble(BubbleDelivery::Shown)
        );
        match &observations[1].stage {
            LookStage::Judge(judge) => {
                assert_eq!(judge.answer, JudgeAnswer::Spoke);
                assert_eq!(judge.latency_ms, 9);
                assert!(judge.tokens > 0);
            }
            other => panic!("expected the judge layer, got {other:?}"),
        }
        assert_eq!(host.diagnostics().counts().judge_spoke, 1);
        assert_eq!(host.diagnostics().counts().bubble_shown, 1);
    }

    #[test]
    fn settle_retains_a_bubble_the_user_did_not_see() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let judge = FakeJudge::speaking("look here");

        let look = due_look(&mut host, &ledger, &gate, &rules);
        host.settle(
            &look,
            Settlement {
                result: judge.judge(&look.prompt),
                model: judge.model(),
                latency_ms: 1,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: look.epoch,
                target_version: look.target_version.clone(),
                reservation: None,
                at: at(901),
                delivery: Delivered::None,
            },
        );
        let counts = host.diagnostics().counts();
        assert_eq!((counts.judge_spoke, counts.bubble_suppressed), (1, 1));
        assert_eq!(
            last_stage(&host),
            &LookStage::Bubble(BubbleDelivery::Unplaced)
        );
    }

    #[test]
    fn settle_keeps_a_draft_in_the_tray_without_spending_the_bubble() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let judge = FakeJudge::drafting("A reply you can reuse");

        let look = due_look(&mut host, &ledger, &gate, &rules);
        let outcome = host.settle(
            &look,
            Settlement {
                result: judge.judge(&look.prompt),
                model: judge.model(),
                latency_ms: 5,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: look.epoch,
                target_version: look.target_version.clone(),
                reservation: None,
                at: at(901),
                delivery: Delivered::Tray,
            },
        );
        assert!(!outcome.spoke(), "a draft is not a bubble");
        assert_eq!(
            outcome
                .verdict
                .as_ref()
                .map(|verdict| verdict.draft.body.as_str()),
            Some("A reply you can reuse")
        );
        let counts = host.diagnostics().counts();
        assert_eq!(
            (counts.judge_drafted, counts.draft_tray, counts.bubble_shown),
            (1, 1, 0)
        );
        assert_eq!(last_stage(&host), &LookStage::Bubble(BubbleDelivery::Tray));
        assert!(
            host.said_recently().is_empty(),
            "a draft is not something the judge said"
        );
        assert_eq!(
            gate.allow(at(902), &look.topic),
            GateDecision::Allow,
            "the draft spent neither the daily cap nor the topic's quiet window"
        );
        assert!(
            ledger.hour_totals_for(at(901), UsageMode::Proactive).tokens > 0,
            "the call that produced the draft still costs"
        );
    }

    #[test]
    fn a_line_kept_in_the_tray_is_delivered_once_and_not_spoken() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let judge = FakeJudge::speaking("about the last window");

        let look = due_look(&mut host, &ledger, &gate, &rules);
        let outcome = host.settle(
            &look,
            Settlement {
                result: judge.judge(&look.prompt),
                model: judge.model(),
                latency_ms: 2,
                ledger: &mut ledger,
                gate: &mut gate,
                // The user switched while the call ran: the line belongs to the old epoch and
                // goes to the tray instead of over the new app.
                epoch: look.epoch + 1,
                target_version: look.target_version.clone(),
                reservation: None,
                at: at(901),
                delivery: Delivered::Tray,
            },
        );
        assert!(outcome.line.is_none(), "nothing was spoken");
        assert!(outcome.issue.is_none(), "a tray fallback is not a failure");
        assert!(host.said_recently().is_empty());
        let counts = host.diagnostics().counts();
        assert_eq!(
            (
                counts.judge_spoke,
                counts.draft_tray,
                counts.bubble_suppressed
            ),
            (1, 1, 0)
        );
        assert_eq!(last_stage(&host), &LookStage::Bubble(BubbleDelivery::Tray));
    }

    #[test]
    fn settle_retains_a_gate_that_closed_during_the_call() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let judge = FakeJudge::speaking("look here");

        let look = due_look(&mut host, &ledger, &gate, &rules);
        // The switch turns off while the model call is in flight.
        gate.set_enabled(false);
        host.settle(
            &look,
            Settlement {
                result: judge.judge(&look.prompt),
                model: judge.model(),
                latency_ms: 1,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: look.epoch,
                target_version: look.target_version.clone(),
                reservation: None,
                at: at(901),
                delivery: Delivered::Bubble,
            },
        );
        assert_eq!(last_stage(&host), &LookStage::Bubble(BubbleDelivery::Gated));
        assert_eq!(host.diagnostics().counts().bubble_suppressed, 1);
    }

    #[test]
    fn settle_retains_silence_and_errors_without_a_bubble_line() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);

        let look = due_look(&mut host, &ledger, &gate, &rules);
        host.settle(
            &look,
            Settlement {
                result: Ok(Verdict {
                    speak: false,
                    line: String::new(),
                    why: "quiet".into(),
                    draft: DraftPayload::default(),
                }),
                model: Some("mock-model".into()),
                latency_ms: 3,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: look.epoch,
                target_version: look.target_version.clone(),
                reservation: None,
                at: at(901),
                delivery: Delivered::Bubble,
            },
        );
        assert!(matches!(
            last_stage(&host),
            LookStage::Judge(JudgeObservation {
                answer: JudgeAnswer::Silent,
                ..
            })
        ));

        // The previous look was at 900; the interval and the ten-minute gap are both satisfied
        // at 1800, with a click inside the new interval to carry.
        let interval = [click(at(1_700))];
        let look = match check(&mut host, &ledger, &gate, &rules, at(1_800), &interval, &[]) {
            Poll::Due(look) => *look,
            other => panic!("expected a second due look, got {other:?}"),
        };
        host.settle(
            &look,
            Settlement {
                result: Err(Issue::new(IssueKind::Failed, "no answer")),
                model: None,
                latency_ms: 5,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: look.epoch,
                target_version: look.target_version.clone(),
                reservation: None,
                at: at(1_801),
                delivery: Delivered::Bubble,
            },
        );
        assert!(matches!(
            last_stage(&host),
            LookStage::Judge(JudgeObservation {
                answer: JudgeAnswer::Error,
                tokens: 0,
                ..
            })
        ));
        let counts = host.diagnostics().counts();
        assert_eq!(
            (counts.judge_silent, counts.judge_error, counts.bubble_shown),
            (1, 1, 0)
        );
    }

    #[test]
    fn helpers_read_the_focus_and_the_current_body() {
        let events = [
            focus(at(10), "com.apple.Safari", "Docs"),
            click(at(20)),
            focus(at(30), "com.apple.Notes", "Ideas"),
        ];
        assert_eq!(focus_started_at(&events), Some(at(30)));
        assert_eq!(
            look_topic(&events),
            topic_key(Some("com.apple.Notes"), None, Some("Ideas"))
        );
        let spans = [span(at(25), 1), span(at(40), 2)];
        assert_eq!(current_body_hash(&spans, Some(at(30))), Some(2));
        assert_eq!(
            current_body_hash(&spans, Some(at(45))),
            None,
            "no body was read for this focus"
        );
        assert_eq!(
            current_body_hash(&[], None),
            None,
            "an empty ring has no body"
        );
    }

    #[test]
    fn a_look_waits_for_idle_and_a_settled_workspace() {
        let rules = rules();
        let gate = open_gate(&rules);
        let ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let interval = [focus(at(0), "com.apple.Safari", "Docs"), click(at(800))];
        let base = LookInput {
            now: at(900),
            signals: LookSignals {
                events: &interval,
                body_hash: None,
            },
            spans: &[],
            ring_since: at(0),
            rules: &rules,
            paused: false,
            allowed: true,
            idle: Some(Duration::from_secs(2)),
            focus_since: None,
            explicit_busy: false,
            epoch: 1,
            target_version: None,
        };
        assert_eq!(host.poll(&ledger, &gate, base), Poll::Idle);
        assert_eq!(last_stage(&host), &LookStage::Poll(PollReason::Idle));

        let settling = LookInput {
            idle: Some(Duration::from_secs(30)),
            focus_since: Some(at(898)),
            ..base
        };
        assert_eq!(host.poll(&ledger, &gate, settling), Poll::Settling);
        assert_eq!(last_stage(&host), &LookStage::Poll(PollReason::Settling));

        // An unreadable idle time is no signal, and an old focus has settled: the schedule runs.
        let settled = LookInput {
            idle: None,
            focus_since: Some(at(100)),
            ..base
        };
        assert_eq!(host.poll(&ledger, &gate, settled), Poll::NotDue);

        let busy = LookInput {
            explicit_busy: true,
            ..base
        };
        assert_eq!(host.poll(&ledger, &gate, busy), Poll::ExplicitBusy);
        assert_eq!(last_stage(&host), &LookStage::Poll(PollReason::Busy));
    }

    #[test]
    fn a_second_look_is_refused_while_one_is_in_flight_and_a_lost_worker_is_recovered() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let interval = [focus(at(0), "com.apple.Safari", "Docs"), click(at(800))];
        let look = due_look(&mut host, &ledger, &gate, &rules);

        assert_eq!(
            check(&mut host, &ledger, &gate, &rules, at(905), &interval, &[]),
            Poll::InFlight
        );
        assert_eq!(last_stage(&host), &LookStage::Poll(PollReason::Busy));

        host.settle(
            &look,
            Settlement {
                result: Ok(Verdict {
                    speak: false,
                    line: String::new(),
                    why: "quiet".into(),
                    draft: DraftPayload::default(),
                }),
                model: None,
                latency_ms: 1,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: look.epoch,
                target_version: look.target_version.clone(),
                reservation: None,
                at: at(906),
                delivery: Delivered::Bubble,
            },
        );
        assert!(
            !matches!(
                check(&mut host, &ledger, &gate, &rules, at(907), &interval, &[]),
                Poll::InFlight
            ),
            "a settled look releases the mark"
        );

        // A worker that never settles would silence every later check; past MAX_IN_FLIGHT the
        // mark is presumed lost and the check runs again.
        let mut stuck_host = LookHost::new(&rules);
        let _stuck = due_look(&mut stuck_host, &ledger, &gate, &rules);
        assert_eq!(
            check(
                &mut stuck_host,
                &ledger,
                &gate,
                &rules,
                at(905),
                &interval,
                &[]
            ),
            Poll::InFlight
        );
        let late_secs = 900 + MAX_IN_FLIGHT.as_secs() + 1;
        assert!(!matches!(
            check(
                &mut stuck_host,
                &ledger,
                &gate,
                &rules,
                at(late_secs),
                &interval,
                &[]
            ),
            Poll::InFlight
        ));

        // A worker that skipped before its call reports it, so no timeout is spent.
        let mut host = LookHost::new(&rules);
        let look = due_look(&mut host, &ledger, &gate, &rules);
        host.abandon(look.at);
        assert!(!matches!(
            check(&mut host, &ledger, &gate, &rules, at(905), &interval, &[]),
            Poll::InFlight
        ));
    }

    #[test]
    fn a_stale_worker_does_not_release_a_newer_look() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let first = due_look(&mut host, &ledger, &gate, &rules);
        let interval = [
            focus(at(0), "com.apple.Safari", "Docs"),
            click(at(800)),
            click(at(1600)),
        ];

        // The first worker outlives its window; the check treats the mark as lost and the
        // schedule, past its minimum gap and with a fresh click, issues a second look.
        let second = match check(&mut host, &ledger, &gate, &rules, at(1900), &interval, &[]) {
            Poll::Due(look) => look,
            other => panic!("expected a recovered look, got {other:?}"),
        };

        // The stale worker reports late. Neither its abandonment nor its settlement may release
        // the newer look's mark, or a third call could overlap the second.
        host.abandon(first.at);
        assert_eq!(
            check(&mut host, &ledger, &gate, &rules, at(1950), &interval, &[]),
            Poll::InFlight
        );
        host.settle(
            &first,
            Settlement {
                result: Ok(Verdict {
                    speak: false,
                    line: String::new(),
                    draft: DraftPayload::default(),
                    why: "quiet".into(),
                }),
                model: None,
                latency_ms: 1,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: first.epoch,
                target_version: first.target_version.clone(),
                at: at(1951),
                reservation: None,
                delivery: Delivered::None,
            },
        );
        assert_eq!(
            check(&mut host, &ledger, &gate, &rules, at(1952), &interval, &[]),
            Poll::InFlight,
            "the second look is still running"
        );
        // The stale answer is not kept either: a judge line here would attach to the second
        // check in the replay and credit it with an answer it never produced.
        let counts = host.diagnostics().counts();
        assert_eq!((counts.judge_silent, counts.judge_spoke), (0, 0));

        // The second worker's own report does release it.
        host.abandon(second.at);
        assert_ne!(
            check(&mut host, &ledger, &gate, &rules, at(1953), &interval, &[]),
            Poll::InFlight
        );
    }

    #[test]
    fn a_stale_worker_cannot_attach_its_packet_to_a_newer_look() {
        let rules = rules();
        let gate = open_gate(&rules);
        let ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let first = due_look(&mut host, &ledger, &gate, &rules);
        let interval = [
            focus(at(0), "com.apple.Safari", "Docs"),
            click(at(800)),
            click(at(1600)),
        ];
        let second = match check(&mut host, &ledger, &gate, &rules, at(1900), &interval, &[]) {
            Poll::Due(look) => look,
            other => panic!("expected a recovered look, got {other:?}"),
        };

        let packet = PacketObservation {
            chars: 120,
            tokens: 40,
            reserved: 44,
            nodes: 3,
            hash: 7,
            truncated: false,
        };
        // The stale worker's packet describes the first check, not the newer one; recording it
        // would attach it to the newer check and orphan the newer worker's own packet.
        assert!(!host.note_packet(first.at, at(1950), packet));
        assert!(
            !host
                .diagnostics()
                .observations()
                .iter()
                .any(|line| matches!(line.stage, LookStage::Packet(_)))
        );

        // The newer worker's own packet is recorded.
        assert!(host.note_packet(second.at, at(1951), packet));
        assert!(matches!(
            host.diagnostics().last().map(|line| &line.stage),
            Some(LookStage::Packet(_))
        ));
    }

    #[test]
    fn a_backward_clock_does_not_release_the_in_flight_mark() {
        let rules = rules();
        let gate = open_gate(&rules);
        let ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let _look = due_look(&mut host, &ledger, &gate, &rules);
        let interval = [focus(at(0), "com.apple.Safari", "Docs"), click(at(800))];

        // The wall clock stepped back, so the age cannot be proven. The mark stays, because
        // releasing it could start a second call beside the first.
        assert_eq!(
            check(&mut host, &ledger, &gate, &rules, at(800), &interval, &[]),
            Poll::InFlight
        );
        assert_eq!(last_stage(&host), &LookStage::Poll(PollReason::Busy));
    }

    #[test]
    fn an_answer_after_the_packet_expires_is_withheld_but_charged() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let look = due_look(&mut host, &ledger, &gate, &rules);

        let outcome = host.settle(
            &look,
            Settlement {
                result: Ok(Verdict {
                    speak: true,
                    line: "a late remark".into(),
                    why: "test".into(),
                    draft: DraftPayload::default(),
                }),
                model: Some("mock-model".into()),
                latency_ms: 31_000,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: look.epoch,
                target_version: look.target_version.clone(),
                reservation: None,
                at: look.deadline + Duration::from_secs(1),
                delivery: Delivered::Bubble,
            },
        );
        assert!(!outcome.spoke());
        assert_eq!(
            outcome.issue.as_ref().map(|issue| issue.kind),
            Some(IssueKind::Downgraded)
        );
        assert_eq!(
            last_stage(&host),
            &LookStage::Bubble(BubbleDelivery::Expired)
        );
        assert!(
            ledger.hour_totals_for(at(901), UsageMode::Proactive).tokens > 0,
            "the call was spent even though the line was withheld"
        );
        assert!(host.said_recently().is_empty());
        assert_eq!(
            gate.allow(at(901), &look.topic),
            GateDecision::Allow,
            "a withheld remark does not mute its topic"
        );
    }

    #[test]
    fn a_focus_switch_during_the_call_withholds_the_line() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let look = due_look(&mut host, &ledger, &gate, &rules);

        let outcome = host.settle(
            &look,
            Settlement {
                result: Ok(Verdict {
                    speak: true,
                    line: "about the last window".into(),
                    why: "test".into(),
                    draft: DraftPayload::default(),
                }),
                model: Some("mock-model".into()),
                latency_ms: 2_000,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: look.epoch + 1,
                target_version: look.target_version.clone(),
                reservation: None,
                at: at(910),
                delivery: Delivered::Bubble,
            },
        );
        assert!(!outcome.spoke(), "the answer names a window the user left");
        assert_eq!(
            outcome.issue.as_ref().map(|issue| issue.kind),
            Some(IssueKind::Downgraded)
        );
        assert_eq!(
            last_stage(&host),
            &LookStage::Bubble(BubbleDelivery::Expired)
        );
        assert!(ledger.hour_totals_for(at(901), UsageMode::Proactive).tokens > 0);
        assert!(host.said_recently().is_empty());
    }

    /// Acceptance for the interval trigger: 30 focus switches inside a ten-minute stretch, with
    /// an interval longer than the stretch, spend no call and never reach the due state that
    /// starts the worker (the only place a body is read or a packet built). Only the interval's
    /// own expiry spends one.
    #[test]
    fn focus_switches_inside_the_interval_spend_no_call_and_start_no_worker() {
        let rules = ProactiveRules {
            look_every_secs: 1_800,
            ..rules()
        };
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let mut events = vec![focus(at(0), "com.apple.Safari", "Docs")];
        assert_eq!(
            check(&mut host, &ledger, &gate, &rules, at(0), &events, &[]),
            Poll::NotDue,
            "the first check only starts the interval"
        );

        for i in 1..=30u64 {
            let now = at(i * 20);
            events.push(focus(now, "com.apple.Safari", "Docs"));
            assert_eq!(
                check(&mut host, &ledger, &gate, &rules, now, &events, &[]),
                Poll::NotDue,
                "switch {i} does not bring the look forward"
            );
            assert_eq!(
                last_stage(&host),
                &LookStage::Poll(PollReason::NotDue(NotDueReason::IntervalNotElapsed))
            );
        }

        // The interval expires after the stretch: exactly one look, and the switches it waited
        // out are not mistaken for an empty update.
        let due = match check(&mut host, &ledger, &gate, &rules, at(1_800), &events, &[]) {
            Poll::Due(look) => look,
            other => panic!("expected the interval's look, got {other:?}"),
        };
        host.settle(
            &due,
            Settlement {
                result: Ok(Verdict {
                    speak: false,
                    line: String::new(),
                    draft: DraftPayload::default(),
                    why: "test".into(),
                }),
                model: None,
                latency_ms: 5,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: due.epoch,
                target_version: due.target_version.clone(),
                reservation: None,
                at: at(1_801),
                delivery: Delivered::None,
            },
        );
    }

    /// Acceptance for single-flight: ticks inside a look are skipped, queue nothing and do not
    /// advance the interval, and the first tick after settle follows the original schedule.
    #[test]
    fn in_flight_ticks_do_not_queue_or_advance_the_interval() {
        let rules = rules();
        let mut gate = open_gate(&rules);
        let mut ledger = Ledger::memory();
        let mut host = LookHost::new(&rules);
        let look = due_look(&mut host, &ledger, &gate, &rules);
        let interval = [focus(at(0), "com.apple.Safari", "Docs"), click(at(800))];

        // Within the packet's 30 s lifetime, so this is a normal settle, not the expired path.
        for tick in [905, 910, 915, 920] {
            assert_eq!(
                check(&mut host, &ledger, &gate, &rules, at(tick), &interval, &[]),
                Poll::InFlight,
                "a tick inside the look is skipped, not queued"
            );
        }
        assert_eq!(last_stage(&host), &LookStage::Poll(PollReason::Busy));

        host.settle(
            &look,
            Settlement {
                result: Ok(Verdict {
                    speak: false,
                    line: String::new(),
                    draft: DraftPayload::default(),
                    why: "test".into(),
                }),
                model: None,
                latency_ms: 5,
                ledger: &mut ledger,
                gate: &mut gate,
                epoch: look.epoch,
                target_version: look.target_version.clone(),
                reservation: None,
                at: at(925),
                delivery: Delivered::None,
            },
        );

        // The in-flight ticks did not move the interval's start: it still runs from the 900 s
        // look, so the tick just before the plan is early and the one at the plan is due.
        let later = [
            focus(at(0), "com.apple.Safari", "Docs"),
            click(at(800)),
            click(at(1_790)),
        ];
        assert_eq!(
            check(&mut host, &ledger, &gate, &rules, at(1_799), &later, &[]),
            Poll::NotDue
        );
        assert!(matches!(
            check(&mut host, &ledger, &gate, &rules, at(1_800), &later, &[]),
            Poll::Due(_)
        ));
    }

    #[test]
    fn a_changed_or_missing_target_is_a_move() {
        let version = |hash: &str| TargetVersion {
            workspace_id: WorkspaceId("word".into()),
            document_id: DocumentId("C:/docs/report.docx".into()),
            target_anchor: TargetAnchor("paragraph:3".into()),
            target_hash: TargetHash(hash.into()),
        };
        let current = version("h-1");
        assert!(!target_moved(None, None));
        assert!(!target_moved(None, Some(&current)));
        assert!(!target_moved(Some(&current), Some(&current)));
        assert!(target_moved(Some(&current), Some(&version("h-2"))));
        assert!(target_moved(Some(&current), None));
        assert!(
            target_moved(Some(&current), Some(&version(" "))),
            "a malformed current version is not a match"
        );
    }
}
