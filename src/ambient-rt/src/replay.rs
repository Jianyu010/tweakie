//! Offline replay of the retained look timeline: attribute every silence and every bubble.
//!
//! [`LookDiagnostics`](crate::look_diagnostics::LookDiagnostics) keeps the lines; this module
//! reads them back after the fact. Each poll line becomes one [`LookCheck`], and the packet,
//! judge and bubble lines that followed it attach to that check. A check that surfaced names the
//! judge answer and the delivery; a check that stayed quiet names the one layer that stopped it.
//!
//! The replay is pure and offline: it takes a recorded timeline, adds no capture and calls no
//! model. The same one-day window and entry bound the ring applies are applied to a decoded file,
//! so a saved day replays as it was kept. No line carries text, a title, a URL or an app
//! identity; the workspace is a bounded kind label.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::look_diagnostics::{
    BubbleDelivery, JudgeAnswer, JudgeObservation, LookBudget, LookCounts, LookObservation,
    LookStage, LookStop, MAX_ENTRIES, PacketObservation, PollReason, RETAIN, tally,
};

/// The layer a worker stop belongs to: budget and delivery when the data or the cap stopped it,
/// the outer gate otherwise.
fn stop_layer(stop: LookStop) -> SilenceLayer {
    match stop {
        LookStop::OverBudget | LookStop::PacketOverBudget => SilenceLayer::Budget,
        LookStop::PacketExpired => SilenceLayer::Delivery,
        LookStop::JudgeUnavailable | LookStop::FrontChanged | LookStop::WorkerFailed => {
            SilenceLayer::Outer
        }
    }
}

/// The layer that stopped a check from surfacing anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SilenceLayer {
    /// A gate before the schedule answered: pause, exclusion, busy, idle, settling, no judge or
    /// stopped recording.
    Outer,
    /// The bubble gate refused the topic.
    Gate,
    /// The proactive hour's cap was spent.
    Budget,
    /// The schedule was not due, or the interval carried nothing new.
    Schedule,
    /// The judge chose silence, or the call failed.
    Judge,
    /// The answer was not delivered: unplaced, re-gated or expired.
    Delivery,
    /// The timeline ends after a due poll: no packet or judge line was recorded for it.
    Incomplete,
}

impl SilenceLayer {
    /// The short name the replay and the CLI use; never contains any captured text.
    pub fn name(self) -> &'static str {
        match self {
            Self::Outer => "outer gate",
            Self::Gate => "bubble gate",
            Self::Budget => "budget",
            Self::Schedule => "schedule",
            Self::Judge => "judge",
            Self::Delivery => "delivery",
            Self::Incomplete => "incomplete",
        }
    }
}

/// What one check did, with the stages that followed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    /// The check stopped before a look started.
    Refused(PollReason),
    /// The check was due. The stages are `None` when the timeline has no line for them.
    Look {
        packet: Option<PacketObservation>,
        judge: Option<JudgeObservation>,
        bubble: Option<BubbleDelivery>,
        /// Set when the worker gave up before the judge answered.
        stop: Option<LookStop>,
    },
}

impl CheckOutcome {
    /// The layer that kept this check quiet, or `None` when the user saw a bubble or a draft.
    pub fn silence(&self) -> Option<SilenceLayer> {
        match self {
            Self::Refused(reason) => Some(match reason {
                PollReason::NotDue(_) => SilenceLayer::Schedule,
                PollReason::Gated(_) => SilenceLayer::Gate,
                PollReason::OverBudget => SilenceLayer::Budget,
                PollReason::Paused
                | PollReason::Excluded
                | PollReason::Busy
                | PollReason::Idle
                | PollReason::Settling
                | PollReason::JudgeUnavailable
                | PollReason::RecordingOff
                | PollReason::NoInterval => SilenceLayer::Outer,
                // A due poll is represented by `Look`, not `Refused`.
                PollReason::Due => SilenceLayer::Incomplete,
            }),
            Self::Look {
                judge: None,
                stop: Some(stop),
                ..
            } => Some(stop_layer(*stop)),
            Self::Look { judge: None, .. } => Some(SilenceLayer::Incomplete),
            Self::Look {
                judge: Some(judge),
                bubble,
                ..
            } => match judge.answer {
                JudgeAnswer::Silent | JudgeAnswer::Error => Some(SilenceLayer::Judge),
                JudgeAnswer::Spoke | JudgeAnswer::Drafted => match bubble {
                    Some(BubbleDelivery::Shown | BubbleDelivery::Tray) => None,
                    Some(
                        BubbleDelivery::Unplaced | BubbleDelivery::Gated | BubbleDelivery::Expired,
                    ) => Some(SilenceLayer::Delivery),
                    None => Some(SilenceLayer::Incomplete),
                },
            },
        }
    }

