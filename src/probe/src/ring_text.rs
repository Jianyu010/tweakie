//! The text ring's model-facing view (issue #599): a derived item per stored span, not the raw
//! entry. The ask's recorder text consumes it (issue #602); the proactive digest shares the
//! anchor-aware excerpt and label helpers.
//!
//! An item keeps what a model can use: when the span was sampled, a short source label, the
//! anchor (when it is not the head) and an excerpt cut in the anchor's direction, plus the
//! source length only when the excerpt is shorter than the source. The dedupe hash and the raw
//! app id stay out.

use std::time::SystemTime;

use common::one_line;
use common::rfc3339_utc;
use common::tokens::{take_prefix, take_suffix};
use contracts::{BodyAnchor, TargetKey, TextBudget, TextSpan};

/// Longest source label rendered from an untrusted locator or app name.
const MAX_SOURCE_CHARS: usize = 200;

/// One text-ring span as a model-facing item.
#[derive(Debug, Clone, PartialEq)]
pub struct RingItem {
    /// When the span was sampled.
    pub at: SystemTime,
    /// Short label for where the text is from: the URL host, the document path, or the app
    /// display name. Empty when the target names none of them; the raw app id is never a label.
    pub source: String,
    /// Where the excerpt starts in the source; the head is the default and omitted when rendered.
    pub anchor: BodyAnchor,
    /// The excerpt, one line and cut to the item's token budget in the anchor's direction. A cut
    /// is marked with an ellipsis on the side that was dropped.
    pub text: String,
    /// The source length in characters, present only when `text` is shorter than the source.
    pub total_chars: Option<usize>,
}

impl RingItem {
    fn from_span(span: &TextSpan, tokens: usize) -> Self {
        let line = one_line(&span.text, usize::MAX);
        let (text, cut) = excerpt(&line, span.anchor, tokens);
        let stored_chars = span.text.chars().count();
        let source_chars = span.total_chars.max(stored_chars);
        Self {
            at: span.at,
            source: source_label(&span.target),
            anchor: span.anchor,
            text,
            total_chars: (cut || source_chars > stored_chars).then_some(source_chars),
        }
    }

    /// One line: `HH:MM (source, anchor): "text" [N chars in all]`. The head anchor and an empty
    /// source are omitted; the length appears only for a cut excerpt.
    pub fn render(&self) -> String {
        let mut meta: Vec<String> = Vec::new();
        if !self.source.is_empty() {
            meta.push(self.source.clone());
        }
        if self.anchor != BodyAnchor::Head {
            meta.push(anchor_label(self.anchor));
        }
        let head = if meta.is_empty() {
            hhmm(self.at)
        } else {
            format!("{} ({})", hhmm(self.at), meta.join(", "))
        };
        let mut line = format!("{head}: \"{}\"", self.text);
        if let Some(total) = self.total_chars {
            line.push_str(&format!(" [{total} chars in all]"));
        }
        line
    }
}

/// Derive items for the spans that appeared in `(since, at]`, newest first, at most `max_items`,
/// each cut to `tokens` in its anchor's direction. The interval bounds are the digest's: a span
/// at `since` belongs to the previous interval, one at `at` to this one.
pub fn ring_items(
    spans: &[TextSpan],
    since: SystemTime,
    at: SystemTime,
    max_items: usize,
    tokens: TextBudget,
) -> Vec<RingItem> {
    ring_items_except(spans, since, at, max_items, tokens, None)
}

/// [`ring_items`], leaving out spans whose body hash is `except` (the page the user is still on,
/// which the ask already carries as the live reader body).
pub fn ring_items_except(
    spans: &[TextSpan],
    since: SystemTime,
    at: SystemTime,
    max_items: usize,
    tokens: TextBudget,
    except: Option<u64>,
) -> Vec<RingItem> {
    let mut in_interval: Vec<&TextSpan> = spans
        .iter()
        .filter(|span| span.at > since && span.at <= at)
        .filter(|span| except != Some(span.hash))
        .collect();
    in_interval.sort_by_key(|span| std::cmp::Reverse(span.at));
    in_interval
        .into_iter()
        .take(max_items)
        .map(|span| RingItem::from_span(span, tokens.tokens()))
        .collect()
}

/// Cut `text` to `tokens` estimated tokens in the anchor's direction: a tail-anchored body keeps
/// its end (its newest text), everything else keeps its start. The ellipsis marks the cut side.
pub fn excerpt(text: &str, anchor: BodyAnchor, tokens: usize) -> (String, bool) {
    if matches!(anchor, BodyAnchor::Tail) {
        let (kept, cut) = take_suffix(text, tokens);
        if cut {
            (format!("…{kept}"), true)
        } else {
            (kept.to_owned(), false)
        }
    } else {
        let (kept, cut) = take_prefix(text, tokens);
        if cut {
            (format!("{kept}…"), true)
        } else {
            (kept.to_owned(), false)
        }
    }
}

/// The short label a model sees for the span's source: the host first (one site stays one place
/// across pages), then the document path, then the app display name. The raw app id never
/// becomes a label (on Windows it is the executable path); with none of the three the source is
/// empty. Sanitized and bounded like any untrusted locator.
fn source_label(target: &TargetKey) -> String {
    [
        target.host.as_deref(),
        target.document.as_deref(),
        target.app_name.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|value| !value.is_empty())
    .map(|value| one_line(value, MAX_SOURCE_CHARS))
    .unwrap_or_default()
}

/// `10:32` in UTC. The date is in the heading the caller adds from `since`/`at`, so episodes stay
/// short.
pub fn hhmm(at: SystemTime) -> String {
    let stamp = rfc3339_utc(at);
    stamp.get(11..16).unwrap_or(&stamp).to_owned()
}

