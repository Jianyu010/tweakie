//! Metadata-only metrics for tool calls and the authorization cards.
//!
//! The evaluation answers "did the tools work, how slow were they, and how much did authorization
//! cost" without keeping any document text. Every tool call leaves one line at the dispatch seam:
//! the catalog tool, the sub-operation it named (for example `content.edit`'s `propose` and
//! `apply`), how it ended, its latency and — for an applied write — whether Word closed its
//! single undo record. Each authorization card leaves one line: offered, declined, granted for
//! the conversation or always.
//!
//! The ring is bounded and memory-only like the look timeline; [`ToolMetrics`] is written beside
//! calls that already happened, so recording never changes whether a call runs or returns.
//! [`summary`] turns a recorded day into the rates and percentiles the evaluation reports, and
//! the events survive a JSON-lines round trip for an offline replay.

use std::collections::{BTreeMap, VecDeque};
use std::time::SystemTime;

use contracts::{IssueKind, ToolResult};
use serde::{Deserialize, Serialize};

use crate::look_diagnostics::{MAX_ENTRIES, RETAIN};

/// How one tool call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolOutcome {
    /// The call produced its result: nodes, a proposal, or an applied edit.
    Ok,
    /// The tool or the target does not support the operation.
    Unsupported,
    /// The write is waiting for the panel's authorization card.
    NeedsAuthorization,
    /// The action is waiting for the panel's confirmation card.
    NeedsConfirmation,
    /// The target moved or changed since it was read; the write was not done.
    Conflict,
    /// The call was refused for a reason that is not a target change.
    NotDone,
    /// The call failed for another reason.
    Failed,
}

/// What a handler reports beside its tool result when the generic result is not the whole story.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CallNote {
    /// Overrides the outcome derived from the tool result.
    pub outcome: Option<ToolOutcome>,
    /// The sub-operation this call names, e.g. `propose` or `apply` for `content.edit`.
    pub detail: Option<&'static str>,
    /// Whether an applied write closed its single undo record.
    pub undo_closed: Option<bool>,
}

/// The outcome a tool result implies when its handler reports no finer classification. A
/// downgrade is still a success: the call produced its answer and told the model what was cut.
pub(crate) fn outcome_of(result: &ToolResult) -> ToolOutcome {
    if let Some(action) = &result.action {
        if action.needs_authorization {
            return ToolOutcome::NeedsAuthorization;
        }
        if action.needs_confirmation {
            return ToolOutcome::NeedsConfirmation;
        }
    }
    let mut outcome = ToolOutcome::Ok;
    for issue in &result.issues {
        match issue.kind {
            IssueKind::Downgraded => {}
            IssueKind::Unsupported => return ToolOutcome::Unsupported,
            _ => outcome = ToolOutcome::Failed,
        }
    }
    outcome
}

/// One tool call's line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallEvent {
    pub at: SystemTime,
    /// The catalog tool name, for example `content.edit`.
    pub tool: String,
    /// The sub-operation the tool named for this call (`content.edit`'s `propose` or `apply`);
    /// `None` when the tool is one operation.
    #[serde(default)]
    pub detail: Option<String>,
    pub outcome: ToolOutcome,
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
pub enum ToolEvent {
    Call(ToolCallEvent),
    Card(CardEvent),
}

/// One tool's (or sub-operation's) rates and latencies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolStats {
    pub tries: u64,
    pub ok: u64,
    pub unsupported: u64,
    pub needs_authorization: u64,
    pub needs_confirmation: u64,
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

impl ToolStats {
    /// The share of attempts that produced their result; zero when nothing was tried.
    pub fn success_rate(&self) -> f64 {
        ratio(self.ok, self.tries)
    }
}

/// One tool (or one sub-operation) in a recorded day's summary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRow {
    pub tool: String,
    pub detail: Option<String>,
    pub stats: ToolStats,
}

/// A recorded day's tool-call and authorization summary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolSummary {
    /// One row per tool and sub-operation, sorted by tool name then detail.
    pub tools: Vec<ToolRow>,
    pub cards_offered: u64,
    pub cards_declined: u64,
    pub cards_session: u64,
    pub cards_always: u64,
}

impl ToolSummary {
    /// Calls that did not land because their target changed.
    pub fn conflicts(&self) -> u64 {
        self.tools
            .iter()
            .map(|row| row.stats.conflict)
            .fold(0u64, u64::saturating_add)
    }