    /// Whether the user saw the look's bubble or tray draft.
    pub fn surfaced(&self) -> bool {
        self.silence().is_none()
    }
}

/// One replayed check: the poll line and what followed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookCheck {
    pub at: SystemTime,
    pub workspace: Option<String>,
    pub budget: Option<LookBudget>,
    pub outcome: CheckOutcome,
}

/// Why a surfaced look was shown when it was: the due poll, the judge answer and the delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhyNow<'a> {
    pub at: SystemTime,
    pub workspace: Option<&'a str>,
    pub budget: Option<LookBudget>,
    pub judge: &'a JudgeObservation,
    pub bubble: BubbleDelivery,
}

impl LookCheck {
    /// The "why now" answer for a surfaced look; `None` for a look the user did not see.
    pub fn why_now(&self) -> Option<WhyNow<'_>> {
        let CheckOutcome::Look {
            judge: Some(judge),
            bubble: Some(bubble),
            ..
        } = &self.outcome
        else {
            return None;
        };
        matches!(bubble, BubbleDelivery::Shown | BubbleDelivery::Tray).then(|| WhyNow {
            at: self.at,
            workspace: self.workspace.as_deref(),
            budget: self.budget,
            judge,
            bubble: *bubble,
        })
    }
}

/// A replayed day: the ordered checks and their summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookReplay {
    pub checks: Vec<LookCheck>,
    pub counts: LookCounts,
    /// Silent checks by the layer that stopped them.
    pub silent: BTreeMap<SilenceLayer, u64>,
    /// Checks whose bubble or draft the user saw.
    pub surfaced: u64,
    /// Stage lines with no current check to attach to: a truncated file, or a stage whose poll
    /// fell out of the retained window. A stale settle records no stage, so it never lands here.
    pub orphan_lines: u64,
}

impl LookReplay {
    /// Replays a recorded timeline. The ring's one-day window and entry bound are applied
    /// relative to the newest line, so a decoded file replays like the ring that wrote it.
    pub fn new(observations: &[LookObservation]) -> Self {
        let observations = within_window(observations);
        let mut checks: Vec<LookCheck> = Vec::new();
        let mut orphan_lines = 0u64;
        for observation in &observations {
            match &observation.stage {
                LookStage::Poll(reason) => {
                    let outcome = if matches!(reason, PollReason::Due) {
                        CheckOutcome::Look {
                            packet: None,
                            judge: None,
                            bubble: None,
                            stop: None,
                        }
                    } else {
                        CheckOutcome::Refused(*reason)
                    };
                    checks.push(LookCheck {
                        at: observation.at,
                        workspace: observation.workspace.clone(),
                        budget: observation.budget,
                        outcome,
                    });
                }
                LookStage::Stopped(stop) => {
                    if !checks
                        .last_mut()
                        .is_some_and(|check| attach_stopped(check, *stop))
                    {
                        orphan_lines = orphan_lines.saturating_add(1);
                    }
                }
                LookStage::Packet(packet) => {
                    if !checks
                        .last_mut()
                        .is_some_and(|check| attach_packet(check, *packet))
                    {
                        orphan_lines = orphan_lines.saturating_add(1);
                    }
                }
                LookStage::Judge(judge) => {
                    if !checks
                        .last_mut()
                        .is_some_and(|check| attach_judge(check, *judge))
                    {
                        orphan_lines = orphan_lines.saturating_add(1);
                    }
                }
                LookStage::Bubble(bubble) => {
                    if !checks
                        .last_mut()
                        .is_some_and(|check| attach_bubble(check, *bubble))
                    {
                        orphan_lines = orphan_lines.saturating_add(1);
                    }
                }
            }
        }

        let mut silent = BTreeMap::new();
        let mut surfaced = 0u64;
        for check in &checks {
            match check.outcome.silence() {
                Some(layer) => *silent.entry(layer).or_insert(0) += 1,
                None => surfaced = surfaced.saturating_add(1),
            }
        }
        Self {
            checks,
            counts: tally(&observations),
            silent,
            surfaced,
            orphan_lines,
        }
    }

