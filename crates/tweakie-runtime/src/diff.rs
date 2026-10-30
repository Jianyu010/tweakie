//! Cross-turn text diff (#4, slice F): on a follow-up, the description-backed text items become
//! a line diff against the previous turn instead of being sent again, while images are always
//! resent (a model sent no pixels for a turn has nothing to look at). The base is the previous
//! turn's stored context description, which the conversation history replays, so the model has
//! the unchanged lines there.
//!
//! The baseline lives in the session's memory only: `history.json` keeps the text description of
//! finished turns (invariant 4), never this structure, a fingerprint or a diff.

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use tweakie_contracts::{
    Budget, CaptureMethod, Confidence, ContextBundle, ContextPacket, Evidence, EvidenceContent,
    EvidenceHandle, Provenance, Redaction, RedactionStatus, Tier, TraceEvent, Trust,
};
use tweakie_hunter::api::EvidenceCachePort;

/// The longest gap between captures that still lets the previous description be the diff base.
const MAX_GAP: Duration = Duration::from_secs(120);

/// The diff is sent only when it is under this share of the full text, in characters.
const MAX_DIFF_PERCENT: usize = 60;

/// The tools whose text is part of the stored history description. The model has the previous
/// turn's copy in the conversation history, so these are the only items a diff may replace: a UI
/// tree or an adapter's read is not in that description, and omitting its unchanged lines would
/// lose them.
const DESCRIBED_TOOLS: [&str; 2] = ["sensors", "selected_text"];

/// The previous finished turn's context, kept in the session's memory for the next turn's diff.
#[derive(Debug, Clone, PartialEq)]
pub struct DiffBaseline {
    pub(crate) app: Option<String>,
    pub(crate) window: Option<String>,
    pub(crate) url: Option<String>,
    pub(crate) at: SystemTime,
    /// `ContextPacket::describe_for_history()` of that turn, exactly as `history.json` stores it.
    pub(crate) text: String,
    /// The turn's selection was clipped, so `text` is not the whole context.
    pub(crate) truncated: bool,
}

impl DiffBaseline {
    /// The baseline a finished turn leaves: the same description the history stores, plus the
    /// facts the reset rules compare and whether that description was clipped.
    pub(crate) fn of(packet: &ContextPacket) -> Self {
        Self {
            app: packet.app_name.clone(),
            window: packet.window_title.clone(),
            url: packet.url.clone(),
            at: packet.captured_at,
            text: packet.describe_for_history(),
            truncated: packet
                .selected_text
                .as_deref()
                .is_some_and(|text| text.chars().count() > ContextPacket::MAX_SELECTED_TEXT_CHARS),
        }
    }
}

