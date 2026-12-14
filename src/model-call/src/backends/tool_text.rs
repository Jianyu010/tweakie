//! Tool calls written as text (#546, #573): a model whose relay does not translate the provider
//! tool protocol may print markup such as DeepSeek's DSML in its visible answer. The guard holds
//! the tail of the text stream, detects the opener, and parses the first complete call so the
//! round can continue. Malformed markup stays fail-closed.

use std::sync::atomic::{AtomicU64, Ordering};

use contracts::{ToolCall, ToolCallId};
use serde_json::{Map, Value};

use crate::tools::parse_function;

pub(crate) const TOOL_MARKUP_MESSAGE: &str = "The model wrote tool calls as text instead of using the tool protocol. Step-by-step cannot \
     continue; retry, or choose an agent that supports Tweakie's tools.";

/// What a text delta yields: prose that is safe to show, or the stream is holding markup.
pub(crate) enum Ready {
    Text(String),
    Markup,
}

/// Visible text of one stream, held back by a few characters so a marker split across deltas is
/// still caught. Once an opener appears the rest is held and parsed at the end of the stream.
#[derive(Default)]
pub(crate) struct TextGuard {
    held: String,
    markup: bool,
}

impl TextGuard {
    /// The text that is safe to show now. At most [`GUARD_TAIL`] characters stay behind, so no
    /// prose is delayed noticeably. The prose before an opener is returned once, then the rest is
    /// held for the parse.
    pub(crate) fn push(&mut self, text: &str) -> Ready {
        self.held.push_str(text);
        if self.markup {
            return Ready::Markup;
        }
        if let Some(at) = markup_start(&self.held) {
            self.markup = true;
            let preamble = self.held[..at].to_owned();
            return if preamble.is_empty() {
                Ready::Markup
            } else {
                Ready::Text(preamble)
            };
        }
        let cut = tail_start(&self.held);
        Ready::Text(self.held.drain(..cut).collect())
    }

    pub(crate) fn is_markup(&self) -> bool {
        self.markup
    }

    /// The prose still held when the stream ends. Empty once markup was seen.
    pub(crate) fn finish(&mut self) -> String {
        if self.markup {
            self.held.clear();
            String::new()
        } else {
            std::mem::take(&mut self.held)
        }
    }

    /// Every complete call in the held markup, in order. `None` is a truncated call; an empty
    /// list is no call at all. Call before `finish`.
    pub(crate) fn calls(&self) -> Option<Vec<ToolCall>> {
        parse_markup(&self.held)
    }
}

/// Characters kept back across deltas: longer than any marker, so a marker split at any point
/// is completed in the buffer before it is checked.
const GUARD_TAIL: usize = 10;

/// The earliest tool-call markup opener. Both the full-width and ASCII bar spellings are seen in
/// practice; matching the opener plus `DSML` avoids failing an answer that merely discusses the
/// format.
fn markup_start(text: &str) -> Option<usize> {
    ["<｜DSML", "<｜｜DSML", "<|DSML", "<||DSML"]
        .iter()
        .filter_map(|marker| text.find(marker))
        .min()
}

/// The byte index where the last [`GUARD_TAIL`] characters start.
fn tail_start(text: &str) -> usize {
    text.char_indices()
        .rev()
        .nth(GUARD_TAIL - 1)
        .map_or(0, |(index, _)| index)
}

/// Parses every complete DSML call in `text`, in order: `invoke name="…"` with
/// `parameter name="…"` values. A call whose closer is missing makes the whole block `None`, so
/// a truncated stream is never answered as if it were complete. DSML has no call id, so one is
/// generated per call; the typed parse validates the name and arguments and turns anything
/// unknown or malformed into `TweakieTool::Unknown`, which is answered but never executed.
fn parse_markup(text: &str) -> Option<Vec<ToolCall>> {
    let mut calls = Vec::new();
    let mut rest = text;
    loop {
        let Some(at) = rest.find("invoke name=\"") else {
            return Some(calls);
        };
        let (call, tail) = parse_call(&rest[at..])?;
        calls.push(call);
        rest = tail;
    }
}