    /// The first and newest retained instants, for a header line.
    pub fn window(&self) -> Option<(SystemTime, SystemTime)> {
        Some((self.checks.first()?.at, self.checks.last()?.at))
    }
}

/// Attaches a packet line to its due check; false when the latest check already has one or is
/// not a look.
fn attach_packet(check: &mut LookCheck, packet: PacketObservation) -> bool {
    match &mut check.outcome {
        CheckOutcome::Look { packet: slot, .. } if slot.is_none() => {
            *slot = Some(packet);
            true
        }
        _ => false,
    }
}

/// Attaches a worker stop to its due check, unless an answer already followed it.
fn attach_stopped(check: &mut LookCheck, stop: LookStop) -> bool {
    match &mut check.outcome {
        CheckOutcome::Look {
            judge: None,
            stop: slot,
            ..
        } if slot.is_none() => {
            *slot = Some(stop);
            true
        }
        _ => false,
    }
}

fn attach_judge(check: &mut LookCheck, judge: JudgeObservation) -> bool {
    match &mut check.outcome {
        CheckOutcome::Look { judge: slot, .. } if slot.is_none() => {
            *slot = Some(judge);
            true
        }
        _ => false,
    }
}

fn attach_bubble(check: &mut LookCheck, bubble: BubbleDelivery) -> bool {
    match &mut check.outcome {
        CheckOutcome::Look { bubble: slot, .. } if slot.is_none() => {
            *slot = Some(bubble);
            true
        }
        _ => false,
    }
}

/// Keeps the newest day and at most [`MAX_ENTRIES`] lines, in input order.
fn within_window(observations: &[LookObservation]) -> Vec<LookObservation> {
    let Some(newest) = observations.iter().map(|observation| observation.at).max() else {
        return Vec::new();
    };
    let mut kept: Vec<LookObservation> = observations
        .iter()
        .filter(|observation| {
            // A backward clock is kept, like the ring keeps it: only a measurable age drops.
            newest
                .duration_since(observation.at)
                .map_or(true, |age| age < RETAIN)
        })
        .cloned()
        .collect();
    if kept.len() > MAX_ENTRIES {
        kept.drain(..kept.len() - MAX_ENTRIES);
    }
    kept
}

/// Encodes a timeline as one JSON object per line: the ring's metadata, nothing more.
pub fn encode_timeline(observations: &[LookObservation]) -> Result<String, String> {
    let mut text = String::new();
    for observation in observations {
        text.push_str(
            &serde_json::to_string(observation)
                .map_err(|error| format!("could not encode a look line: {error}"))?,
        );
        text.push('\n');
    }
    Ok(text)
}

/// Decodes a saved timeline. A malformed line fails with its number; the same one-day window
/// and entry bound the ring applies are applied relative to the newest line.
pub fn decode_timeline(text: &str) -> Result<Vec<LookObservation>, String> {
    let mut observations = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        observations.push(
            serde_json::from_str(line)
                .map_err(|error| format!("look line {}: {error}", index + 1))?,
        );
    }
    Ok(within_window(&observations))
}

