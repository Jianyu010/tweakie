//! Metadata-only metrics for the Word loop and the authorization cards.
//!
//! The evaluation answers "did the loop work, how slow was it, and how much did authorization
//! cost" without keeping any document text. Each content operation leaves one line: the op, how
//! it ended, its latency and — for an applied write — whether Word closed its single undo
//! record. Each authorization card leaves one line: offered, declined, granted for the
//! conversation or always.
//!
//! The ring is bounded and memory-only like the look timeline; [`LoopMetrics`] is written beside
//! decisions that already happened, so recording never changes whether an operation runs or a
//! card appears. [`summary`] turns a recorded day into the rates and percentiles the evaluation
//! reports, and the events survive a JSON-lines round trip for an offline replay.

use std::collections::VecDeque;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::look_diagnostics::{MAX_ENTRIES, RETAIN};

/// One content tool operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoopOp {
    Read,
    Propose,
    Apply,
}

/// How a content operation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpOutcome {
    /// The call produced its result: nodes, a proposal, or an applied edit.
    Ok,
    /// The workspace or the target does not support the operation.
    Unsupported,
    /// The write is waiting for the panel's authorization card.
    NeedsAuthorization,
    /// The target moved or changed since it was read; the write was not done.
    Conflict,
    /// The write was refused for a reason that is not a target change.
    NotDone,
    /// The call failed for another reason.
    Failed,
}

/// One content operation's line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpEvent {
    pub at: SystemTime,
    pub op: LoopOp,
    pub outcome: OpOutcome,
    pub latency_ms: u64,
    /// Whether the write's single undo record closed; present only for an applied write.
    pub undo_closed: Option<bool>,
}

/// Which card the panel showed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CardKind {
    /// An action's authorization card.
    Action,
    /// A content write's authorization card.
    Content,
}

/// What happened to an authorization card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CardOutcome {
    /// The card was put in front of the user.
    Offered,
    /// The user dismissed it.
    Declined,
    /// The user granted it for this conversation.
    Session,
    /// The user granted it always.
    Always,
}

/// One authorization card's line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardEvent {
    pub at: SystemTime,
    pub kind: CardKind,
    pub outcome: CardOutcome,
}

/// One line in the retained evaluation timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LoopEvent {
    Op(OpEvent),
    Card(CardEvent),
}

/// Per-operation rates and latencies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpStats {
    pub tries: u64,
    pub ok: u64,
    pub unsupported: u64,
    pub needs_authorization: u64,
    /// Target changes, kept apart from other refusals so the conflict rate is not inflated.
    pub conflict: u64,
    pub not_done: u64,
    pub failed: u64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    /// Applied writes with a closed undo record, and with an open one.
    pub undo_closed: u64,
    pub undo_open: u64,
}

impl OpStats {
    /// The share of attempts that produced their result; zero when nothing was tried.
    pub fn success_rate(&self) -> f64 {
        ratio(self.ok, self.tries)
    }
}

/// A recorded day's Word-loop and authorization summary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoopSummary {
    pub read: OpStats,
    pub propose: OpStats,
    pub apply: OpStats,
    pub cards_offered: u64,
    pub cards_declined: u64,
    pub cards_session: u64,
    pub cards_always: u64,
}

impl LoopSummary {
    /// Writes that did not land because the target changed: the conflict count.
    pub fn conflicts(&self) -> u64 {
        self.apply.conflict
    }

    /// The share of apply attempts that hit a target change; zero when nothing was applied.
    pub fn conflict_rate(&self) -> f64 {
        ratio(self.conflicts(), self.apply.tries)
    }

    /// The share of applied writes whose one undo record closed, or `None` when no apply
    /// reported it.
    pub fn undo_coverage(&self) -> Option<f64> {
        let total = self.apply.undo_closed.saturating_add(self.apply.undo_open);
        (total > 0).then(|| ratio(self.apply.undo_closed, total))
    }
}

