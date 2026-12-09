//! The proactive look's retained diagnostic timeline (R1): which layer answered and why.
//!
//! "Why did the cat stay quiet?" has four possible answers, and they used to collapse into one
//! `Poll::NotDue`: the outer gates said no, the interval was not due or empty, the judge chose
//! silence, or the answer never reached a bubble. [`LookDiagnostics`] keeps one metadata line per
//! decision in a bounded ring, so a day of checks can be read back after the fact.
//!
//! Only metadata is kept: a time, the layer, its reason, and the proactive hour's budget. Never a
//! window title, URL, document name, app identity or body text. The ring is memory-only (like the
//! usage ledger's per-call detail) and retains at most [`RETAIN`] or [`MAX_ENTRIES`]; T5's offline
//! replay reads it, it does not own it.
//!
//! This module makes no decision of its own. Recording happens beside the decision that was
//! already made, so adding or dropping a line never changes whether a look runs or speaks.

use std::collections::VecDeque;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::bubble_gate::GateDecision;
use crate::judge_schedule::NotDueReason;

/// How long an observation stays in the ring.
pub const RETAIN: Duration = Duration::from_secs(24 * 60 * 60);

/// The hard entry bound, in case checks are denser than the one-day window allows.
pub const MAX_ENTRIES: usize = 20_000;

/// The proactive hour's budget when a poll ran: what it spent and what the rules allow.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LookBudget {
    pub calls: u64,
    pub tokens: u64,
    pub max_calls: u64,
    pub max_tokens: u64,
}

/// Why a check did or did not produce a due look.
///
/// `Due` is the only variant that leads to a judge call. The others name the first gate that
/// answered, including the checks the caller makes before `LookHost::poll` (switch, consent,
/// judge readiness, recorder state) so "silent" is never just an absence of records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PollReason {
    /// The schedule produced an interval.
    Due,
    /// The interval was not due, or carried nothing new.
    NotDue(NotDueReason),
    /// Capture is paused, or Secure Input / the lock screen holds the ring.
    Paused,
    /// The frontmost app is excluded from capture or could not be identified.
    Excluded,
    /// A proactive look is already in flight, or an explicit ask is being answered.
    Busy,
    /// The user has not been idle long enough for a look (typing, clicking, scrolling).
    Idle,
    /// The current workspace took focus too recently; the trailing-edge debounce is open.
    Settling,
    /// The bubble gate refused the topic (switch, consent, daily cap, same topic).
    Gated(GateDecision),
    /// The `[proactive]` call or token cap for this UTC hour is spent.
    OverBudget,
    /// No one-shot judge is connected, or the route table does not grant one.
    JudgeUnavailable,
    /// Recent-activity recording is stopped.
    RecordingOff,
    /// The recorder had no ring to read at this check.
    NoInterval,
}

/// What the judge answered for a due look.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JudgeAnswer {
    /// The verdict asked to speak and carried a non-empty line.
    Spoke,
    /// The verdict offered bounded text for the tray instead of a bubble.
    Drafted,
    /// The verdict chose silence (or carried an empty line).
    Silent,
    /// The call failed; a look's failure is silence, not a hard error.
    Error,
}

/// What happened to the text the judge returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BubbleDelivery {
    /// The surface placed the bubble and the gate still allowed its topic.
    Shown,
    /// The text went to the tray instead: a draft, or a line kept back because the user had
    /// left, the surface would not take it, or its topic was gated.
    Tray,
    /// The surface could not place the bubble and nothing was kept.
    Unplaced,
    /// The gate stopped allowing the topic while the call was in flight.
    Gated,
    /// The answer arrived after its packet expired, or for a superseded attention epoch/target.
    Expired,
}

/// The packet built for a due look, in the only terms diagnostics may keep: size, price,
/// reservation, node count, a hash and whether anything was cut. Never the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PacketObservation {
    pub chars: u64,
    pub tokens: u64,
    pub reserved: u64,
    pub nodes: u64,
    pub hash: u64,
    pub truncated: bool,
}

/// The judge's answer, with what the call cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeObservation {
    pub answer: JudgeAnswer,
    pub latency_ms: u64,
    /// The estimated input + output tokens this look charged, as the ledger counted them.
    pub tokens: u64,
}

