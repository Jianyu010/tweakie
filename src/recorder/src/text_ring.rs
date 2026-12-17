//! The text-span ring (spec §2.2, #327): the last pages' bodies beside the event ring, in
//! memory only. It answers "what did the page I just left say?" where the frame track answered
//! "what did it look like".
//!
//! The body is stored in clear because the model needs it. Privacy comes from being memory-only
//! plus the clearing policies (pause, allowlist, policy revision, conversation switch, process
//! exit), never from hashing. `hash` only deduplicates an unchanged target (spec §2.2).
//!
//! The recorder is L2 and must not read text itself: the Probe reads and slices a body, then
//! calls [`crate::api::Recorder::record_span`] (plan S5-1 layer rule).

use std::collections::VecDeque;

use common::tokens::{take_prefix, take_suffix};
use contracts::{BodyAnchor, TargetKey, TextBudget, TextSpan};

/// A hard cap on the ring, so a page of churn cannot grow it without bound. The number of spans
/// a consumer sends is a separate, smaller limit (`text-span-keep`, S5-2); this is the ring's own
/// capacity, like `MAX_EVENTS` for the event track.
pub(crate) const MAX_SPANS: usize = 200;

/// The newest spans, oldest first, at most `keep` of them: what an attention clip carries
/// (`text-span-keep`, spec §2.2).
pub(crate) fn recent(spans: &VecDeque<TextSpan>, keep: usize) -> Vec<TextSpan> {
    let skip = spans.len().saturating_sub(keep);
    spans.iter().skip(skip).cloned().collect()
}

pub(crate) struct TextRing {
    /// Oldest first, as the event track keeps its events.
    spans: VecDeque<TextSpan>,
    max_tokens: TextBudget,
}

impl TextRing {
    pub(crate) fn new(max_tokens: TextBudget) -> Self {
        Self {
            spans: VecDeque::new(),
            max_tokens,
        }
    }

    /// Re-caps stored bodies (`text-span-tokens` changed in Settings). A smaller budget
    /// truncates the bodies already held, so the next snapshot honours the new promise.
    pub(crate) fn set_max_tokens(&mut self, max_tokens: TextBudget) {
        self.max_tokens = max_tokens;
        let max = self.max_tokens.tokens();
        for span in &mut self.spans {
            span.text = capped(std::mem::take(&mut span.text), span.anchor, max);
        }
    }

    /// Records one span. A span whose target and body hash match a span already in the ring
    /// refreshes that entry instead of adding a duplicate: the page did not change, so it stays
    /// one entry. The refreshed entry moves to the back, because the ring is read by position: a
    /// page the user came back to is the newest one, even though it was first seen earlier.
    /// Returns whether the ring now holds a new body.
    pub(crate) fn record(&mut self, mut span: TextSpan) -> bool {
        span.text = capped(
            std::mem::take(&mut span.text),
            span.anchor,
            self.max_tokens.tokens(),
        );
        if let Some(index) = self.spans.iter().position(|old| {
            // A re-cap keeps the entry's old hash over the longer body, so an equal body at the
            // same anchor matches too and refreshes the hash to the sampler's current one.
            same_target(&old.target, &span.target)
                && (old.hash == span.hash || (old.anchor == span.anchor && old.text == span.text))
        }) {
            let mut existing = self.spans.remove(index).expect("found by position");
            existing.at = span.at;
            existing.hash = span.hash;
            // The body may have been re-read at a different budget or length since the entry was
            // stored; the fresh sample is the current one. A label that is known now replaces the
            // old one, and a sample without a name keeps it.
            existing.text = span.text;
            existing.total_chars = span.total_chars;
            existing.anchor = span.anchor;
            let mut target = span.target;
            if target.app_name.is_none() {
                target.app_name = existing.target.app_name.take();
            }
            existing.target = target;
            self.spans.push_back(existing);
            return false;
        }
        self.spans.push_back(span);
        while self.spans.len() > MAX_SPANS {
            self.spans.pop_front();
        }
        true
    }

