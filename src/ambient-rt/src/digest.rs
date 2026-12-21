//! The interval digest (context supply v2 §4.2, step S6-2, #334): the whole look interval as
//! episodes and text excerpts, not the last two minutes.
//!
//! The ask path's timeline (`probe::api::attention_packet`) is deliberately short: a dialogue
//! turn only needs what happened around the question. The judge's look is different — its
//! interval is 15 minutes, and a digest that renders the last 120 s covers 13% of it (spec §12).
//! This module renders the interval from `since` to `at`, with absolute times instead of
//! "5 min ago" repetitions, and checks its own coverage: when the event ring no longer reaches
//! back to `since`, the missing stretch is reported as a [`Coverage`] gap rather than silently
//! shortened.
//!
//! Episodes are target segments: a `FocusChanged` starts one, the actions until the next switch
//! count into it, and the last one runs to `at`. Scrolls within [`SCROLL_RUN`] on one display are
//! one run, as in the ask timeline. Over [`MAX_EPISODES`] segments the oldest are folded into a
//! single marked episode, so the line cap never drops the interval's beginning.
//!
//! Spans are the text ring's newly appeared bodies that differ from the current body, at most
//! [`MAX_SPANS`] of [`SPAN_TOKENS`] estimated tokens each; the body itself is the digest's
//! separate field (added with the judge's payload in S6-3).

use std::time::{Duration, SystemTime};

use common::one_line;
use contracts::{AttentionEvent, AttentionEventKind, BodyAnchor, TextBudget, TextSpan};
use probe::api::{anchor_label, excerpt, hhmm};

use crate::judge_schedule::Digest;

/// At most this many episode lines. More segments are folded, never dropped.
pub const MAX_EPISODES: usize = 20;
/// The text ring contributes at most this many excerpts per look (§4.2 `digest-spans-per-call`).
pub const MAX_SPANS: usize = 2;
/// Each excerpt costs at most this many estimated tokens (§4.2 `digest-span-tokens`).
pub const SPAN_TOKENS: TextBudget = TextBudget::from_tokens(250);

/// Per-look digest budgets from the `[proactive]` rules: the most excerpts one look carries
/// (`digest-spans-per-call`) and each excerpt's estimated-token budget (`digest-span-tokens`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DigestLimits {
    pub max_spans: usize,
    pub span_tokens: TextBudget,
}

impl Default for DigestLimits {
    fn default() -> Self {
        Self {
            max_spans: MAX_SPANS,
            span_tokens: SPAN_TOKENS,
        }
    }
}
/// Longest window name rendered from an untrusted source.
const MAX_UNTRUSTED_CHARS: usize = 200;
/// Scrolls this close together on one display are one line (spec §4.2, same as the ask timeline).
const SCROLL_RUN: Duration = Duration::from_secs(5);

/// The judge call's narrow projection of one interval.
#[derive(Debug, Clone, PartialEq)]
pub struct IntervalDigest {
    pub episodes: Vec<Episode>,
    pub spans: Vec<SpanExcerpt>,
    pub coverage: Coverage,
}

/// One target segment: where the user was, from when to when, and what they did there.
#[derive(Debug, Clone, PartialEq)]
pub struct Episode {
    pub from: SystemTime,
    pub to: SystemTime,
    /// The window the segment is about, one line, sanitized. `None` before the interval's first
    /// `FocusChanged`: the ring cannot name the window the user was already in.
    pub target: Option<String>,
    pub clicks: usize,
    /// Raw scroll events.
    pub scrolls: usize,
    /// Coalesced scroll runs: consecutive scrolls on one display within [`SCROLL_RUN`].
    pub scroll_runs: usize,
    pub selections: usize,
    pub urls: usize,
    /// How many earlier episodes were folded into this one to stay within [`MAX_EPISODES`].
    pub folded: usize,
    /// Named windows this line stands for: one for a normal episode with a target, and the sum
    /// of the folded ones for a folded episode. The opening stretch is not a window, and a
    /// switch with no app or title cannot be named, so this can be less than `folded + 1`.
    pub named: usize,
}