/// A plain-text replay for the CLI and the evaluation record: relative times only.
pub fn render(replay: &LookReplay) -> String {
    let mut text = String::new();
    let Some((first, last)) = replay.window() else {
        text.push_str("look replay: no retained polls");
        if replay.orphan_lines > 0 {
            text.push_str(&format!(" ({} orphan lines)", replay.orphan_lines));
        }
        text.push('\n');
        return text;
    };
    let span = last.duration_since(first).unwrap_or(Duration::ZERO);
    text.push_str(&format!(
        "look replay: {} checks over {} ({} surfaced, {} silent, {} orphan lines)\n",
        replay.checks.len(),
        offset(span),
        replay.surfaced,
        replay.checks.len().saturating_sub(replay.surfaced as usize),
        replay.orphan_lines,
    ));
    let counts = replay.counts;
    text.push_str(&format!(
        "polls {}: due {}, not due {}, gated {}, over budget {}, paused {}, excluded {}, \
         busy {}, idle {}, settling {}, skipped {}\n",
        counts.polls,
        counts.due,
        counts.not_due,
        counts.gated,
        counts.over_budget,
        counts.paused,
        counts.excluded,
        counts.busy,
        counts.idle,
        counts.settling,
        counts.skipped,
    ));
    text.push_str(&format!(
        "packets {} (truncated {}), judge spoke {} drafted {} silent {} error {}, \
         bubble shown {} tray {} suppressed {}\n",
        counts.packets,
        counts.packet_truncated,
        counts.judge_spoke,
        counts.judge_drafted,
        counts.judge_silent,
        counts.judge_error,
        counts.bubble_shown,
        counts.draft_tray,
        counts.bubble_suppressed,
    ));
    for (layer, count) in &replay.silent {
        text.push_str(&format!("silent: {} {count}\n", layer.name()));
    }
    for check in &replay.checks {
        let at = offset(check.at.duration_since(first).unwrap_or(Duration::ZERO));
        let workspace = check.workspace.as_deref().unwrap_or("unknown");
        match &check.outcome {
            CheckOutcome::Refused(reason) => {
                let layer = check
                    .outcome
                    .silence()
                    .map(SilenceLayer::name)
                    .unwrap_or("silent");
                text.push_str(&format!(
                    "{at} {workspace}: {reason:?} silent: {layer}{}\n",
                    budget_text(check.budget),
                ));
            }
            CheckOutcome::Look {
                packet,
                judge,
                bubble,
                stop,
            } => {
                let mut line = format!("{at} {workspace}: due{}", budget_text(check.budget));
                if let Some(packet) = packet {
                    line.push_str(&format!(
                        ", packet {} chars {} tokens",
                        packet.chars, packet.tokens
                    ));
                    if packet.truncated {
                        line.push_str(" (truncated)");
                    }
                }
                if let Some(judge) = judge {
                    line.push_str(&format!(
                        ", judge {:?} {}ms {} tokens",
                        judge.answer, judge.latency_ms, judge.tokens
                    ));
                }
                if let Some(stop) = stop {
                    line.push_str(&format!(", stopped: {}", stop.name()));
                }
                match bubble {
                    Some(bubble) => {
                        line.push_str(&format!(", bubble {bubble:?}"));
                    }
                    None => line.push_str(", no bubble line"),
                }
                match check.outcome.silence() {
                    Some(layer) => line.push_str(&format!(" silent: {}", layer.name())),
                    None => line.push_str(" (why now)"),
                }
                text.push_str(&line);
                text.push('\n');
            }
        }
    }
    text
}

/// The per-poll budget, so a replay shows how close the hour was to its cap. Empty when the
/// poll line carried none.
fn budget_text(budget: Option<LookBudget>) -> String {
    match budget {
        Some(budget) => format!(
            ", budget {}/{} calls {}/{} tokens",
            budget.calls, budget.max_calls, budget.tokens, budget.max_tokens,
        ),
        None => String::new(),
    }
}