fn ratio(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

/// A bounded, metadata-only timeline of content operations and authorization cards.
#[derive(Debug, Clone, Default)]
pub struct LoopMetrics {
    events: VecDeque<LoopEvent>,
}

impl LoopMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one content operation. `undo_closed` is `Some` only for an applied write.
    pub fn record_op(
        &mut self,
        at: SystemTime,
        op: LoopOp,
        outcome: OpOutcome,
        latency_ms: u64,
        undo_closed: Option<bool>,
    ) {
        self.push(LoopEvent::Op(OpEvent {
            at,
            op,
            outcome,
            latency_ms,
            undo_closed,
        }));
    }

    /// Records one authorization card outcome.
    pub fn record_card(&mut self, at: SystemTime, kind: CardKind, outcome: CardOutcome) {
        self.push(LoopEvent::Card(CardEvent { at, kind, outcome }));
    }

    /// The retained timeline, oldest first. Retention is applied on write.
    pub fn events(&self) -> &VecDeque<LoopEvent> {
        &self.events
    }

    /// The summary over the retained lines.
    pub fn summary(&self) -> LoopSummary {
        summary(&self.events)
    }

    /// Drops every retained line.
    pub fn clear(&mut self) {
        self.events.clear();
    }

    fn push(&mut self, event: LoopEvent) {
        let at = match &event {
            LoopEvent::Op(op) => op.at,
            LoopEvent::Card(card) => card.at,
        };
        self.events.push_back(event);
        // A backward clock must not empty the ring: only a measurable age drops a line.
        while let Some(front) = self.events.front() {
            let front_at = match front {
                LoopEvent::Op(op) => op.at,
                LoopEvent::Card(card) => card.at,
            };
            match at.duration_since(front_at) {
                Ok(age) if age >= RETAIN => {
                    self.events.pop_front();
                }
                _ => break,
            }
        }
        while self.events.len() > MAX_ENTRIES {
            self.events.pop_front();
        }
    }
}

/// Summarizes any recorded sequence, such as a decoded file.
pub fn summary<'a>(events: impl IntoIterator<Item = &'a LoopEvent>) -> LoopSummary {
    let mut latencies = (Vec::new(), Vec::new(), Vec::new());
    let mut out = LoopSummary::default();
    for event in events {
        match event {
            LoopEvent::Op(op) => {
                let stats = match op.op {
                    LoopOp::Read => &mut out.read,
                    LoopOp::Propose => &mut out.propose,
                    LoopOp::Apply => &mut out.apply,
                };
                stats.tries = stats.tries.saturating_add(1);
                match op.outcome {
                    OpOutcome::Ok => stats.ok = stats.ok.saturating_add(1),
                    OpOutcome::Unsupported => {
                        stats.unsupported = stats.unsupported.saturating_add(1)
                    }
                    OpOutcome::NeedsAuthorization => {
                        stats.needs_authorization = stats.needs_authorization.saturating_add(1)
                    }
                    OpOutcome::Conflict => stats.conflict = stats.conflict.saturating_add(1),
                    OpOutcome::NotDone => stats.not_done = stats.not_done.saturating_add(1),
                    OpOutcome::Failed => stats.failed = stats.failed.saturating_add(1),
                }
                if let Some(closed) = op.undo_closed {
                    if closed {
                        stats.undo_closed = stats.undo_closed.saturating_add(1);
                    } else {
                        stats.undo_open = stats.undo_open.saturating_add(1);
                    }
                }
                match op.op {
                    LoopOp::Read => latencies.0.push(op.latency_ms),
                    LoopOp::Propose => latencies.1.push(op.latency_ms),
                    LoopOp::Apply => latencies.2.push(op.latency_ms),
                }
            }
            LoopEvent::Card(card) => match card.outcome {
                CardOutcome::Offered => out.cards_offered = out.cards_offered.saturating_add(1),
                CardOutcome::Declined => out.cards_declined = out.cards_declined.saturating_add(1),
                CardOutcome::Session => out.cards_session = out.cards_session.saturating_add(1),
                CardOutcome::Always => out.cards_always = out.cards_always.saturating_add(1),
            },
        }
    }
    for (stats, mut values) in [
        (&mut out.read, latencies.0),
        (&mut out.propose, latencies.1),
        (&mut out.apply, latencies.2),
    ] {
        values.sort_unstable();
        stats.p50_ms = percentile(&values, 50.0);
        stats.p95_ms = percentile(&values, 95.0);
    }
    out
}