/// One excerpt of the text ring: a body that appeared during the interval and differs from the
/// current one.
#[derive(Debug, Clone, PartialEq)]
pub struct SpanExcerpt {
    pub at: SystemTime,
    pub anchor: BodyAnchor,
    pub text: String,
    /// Characters in the source document, so "there is more here" survives the cut.
    pub total_chars: usize,
    /// Whether the excerpt was cut to the digest's span budget.
    pub truncated: bool,
}

/// How much of `since..at` the digest actually covers.
#[derive(Debug, Clone, PartialEq)]
pub struct Coverage {
    /// The interval's start: the previous look, or the schedule's start.
    pub since: SystemTime,
    /// Where the digest's evidence begins. Clamped to `at`: a ring that starts after the
    /// interval leaves this equal to `at`, never past it.
    pub from: SystemTime,
    /// The oldest instant the event ring holds. When the ring starts after `at` it is later than
    /// `from`, so the gap line names this rather than the clamped evidence start.
    pub ring_from: SystemTime,
    /// `Some` when the event ring did not reach back to `since`; the missing stretch is never
    /// silently assumed to be empty.
    pub gap: Option<Duration>,
}

impl Coverage {
    /// Whether the whole interval has evidence. This is the §12 acceptance check.
    pub fn full(&self) -> bool {
        self.gap.is_none()
    }
}

/// Renders one interval. `ring_since` is the oldest instant the event ring still holds; it is
/// what makes a coverage gap detectable, so it must come from the recorder, not be assumed equal
/// to `since`.
pub fn digest(
    since: SystemTime,
    at: SystemTime,
    events: &[AttentionEvent],
    ring_since: SystemTime,
    spans: &[TextSpan],
    body_hash: Option<u64>,
) -> IntervalDigest {
    digest_with_limits(
        since,
        at,
        events,
        ring_since,
        spans,
        body_hash,
        DigestLimits::default(),
    )
}

/// [`digest`] with the look's own span limits from the `[proactive]` rules.
pub fn digest_with_limits(
    since: SystemTime,
    at: SystemTime,
    events: &[AttentionEvent],
    ring_since: SystemTime,
    spans: &[TextSpan],
    body_hash: Option<u64>,
    limits: DigestLimits,
) -> IntervalDigest {
    // A ring that starts after `at` covers nothing: the whole interval is the gap.
    let covered_from = since.max(ring_since).min(at);
    let gap =
        (covered_from > since).then(|| covered_from.duration_since(since).unwrap_or_default());
    // The event list and the ring start are separate inputs: an event before the ring's oldest
    // entry must not name or count into the opening segment, while one exactly at that entry is
    // the switch that names it. A switch exactly at `since` names the opening too: the previous
    // digest ends there and cannot start a zero-length segment, so this is its only rendering.
    // Its other actions at the boundary instant stay with the previous interval.
    let in_interval: Vec<&AttentionEvent> = events
        .iter()
        .filter(|event| {
            event.at <= at
                && event.at >= covered_from
                && (event.at > since
                    || (event.at == since
                        && matches!(&event.kind, AttentionEventKind::FocusChanged { .. })))
        })
        .collect();
    IntervalDigest {
        // A covered stretch of zero length has no episode: when the ring starts at or after
        // `at` the gap line is the whole story, and a zero-length segment would read as its
        // own reversed or empty range.
        episodes: if covered_from < at {
            episodes(covered_from, at, &in_interval)
        } else {
            Vec::new()
        },
        spans: excerpts(since, at, spans, body_hash, limits),
        coverage: Coverage {
            since,
            from: covered_from,
            ring_from: ring_since,
            gap,
        },
    }
}

impl Digest {
    /// The schedule's interval as the judge call reads it (§4.2), with the rules' span limits.
    pub fn digest(
        &self,
        ring_since: SystemTime,
        spans: &[TextSpan],
        limits: DigestLimits,
    ) -> IntervalDigest {
        digest_with_limits(
            self.since,
            self.at,
            &self.events,
            ring_since,
            spans,
            self.body_hash,
            limits,
        )
    }
}

impl IntervalDigest {
    /// Whether the first episode starts no later than the previous look (§12's coverage check).
    /// When the ring starts late this is false; the gap is then in [`Coverage`], not hidden.
    pub fn covers_since(&self) -> bool {
        self.coverage.full()
            && self
                .episodes
                .first()
                .is_none_or(|episode| episode.from <= self.coverage.since)
    }