/// One layer's answer for one moment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LookStage {
    /// `LookHost::poll` (or the caller before it) answered.
    Poll(PollReason),
    /// A due look stopped in the worker before its judge answered.
    Stopped(LookStop),
    /// The packet for a due look was built and reserved.
    Packet(PacketObservation),
    /// The judge answered a due look.
    Judge(JudgeObservation),
    /// The judge's line was released or withheld.
    Bubble(BubbleDelivery),
}

/// Why a due look stopped in the worker before the judge answered. These happen after the poll
/// said `Due`, so they are stages on that check rather than a second poll line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LookStop {
    /// No one-shot judge was connected by the time the worker started.
    JudgeUnavailable,
    /// The proactive hour could not reserve the call's tokens.
    OverBudget,
    /// The built packet exceeded the input budget and was not sent.
    PacketOverBudget,
    /// The packet's deadline passed before the call could be made.
    PacketExpired,
    /// The capture policy or the foreground app changed since the poll.
    FrontChanged,
    /// The worker thread could not be started.
    WorkerFailed,
}

impl LookStop {
    /// The short name the replay uses; never contains any captured text.
    pub fn name(self) -> &'static str {
        match self {
            Self::JudgeUnavailable => "judge unavailable",
            Self::OverBudget => "budget",
            Self::PacketOverBudget => "packet over budget",
            Self::PacketExpired => "packet expired",
            Self::FrontChanged => "front changed",
            Self::WorkerFailed => "worker failed",
        }
    }
}

/// One line in the retained timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LookObservation {
    pub at: SystemTime,
    pub stage: LookStage,
    /// The workspace kind the check was about, on poll lines: a bounded label such as "word",
    /// never the app identity or the title. `None` when the ring carried no focus event.
    pub workspace: Option<String>,
    /// The proactive hour's budget, on poll lines. Judge and bubble lines follow the poll that
    /// produced them; keeping the budget there avoids re-reading the ledger under a second lock.
    pub budget: Option<LookBudget>,
}

impl LookObservation {
    /// Whether this line was a poll that reached the schedule.
    pub fn is_due(&self) -> bool {
        matches!(self.stage, LookStage::Poll(PollReason::Due))
    }
}

/// The four layers' counts over the retained window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LookCounts {
    /// Every poll line, including the caller's pre-poll skips.
    pub polls: u64,
    /// Polls that produced a due interval.
    pub due: u64,
    /// Polls the schedule refused for any reason.
    pub not_due: u64,
    pub paused: u64,
    pub excluded: u64,
    /// Polls refused because a look was in flight or an ask was being answered.
    pub busy: u64,
    /// Polls refused because the user had not been idle long enough.
    pub idle: u64,
    /// Polls refused because the current workspace had just taken focus.
    pub settling: u64,
    /// Gate refusals on the poll line, before the judge call. A bubble the gate re-refuses
    /// while the call is in flight is counted in [`Self::bubble_suppressed`] instead.
    pub gated: u64,
    pub over_budget: u64,
    /// Pre-poll skips: no judge, recording off, or no ring.
    pub skipped: u64,
    /// Packet lines: one per look that reached a built, reserved packet.
    pub packets: u64,
    /// Packets that had to shorten a body with a marker.
    pub packet_truncated: u64,
    pub judge_spoke: u64,
    /// Verdicts that offered a tray draft instead of a bubble.
    pub judge_drafted: u64,
    pub judge_silent: u64,
    pub judge_error: u64,
    pub bubble_shown: u64,
    /// Texts the tray kept instead of showing a bubble.
    pub draft_tray: u64,
    /// Bubbles the judge wanted but the user never saw (unplaced or re-gated).
    pub bubble_suppressed: u64,
}

/// A bounded, metadata-only timeline of the proactive look's decisions.
#[derive(Debug, Clone, Default)]
pub struct LookDiagnostics {
    observations: VecDeque<LookObservation>,
}

impl LookDiagnostics {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a poll line. `budget` is the proactive hour's state at `at`; `workspace` is the
    /// bounded kind label of the check's target, when one is known.
    pub fn record_poll(
        &mut self,
        at: SystemTime,
        reason: PollReason,
        budget: LookBudget,
        workspace: Option<&str>,
    ) {
        self.push(LookObservation {
            at,
            stage: LookStage::Poll(reason),
            workspace: workspace.map(str::to_owned),
            budget: Some(budget),
        });
    }