    /// Every recorded call.
    pub fn calls(&self) -> u64 {
        self.tools
            .iter()
            .map(|row| row.stats.tries)
            .fold(0u64, u64::saturating_add)
    }

    /// The share of calls that hit a target change; zero when nothing was called.
    pub fn conflict_rate(&self) -> f64 {
        ratio(self.conflicts(), self.calls())
    }

    /// The share of applied writes whose one undo record closed, or `None` when no call
    /// reported it.
    pub fn undo_coverage(&self) -> Option<f64> {
        let closed = self
            .tools
            .iter()
            .map(|row| row.stats.undo_closed)
            .fold(0u64, u64::saturating_add);
        let open = self
            .tools
            .iter()
            .map(|row| row.stats.undo_open)
            .fold(0u64, u64::saturating_add);
        let total = closed.saturating_add(open);
        (total > 0).then(|| ratio(closed, total))
    }
}

fn ratio(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

/// A bounded, metadata-only timeline of tool calls and authorization cards.
#[derive(Debug, Clone, Default)]
pub struct ToolMetrics {
    events: VecDeque<ToolEvent>,
}

impl ToolMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one tool call. `undo_closed` is `Some` only for an applied write.
    #[allow(clippy::too_many_arguments)]
    pub fn record_call(
        &mut self,
        at: SystemTime,
        tool: &str,
        detail: Option<&str>,
        outcome: ToolOutcome,
        latency_ms: u64,
        undo_closed: Option<bool>,
    ) {
        self.push(ToolEvent::Call(ToolCallEvent {
            at,
            tool: tool.to_owned(),
            detail: detail.map(str::to_owned),
            outcome,
            latency_ms,
            undo_closed,
        }));
    }

    /// Records one authorization card outcome.
    pub fn record_card(&mut self, at: SystemTime, kind: CardKind, outcome: CardOutcome) {
        self.push(ToolEvent::Card(CardEvent { at, kind, outcome }));
    }

    /// The retained timeline, oldest first. Retention is applied on write.
    pub fn events(&self) -> &VecDeque<ToolEvent> {
        &self.events
    }

    /// The summary over the retained lines.
    pub fn summary(&self) -> ToolSummary {
        summary(&self.events)
    }

    /// Drops every retained line.
    pub fn clear(&mut self) {
        self.events.clear();
    }

    fn push(&mut self, event: ToolEvent) {
        let at = match &event {
            ToolEvent::Call(call) => call.at,
            ToolEvent::Card(card) => card.at,
        };
        self.events.push_back(event);
        // A backward clock must not empty the ring: only a measurable age drops a line.
        while let Some(front) = self.events.front() {
            let front_at = match front {
                ToolEvent::Call(call) => call.at,
                ToolEvent::Card(card) => card.at,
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
pub fn summary<'a>(events: impl IntoIterator<Item = &'a ToolEvent>) -> ToolSummary {
    let mut rows: BTreeMap<(String, Option<String>), (ToolStats, Vec<u64>)> = BTreeMap::new();
    let mut out = ToolSummary::default();
    for event in events {
        match event {
            ToolEvent::Call(call) => {
                let (stats, latencies) = rows
                    .entry((call.tool.clone(), call.detail.clone()))
                    .or_insert_with(|| (ToolStats::default(), Vec::new()));
                stats.tries = stats.tries.saturating_add(1);
                match call.outcome {
                    ToolOutcome::Ok => stats.ok = stats.ok.saturating_add(1),
                    ToolOutcome::Unsupported => {
                        stats.unsupported = stats.unsupported.saturating_add(1)
                    }
                    ToolOutcome::NeedsAuthorization => {
                        stats.needs_authorization = stats.needs_authorization.saturating_add(1)
                    }
                    ToolOutcome::NeedsConfirmation => {
                        stats.needs_confirmation = stats.needs_confirmation.saturating_add(1)
                    }
                    ToolOutcome::Conflict => stats.conflict = stats.conflict.saturating_add(1),
                    ToolOutcome::NotDone => stats.not_done = stats.not_done.saturating_add(1),
                    ToolOutcome::Failed => stats.failed = stats.failed.saturating_add(1),
                }
                if let Some(closed) = call.undo_closed {
                    if closed {
                        stats.undo_closed = stats.undo_closed.saturating_add(1);
                    } else {
                        stats.undo_open = stats.undo_open.saturating_add(1);
                    }
                }
                latencies.push(call.latency_ms);
            }
            ToolEvent::Card(card) => match card.outcome {
                CardOutcome::Offered => out.cards_offered = out.cards_offered.saturating_add(1),
                CardOutcome::Declined => out.cards_declined = out.cards_declined.saturating_add(1),
                CardOutcome::Session => out.cards_session = out.cards_session.saturating_add(1),
                CardOutcome::Always => out.cards_always = out.cards_always.saturating_add(1),
            },
        }
    }
    for ((tool, detail), (mut stats, mut values)) in rows {
        values.sort_unstable();
        stats.p50_ms = percentile(&values, 50.0);
        stats.p95_ms = percentile(&values, 95.0);
        out.tools.push(ToolRow {
            tool,
            detail,
            stats,
        });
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
pub fn encode(events: &[ToolEvent]) -> Result<String, String> {
    let mut text = String::new();
    for event in events {
        text.push_str(
            &serde_json::to_string(event)
                .map_err(|error| format!("could not encode a tool-call line: {error}"))?,
        );
        text.push('\n');
    }
    Ok(text)
}

/// Decodes a saved timeline. A malformed line fails with its number; the one-day window and
/// entry bound are applied relative to the newest line.
pub fn decode(text: &str) -> Result<Vec<ToolEvent>, String> {
    let mut events = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        events.push(
            serde_json::from_str(line)
                .map_err(|error| format!("tool-call line {}: {error}", index + 1))?,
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

fn event_at(event: &ToolEvent) -> SystemTime {
    match event {
        ToolEvent::Call(call) => call.at,
        ToolEvent::Card(card) => card.at,
    }
}

/// Keeps a recorded name on one token: a model-supplied tool name with a space or newline must
/// not read as another tool plus detail, or forge a summary line.
fn display_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | ':') {
            out.push(ch);
        } else {
            out.push_str(&format!("\\u{{{:x}}}", ch as u32));
        }
    }
    out
}

/// A plain-text summary for the CLI and the evaluation record.
pub fn render(summary: &ToolSummary) -> String {
    let mut text = String::new();
    for row in &summary.tools {
        let name = match &row.detail {
            Some(detail) => format!("{} {}", display_name(&row.tool), display_name(detail)),
            None => display_name(&row.tool),
        };
        let stats = row.stats;
        text.push_str(&format!(
            "{name}: tries {}, ok {} ({:.0}%), unsupported {}, needs authorization {}, \
             needs confirmation {}, target changed {}, not done {}, failed {}; p50 {}ms p95 {}ms\n",
            stats.tries,
            stats.ok,
            stats.success_rate() * 100.0,
            stats.unsupported,
            stats.needs_authorization,
            stats.needs_confirmation,
            stats.conflict,
            stats.not_done,
            stats.failed,
            stats.p50_ms,
            stats.p95_ms,
        ));
    }
    text.push_str(&format!(
        "conflicts: {} (target changed, {:.0}% of calls)\n",
        summary.conflicts(),
        summary.conflict_rate() * 100.0,
    ));
    let closed: u64 = summary
        .tools
        .iter()
        .map(|row| row.stats.undo_closed)
        .fold(0u64, u64::saturating_add);
    let open: u64 = summary
        .tools
        .iter()
        .map(|row| row.stats.undo_open)
        .fold(0u64, u64::saturating_add);
    match summary.undo_coverage() {
        Some(coverage) => text.push_str(&format!(
            "undo: {} closed / {} reported ({:.0}%)\n",
            closed,
            closed.saturating_add(open),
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

    fn call(
        secs: u64,
        tool: &str,
        detail: Option<&str>,
        outcome: ToolOutcome,
        latency_ms: u64,
        undo: Option<bool>,
    ) -> ToolEvent {
        ToolEvent::Call(ToolCallEvent {
            at: at(secs),
            tool: tool.into(),
            detail: detail.map(str::to_owned),
            outcome,
            latency_ms,
            undo_closed: undo,
        })
    }

    fn card(secs: u64, kind: CardKind, outcome: CardOutcome) -> ToolEvent {
        ToolEvent::Card(CardEvent {
            at: at(secs),
            kind,
            outcome,
        })
    }

    #[test]
    fn rates_and_conflicts_come_from_the_lines() {
        let events = vec![
            call(0, "content.read", None, ToolOutcome::Ok, 10, None),
            call(1, "content.read", None, ToolOutcome::Unsupported, 20, None),
            call(
                2,
                "content.edit",
                Some("propose"),
                ToolOutcome::Ok,
                30,
                None,
            ),
            call(
                3,
                "content.edit",
                Some("apply"),
                ToolOutcome::Ok,
                40,
                Some(true),
            ),
            call(
                4,
                "content.edit",
                Some("apply"),
                ToolOutcome::Conflict,
                50,
                None,
            ),
            call(
                5,
                "content.edit",
                Some("apply"),
                ToolOutcome::NotDone,
                60,
                None,
            ),
            call(
                6,
                "content.edit",
                Some("apply"),
                ToolOutcome::NeedsAuthorization,
                70,
                None,
            ),
            call(
                7,
                "desktop.read",
                None,
                ToolOutcome::NeedsConfirmation,
                80,
                None,
            ),
        ];
        let summary = summary(&events);
        assert_eq!(summary.tools.len(), 4);
        let row = |tool: &str, detail: Option<&str>| {
            summary
                .tools
                .iter()
                .find(|row| row.tool == tool && row.detail.as_deref() == detail)
                .map(|row| row.stats)
                .expect("the row exists")
        };
        assert_eq!(
            (
                row("content.read", None).tries,
                row("content.read", None).ok
            ),
            (2, 1)
        );
        assert!((row("content.read", None).success_rate() - 0.5).abs() < f64::EPSILON);
        assert_eq!(row("content.edit", Some("propose")).tries, 1);
        let apply = row("content.edit", Some("apply"));
        assert_eq!(apply.tries, 4);
        // Only a target change is a conflict; a refused write for another reason is not.
        assert_eq!(apply.conflict, 1);
        assert_eq!(apply.not_done, 1);
        assert_eq!(apply.needs_authorization, 1);
        assert_eq!(summary.conflicts(), 1);
        assert_eq!(summary.calls(), 8);
        assert!((summary.conflict_rate() - 0.125).abs() < 1e-9);
        assert_eq!(row("desktop.read", None).needs_confirmation, 1);
        assert_eq!(summary.undo_coverage(), Some(1.0));
    }

    #[test]
    fn rows_are_sorted_by_tool_then_detail() {
        let events = vec![
            call(0, "workspace.current", None, ToolOutcome::Ok, 1, None),
            call(1, "content.read", None, ToolOutcome::Ok, 1, None),
            call(2, "content.edit", Some("propose"), ToolOutcome::Ok, 1, None),
            call(3, "content.edit", Some("apply"), ToolOutcome::Ok, 1, None),
        ];
        let summary = summary(&events);
        let keys: Vec<_> = summary
            .tools
            .iter()
            .map(|row| (row.tool.as_str(), row.detail.as_deref()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("content.edit", Some("apply")),
                ("content.edit", Some("propose")),
                ("content.read", None),
                ("workspace.current", None),
            ]
        );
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
        let events: Vec<ToolEvent> = (0..20)
            .map(|index| {
                call(
                    index,
                    "content.read",
                    None,
                    ToolOutcome::Ok,
                    (index + 1) * 10,
                    None,
                )
            })
            .collect();
        let summary = summary(&events);
        let stats = summary.tools[0].stats;
        assert_eq!(stats.p50_ms, 100);
        assert_eq!(stats.p95_ms, 190);
        assert_eq!(stats.tries, 20);
    }

    #[test]
    fn an_empty_timeline_has_zero_rates_and_no_undo_claim() {
        let events: Vec<ToolEvent> = Vec::new();
        let summary = summary(&events);
        assert_eq!(summary.calls(), 0);
        assert_eq!(summary.conflict_rate(), 0.0);
        assert_eq!(summary.undo_coverage(), None);
        assert!(render(&summary).contains("undo: no applied write reported a record"));
    }

    #[test]
    fn an_open_undo_record_counts_against_coverage() {
        let events = vec![
            call(
                0,
                "content.edit",
                Some("apply"),
                ToolOutcome::Ok,
                10,
                Some(true),
            ),
            call(
                1,
                "content.edit",
                Some("apply"),
                ToolOutcome::Ok,
                10,
                Some(false),
            ),
        ];
        let summary = summary(&events);
        assert_eq!(summary.tools[0].stats.undo_closed, 1);
        assert_eq!(summary.tools[0].stats.undo_open, 1);
        assert_eq!(summary.undo_coverage(), Some(0.5));
    }

    #[test]
    fn the_timeline_keeps_one_day_and_a_hard_bound() {
        let mut metrics = ToolMetrics::new();
        metrics.record_call(at(0), "content.read", None, ToolOutcome::Ok, 10, None);
        metrics.record_call(
            at(24 * 3_600),
            "content.read",
            None,
            ToolOutcome::Ok,
            10,
            None,
        );
        assert_eq!(metrics.events().len(), 1);
        assert_eq!(metrics.summary().calls(), 1);
    }

    #[test]
    fn the_timeline_round_trips_through_json_lines() {
        let events = vec![
            call(0, "content.read", None, ToolOutcome::Ok, 10, None),
            call(
                1,
                "content.edit",
                Some("apply"),
                ToolOutcome::Ok,
                20,
                Some(true),
            ),
            card(2, CardKind::Action, CardOutcome::Always),
        ];
        let text = encode(&events).unwrap();
        assert_eq!(text.lines().count(), 3);
        assert_eq!(decode(&text).unwrap(), events);
    }

    #[test]
    fn a_malformed_line_fails_with_its_number() {
        let text = encode(&[call(0, "content.read", None, ToolOutcome::Ok, 10, None)]).unwrap();
        let error = decode(&format!("{text}not json\n")).unwrap_err();
        assert!(error.contains("tool-call line 2"), "{error}");
    }

    #[test]
    fn rendered_names_cannot_forge_another_row_or_line() {
        let events = vec![
            call(0, "content.edit", Some("apply"), ToolOutcome::Ok, 1, None),
            call(
                1,
                "content.edit apply: tries 99\ncards: forged",
                None,
                ToolOutcome::Failed,
                1,
                None,
            ),
        ];
        let text = render(&summary(&events));
        let lines: Vec<_> = text.lines().collect();
        // One line per row plus conflicts, undo and cards.
        assert_eq!(lines.len(), 5, "{text}");
        assert!(
            lines[0].starts_with("content.edit apply: tries 1,"),
            "{text}"
        );
        assert!(
            lines[1].starts_with("content.edit\\u{20}apply:\\u{20}tries\\u{20}99\\u{a}cards:"),
            "{text}"
        );
    }

    #[test]
    fn the_generic_outcome_ignores_downgrades_and_reads_the_action_flags() {
        use contracts::{ActionEffects, ActionSummary, Issue, ToolCallId};

        let failed = ToolResult::failed(
            ToolCallId("c-1".into()),
            Issue::new(IssueKind::Failed, "no"),
        );
        assert_eq!(outcome_of(&failed), ToolOutcome::Failed);
        let unsupported = ToolResult::failed(
            ToolCallId("c-2".into()),
            Issue::new(IssueKind::Unsupported, "no"),
        );
        assert_eq!(outcome_of(&unsupported), ToolOutcome::Unsupported);
        let downgraded = ToolResult::failed(
            ToolCallId("c-3".into()),
            Issue::new(IssueKind::Downgraded, "cut"),
        );
        assert_eq!(outcome_of(&downgraded), ToolOutcome::Ok);

        let with_action = |needs_authorization: bool, needs_confirmation: bool| ToolResult {
            id: ToolCallId("c-4".into()),
            bundle: contracts::ContextBundle::default(),
            issues: Vec::new(),
            cached: false,
            action: Some(ActionSummary {
                verb: "invoke".into(),
                rung: None,
                dispatched: false,
                verified: false,
                effects: ActionEffects::default(),
                needs_confirmation,
                needs_authorization,
                snapshot: None,
                steps: Vec::new(),
                remaining: 0,
            }),
        };
        assert_eq!(
            outcome_of(&with_action(true, false)),
            ToolOutcome::NeedsAuthorization
        );
        assert_eq!(
            outcome_of(&with_action(false, true)),
            ToolOutcome::NeedsConfirmation
        );
        assert_eq!(outcome_of(&with_action(false, false)), ToolOutcome::Ok);
    }
}