    /// The prompt block: one paragraph per episode with absolute UTC times, then the excerpts
    /// and the coverage line. Empty when the interval has nothing to say.
    pub fn render(&self) -> String {
        let mut lines: Vec<String> = Vec::new();
        for episode in &self.episodes {
            let what = match (episode.folded, episode.target.as_deref()) {
                (0, Some(target)) => target.to_owned(),
                (0, None) => "no focus change recorded".to_owned(),
                // Only the folded line counts windows, and only the ones the digest can name:
                // the opening stretch is not a window and an unnamed switch is not nameable.
                (_, _) if episode.named > 0 => plural(episode.named, "window"),
                (_, _) => "no named window".to_owned(),
            };
            let mut line = format!("{}–{} {what}", hhmm(episode.from), hhmm(episode.to));
            let counts = episode.counts();
            if !counts.is_empty() {
                line.push_str(": ");
                line.push_str(&counts);
            }
            lines.push(line);
        }
        for span in &self.spans {
            lines.push(format!(
                "{} ({}): \"{}\"{}",
                hhmm(span.at),
                anchor_label(span.anchor),
                span.text,
                if span.truncated {
                    format!(" [{} chars in all]", span.total_chars)
                } else {
                    String::new()
                }
            ));
        }
        if let Some(gap) = self.coverage.gap {
            lines.push(format!(
                "coverage gap: {} had no evidence (the ring starts at {})",
                human_span(gap),
                hhmm(self.coverage.ring_from),
            ));
        }
        if lines.is_empty() {
            String::new()
        } else {
            lines.join("\n")
        }
    }
}

impl Episode {
    fn new(from: SystemTime, to: SystemTime, target: Option<String>) -> Self {
        Self {
            from,
            to,
            named: usize::from(target.is_some()),
            target,
            clicks: 0,
            scrolls: 0,
            scroll_runs: 0,
            selections: 0,
            urls: 0,
            folded: 0,
        }
    }

    fn absorb(&mut self, next: &Episode) {
        self.to = next.to;
        self.clicks += next.clicks;
        self.scrolls += next.scrolls;
        self.scroll_runs += next.scroll_runs;
        self.selections += next.selections;
        self.urls += next.urls;
        self.folded += next.folded + 1;
        self.named += next.named;
    }

    /// The action counts as one prompt phrase; empty when the segment has no recorded action.
    fn counts(&self) -> String {
        let mut parts = Vec::new();
        if self.clicks > 0 {
            parts.push(plural(self.clicks, "click"));
        }
        if self.scrolls > 0 {
            let runs = if self.scroll_runs < self.scrolls && self.scroll_runs > 1 {
                format!(" in {} runs", self.scroll_runs)
            } else {
                String::new()
            };
            parts.push(format!("{}{runs}", plural(self.scrolls, "scroll")));
        }
        if self.selections > 0 {
            parts.push(plural(self.selections, "selection"));
        }
        if self.urls > 0 {
            parts.push(plural(self.urls, "URL change"));
        }
        parts.join(", ")
    }
}