/// Replace `bundle`'s description-backed text with a line diff against `previous`, when every
/// reset rule allows it and the diff is worth sending. Returns the traces to append: a summary
/// and one note per omitted item. A reset sends the full text and adds nothing.
pub(crate) fn apply(
    bundle: &mut ContextBundle,
    previous: Option<&DiffBaseline>,
    packet: &ContextPacket,
    cache: &dyn EvidenceCachePort,
    session: u64,
) -> Vec<TraceEvent> {
    let Some(previous) = previous else {
        return Vec::new();
    };
    // A different app, window or URL is a different view; the previous text is no base for it.
    if previous.app != packet.app_name
        || previous.window != packet.window_title
        || previous.url != packet.url
    {
        return Vec::new();
    }
    // A clipped description cannot be the base: the model never saw what was cut.
    if previous.truncated {
        return Vec::new();
    }
    // A long gap, or a clock that moved backwards, makes the previous capture unreliable.
    let recent = packet
        .captured_at
        .duration_since(previous.at)
        .is_ok_and(|gap| gap <= MAX_GAP);
    if !recent {
        return Vec::new();
    }
    let full = packet.describe_for_history();
    let full_chars = full.chars().count();
    if full_chars == 0 {
        return Vec::new();
    }
    let body = line_diff(&previous.text, &full);
    let text = if body.is_empty() {
        "The context is unchanged from the previous turn; its full text is in that turn's \
         context.\n"
            .to_owned()
    } else {
        format!(
            "Context diff from the previous turn (the same app, window and URL); unchanged lines \
             are in that turn's context:\n{body}"
        )
    };
    let diff_chars = text.chars().count();
    if diff_chars.saturating_mul(100) >= full_chars.saturating_mul(MAX_DIFF_PERCENT) {
        return Vec::new();
    }

    let replaced: Vec<usize> = bundle
        .evidence
        .iter()
        .enumerate()
        .filter(|(_, item)| is_described(item))
        .map(|(index, _)| index)
        .collect();
    if replaced.is_empty() {
        return Vec::new();
    }
    // The base is untrusted; a trusted item must not be folded into it.
    if replaced
        .iter()
        .any(|&index| bundle.evidence[index].trust != Trust::Untrusted)
    {
        return Vec::new();
    }
    // Never grow the bundle: the budget fit already chose the text it sent, and the diff has to
    // be smaller than what it removes.
    let replaced_chars: usize = replaced
        .iter()
        .map(|&index| text_chars(&bundle.evidence[index]))
        .sum();
    if diff_chars >= replaced_chars {
        return Vec::new();
    }

    let mut item = Evidence {
        handle: EvidenceHandle(String::new()),
        tier: Tier::Text,
        content: EvidenceContent::Text(text),
        provenance: Provenance {
            tool: "diff".into(),
            source: Some("previous turn".into()),
            at: packet.captured_at,
            method: CaptureMethod::Sensor,
            confidence: Confidence::High,
        },
        // Derived from the previous turn's untrusted text; fenced as data like any item.
        trust: Trust::Untrusted,
        redaction: Redaction {
            status: RedactionStatus::None,
        },
        cost: Budget::default(),
        estimate_tokens: None,
    };
    // A diff the session no longer owns must not be handed out with a handle that answers None.
    let Some(handle) = cache.insert(session, &item) else {
        return Vec::new();
    };
    item.handle = handle;

    let first = replaced[0];
    let tools: Vec<String> = replaced
        .iter()
        .map(|&index| bundle.evidence[index].provenance.tool.clone())
        .collect();
    bundle.evidence.retain(|item| !is_described(item));
    bundle
        .evidence
        .insert(first.min(bundle.evidence.len()), item);

    let at = SystemTime::now();
    let percent = diff_chars.saturating_mul(100) / full_chars;
    let mut trace = vec![TraceEvent {
        at,
        source: "hunter.diff".into(),
        message: format!(
            "replaced {} description item(s) with a {percent}% diff of the previous turn \
             (~{diff_chars} of ~{full_chars} characters)",
            tools.len()
        ),
    }];
    for tool in tools {
        trace.push(TraceEvent {
            at,
            source: "hunter.diff".into(),
            message: format!(
                "unchanged, omitted: {tool} (the unchanged lines are in the previous turn's context)"
            ),
        });
    }
    trace
}

/// Whether an item's text is part of the stored history description.
fn is_described(item: &Evidence) -> bool {
    matches!(item.tier, Tier::Text | Tier::UiTree)
        && DESCRIBED_TOOLS.contains(&item.provenance.tool.as_str())
}

fn text_chars(item: &Evidence) -> usize {
    match &item.content {
        EvidenceContent::Text(text) => text.chars().count(),
        EvidenceContent::Image(_) => 0,
    }
}

