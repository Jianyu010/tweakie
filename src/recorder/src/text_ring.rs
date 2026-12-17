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
    /// Parallel to `spans`: set when the budget changed after the body was stored. Its hash then
    /// describes the slice at the old budget, and a re-cap cannot reproduce the reader's window
    /// (a selection or a bottom-clamped viewport depends on the source), so the next sample of
    /// the same target and anchor replaces the entry whatever its body says.
    stale: VecDeque<bool>,
    max_tokens: TextBudget,
}

impl TextRing {
    pub(crate) fn new(max_tokens: TextBudget) -> Self {
        Self {
            spans: VecDeque::new(),
            stale: VecDeque::new(),
            max_tokens,
        }
    }

    /// Re-caps stored bodies (`text-span-tokens` changed in Settings). A smaller budget
    /// truncates the bodies already held, so the next snapshot honours the new promise.
    pub(crate) fn set_max_tokens(&mut self, max_tokens: TextBudget) {
        let changed = max_tokens.tokens() != self.max_tokens.tokens();
        self.max_tokens = max_tokens;
        let max = self.max_tokens.tokens();
        for (span, stale) in self.spans.iter_mut().zip(self.stale.iter_mut()) {
            span.text = capped(std::mem::take(&mut span.text), span.anchor, max);
            *stale |= changed;
        }
    }

    /// Records one span. A span whose target and body hash match a span already in the ring
    /// refreshes that entry instead of adding a duplicate: the page did not change, so it stays
    /// one entry. The refreshed entry moves to the back, because the ring is read by position: a
    /// page the user came back to is the newest one, even though it was first seen earlier.
    /// Returns whether the ring now holds a new body.
    pub(crate) fn record(&mut self, mut span: TextSpan) -> bool {
        let read_chars = span.text.chars().count();
        span.text = capped(
            std::mem::take(&mut span.text),
            span.anchor,
            self.max_tokens.tokens(),
        );
        // The sampler hashed the body it read; if the budget shrank between that read and this
        // call, the capped body no longer matches the hash, so the entry is stale like a re-cap.
        let capped_new = span.text.chars().count() != read_chars;
        // An exact hash match wins over a stale entry, or a stale entry could preempt the entry
        // the sample really repeats and leave two entries for one page.
        let hash_match = self
            .spans
            .iter()
            .position(|old| same_target(&old.target, &span.target) && old.hash == span.hash);
        let stale_match = self.spans.iter().enumerate().rposition(|(index, old)| {
            self.stale[index] && same_target(&old.target, &span.target) && old.anchor == span.anchor
        });
        if let Some(index) = hash_match.or(stale_match) {
            let mut existing = self.spans.remove(index).expect("found by position");
            self.stale.remove(index);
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
            self.stale.push_back(capped_new);
            return false;
        }
        self.spans.push_back(span);
        self.stale.push_back(capped_new);
        while self.spans.len() > MAX_SPANS {
            self.spans.pop_front();
            self.stale.pop_front();
        }
        true
    }

    pub(crate) fn clear(&mut self) {
        self.spans.clear();
        self.stale.clear();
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
    fn a_re_capped_selection_is_replaced_by_the_fresh_reader_window() {
        let mut ring = TextRing::new(TextBudget::from_tokens(2));
        let mut selection = span("example.com", "xxMIDyy", 1);
        selection.anchor = BodyAnchor::Selection;
        ring.record(selection);
        ring.set_max_tokens(TextBudget::from_tokens(1));
        // The re-cap cannot reproduce the reader's window around the selection, so the fresh
        // sample replaces the derived excerpt whatever text it carries.
        let mut fresh = span("example.com", "MIDy", 2);
        fresh.anchor = BodyAnchor::Selection;
        assert!(!ring.record(fresh));
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.spans()[0].text, "MIDy");
        assert_eq!(ring.spans()[0].hash, 2);
    }

    #[test]
    fn a_re_capped_bottom_viewport_is_replaced_by_the_fresh_window() {
        let mut ring = TextRing::new(TextBudget::from_tokens(2));
        let mut bottom = span("example.com", "abcdef", 1);
        bottom.anchor = BodyAnchor::Viewport { scroll_pct: 1.0 };
        ring.record(bottom);
        ring.set_max_tokens(TextBudget::from_tokens(1));
        let mut fresh = span("example.com", "cdef", 2);
        fresh.anchor = BodyAnchor::Viewport { scroll_pct: 1.0 };
        assert!(!ring.record(fresh), "the fresh window is the same page");
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.spans()[0].text, "cdef");
    }

    #[test]
    fn growing_the_budget_after_a_re_read_refreshes_the_same_entry() {
        let mut ring = TextRing::new(TextBudget::from_tokens(4));
        ring.record(span("example.com", "abcdefgh", 1));
        ring.set_max_tokens(TextBudget::from_tokens(1));
        // Re-read at the small budget, then grow back and re-read the longer window.
        assert!(!ring.record(span("example.com", "abcd", 2)));
        ring.set_max_tokens(TextBudget::from_tokens(4));
        assert!(
            !ring.record(span("example.com", "abcdefgh", 1)),
            "the grown window is the same page, not a second entry"
        );
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.spans()[0].text, "abcdefgh");
    }

    #[test]
    fn an_exact_hash_match_wins_over_a_stale_entry_on_the_same_target() {
        let mut ring = TextRing::new(TextBudget::from_tokens(4));
        ring.record(span("example.com", "first body", 1));
        ring.record(span("example.com", "second body", 2));
        ring.set_max_tokens(TextBudget::from_tokens(2));
        // The sample repeats the older body exactly: it refreshes that entry, not the newer
        // stale one, so the newer entry stays as its own body.
        assert!(!ring.record(span("example.com", "first body", 1)));
        assert_eq!(ring.len(), 2);
        let hashes: Vec<_> = ring.spans().iter().map(|s| s.hash).collect();
        assert_eq!(hashes, [2, 1]);
    }

    #[test]
    fn a_stale_sample_without_a_hash_match_replaces_the_newest_stale_entry() {
        let mut ring = TextRing::new(TextBudget::from_tokens(4));
        ring.record(span("example.com", "first body", 1));
        ring.record(span("example.com", "second body", 2));
        ring.set_max_tokens(TextBudget::from_tokens(2));
        // The fresh window at the new budget carries a new hash and replaces the newest stale
        // entry only; the earlier body stays.
        assert!(!ring.record(span("example.com", "second", 3)));
        assert_eq!(ring.len(), 2);
        let hashes: Vec<_> = ring.spans().iter().map(|s| s.hash).collect();
        assert_eq!(hashes, [1, 3]);
    }

    #[test]
    fn a_body_capped_on_arrival_is_stale_and_the_next_sample_replaces_it() {
        let mut ring = TextRing::new(TextBudget::from_tokens(1));
        // The sampler read its body under a larger budget than the ring now honours.
        ring.record(span("example.com", "abcdefgh", 1));
        assert_eq!(ring.spans()[0].text, "abcd");
        assert!(
            !ring.record(span("example.com", "abcd", 2)),
            "the fresh sample at the ring's budget replaces the capped one"
        );
        assert_eq!(ring.len(), 1);
        assert_eq!(ring.spans()[0].hash, 2);
        assert_eq!(ring.spans()[0].text, "abcd");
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