/// Nearest-rank percentile over an ascending list.
fn percentile(sorted: &[u64], percent: f64) -> u64 {
    let Some(last) = sorted.last() else {
        return 0;
    };
    let rank = ((percent / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)].min(*last)
}

/// Encodes the timeline as one JSON object per line: metadata only.
pub fn encode(events: &[LoopEvent]) -> Result<String, String> {
    let mut text = String::new();
    for event in events {
        text.push_str(
            &serde_json::to_string(event)
                .map_err(|error| format!("could not encode a loop line: {error}"))?,
        );
        text.push('\n');
    }
    Ok(text)
}

/// Decodes a saved timeline. A malformed line fails with its number; the one-day window and
/// entry bound are applied relative to the newest line.
pub fn decode(text: &str) -> Result<Vec<LoopEvent>, String> {
    let mut events = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        events.push(
            serde_json::from_str(line)
                .map_err(|error| format!("loop line {}: {error}", index + 1))?,
        );
    }
    let Some(newest) = events.iter().map(event_at).max() else {
        return Ok(Vec::new());
    };
    events.retain(|event| {
        newest
            .duration_since(event_at(event))
            .map_or(true, |age| age < RETAIN)
    });
    if events.len() > MAX_ENTRIES {
        events.drain(..events.len() - MAX_ENTRIES);
    }
    Ok(events)
}

fn event_at(event: &LoopEvent) -> SystemTime {
    match event {
        LoopEvent::Op(op) => op.at,
        LoopEvent::Card(card) => card.at,
    }
}