/// A line-level diff with the unchanged lines left out: `- ` for a line only the previous text
/// has, `+ ` for a line only this text has. A multiset comparison, so repeated lines are counted;
/// the description is metadata plus a selection, where order moves rarely.
fn line_diff(previous: &str, current: &str) -> String {
    let mut remaining: HashMap<&str, usize> = HashMap::new();
    for line in previous.lines() {
        *remaining.entry(line).or_default() += 1;
    }
    let mut added = Vec::new();
    for line in current.lines() {
        match remaining.get_mut(line) {
            Some(count) if *count > 0 => *count -= 1,
            _ => added.push(line),
        }
    }
    let mut removed = Vec::new();
    for line in previous.lines() {
        if let Some(count) = remaining.get_mut(line)
            && *count > 0
        {
            *count -= 1;
            removed.push(line);
        }
    }
    let mut body = String::new();
    for line in removed {
        body.push_str("- ");
        body.push_str(line);
        body.push('\n');
    }
    for line in added {
        body.push_str("+ ");
        body.push_str(line);
        body.push('\n');
    }
    body
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tweakie_contracts::{ContextPacket, EvidenceContent};
    use tweakie_hunter::api::v0_bundle;
    use tweakie_store::api::EvidenceCache;

    use super::*;

    fn packet(selection: &str, at: SystemTime) -> ContextPacket {
        ContextPacket {
            captured_at: at,
            app_name: Some("Preview".into()),
            window_title: Some("Paper".into()),
            url: Some("https://example.com/paper".into()),
            selected_text: Some(selection.into()),
            screenshot_jpeg: Some(vec![0xFF, 0xD8]),
            ..Default::default()
        }
    }

    fn long_selection() -> String {
        (1..=30)
            .map(|line| format!("line {line} of the paper"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// One change in a long selection, ten seconds later: a small diff worth sending.
    fn small_change() -> (ContextPacket, ContextPacket) {
        let at = SystemTime::UNIX_EPOCH;
        let previous = packet(&long_selection(), at);
        let mut changed = long_selection();
        changed.push_str("\nline 31, added later");
        let current = packet(&changed, at + Duration::from_secs(10));
        (previous, current)
    }

    fn tools(bundle: &ContextBundle) -> Vec<&str> {
        bundle
            .evidence
            .iter()
            .map(|item| item.provenance.tool.as_str())
            .collect()
    }

    #[test]
    fn a_long_unchanged_selection_becomes_a_diff() {
        let (previous, current) = small_change();
        let baseline = DiffBaseline::of(&previous);
        let mut bundle = v0_bundle(&current);
        let cache = EvidenceCache::new();
        let trace = apply(
            &mut bundle,
            Some(&baseline),
            &current,
            &cache,
            cache.session(),
        );

        assert_eq!(
            tools(&bundle),
            ["diff", "screenshot"],
            "the described text is one diff item; the screen stays"
        );
        let diff = &bundle.evidence[0];
        let EvidenceContent::Text(text) = &diff.content else {
            panic!("the diff is text");
        };
        assert!(text.contains("+ line 31, added later"), "{text}");
        assert!(text.contains("- captured_at:"), "the timestamp changed");
        assert!(
            text.chars().count() < current.describe_for_history().chars().count(),
            "the diff is shorter than the full text"
        );
        assert_eq!(
            cache.get(&diff.handle).unwrap().content,
            diff.content,
            "the diff item is cached like any other item"
        );
        assert_eq!(trace.len(), 3, "a summary and one note per omitted item");
        assert!(trace[0].message.contains("diff of the previous turn"));
        assert!(
            trace[1..]
                .iter()
                .all(|event| event.message.contains("unchanged, omitted")),
        );
    }

    #[test]
    fn images_are_never_diffed() {
        let (previous, current) = small_change();
        let mut bundle = v0_bundle(&current);
        let cache = EvidenceCache::new();
        apply(
            &mut bundle,
            Some(&DiffBaseline::of(&previous)),
            &current,
            &cache,
            cache.session(),
        );
        assert!(
            bundle
                .evidence
                .iter()
                .any(|item| matches!(item.content, EvidenceContent::Image(_))),
            "the screenshot is still sent: a diff never removes pixels"
        );
    }

    #[test]
    fn every_reset_rule_sends_the_full_text() {
        let (previous, current) = small_change();
        let baseline = DiffBaseline::of(&previous);
        let cache = EvidenceCache::new();
        let session = cache.session();

        let cases: Vec<(&str, Option<DiffBaseline>, ContextPacket)> = vec![
            ("no baseline", None, current.clone()),
            (
                "another app",
                Some(baseline.clone()),
                ContextPacket {
                    app_name: Some("Xcode".into()),
                    ..current.clone()
                },
            ),
            (
                "another window",
                Some(baseline.clone()),
                ContextPacket {
                    window_title: Some("main.rs".into()),
                    ..current.clone()
                },
            ),
            (
                "another URL",
                Some(baseline.clone()),
                ContextPacket {
                    url: Some("https://example.com/other".into()),
                    ..current.clone()
                },
            ),
            (
                "a long gap",
                Some(baseline.clone()),
                ContextPacket {
                    captured_at: current.captured_at + MAX_GAP + Duration::from_secs(1),
                    ..current.clone()
                },
            ),
            (
                "a clipped previous description",
                Some(DiffBaseline {
                    truncated: true,
                    ..baseline.clone()
                }),
                current.clone(),
            ),
            (
                "a different selection",
                Some(baseline.clone()),
                ContextPacket {
                    selected_text: Some("a completely different page\n".repeat(30)),
                    ..current.clone()
                },
            ),
        ];
        for (name, previous, packet) in cases {
            let mut bundle = v0_bundle(&packet);
            let trace = apply(&mut bundle, previous.as_ref(), &packet, &cache, session);
            assert!(
                trace.is_empty(),
                "{name}: a reset adds no diff trace, got {trace:?}"
            );
            assert!(
                tools(&bundle).contains(&"sensors"),
                "{name}: the full sensors text is sent"
            );
            assert!(!tools(&bundle).contains(&"diff"), "{name}: no diff item");
        }
    }

    #[test]
    fn a_budget_truncated_item_is_not_replaced_by_a_larger_diff() {
        let (previous, current) = small_change();
        let mut bundle = v0_bundle(&current);
        // Simulate the assembler cutting the selection to a few characters: the diff (a header
        // plus the changed lines) would grow the bundle.
        for item in &mut bundle.evidence {
            if item.provenance.tool == "selected_text"
                && let EvidenceContent::Text(text) = &mut item.content
            {
                text.truncate(10);
            }
        }
        let cache = EvidenceCache::new();
        let trace = apply(
            &mut bundle,
            Some(&DiffBaseline::of(&previous)),
            &current,
            &cache,
            cache.session(),
        );
        assert!(trace.is_empty());
        assert!(!tools(&bundle).contains(&"diff"));
    }

    #[test]
    fn a_stale_session_gets_no_diff_item() {
        let (previous, current) = small_change();
        let mut bundle = v0_bundle(&current);
        let cache = EvidenceCache::new();
        let stale = cache.session();
        cache.clear();
        let trace = apply(
            &mut bundle,
            Some(&DiffBaseline::of(&previous)),
            &current,
            &cache,
            stale,
        );
        assert!(trace.is_empty(), "no handle that answers None");
        assert!(!tools(&bundle).contains(&"diff"));
    }

    #[test]
    fn an_unchanged_context_says_so() {
        let at = SystemTime::UNIX_EPOCH;
        let packet = packet(&long_selection(), at);
        let baseline = DiffBaseline::of(&packet);
        let mut bundle = v0_bundle(&packet);
        let cache = EvidenceCache::new();
        let trace = apply(
            &mut bundle,
            Some(&baseline),
            &packet,
            &cache,
            cache.session(),
        );
        assert_eq!(trace.len(), 3, "it still replaces the two text items");
        let EvidenceContent::Text(text) = &bundle.evidence[0].content else {
            panic!("the diff is text");
        };
        assert!(text.contains("unchanged from the previous turn"), "{text}");
    }

    #[test]
    fn the_line_diff_keeps_only_what_changed() {
        let previous = "a\nb\nc\n";
        let current = "a\nc\nd\n";
        let body = line_diff(previous, current);
        assert_eq!(body, "- b\n+ d\n");
        assert_eq!(line_diff("same", "same"), "");
        // Repeated lines are counted, not collapsed.
        assert_eq!(line_diff("x\nx", "x"), "- x\n");
        assert_eq!(line_diff("x", "x\nx"), "+ x\n");
    }
}