/// Short label for a body anchor: the head is the default and omitted by callers that render it.
pub fn anchor_label(anchor: BodyAnchor) -> String {
    match anchor {
        BodyAnchor::Selection => "selection".into(),
        BodyAnchor::Viewport { scroll_pct } => format!("scroll {:.0}%", scroll_pct * 100.0),
        BodyAnchor::Page { page } => format!("page {page}"),
        BodyAnchor::Line { line } => format!("line {line}"),
        BodyAnchor::Timecode { anchor_s } => format!("at {anchor_s:.0}s"),
        BodyAnchor::Tail => "end".into(),
        BodyAnchor::Head => "start".into(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn t(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(10 * 3_600 + secs)
    }

    fn span(at: u64, target: TargetKey, text: &str, total_chars: usize) -> TextSpan {
        TextSpan {
            at: t(at),
            target,
            text: text.into(),
            total_chars,
            anchor: BodyAnchor::Head,
            hash: 7,
        }
    }

    fn web() -> TargetKey {
        TargetKey {
            app_id: Some("C:\\Program Files\\Edge\\msedge.exe".into()),
            app_name: Some("Microsoft Edge".into()),
            host: Some("example.com".into()),
            document: None,
        }
    }

    #[test]
    fn items_are_newest_first_and_bounded_by_the_interval() {
        let spans = vec![
            span(0, web(), "at the start", 12),
            span(30, web(), "older", 5),
            span(90, web(), "newer", 5),
            span(200, web(), "after the interval", 18),
        ];
        let items = ring_items(&spans, t(0), t(100), 10, TextBudget::from_tokens(400));
        let texts: Vec<&str> = items.iter().map(|item| item.text.as_str()).collect();
        assert_eq!(texts, ["newer", "older"]);

        let capped = ring_items(&spans, t(0), t(100), 1, TextBudget::from_tokens(400));
        assert_eq!(capped.len(), 1);
        assert_eq!(capped[0].text, "newer");
    }

    #[test]
    fn the_source_label_prefers_host_then_document_then_name_and_never_the_id() {
        let host = RingItem::from_span(&span(1, web(), "text", 4), 400);
        assert_eq!(host.source, "example.com");

        let document = TargetKey {
            host: None,
            document: Some("C:\\docs\\paper.pdf".into()),
            ..web()
        };
        assert_eq!(
            RingItem::from_span(&span(1, document, "text", 4), 400).source,
            "C:\\docs\\paper.pdf"
        );

        let named = TargetKey {
            app_id: Some("WINWORD.EXE".into()),
            app_name: Some("Microsoft Word".into()),
            host: None,
            document: None,
        };
        assert_eq!(
            RingItem::from_span(&span(1, named, "text", 4), 400).source,
            "Microsoft Word"
        );

        let id_only = TargetKey {
            app_id: Some("C:\\Program Files\\Notepad\\notepad.exe".into()),
            ..TargetKey::default()
        };
        let item = RingItem::from_span(&span(1, id_only, "text", 4), 400);
        assert_eq!(item.source, "", "the raw app id is not a label");
        assert_eq!(item.render(), "10:00: \"text\"");
    }

    #[test]
    fn a_tail_body_is_cut_from_the_end_and_marks_the_dropped_side() {
        let mut tail = span(30, web(), "abcdefgh", 8);
        tail.anchor = BodyAnchor::Tail;
        let items = ring_items(&[tail], t(0), t(60), 1, TextBudget::from_tokens(1));
        assert_eq!(items[0].text, "…efgh", "the newest text, cut before it");
        assert_eq!(items[0].total_chars, Some(8));
        assert_eq!(
            items[0].render(),
            "10:00 (example.com, end): \"…efgh\" [8 chars in all]"
        );
    }

    #[test]
    fn a_head_body_cuts_from_the_start_and_the_length_appears_only_when_cut() {
        let short = ring_items(
            &[span(30, web(), "abcd", 4)],
            t(0),
            t(60),
            1,
            TextBudget::from_tokens(1),
        );
        assert_eq!(short[0].text, "abcd");
        assert_eq!(short[0].total_chars, None);
        assert_eq!(short[0].render(), "10:00 (example.com): \"abcd\"");

        let cut = ring_items(
            &[span(30, web(), "abcdefgh", 8)],
            t(0),
            t(60),
            1,
            TextBudget::from_tokens(1),
        );
        assert_eq!(cut[0].text, "abcd…");
        assert_eq!(cut[0].total_chars, Some(8));
        assert_eq!(
            cut[0].render(),
            "10:00 (example.com): \"abcd…\" [8 chars in all]"
        );
    }

    #[test]
    fn the_hash_and_raw_app_id_never_reach_the_item() {
        let items = ring_items(
            &[span(30, web(), "abcd", 4)],
            t(0),
            t(60),
            1,
            TextBudget::from_tokens(400),
        );
        let rendered = items[0].render();
        assert!(!rendered.contains("msedge.exe"));
        assert!(!rendered.contains("Microsoft Edge"));
        assert_eq!(
            rendered, "10:00 (example.com): \"abcd\"",
            "the source label is the host, not the id or the name"
        );
    }

    #[test]
    fn a_body_already_shorter_than_its_source_keeps_the_source_length() {
        let items = ring_items(
            &[span(30, web(), "abcd", 320)],
            t(0),
            t(60),
            1,
            TextBudget::from_tokens(400),
        );
        assert_eq!(items[0].total_chars, Some(320));
    }
}