    /// Records why a due look stopped in the worker before its judge answered.
    pub fn record_stopped(&mut self, at: SystemTime, stop: LookStop) {
        self.push(LookObservation {
            at,
            stage: LookStage::Stopped(stop),
            workspace: None,
            budget: None,
        });
    }

    /// Records the packet a due look will send.
    pub fn record_packet(&mut self, at: SystemTime, packet: PacketObservation) {
        self.push(LookObservation {
            at,
            stage: LookStage::Packet(packet),
            workspace: None,
            budget: None,
        });
    }

    /// Records the judge's answer for a due look.
    pub fn record_judge(
        &mut self,
        at: SystemTime,
        answer: JudgeAnswer,
        latency_ms: u64,
        tokens: u64,
    ) {
        self.push(LookObservation {
            at,
            stage: LookStage::Judge(JudgeObservation {
                answer,
                latency_ms,
                tokens,
            }),
            workspace: None,
            budget: None,
        });
    }

    /// Records what happened to a line the judge returned.
    pub fn record_bubble(&mut self, at: SystemTime, outcome: BubbleDelivery) {
        self.push(LookObservation {
            at,
            stage: LookStage::Bubble(outcome),
            workspace: None,
            budget: None,
        });
    }

    /// The retained timeline, oldest first, as of the last recorded line. Retention is applied
    /// on write; this view does not itself drop entries.
    pub fn observations(&self) -> &VecDeque<LookObservation> {
        &self.observations
    }

    /// The newest line, for "why was that check silent".
    pub fn last(&self) -> Option<&LookObservation> {
        self.observations.back()
    }

    /// Counts over the retained lines. Retention is applied when a line is recorded, so a reader
    /// that outlives the one-day window without a new write sees the lines as of that last write.
    pub fn counts(&self) -> LookCounts {
        tally(&self.observations)
    }

    /// Drops every retained line. The app's "clear diagnostics" action; counts empty with it.
    pub fn clear(&mut self) {
        self.observations.clear();
    }

    fn push(&mut self, observation: LookObservation) {
        let at = observation.at;
        self.observations.push_back(observation);
        // A backward clock must not empty the ring: only an age that can be measured drops a
        // line. The same convention the bubble gate uses for its quiet windows.
        while let Some(front) = self.observations.front() {
            match at.duration_since(front.at) {
                Ok(age) if age >= RETAIN => {
                    self.observations.pop_front();
                }
                _ => break,
            }
        }
        while self.observations.len() > MAX_ENTRIES {
            self.observations.pop_front();
        }
    }
}