/// A plain-text summary for the CLI and the evaluation record.
pub fn render(summary: &LoopSummary) -> String {
    let mut text = String::new();
    for (name, stats) in [
        ("read", summary.read),
        ("propose", summary.propose),
        ("apply", summary.apply),
    ] {
        text.push_str(&format!(
            "{name}: tries {}, ok {} ({:.0}%), unsupported {}, needs authorization {}, \
             target changed {}, not done {}, failed {}; p50 {}ms p95 {}ms\n",
            stats.tries,
            stats.ok,
            stats.success_rate() * 100.0,
            stats.unsupported,
            stats.needs_authorization,
            stats.conflict,
            stats.not_done,
            stats.failed,
            stats.p50_ms,
            stats.p95_ms,
        ));
    }
    text.push_str(&format!(
        "conflicts: {} (apply target changed, {:.0}% of applies)\n",
        summary.conflicts(),
        summary.conflict_rate() * 100.0,
    ));
    match summary.undo_coverage() {
        Some(coverage) => text.push_str(&format!(
            "undo: {} closed / {} reported ({:.0}%)\n",
            summary.apply.undo_closed,
            summary
                .apply
                .undo_closed
                .saturating_add(summary.apply.undo_open),
            coverage * 100.0,
        )),
        None => text.push_str("undo: no applied write reported a record\n"),
    }
    text.push_str(&format!(
        "cards: offered {}, declined {}, session {}, always {}\n",
        summary.cards_offered, summary.cards_declined, summary.cards_session, summary.cards_always,
    ));
    text
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn op(
        secs: u64,
        op: LoopOp,
        outcome: OpOutcome,
        latency_ms: u64,
        undo: Option<bool>,
    ) -> LoopEvent {
        LoopEvent::Op(OpEvent {
            at: at(secs),
            op,
            outcome,
            latency_ms,
            undo_closed: undo,
        })
    }

    fn card(secs: u64, kind: CardKind, outcome: CardOutcome) -> LoopEvent {
        LoopEvent::Card(CardEvent {
            at: at(secs),
            kind,
            outcome,
        })
    }

    #[test]
    fn rates_and_conflicts_come_from_the_lines() {
        let events = vec![
            op(0, LoopOp::Read, OpOutcome::Ok, 10, None),
            op(1, LoopOp::Read, OpOutcome::Unsupported, 20, None),
            op(2, LoopOp::Propose, OpOutcome::Ok, 30, None),
            op(3, LoopOp::Apply, OpOutcome::Ok, 40, Some(true)),
            op(4, LoopOp::Apply, OpOutcome::Conflict, 50, None),
            op(5, LoopOp::Apply, OpOutcome::NotDone, 60, None),
            op(6, LoopOp::Apply, OpOutcome::NeedsAuthorization, 70, None),
        ];
        let summary = summary(&events);
        assert_eq!(summary.read.tries, 2);
        assert_eq!(summary.read.ok, 1);
        assert!((summary.read.success_rate() - 0.5).abs() < f64::EPSILON);
        assert_eq!(summary.apply.tries, 4);
        // Only a target change is a conflict; a refused write for another reason is not.
        assert_eq!(summary.conflicts(), 1);
        assert_eq!(summary.apply.not_done, 1);
        assert_eq!(summary.apply.needs_authorization, 1);
        assert!((summary.conflict_rate() - 0.25).abs() < 1e-9);
        assert_eq!(summary.undo_coverage(), Some(1.0));
    }

    #[test]
    fn cards_are_counted_by_outcome() {
        let events = vec![
            card(0, CardKind::Action, CardOutcome::Offered),
            card(1, CardKind::Action, CardOutcome::Declined),
            card(2, CardKind::Content, CardOutcome::Offered),
            card(3, CardKind::Content, CardOutcome::Session),
            card(4, CardKind::Content, CardOutcome::Always),
        ];
        let summary = summary(&events);
        assert_eq!(summary.cards_offered, 2);
        assert_eq!(summary.cards_declined, 1);
        assert_eq!(summary.cards_session, 1);
        assert_eq!(summary.cards_always, 1);
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        let events: Vec<LoopEvent> = (0..20)
            .map(|index| op(index, LoopOp::Read, OpOutcome::Ok, (index + 1) * 10, None))
            .collect();
        let summary = summary(&events);
        assert_eq!(summary.read.p50_ms, 100);
        assert_eq!(summary.read.p95_ms, 190);
        assert_eq!(summary.read.tries, 20);
    }

    #[test]
    fn an_empty_timeline_has_zero_rates_and_no_undo_claim() {
        let events: Vec<LoopEvent> = Vec::new();
        let summary = summary(&events);
        assert_eq!(summary.read.tries, 0);
        assert_eq!(summary.read.success_rate(), 0.0);
        assert_eq!(summary.conflict_rate(), 0.0);
        assert_eq!(summary.undo_coverage(), None);
        assert!(render(&summary).contains("undo: no applied write reported a record"));
    }

    #[test]
    fn an_open_undo_record_counts_against_coverage() {
        let events = vec![
            op(0, LoopOp::Apply, OpOutcome::Ok, 10, Some(true)),
            op(1, LoopOp::Apply, OpOutcome::Ok, 10, Some(false)),
        ];
        let summary = summary(&events);
        assert_eq!(summary.apply.undo_closed, 1);
        assert_eq!(summary.apply.undo_open, 1);
        assert_eq!(summary.undo_coverage(), Some(0.5));
    }

    #[test]
    fn the_timeline_keeps_one_day_and_a_hard_bound() {
        let mut metrics = LoopMetrics::new();
        metrics.record_op(at(0), LoopOp::Read, OpOutcome::Ok, 10, None);
        metrics.record_op(at(24 * 3_600), LoopOp::Read, OpOutcome::Ok, 10, None);
        assert_eq!(metrics.events().len(), 1);
        assert_eq!(metrics.summary().read.tries, 1);
    }

    #[test]
    fn the_timeline_round_trips_through_json_lines() {
        let events = vec![
            op(0, LoopOp::Read, OpOutcome::Ok, 10, None),
            op(1, LoopOp::Apply, OpOutcome::Ok, 20, Some(true)),
            card(2, CardKind::Action, CardOutcome::Always),
        ];
        let text = encode(&events).unwrap();
        assert_eq!(text.lines().count(), 3);
        assert_eq!(decode(&text).unwrap(), events);
    }

    #[test]
    fn a_malformed_line_fails_with_its_number() {
        let text = encode(&[op(0, LoopOp::Read, OpOutcome::Ok, 10, None)]).unwrap();
        let error = decode(&format!("{text}not json\n")).unwrap_err();
        assert!(error.contains("loop line 2"), "{error}");
    }
}