/// Parses one `invoke` block at the start of `text`, returning it and the rest after its closer.
/// Parameters are read one closing tag at a time, so tag text inside a value cannot end the block
/// early; a value that does contain a closing parameter tag makes the block fail closed.
fn parse_call(text: &str) -> Option<(ToolCall, &str)> {
    let after = &text["invoke name=\"".len()..];
    let name = after.get(..after.find('"')?)?;
    let mut rest = after.get(after.find('>')? + 1..)?;

    let mut input = Map::new();
    loop {
        rest = rest.trim_start();
        if let Some((0, end)) = closing_tag(rest, "invoke") {
            return Some((
                ToolCall {
                    id: next_id("toolu_text"),
                    tool: parse_function(name, &Value::Object(input)),
                },
                rest.get(end..)?,
            ));
        }
        let at = rest.find("parameter name=\"")?;
        if closing_tag(rest, "invoke").is_some_and(|(close, _)| close < at) {
            return None;
        }
        rest = rest.get(at + "parameter name=\"".len()..)?;
        let key = rest.get(..rest.find('"')?)?;
        let open = rest.find('>')?;
        let string = !rest.get(..open)?.contains("string=\"false\"");
        let value_start = rest.get(open + 1..)?;
        // A missing closer makes the value swallow the next element; a parameter closer that
        // appears after another opener belongs to that element, so the block fails closed.
        let stop = next_opener(value_start);
        let (close, end) = closing_tag(value_start, "parameter")?;
        if stop.is_some_and(|stop| close > stop) {
            return None;
        }
        let raw = value_start.get(..close)?;
        let value = if string {
            // Keep the value's own edge whitespace: an edit's text may start with indentation.
            let raw = raw
                .strip_prefix("\r\n")
                .or_else(|| raw.strip_prefix('\n'))
                .unwrap_or(raw);
            Value::String(raw.to_owned())
        } else {
            let trimmed = raw.trim();
            serde_json::from_str(trimmed).unwrap_or_else(|_| Value::String(trimmed.to_owned()))
        };
        input.insert(key.to_owned(), value);
        rest = value_start.get(end..)?;
    }
}

/// The next real parameter or invoke opener: a DSML tag prefix followed by the element name. A
/// value may mention `invoke name="…"` as plain text without matching it.
fn next_opener(text: &str) -> Option<usize> {
    let mut best: Option<usize> = None;
    for marker in ["<｜DSML", "<｜｜DSML", "<|DSML", "<||DSML"] {
        let mut from = 0;
        while let Some(offset) = text.get(from..)?.find(marker) {
            let at = from + offset;
            let after = text.get(at + marker.len()..)?;
            let name = after
                .trim_start_matches(['｜', '|'])
                .trim_start_matches(char::is_whitespace);
            if name.starts_with("parameter name=\"") || name.starts_with("invoke name=\"") {
                best = Some(best.map_or(at, |earliest| earliest.min(at)));
                break;
            }
            from = at + marker.len();
        }
    }
    best
}

/// The first closing tag named `tag` after `from`: the byte range of `</… tag>`, ending after its
/// `>`. Other closing tags inside a value are skipped, so only the real tag ends it.
fn closing_tag(text: &str, tag: &str) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some(offset) = text.get(from..)?.find("</") {
        let start = from + offset;
        let rest = text.get(start + 2..)?;
        let end = rest.find('>')?;
        if rest.get(..end)?.trim_end().ends_with(tag) {
            return Some((start, start + 2 + end + 1));
        }
        from = start + 2 + end + 1;
    }
    None
}