    pub(crate) fn clear(&mut self) {
        self.spans.clear();
    }

    /// The entries, oldest first; a snapshot slices the newest through [`recent`].
    pub(crate) fn spans(&self) -> &VecDeque<TextSpan> {
        &self.spans
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.spans.len()
    }
}

/// Whether two targets name the same source for dedupe: the identity fields only. `app_name` is
/// a display label, so a name that appears or changes between samples must not make a duplicate.
fn same_target(a: &TargetKey, b: &TargetKey) -> bool {
    a.app_id == b.app_id && a.host == b.host && a.document == b.document
}

/// Re-cap one stored body in the anchor's direction: a tail-anchored body keeps its end (the
/// newest text), everything else keeps its start, matching the reader's slice.
fn capped(text: String, anchor: BodyAnchor, max_tokens: usize) -> String {
    let (kept, _) = if matches!(anchor, BodyAnchor::Tail) {
        take_suffix(&text, max_tokens)
    } else {
        take_prefix(&text, max_tokens)
    };
    kept.to_owned()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use contracts::{BodyAnchor, TargetKey};

    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn span(target: &str, body: &str, hash: u64) -> TextSpan {
        TextSpan {
            at: at(1),
            target: TargetKey {
                app_id: Some("edge.exe".into()),
                app_name: Some("Microsoft Edge".into()),
                host: Some(target.into()),
                document: None,
            },
            text: body.into(),
            total_chars: body.chars().count(),
            anchor: BodyAnchor::Head,
            hash,
        }
    }

    #[test]
    fn a_recorded_span_is_in_the_ring() {
        let mut ring = TextRing::new(TextBudget::from_tokens(400));
        assert!(ring.record(span("example.com", "first", 1)));
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.spans()[0].text, "first");
    }

    #[test]
    fn the_same_target_and_body_refreshes_instead_of_duplicating() {
        let mut ring = TextRing::new(TextBudget::from_tokens(400));
        ring.record(span("example.com", "same", 7));
        let mut again = span("example.com", "same", 7);
        again.at = at(9);
        assert!(!ring.record(again), "an unchanged page is not a new entry");
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.spans()[0].at, at(9), "the revisit refreshes its time");
    }

    #[test]
    fn a_changed_app_name_does_not_make_a_duplicate_entry() {
        let mut ring = TextRing::new(TextBudget::from_tokens(400));
        ring.record(span("example.com", "same", 7));
        let mut renamed = span("example.com", "same", 7);
        renamed.target.app_name = None;
        assert!(
            !ring.record(renamed),
            "the display name is not part of the dedupe key"
        );
        assert_eq!(ring.len(), 1);
        assert_eq!(
            ring.spans()[0].target.app_name.as_deref(),
            Some("Microsoft Edge"),
            "a sample without a name keeps the known label"
        );
    }

    #[test]
    fn a_re_capped_span_still_matches_the_same_page_at_the_new_budget() {
        let mut ring = TextRing::new(TextBudget::from_tokens(4));
        ring.record(span("example.com", "abcdefgh", 1));
        ring.set_max_tokens(TextBudget::from_tokens(1));
        assert_eq!(ring.spans()[0].text, "abcd");
        // At the smaller budget the sampler hashes the shortened body (2, not 1).
        assert!(
            !ring.record(span("example.com", "abcd", 2)),
            "the re-capped entry is the same page"
        );
        assert_eq!(ring.len(), 1);
        assert_eq!(
            ring.spans()[0].hash,
            2,
            "the refreshed entry carries the current hash"
        );
    }

    #[test]
    fn a_duplicate_refresh_restores_the_current_body_after_a_budget_change() {
        let mut ring = TextRing::new(TextBudget::from_tokens(4));
        ring.record(span("example.com", "abcdefgh", 1));
        ring.set_max_tokens(TextBudget::from_tokens(1));
        assert_eq!(ring.spans()[0].text, "abcd");
        ring.set_max_tokens(TextBudget::from_tokens(4));
        assert!(!ring.record(span("example.com", "abcdefgh", 1)));
        assert_eq!(
            ring.spans()[0].text,
            "abcdefgh",
            "the fresh sample is the current body"
        );
    }

    #[test]
    fn a_page_the_user_came_back_to_becomes_the_newest_entry() {
        let mut ring = TextRing::new(TextBudget::from_tokens(400));
        ring.record(span("a.example", "page a", 1));
        ring.record(span("b.example", "page b", 2));
        // The body is unchanged, so this is one entry — but its position is now the newest.
        assert!(!ring.record(span("a.example", "page a", 1)));
        let texts: Vec<_> = ring.spans().iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["page b", "page a"]);
        assert_eq!(
            recent(ring.spans(), 1)[0].text,
            "page a",
            "the newest slice is the page just revisited"
        );
    }

    #[test]
    fn a_changed_body_on_the_same_target_is_a_new_entry() {
        let mut ring = TextRing::new(TextBudget::from_tokens(400));
        ring.record(span("example.com", "before", 1));
        assert!(ring.record(span("example.com", "after", 2)));
        assert_eq!(ring.len(), 2);
    }

    #[test]
    fn the_ring_drops_the_oldest_span_at_its_capacity() {
        let mut ring = TextRing::new(TextBudget::from_tokens(400));
        for index in 0..=MAX_SPANS {
            ring.record(span("example.com", &format!("page {index}"), index as u64));
        }
        assert_eq!(ring.len(), MAX_SPANS);
        assert_eq!(ring.spans().front().unwrap().text, "page 1");
        assert_eq!(
            ring.spans().back().unwrap().text,
            format!("page {MAX_SPANS}")
        );
    }

    #[test]
    fn a_body_longer_than_the_cap_is_truncated_without_splitting_a_character() {
        let mut ring = TextRing::new(TextBudget::from_tokens(4));
        let body = "汉".repeat(10);
        ring.record(span("example.com", &body, 1));
        assert_eq!(ring.spans()[0].text, "汉汉汉汉");
        assert_eq!(
            ring.spans()[0].total_chars,
            10,
            "the source length is not the slice length"
        );
    }

    #[test]
    fn a_tail_body_is_capped_from_the_end() {
        let mut ring = TextRing::new(TextBudget::from_tokens(1));
        let mut tail = span("example.com", "abcdef", 1);
        tail.anchor = BodyAnchor::Tail;
        ring.record(tail);
        assert_eq!(ring.spans()[0].text, "cdef", "the newest text is kept");
    }

    #[test]
    fn shrinking_the_budget_caps_each_body_in_its_anchor_direction() {
        let mut ring = TextRing::new(TextBudget::from_tokens(4));
        ring.record(span("example.com", "abcdefgh", 1));
        let mut tail = span("example.com", "abcdefgh", 2);
        tail.anchor = BodyAnchor::Tail;
        ring.record(tail);
        ring.set_max_tokens(TextBudget::from_tokens(1));
        let texts: Vec<_> = ring.spans().iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["abcd", "efgh"]);
    }

    #[test]
    fn recent_returns_the_newest_spans_oldest_first() {
        let mut ring = TextRing::new(TextBudget::from_tokens(400));
        for index in 0..5 {
            ring.record(span("example.com", &format!("page {index}"), index as u64));
        }
        let newest = recent(ring.spans(), 2);
        assert_eq!(
            newest.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(),
            ["page 3", "page 4"]
        );
        assert_eq!(recent(ring.spans(), 99).len(), 5);
    }

    #[test]
    fn clear_empties_the_ring() {
        let mut ring = TextRing::new(TextBudget::from_tokens(400));
        ring.record(span("example.com", "first", 1));
        ring.clear();
        assert_eq!(ring.len(), 0);
    }
}