/// Target segments over the interval, oldest first. The first starts at `from` even when the
/// first event is later: the stretch with no recorded change is part of the interval's story.
fn episodes(from: SystemTime, at: SystemTime, events: &[&AttentionEvent]) -> Vec<Episode> {
    let mut episodes = vec![Episode::new(from, at, None)];
    let mut last_scroll: Option<(SystemTime, u64)> = None;
    for event in events {
        match &event.kind {
            AttentionEventKind::FocusChanged {
                app, window_title, ..
            } => {
                // The switch ends the segment it leaves and starts the one it enters. A switch
                // exactly at the segment's start is the ring's oldest event when the ring starts
                // after `since`: it names the opening segment instead of being dropped. A second
                // switch at the same instant would only make a zero-length segment, so it is
                // folded into the name we already have.
                // A switch at `at` itself starts nothing: its segment would have zero length
                // and take a line from a real one. The current segment already ends at `at`, and
                // an instant has no duration worth a line.
                if let Some(current) = episodes.last_mut()
                    && event.at < at
                {
                    if event.at > current.from {
                        current.to = event.at;
                        episodes.push(Episode::new(event.at, at, window_name(app, window_title)));
                    } else if current.target.is_none() {
                        current.target = window_name(app, window_title);
                        current.named = usize::from(current.target.is_some());
                    }
                }
                last_scroll = None;
            }
            AttentionEventKind::Click { .. } => {
                if let Some(current) = episodes.last_mut() {
                    current.clicks += 1;
                }
            }
            AttentionEventKind::Scroll { display } => {
                if let Some(current) = episodes.last_mut() {
                    current.scrolls += 1;
                    let run = last_scroll.is_some_and(|(last_at, last_display)| {
                        last_display == *display
                            && event
                                .at
                                .duration_since(last_at)
                                .is_ok_and(|gap| gap <= SCROLL_RUN)
                    });
                    if !run {
                        current.scroll_runs += 1;
                    }
                }
                last_scroll = Some((event.at, *display));
            }
            AttentionEventKind::SelectionChanged => {
                if let Some(current) = episodes.last_mut() {
                    current.selections += 1;
                }
            }
            AttentionEventKind::UrlChanged { .. } => {
                if let Some(current) = episodes.last_mut() {
                    current.urls += 1;
                }
            }
        }
    }
    cap(episodes)
}

/// Folds the oldest segments when there are more than [`MAX_EPISODES`]. The folded episode keeps
/// the interval's first instant, so coverage survives the cap; its `folded` count is rendered.
fn cap(episodes: Vec<Episode>) -> Vec<Episode> {
    if episodes.len() <= MAX_EPISODES {
        return episodes;
    }
    let split = episodes.len() + 1 - MAX_EPISODES;
    let mut folded = episodes[0].clone();
    for episode in &episodes[1..split] {
        folded.absorb(episode);
    }
    folded.target = None;
    let mut out = Vec::with_capacity(MAX_EPISODES);
    out.push(folded);
    out.extend_from_slice(&episodes[split..]);
    out
}

/// The text ring's bodies that appeared in this interval and are not the current body, newest
/// `limits.max_spans`, kept in chronological order.
fn excerpts(
    since: SystemTime,
    at: SystemTime,
    spans: &[TextSpan],
    body_hash: Option<u64>,
    limits: DigestLimits,
) -> Vec<SpanExcerpt> {
    let mut out: Vec<SpanExcerpt> = spans
        .iter()
        .filter(|span| span.at > since && span.at <= at)
        .filter(|span| body_hash != Some(span.hash))
        .map(|span| {
            let line = one_line(&span.text, usize::MAX);
            let (text, truncated) = excerpt(&line, span.anchor, limits.span_tokens.tokens());
            SpanExcerpt {
                at: span.at,
                anchor: span.anchor,
                text,
                total_chars: span.total_chars,
                truncated,
            }
        })
        .collect();
    if out.len() > limits.max_spans {
        out.drain(..out.len() - limits.max_spans);
    }
    out
}

fn window_name(app: &Option<String>, title: &Option<String>) -> Option<String> {
    let app = app.as_deref().map(sanitized).filter(|s| !s.is_empty());
    let title = title.as_deref().map(sanitized).filter(|s| !s.is_empty());
    match (app, title) {
        (Some(app), Some(title)) => Some(format!("{app} — \"{title}\"")),
        (Some(app), None) => Some(app),
        (None, Some(title)) => Some(format!("\"{title}\"")),
        (None, None) => None,
    }
}