/// A compact offset such as `t+1h02m05s`, so no absolute clock or timezone leaks into a report.
fn offset(span: Duration) -> String {
    let secs = span.as_secs();
    if secs >= 3_600 {
        format!(
            "t+{}h{:02}m{:02}s",
            secs / 3_600,
            (secs % 3_600) / 60,
            secs % 60
        )
    } else if secs >= 60 {
        format!("t+{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("t+{secs}s")
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use crate::bubble_gate::GateDecision;
    use crate::judge_schedule::NotDueReason;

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

    fn poll(reason: PollReason, at_secs: u64, workspace: Option<&str>) -> LookObservation {
        LookObservation {
            at: at(at_secs),
            stage: LookStage::Poll(reason),
            workspace: workspace.map(str::to_owned),
            budget: Some(budget()),
        }
    }

    fn judge(answer: JudgeAnswer, at_secs: u64) -> LookObservation {
        LookObservation {
            at: at(at_secs),
            stage: LookStage::Judge(JudgeObservation {
                answer,
                latency_ms: 1_200,
                tokens: 1_700,
            }),
            workspace: None,
            budget: None,
        }
    }

    fn bubble(delivery: BubbleDelivery, at_secs: u64) -> LookObservation {
        LookObservation {
            at: at(at_secs),
            stage: LookStage::Bubble(delivery),
            workspace: None,
            budget: None,
        }
    }

    #[test]
    fn every_silence_names_one_layer() {
        let observations = vec![
            poll(PollReason::Paused, 0, None),
            poll(PollReason::Excluded, 1, None),
            poll(PollReason::Gated(GateDecision::DailyCap), 2, None),
            poll(PollReason::OverBudget, 3, None),
            poll(
                PollReason::NotDue(NotDueReason::IntervalNotElapsed),
                4,
                None,
            ),
            poll(PollReason::Busy, 5, None),
            poll(PollReason::Due, 6, Some("word")),
            judge(JudgeAnswer::Silent, 6),
            poll(PollReason::Due, 7, Some("word")),
            judge(JudgeAnswer::Error, 7),
            poll(PollReason::Due, 8, Some("word")),
            judge(JudgeAnswer::Spoke, 8),
            bubble(BubbleDelivery::Unplaced, 8),
            poll(PollReason::Due, 9, Some("word")),
            judge(JudgeAnswer::Drafted, 9),
            bubble(BubbleDelivery::Expired, 9),
            poll(PollReason::Due, 10, Some("word")),
        ];
        let replay = LookReplay::new(&observations);
        let layers: Vec<Option<SilenceLayer>> = replay
            .checks
            .iter()
            .map(|check| check.outcome.silence())
            .collect();
        assert_eq!(
            layers,
            vec![
                Some(SilenceLayer::Outer),
                Some(SilenceLayer::Outer),
                Some(SilenceLayer::Gate),
                Some(SilenceLayer::Budget),
                Some(SilenceLayer::Schedule),
                Some(SilenceLayer::Outer),
                Some(SilenceLayer::Judge),
                Some(SilenceLayer::Judge),
                Some(SilenceLayer::Delivery),
                Some(SilenceLayer::Delivery),
                Some(SilenceLayer::Incomplete),
            ]
        );
        assert_eq!(replay.surfaced, 0);
        assert_eq!(replay.silent.values().sum::<u64>(), 11);
    }

    #[test]
    fn a_surfaced_look_answers_why_now() {
        let observations = vec![
            poll(PollReason::Due, 0, Some("word")),
            judge(JudgeAnswer::Spoke, 0),
            bubble(BubbleDelivery::Shown, 0),
            poll(PollReason::Due, 600, Some("unknown")),
            judge(JudgeAnswer::Drafted, 600),
            bubble(BubbleDelivery::Tray, 600),
        ];
        let replay = LookReplay::new(&observations);
        assert_eq!(replay.surfaced, 2);
        assert_eq!(replay.checks.len(), 2);
        let first = replay.checks[0].why_now().unwrap();
        assert_eq!(first.workspace, Some("word"));
        assert_eq!(first.bubble, BubbleDelivery::Shown);
        assert_eq!(first.judge.answer, JudgeAnswer::Spoke);
        assert_eq!(first.budget, Some(budget()));
        assert_eq!(
            replay.checks[1].why_now().unwrap().bubble,
            BubbleDelivery::Tray
        );
        // A silent check has no "why now" answer.
        let silent =
            LookReplay::new(&[poll(PollReason::NotDue(NotDueReason::EmptyUpdate), 0, None)]);
        assert!(silent.checks[0].why_now().is_none());
    }

    #[test]
    fn stages_attach_to_the_check_that_produced_them() {
        let observations = vec![
            LookObservation {
                at: at(0),
                stage: LookStage::Packet(PacketObservation {
                    chars: 900,
                    tokens: 700,
                    reserved: 3_548,
                    nodes: 5,
                    hash: 9,
                    truncated: false,
                }),
                workspace: None,
                budget: None,
            },
            poll(PollReason::Due, 1, Some("word")),
            judge(JudgeAnswer::Spoke, 1),
            bubble(BubbleDelivery::Shown, 1),
        ];
        let replay = LookReplay::new(&observations);
        assert_eq!(replay.orphan_lines, 1, "the packet has no poll to join");
        assert_eq!(replay.checks.len(), 1);
        match &replay.checks[0].outcome {
            CheckOutcome::Look {
                packet,
                judge,
                bubble,
                ..
            } => {
                assert!(packet.is_none());
                assert_eq!(judge.as_ref().unwrap().answer, JudgeAnswer::Spoke);
                assert_eq!(*bubble, Some(BubbleDelivery::Shown));
            }
            CheckOutcome::Refused(_) => panic!("a due poll is a look"),
        }
    }

    #[test]
    fn the_replay_keeps_only_the_newest_day() {
        let day = 24 * 3_600;
        let observations = vec![
            poll(PollReason::Due, 0, Some("word")),
            poll(PollReason::Due, day, Some("word")),
        ];
        let replay = LookReplay::new(&observations);
        assert_eq!(replay.checks.len(), 1, "a line a day old is dropped");
        assert_eq!(replay.checks[0].at, at(day));
    }

    #[test]
    fn an_out_of_order_line_is_kept_like_the_ring_keeps_it() {
        let observations = vec![
            poll(PollReason::Due, 10_000, Some("word")),
            poll(PollReason::Due, 9_000, Some("word")),
        ];
        let replay = LookReplay::new(&observations);
        assert_eq!(replay.checks.len(), 2);
    }

    #[test]
    fn a_timeline_round_trips_through_json_lines() {
        let observations = vec![
            poll(PollReason::Due, 0, Some("word")),
            judge(JudgeAnswer::Silent, 0),
            poll(
                PollReason::Gated(GateDecision::SameTopic {
                    remaining: Duration::from_secs(60),
                }),
                60,
                None,
            ),
        ];
        let text = encode_timeline(&observations).unwrap();
        assert_eq!(text.lines().count(), 3);
        assert_eq!(decode_timeline(&text).unwrap(), observations);
    }

    #[test]
    fn a_malformed_line_fails_with_its_number() {
        let text = "{\"at\":{}}\nnot json\n";
        let error = decode_timeline(text).unwrap_err();
        assert!(error.contains("look line 1"), "{error}");
    }

    #[test]
    fn an_empty_timeline_replays_as_empty() {
        let replay = LookReplay::new(&[]);
        assert!(replay.checks.is_empty());
        assert_eq!(replay.surfaced, 0);
        assert!(replay.silent.is_empty());
        assert_eq!(render(&replay), "look replay: no retained polls\n");
    }

    #[test]
    fn a_worker_stop_is_attributed_to_its_due_check() {
        let observations = vec![
            poll(PollReason::Due, 0, Some("word")),
            LookObservation {
                at: at(0),
                stage: LookStage::Stopped(LookStop::OverBudget),
                workspace: None,
                budget: None,
            },
            poll(PollReason::Due, 600, Some("word")),
            LookObservation {
                at: at(600),
                stage: LookStage::Stopped(LookStop::PacketExpired),
                workspace: None,
                budget: None,
            },
        ];
        let replay = LookReplay::new(&observations);
        // Two polls, not a second poll line for the stop, and no phantom "incomplete".
        assert_eq!(replay.counts.polls, 2);
        assert_eq!(replay.checks.len(), 2);
        assert_eq!(
            replay.checks[0].outcome.silence(),
            Some(SilenceLayer::Budget)
        );
        assert_eq!(
            replay.checks[1].outcome.silence(),
            Some(SilenceLayer::Delivery)
        );
        let text = render(&replay);
        assert!(text.contains("stopped: budget"), "{text}");
        assert!(text.contains("stopped: packet expired"), "{text}");
        assert_eq!(replay.orphan_lines, 0);
    }

    #[test]
    fn an_orphan_only_file_reports_its_orphans() {
        let observations = vec![
            judge(JudgeAnswer::Spoke, 0),
            bubble(BubbleDelivery::Shown, 0),
            LookObservation {
                at: at(1),
                stage: LookStage::Packet(PacketObservation {
                    chars: 900,
                    tokens: 700,
                    reserved: 3_548,
                    nodes: 5,
                    hash: 9,
                    truncated: false,
                }),
                workspace: None,
                budget: None,
            },
        ];
        let replay = LookReplay::new(&observations);
        assert!(replay.checks.is_empty());
        assert_eq!(replay.orphan_lines, 3);
        assert_eq!(
            render(&replay),
            "look replay: no retained polls (3 orphan lines)\n"
        );
    }

    #[test]
    fn the_replay_renders_the_per_poll_budget() {
        let text = render(&LookReplay::new(&[poll(PollReason::Due, 0, Some("word"))]));
        assert!(text.contains("budget 1/6 calls 900/20000 tokens"), "{text}");
    }

    #[test]
    fn the_rendered_replay_carries_no_absolute_time() {
        let observations = vec![
            poll(PollReason::Due, 0, Some("word")),
            judge(JudgeAnswer::Spoke, 0),
            bubble(BubbleDelivery::Shown, 0),
            poll(PollReason::NotDue(NotDueReason::MinGap), 3_725, None),
        ];
        let text = render(&LookReplay::new(&observations));
        assert!(text.contains("t+0s word: due"));
        assert!(text.contains("(why now)"));
        assert!(text.contains("t+1h02m05s unknown: NotDue(MinGap) silent: schedule"));
        assert!(!text.contains("1970"));
    }
}