/// A call id for a provider stream that carried none.
pub(crate) fn next_id(prefix: &str) -> ToolCallId {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    ToolCallId(format!("{prefix}_{}", NEXT.fetch_add(1, Ordering::Relaxed)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::{EditMode, EditOp, InsertPosition, SnapshotScope, TweakieTool};

    fn forward(chunks: &[&str]) -> Option<String> {
        let mut guard = TextGuard::default();
        let mut out = String::new();
        for chunk in chunks {
            match guard.push(chunk) {
                Ready::Text(ready) => out += &ready,
                Ready::Markup => {}
            }
        }
        if guard.is_markup() {
            return None;
        }
        out += &guard.finish();
        Some(out)
    }

    #[test]
    fn prose_is_forwarded_intact_despite_the_guard_tail() {
        let text = "The paragraph says hello and keeps going.";
        let chunks: Vec<String> = text.chars().map(|c| c.to_string()).collect();
        let refs: Vec<&str> = chunks.iter().map(String::as_str).collect();
        assert_eq!(forward(&refs).as_deref(), Some(text));
    }

    #[test]
    fn an_answer_that_merely_names_dsml_is_forwarded() {
        assert_eq!(
            forward(&["DSML is a text format. "]).as_deref(),
            Some("DSML is a text format. ")
        );
    }

    #[test]
    fn a_complete_call_split_across_deltas_is_parsed() {
        let markup = concat!(
            "<｜｜DSML｜｜ calls>\n",
            "<｜｜DSML｜｜ invoke name=\"content.edit\">\n",
            "<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">r-1</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"op\" string=\"true\">insert</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"position\" string=\"true\">after</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"value\" string=\"true\">世界！很高兴见到你。</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"mode\" string=\"true\">apply</｜｜DSML｜｜ parameter>\n",
            "</｜｜DSML｜｜ invoke>\n",
            "</｜｜DSML｜｜ calls>"
        );
        let chunks: Vec<String> = markup.chars().map(|c| c.to_string()).collect();
        let mut guard = TextGuard::default();
        for chunk in &chunks {
            let _ = guard.push(chunk);
        }
        assert!(guard.is_markup());
        let calls = guard.calls().expect("a complete block");
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert!(call.id.0.starts_with("toolu_text_"));
        assert!(matches!(
            call.tool,
            TweakieTool::ContentEdit { ref request }
                if request.reference.0 == "r-1"
                    && request.op == EditOp::Insert
                    && request.position == InsertPosition::After
                    && request.value == "世界！很高兴见到你。"
                    && request.mode == EditMode::Apply
        ));
    }

    #[test]
    fn the_prose_before_a_marker_is_still_shown() {
        let markup = concat!(
            "Let me look. ",
            "<｜｜DSML｜｜ calls>\n",
            "<｜｜DSML｜｜ invoke name=\"content.read\">\n",
            "<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">r-1</｜｜DSML｜｜ parameter>\n",
            "</｜｜DSML｜｜ invoke>\n",
            "</｜｜DSML｜｜ calls>"
        );
        let mut guard = TextGuard::default();
        assert!(matches!(guard.push(markup), Ready::Text(text) if text == "Let me look. "));
        assert!(guard.is_markup());
        assert_eq!(guard.calls().map(|calls| calls.len()), Some(1));
    }

    #[test]
    fn an_invoke_without_its_closer_is_not_a_call() {
        let mut guard = TextGuard::default();
        let _ = guard.push(concat!(
            "<｜｜DSML｜｜ calls>\n",
            "<｜｜DSML｜｜ invoke name=\"content.read\">\n",
            "<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">r-1</｜｜DSML｜｜ parameter>\n"
        ));
        assert!(guard.is_markup());
        assert!(guard.calls().is_none());
    }

    #[test]
    fn the_ascii_bar_opener_is_detected_too() {
        let mut guard = TextGuard::default();
        assert!(matches!(guard.push("<|DSML|"), Ready::Markup));
        assert!(guard.is_markup());
    }

    #[test]
    fn an_incomplete_or_malformed_call_is_not_parsed() {
        let mut guard = TextGuard::default();
        let _ = guard.push("<｜｜DSML｜｜ calls> ...");
        assert!(guard.is_markup());
        assert_eq!(guard.calls().map(|calls| calls.len()), Some(0));
    }

    #[test]
    fn a_non_string_parameter_is_json() {
        let markup = concat!(
            "<｜｜DSML｜｜ calls>\n",
            "<｜｜DSML｜｜ invoke name=\"desktop.snapshot\">\n",
            "<｜｜DSML｜｜ parameter name=\"scope\" string=\"true\">bound-window</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"background\" string=\"false\">true</｜｜DSML｜｜ parameter>\n",
            "</｜｜DSML｜｜ invoke>\n",
            "</｜｜DSML｜｜ calls>"
        );
        let mut guard = TextGuard::default();
        let _ = guard.push(markup);
        let calls = guard.calls().expect("a complete block");
        assert_eq!(calls.len(), 1);
        assert!(matches!(
            calls[0].tool,
            TweakieTool::DesktopSnapshot {
                scope: SnapshotScope::BoundWindow,
                background: true
            }
        ));
    }

    #[test]
    fn every_invoke_in_a_block_becomes_a_call() {
        let markup = concat!(
            "<｜｜DSML｜｜ calls>\n",
            "<｜｜DSML｜｜ invoke name=\"content.read\">\n",
            "<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">r-1</｜｜DSML｜｜ parameter>\n",
            "</｜｜DSML｜｜ invoke>\n",
            "<｜｜DSML｜｜ invoke name=\"content.read\">\n",
            "<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">r-2</｜｜DSML｜｜ parameter>\n",
            "</｜｜DSML｜｜ invoke>\n",
            "</｜｜DSML｜｜ calls>"
        );
        let mut guard = TextGuard::default();
        let _ = guard.push(markup);
        let calls = guard.calls().expect("a complete block");
        assert_eq!(calls.len(), 2);
        let refs: Vec<_> = calls
            .iter()
            .map(|call| match &call.tool {
                TweakieTool::ContentRead {
                    reference: Some(reference),
                    ..
                } => reference.0.as_str(),
                other => panic!("not a read: {other:?}"),
            })
            .collect();
        assert_eq!(refs, ["r-1", "r-2"]);
        assert_ne!(calls[0].id, calls[1].id);
    }

    #[test]
    fn a_string_value_keeps_its_own_edge_whitespace() {
        let markup = concat!(
            "<｜｜DSML｜｜ calls>\n",
            "<｜｜DSML｜｜ invoke name=\"content.edit\">\n",
            "<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">r-1</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"op\" string=\"true\">insert</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"position\" string=\"true\">after</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"value\" string=\"true\">\n    indented\n</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"mode\" string=\"true\">apply</｜｜DSML｜｜ parameter>\n",
            "</｜｜DSML｜｜ invoke>\n",
            "</｜｜DSML｜｜ calls>"
        );
        let mut guard = TextGuard::default();
        let _ = guard.push(markup);
        let calls = guard.calls().expect("a complete block");
        assert!(matches!(
            &calls[0].tool,
            TweakieTool::ContentEdit { request } if request.value == "    indented\n"
        ));
    }

    #[test]
    fn a_value_that_mentions_tags_does_not_cut_the_block() {
        let markup = concat!(
            "<｜｜DSML｜｜ calls>\n",
            "<｜｜DSML｜｜ invoke name=\"content.edit\">\n",
            "<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">r-1</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"op\" string=\"true\">insert</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"position\" string=\"true\">after</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"value\" string=\"true\">edit <parameter> here, not </｜｜DSML｜｜ invoke></｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"mode\" string=\"true\">apply</｜｜DSML｜｜ parameter>\n",
            "</｜｜DSML｜｜ invoke>\n",
            "</｜｜DSML｜｜ calls>"
        );
        let mut guard = TextGuard::default();
        let _ = guard.push(markup);
        let calls = guard.calls().expect("a complete block");
        assert!(matches!(
            &calls[0].tool,
            TweakieTool::ContentEdit { request }
                if request.value == "edit <parameter> here, not </｜｜DSML｜｜ invoke>"
        ));
    }

    #[test]
    fn a_value_that_names_an_opener_in_plain_text_is_kept() {
        let markup = concat!(
            "<｜｜DSML｜｜ calls>\n",
            "<｜｜DSML｜｜ invoke name=\"content.edit\">\n",
            "<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">r-1</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"op\" string=\"true\">insert</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"position\" string=\"true\">after</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"value\" string=\"true\">write invoke name=\"x\" and parameter name=\"y\"</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"mode\" string=\"true\">apply</｜｜DSML｜｜ parameter>\n",
            "</｜｜DSML｜｜ invoke>\n",
            "</｜｜DSML｜｜ calls>"
        );
        let mut guard = TextGuard::default();
        let _ = guard.push(markup);
        let calls = guard.calls().expect("a complete block");
        assert!(matches!(
            &calls[0].tool,
            TweakieTool::ContentEdit { request }
                if request.value == "write invoke name=\"x\" and parameter name=\"y\""
        ));
    }

    #[test]
    fn a_missing_parameter_closer_fails_the_block() {
        // The first parameter has no closer; the next invoke's closer must not end its value.
        let markup = concat!(
            "<｜｜DSML｜｜ calls>\n",
            "<｜｜DSML｜｜ invoke name=\"content.read\">\n",
            "<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">r-1\n",
            "</｜｜DSML｜｜ invoke>\n",
            "<｜｜DSML｜｜ invoke name=\"content.read\">\n",
            "<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">r-2</｜｜DSML｜｜ parameter>\n",
            "</｜｜DSML｜｜ invoke>\n",
            "</｜｜DSML｜｜ calls>"
        );
        let mut guard = TextGuard::default();
        let _ = guard.push(markup);
        assert!(guard.calls().is_none());
    }

    #[test]
    fn a_missing_parameter_closer_before_another_parameter_fails_the_block() {
        let markup = concat!(
            "<｜｜DSML｜｜ calls>\n",
            "<｜｜DSML｜｜ invoke name=\"content.read\">\n",
            "<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">r-1\n",
            "<｜｜DSML｜｜ parameter name=\"target\" string=\"true\">page</｜｜DSML｜｜ parameter>\n",
            "</｜｜DSML｜｜ invoke>\n",
            "</｜｜DSML｜｜ calls>"
        );
        let mut guard = TextGuard::default();
        let _ = guard.push(markup);
        assert!(guard.calls().is_none());
    }

    #[test]
    fn a_value_that_names_invoke_does_not_cut_the_block() {
        let markup = concat!(
            "<｜｜DSML｜｜ calls>\n",
            "<｜｜DSML｜｜ invoke name=\"content.edit\">\n",
            "<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">r-1</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"op\" string=\"true\">insert</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"position\" string=\"true\">after</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"value\" string=\"true\">f(\"<invoke>\")</｜｜DSML｜｜ parameter>\n",
            "<｜｜DSML｜｜ parameter name=\"mode\" string=\"true\">apply</｜｜DSML｜｜ parameter>\n",
            "</｜｜DSML｜｜ invoke>\n",
            "</｜｜DSML｜｜ calls>"
        );
        let mut guard = TextGuard::default();
        let _ = guard.push(markup);
        let calls = guard.calls().expect("a complete block");
        assert!(matches!(
            &calls[0].tool,
            TweakieTool::ContentEdit { request } if request.value == "f(\"<invoke>\")"
        ));
    }

    #[test]
    fn a_truncated_trailing_invoke_fails_the_block() {
        let markup = concat!(
            "<｜｜DSML｜｜ calls>\n",
            "<｜｜DSML｜｜ invoke name=\"content.read\">\n",
            "<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">r-1</｜｜DSML｜｜ parameter>\n",
            "</｜｜DSML｜｜ invoke>\n",
            "<｜｜DSML｜｜ invoke name=\"content.read\">\n",
            "<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">r-2</｜｜DSML｜｜ parameter>\n"
        );
        let mut guard = TextGuard::default();
        let _ = guard.push(markup);
        assert!(guard.calls().is_none());
    }
}