/// The four layers' counts over any observation sequence, such as a decoded day.
pub fn tally<'a>(observations: impl IntoIterator<Item = &'a LookObservation>) -> LookCounts {
    let mut counts = LookCounts::default();
    for observation in observations {
        match &observation.stage {
            LookStage::Poll(reason) => {
                counts.polls = counts.polls.saturating_add(1);
                match reason {
                    PollReason::Due => counts.due = counts.due.saturating_add(1),
                    PollReason::NotDue(_) => counts.not_due = counts.not_due.saturating_add(1),
                    PollReason::Paused => counts.paused = counts.paused.saturating_add(1),
                    PollReason::Excluded => counts.excluded = counts.excluded.saturating_add(1),
                    PollReason::Busy => counts.busy = counts.busy.saturating_add(1),
                    PollReason::Idle => counts.idle = counts.idle.saturating_add(1),
                    PollReason::Settling => counts.settling = counts.settling.saturating_add(1),
                    PollReason::Gated(_) => counts.gated = counts.gated.saturating_add(1),
                    PollReason::OverBudget => {
                        counts.over_budget = counts.over_budget.saturating_add(1)
                    }
                    PollReason::JudgeUnavailable
                    | PollReason::RecordingOff
                    | PollReason::NoInterval => counts.skipped = counts.skipped.saturating_add(1),
                }
            }
            // A stopped due look is attributed by the replay on its poll line; it adds no poll.
            LookStage::Stopped(_) => {}
            LookStage::Packet(packet) => {
                counts.packets = counts.packets.saturating_add(1);
                if packet.truncated {
                    counts.packet_truncated = counts.packet_truncated.saturating_add(1);
                }
            }
            LookStage::Judge(judge) => match judge.answer {
                JudgeAnswer::Spoke => counts.judge_spoke = counts.judge_spoke.saturating_add(1),
                JudgeAnswer::Drafted => {
                    counts.judge_drafted = counts.judge_drafted.saturating_add(1)
                }
                JudgeAnswer::Silent => counts.judge_silent = counts.judge_silent.saturating_add(1),
                JudgeAnswer::Error => counts.judge_error = counts.judge_error.saturating_add(1),
            },
            LookStage::Bubble(BubbleDelivery::Shown) => {
                counts.bubble_shown = counts.bubble_shown.saturating_add(1)
            }
            LookStage::Bubble(BubbleDelivery::Tray) => {
                counts.draft_tray = counts.draft_tray.saturating_add(1)
            }
            LookStage::Bubble(
                BubbleDelivery::Unplaced | BubbleDelivery::Gated | BubbleDelivery::Expired,
            ) => counts.bubble_suppressed = counts.bubble_suppressed.saturating_add(1),
        }
    }
    counts
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn budget() -> LookBudget {
        LookBudget {
            calls: 1,
            tokens: 900,
            max_calls: 6,
            max_tokens: 20_000,
        }
    }

    #[test]
    fn each_layer_is_counted() {
        let mut diagnostics = LookDiagnostics::new();
        diagnostics.record_poll(at(0), PollReason::Due, budget(), None);
        diagnostics.record_judge(at(0), JudgeAnswer::Spoke, 1_500, 1_700);
        diagnostics.record_bubble(at(0), BubbleDelivery::Shown);
        diagnostics.record_poll(
            at(5),
            PollReason::NotDue(NotDueReason::EmptyUpdate),
            budget(),
            None,
        );
        diagnostics.record_poll(
            at(10),
            PollReason::Gated(GateDecision::SameTopic {
                remaining: Duration::from_secs(60),
            }),
            budget(),
            None,
        );
        diagnostics.record_poll(at(15), PollReason::OverBudget, budget(), None);
        diagnostics.record_poll(at(20), PollReason::Paused, budget(), None);
        diagnostics.record_poll(at(25), PollReason::Excluded, budget(), None);
        diagnostics.record_poll(at(27), PollReason::Busy, budget(), None);
        diagnostics.record_poll(at(28), PollReason::Idle, budget(), None);
        diagnostics.record_poll(at(29), PollReason::Settling, budget(), None);
        diagnostics.record_poll(at(30), PollReason::JudgeUnavailable, budget(), None);
        diagnostics.record_judge(at(35), JudgeAnswer::Silent, 800, 1_600);
        diagnostics.record_judge(at(40), JudgeAnswer::Error, 12, 0);
        diagnostics.record_poll(at(45), PollReason::Due, budget(), None);
        diagnostics.record_judge(at(45), JudgeAnswer::Spoke, 700, 1_500);
        diagnostics.record_bubble(at(45), BubbleDelivery::Unplaced);
        diagnostics.record_bubble(at(50), BubbleDelivery::Expired);
        diagnostics.record_judge(at(55), JudgeAnswer::Drafted, 600, 1_400);
        diagnostics.record_bubble(at(55), BubbleDelivery::Tray);

        let counts = diagnostics.counts();
        assert_eq!(counts.polls, 11);
        assert_eq!(counts.due, 2);
        assert_eq!(counts.not_due, 1);
        assert_eq!(counts.paused, 1);
        assert_eq!(counts.excluded, 1);
        assert_eq!(counts.busy, 1);
        assert_eq!(counts.idle, 1);
        assert_eq!(counts.settling, 1);
        assert_eq!(counts.gated, 1);
        assert_eq!(counts.over_budget, 1);
        assert_eq!(counts.skipped, 1);
        assert_eq!(counts.judge_spoke, 2);
        assert_eq!(counts.judge_drafted, 1);
        assert_eq!(counts.judge_silent, 1);
        assert_eq!(counts.judge_error, 1);
        assert_eq!(counts.bubble_shown, 1);
        assert_eq!(counts.draft_tray, 1);
        assert_eq!(counts.bubble_suppressed, 2);
        assert_eq!(diagnostics.observations().len(), 20);
    }

    #[test]
    fn packet_lines_count_sizes_and_truncation_without_text() {
        let mut diagnostics = LookDiagnostics::new();
        diagnostics.record_packet(
            at(0),
            PacketObservation {
                chars: 900,
                tokens: 700,
                reserved: 3_548,
                nodes: 5,
                hash: 9,
                truncated: true,
            },
        );
        diagnostics.record_packet(
            at(1),
            PacketObservation {
                chars: 100,
                tokens: 80,
                reserved: 3_548,
                nodes: 2,
                hash: 3,
                truncated: false,
            },
        );
        let counts = diagnostics.counts();
        assert_eq!((counts.packets, counts.packet_truncated), (2, 1));
    }

    #[test]
    fn the_bubble_layer_distinguishes_shown_from_suppressed() {
        let mut diagnostics = LookDiagnostics::new();
        diagnostics.record_bubble(at(0), BubbleDelivery::Shown);
        diagnostics.record_bubble(at(1), BubbleDelivery::Unplaced);
        diagnostics.record_bubble(at(2), BubbleDelivery::Gated);
        diagnostics.record_bubble(at(3), BubbleDelivery::Tray);
        let counts = diagnostics.counts();
        assert_eq!((counts.bubble_shown, counts.bubble_suppressed), (1, 2));
        assert_eq!(counts.draft_tray, 1);
    }

    #[test]
    fn the_timeline_keeps_one_day_and_drops_older_lines() {
        let mut diagnostics = LookDiagnostics::new();
        diagnostics.record_poll(at(0), PollReason::Due, budget(), None);
        diagnostics.record_poll(at(23 * 3_600), PollReason::Due, budget(), None);
        assert_eq!(diagnostics.observations().len(), 2);

        diagnostics.record_poll(at(24 * 3_600), PollReason::Due, budget(), None);
        assert_eq!(
            diagnostics.observations().len(),
            2,
            "the line from the start of the day is now exactly a day old and is dropped"
        );
        assert_eq!(diagnostics.last().unwrap().at, at(24 * 3_600));
        assert_eq!(diagnostics.counts().due, 2);
    }

    #[test]
    fn a_backward_clock_keeps_the_ring() {
        let mut diagnostics = LookDiagnostics::new();
        diagnostics.record_poll(at(10_000), PollReason::Due, budget(), None);
        diagnostics.record_poll(at(9_000), PollReason::Due, budget(), None);
        assert_eq!(diagnostics.observations().len(), 2);
        assert_eq!(diagnostics.counts().due, 2);
    }

    #[test]
    fn the_entry_bound_keeps_the_newest_lines() {
        let mut diagnostics = LookDiagnostics::new();
        for index in 0..(MAX_ENTRIES + 5) {
            diagnostics.record_poll(
                at(u64::try_from(index).unwrap()),
                PollReason::Due,
                budget(),
                None,
            );
        }
        assert_eq!(diagnostics.observations().len(), MAX_ENTRIES);
        assert_eq!(diagnostics.counts().due, MAX_ENTRIES as u64);
    }

    #[test]
    fn clear_empties_the_timeline_and_its_counts() {
        let mut diagnostics = LookDiagnostics::new();
        diagnostics.record_poll(at(0), PollReason::Due, budget(), None);
        diagnostics.record_bubble(at(0), BubbleDelivery::Shown);
        diagnostics.clear();
        assert!(diagnostics.observations().is_empty());
        assert_eq!(diagnostics.counts(), LookCounts::default());
        assert!(diagnostics.last().is_none());
    }

    #[test]
    fn a_due_line_is_recognizable() {
        let mut diagnostics = LookDiagnostics::new();
        diagnostics.record_poll(at(0), PollReason::Due, budget(), None);
        diagnostics.record_poll(at(1), PollReason::Paused, budget(), None);
        assert!(diagnostics.observations()[0].is_due());
        assert!(!diagnostics.observations()[1].is_due());
    }
}