fn sanitized(value: &str) -> String {
    one_line(value, MAX_UNTRUSTED_CHARS).trim().to_owned()
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

fn human_span(span: Duration) -> String {
    let secs = span.as_secs();
    if secs >= 60 {
        format!("{} min {} s", secs / 60, secs % 60)
    } else {
        format!("{secs} s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(secs: u64) -> SystemTime {
        // 10:00:00 UTC, so the rendered absolute times are easy to read in assertions.
        SystemTime::UNIX_EPOCH + Duration::from_secs(10 * 3_600 + secs)
    }

    fn focus(at: u64, app: &str, title: &str) -> AttentionEvent {
        AttentionEvent {
            at: t(at),
            kind: AttentionEventKind::FocusChanged {
                display: Some(1),
                display_since: Some(t(at)),
                app: Some(app.into()),
                window_title: Some(title.into()),
            },
        }
    }

    fn click(at: u64) -> AttentionEvent {
        AttentionEvent {
            at: t(at),
            kind: AttentionEventKind::Click {
                display: 1,
                x: 0.5,
                y: 0.5,
                element: Some("AXButton \"Save\"".into()),
            },
        }
    }

    fn scroll(at: u64) -> AttentionEvent {
        AttentionEvent {
            at: t(at),
            kind: AttentionEventKind::Scroll { display: 1 },
        }
    }

    fn span(at: u64, text: &str, hash: u64) -> TextSpan {
        TextSpan {
            at: t(at),
            target: contracts::TargetKey::default(),
            text: text.into(),
            total_chars: text.chars().count(),
            anchor: BodyAnchor::Head,
            hash,
        }
    }

    #[test]
    fn the_first_episode_starts_at_since_and_covers_the_whole_interval() {
        let events = vec![
            focus(60, "Safari", "Paper"),
            click(120),
            click(180),
            focus(300, "Xcode", "main.rs"),
            scroll(310),
            scroll(312),
            scroll(330),
        ];
        let digest = digest(t(0), t(900), &events, t(0), &[], None);
        assert!(digest.coverage.full(), "{:?}", digest.coverage);
        assert!(digest.covers_since());
        assert_eq!(digest.episodes.first().unwrap().from, t(0));
        assert_eq!(digest.episodes.last().unwrap().to, t(900));
        assert_eq!(digest.episodes.len(), 3, "{:?}", digest.episodes);
        let safari = &digest.episodes[1];
        assert_eq!(safari.target.as_deref(), Some("Safari — \"Paper\""));
        assert_eq!(safari.clicks, 2);
        let xcode = &digest.episodes[2];
        assert_eq!(xcode.scrolls, 3);
        assert_eq!(xcode.scroll_runs, 2, "the 2 s pair is one run");

        let rendered = digest.render();
        assert!(
            !rendered.contains("ago"),
            "absolute times, not relative: {rendered}"
        );
        assert!(rendered.contains("10:00–10:01"), "{rendered}");
        assert!(
            rendered.contains("Safari — \"Paper\": 2 clicks"),
            "{rendered}"
        );
    }

    #[test]
    fn a_ring_that_starts_after_since_reports_the_gap() {
        let events = vec![focus(400, "Safari", "Paper"), click(420)];
        let digest = digest(t(0), t(900), &events, t(300), &[], None);
        assert!(!digest.coverage.full());
        assert_eq!(digest.coverage.gap, Some(Duration::from_secs(300)));
        assert_eq!(digest.coverage.from, t(300));
        assert_eq!(digest.episodes.first().unwrap().from, t(300));
        assert!(
            !digest.covers_since(),
            "5 minutes of the interval are missing"
        );
        let rendered = digest.render();
        assert!(rendered.contains("coverage gap: 5 min 0 s"), "{rendered}");
    }

    #[test]
    fn a_ring_that_starts_after_the_interval_covers_nothing() {
        // The recorder was cleared mid-interval and the ring's first entry is already past `at`:
        // the gap is the whole interval, not a negative or empty stretch.
        let digest = digest(t(0), t(100), &[], t(500), &[], None);
        assert_eq!(
            digest.coverage.from,
            t(100),
            "evidence never begins after `at`"
        );
        assert_eq!(digest.coverage.ring_from, t(500));
        assert_eq!(digest.coverage.gap, Some(Duration::from_secs(100)));
        assert!(!digest.coverage.full());
        assert!(!digest.covers_since());
        assert!(
            digest.episodes.is_empty(),
            "a zero-length stretch is not an episode: {:?}",
            digest.episodes
        );
        let rendered = digest.render();
        assert!(
            rendered.contains("the ring starts at 10:08"),
            "the gap names the actual ring start, not the clamped one: {rendered}"
        );
        assert!(
            !rendered.contains("–"),
            "no backwards or empty episode range: {rendered}"
        );
    }

    #[test]
    fn an_event_before_the_evidence_start_does_not_name_the_opening_segment() {
        // The collector can hold events the ring already dropped. The opening segment starts at
        // the ring's oldest instant, so an earlier switch cannot name it and its actions cannot
        // count into it even though the archive still has them.
        let events = vec![
            focus(100, "Old", "dropped"),
            click(110),
            focus(300, "Safari", "Paper"),
            click(320),
        ];
        let digest = digest(t(0), t(900), &events, t(300), &[], None);
        let first = &digest.episodes[0];
        assert_eq!(first.from, t(300));
        assert_eq!(first.target.as_deref(), Some("Safari — \"Paper\""));
        assert_eq!(first.clicks, 1, "only the click inside the covered stretch");
        assert_eq!(digest.episodes.len(), 1);
        let rendered = digest.render();
        assert!(!rendered.contains("dropped"), "{rendered}");
    }

    #[test]
    fn a_switch_at_the_interval_end_starts_no_zero_length_episode() {
        let events = vec![
            focus(60, "Safari", "Paper"),
            click(120),
            focus(900, "Xcode", "main.rs"),
        ];
        let digest = digest(t(0), t(900), &events, t(0), &[], None);
        assert_eq!(digest.episodes.len(), 2, "{:?}", digest.episodes);
        let last = digest.episodes.last().unwrap();
        assert_eq!(last.from, t(60));
        assert_eq!(last.to, t(900));
        assert_eq!(last.target.as_deref(), Some("Safari — \"Paper\""));
        assert!(
            digest
                .episodes
                .iter()
                .all(|episode| episode.from < episode.to),
            "no zero-length segment: {:?}",
            digest.episodes
        );
        let rendered = digest.render();
        assert!(!rendered.contains("10:15–10:15"), "{rendered}");
    }

    #[test]
    fn a_focus_change_at_the_ring_start_names_the_opening_segment() {
        // The ring's oldest event is the switch itself. It belongs to this interval, so the
        // opening segment must carry its target instead of saying "no focus change recorded".
        let events = vec![focus(300, "Safari", "Paper"), click(320)];
        let digest = digest(t(0), t(900), &events, t(300), &[], None);
        let first = &digest.episodes[0];
        assert_eq!(first.from, t(300));
        assert_eq!(first.target.as_deref(), Some("Safari — \"Paper\""));
        assert_eq!(first.clicks, 1);
        assert_eq!(digest.episodes.len(), 1, "no zero-length segment before it");
        let rendered = digest.render();
        assert!(!rendered.contains("no focus change recorded"), "{rendered}");
    }

    #[test]
    fn more_segments_than_the_cap_fold_the_oldest_instead_of_dropping_them() {
        let events: Vec<AttentionEvent> = (0..30)
            .map(|i| focus(30 * (i + 1), "App", &format!("window {i}")))
            .collect();
        let digest = digest(t(0), t(900), &events, t(0), &[], None);
        assert_eq!(digest.episodes.len(), MAX_EPISODES);
        assert_eq!(digest.episodes.first().unwrap().from, t(0));
        assert!(digest.episodes[0].folded > 0);
        assert!(digest.covers_since());
        let rendered = digest.render();
        assert_eq!(rendered.lines().count(), MAX_EPISODES);
        assert!(
            rendered.contains("10 windows"),
            "the folded line counts the nameable windows, not the opening stretch: {rendered}"
        );
        assert!(
            rendered
                .lines()
                .next()
                .is_some_and(|line| line.starts_with("10:00")),
            "{rendered}"
        );
    }

    #[test]
    fn excerpts_are_new_bodies_different_from_the_current_one_capped_and_sanitized() {
        let long = "x".repeat(SPAN_TOKENS.read_chars() + 50);
        let spans = vec![
            span(10, "before the interval", 1),
            span(100, "the page the user left", 2),
            span(500, &long, 3),
            span(600, "the current body", 4),
        ];
        let digest = digest(t(0), t(900), &[], t(0), &spans, Some(4));
        let texts: Vec<&str> = digest.spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(digest.spans.len(), MAX_SPANS, "{texts:?}");
        assert!(
            !texts
                .iter()
                .any(|text| text.contains("before the interval"))
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("the page the user left"))
        );
        assert!(
            texts.iter().any(|text| text.ends_with('…')),
            "the long body is cut with an ellipsis: {texts:?}"
        );
        assert!(digest.spans.iter().any(|s| s.truncated));
        let rendered = digest.render();
        assert!(
            rendered.contains("\"the page the user left\""),
            "{rendered}"
        );

        // The lower bound is exclusive, and the cap above cannot show it: a span at exactly
        // `since` belongs to the previous interval. With nothing newer competing, only the
        // in-interval span may appear (F7).
        let boundary = vec![
            span(0, "at the interval start", 9),
            span(500, "the page the user left", 2),
        ];
        // The local `digest` above shadows the function, so call it qualified here.
        let boundary_digest = super::digest(t(0), t(900), &[], t(0), &boundary, None);
        let boundary_texts: Vec<&str> = boundary_digest
            .spans
            .iter()
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(
            boundary_texts,
            vec!["the page the user left"],
            "a body seen at `since` was delivered with the previous interval"
        );
    }

    #[test]
    fn the_digest_limits_rule_how_many_spans_and_how_much_text_a_look_carries() {
        let spans = [
            span(100, "alpha", 1),
            span(200, "beta", 2),
            span(300, "gamma", 3),
        ];
        let none = digest_with_limits(
            t(0),
            t(900),
            &[],
            t(0),
            &spans,
            None,
            DigestLimits {
                max_spans: 0,
                ..DigestLimits::default()
            },
        );
        assert!(
            none.spans.is_empty(),
            "0 spans keeps the digest to episodes"
        );
        let one = digest_with_limits(
            t(0),
            t(900),
            &[],
            t(0),
            &spans,
            None,
            DigestLimits {
                max_spans: 1,
                ..DigestLimits::default()
            },
        );
        assert_eq!(one.spans.len(), 1);
        assert_eq!(one.spans[0].text, "gamma", "the newest span is kept");
        let small = TextBudget::from_tokens(100);
        let narrow = digest_with_limits(
            t(0),
            t(900),
            &[],
            t(0),
            &[span(100, &"x".repeat(1_000), 1)],
            None,
            DigestLimits {
                max_spans: 2,
                span_tokens: small,
            },
        );
        assert!(narrow.spans[0].truncated);
        assert!(narrow.spans[0].text.chars().count() <= small.read_chars() + 1);
    }

    #[test]
    fn a_tail_anchored_span_keeps_its_end_when_the_excerpt_is_cut() {
        let long = format!("{}TAIL", "x".repeat(SPAN_TOKENS.read_chars() + 50));
        let mut tail = span(500, &long, 3);
        tail.anchor = BodyAnchor::Tail;
        let digest = digest(t(0), t(900), &[], t(0), &[tail], None);
        let excerpt = &digest.spans[0];
        assert!(excerpt.truncated);
        assert!(excerpt.text.starts_with('…'), "{}", excerpt.text);
        assert!(excerpt.text.ends_with("TAIL"), "{}", excerpt.text);
    }

    #[test]
    fn a_viewport_anchor_renders_its_ratio_as_a_percentage() {
        let mut scrolled = span(100, "the page", 2);
        scrolled.anchor = BodyAnchor::Viewport { scroll_pct: 0.4 };
        let digest = digest(t(0), t(900), &[], t(0), &[scrolled], None);
        let rendered = digest.render();
        assert!(rendered.contains("(scroll 40%)"), "{rendered}");
    }

    #[test]
    fn a_switch_at_since_names_the_opening_but_its_actions_do_not_count() {
        // The previous digest ends at this instant and cannot render a zero-length segment, so
        // the boundary switch names this interval's opening segment. A click at the boundary
        // instant was already counted by the previous interval and stays out here.
        let events = vec![focus(0, "Safari", "Paper"), click(0), click(10)];
        let digest = digest(t(0), t(900), &events, t(0), &[], None);
        assert_eq!(
            digest.episodes[0].target.as_deref(),
            Some("Safari — \"Paper\"")
        );
        assert_eq!(digest.episodes[0].clicks, 1, "the boundary click stays out");
    }
}
