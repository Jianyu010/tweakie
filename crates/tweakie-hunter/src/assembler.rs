//! Assembler: evidence → `ContextBundle`, ranked, deduplicated and fitted to the caller's token
//! budget (#4, #107).
//!
//! The tier ladder is extracted text → UI tree → OCR → crop → screenshot. The producer declares
//! the tier on the item (#12); the assembler ranks by it and never guesses one from
//! `provenance.tool`. Fencing and redaction, diffing against a previous bundle and the
//! model-backed compressor are later slices.
//!
//! Evidence that does not fit is never silently lost: a truncation or budget drop becomes an
//! `Issue` carrying the item's handle, so the brain can ask for more through `context.expand`.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::SystemTime;

use tweakie_contracts::{
    Budget, ContextBundle, Evidence, EvidenceContent, HuntOutcome, Issue, IssueKind, TargetModel,
    Tier, TraceEvent,
};

/// Token accounting for text, in quarters so one helper drives both the estimate and the
/// truncation length (#109). Latin text packs about four characters into a token; a non-ASCII
/// character (CJK, emoji) costs about one token. Calibrated on the evaluation set (#15), not a
/// tokenizer.
const QUARTERS_PER_TOKEN: u64 = 4;

/// Appended to text that had to shrink; counts against the tokens it was allowed.
const TRUNCATION: char = '…';

/// No image is free. A producer's estimate may price a crop below a display, but a zero (or a
/// target configured for zero) would let an image into a spent budget and make the accounting
/// lie; one token is the floor.
const MIN_IMAGE_TOKENS: u64 = 1;

/// Compile `evidence` into a bundle that fits `budget`.
///
/// Crate-private until `Hunter::hunt` can call it: the executor that produces the evidence is
/// still a stub (#4).
#[allow(
    dead_code,
    reason = "called by Hunter::hunt once the executor lands (#4)"
)]
pub(crate) fn assemble(
    evidence: Vec<Evidence>,
    budget: Budget,
    target: TargetModel,
) -> HuntOutcome {
    let total = evidence.len();
    let (evidence, empty) = drop_empty(evidence);
    let ranked_total = total - empty;
    let ranked = rank(evidence);
    let (ranked, duplicates) = dedupe(ranked);
    let (kept, issues, tokens) = fit(ranked, budget, target);

    let at = SystemTime::now();
    let dropped = match budget.tokens {
        Some(limit) => format!(
            "kept {} of {ranked_total} items, ~{tokens} of {limit} tokens",
            kept.len()
        ),
        None => format!(
            "kept {} of {ranked_total} items, ~{tokens} tokens, no token limit",
            kept.len()
        ),
    };
    HuntOutcome {
        bundle: ContextBundle {
            evidence: kept,
            return_tail: None,
        },
        issues,
        trace: vec![
            TraceEvent {
                at,
                source: "hunter.assembler".into(),
                message: format!(
                    "ranked {ranked_total} items; dropped {empty} empty and {duplicates} duplicate items"
                ),
            },
            TraceEvent {
                at,
                source: "hunter.assembler".into(),
                message: dropped,
            },
        ],
    }
}

/// Drop items that carry nothing: a tool that found no tree, an empty selection.
fn drop_empty(evidence: Vec<Evidence>) -> (Vec<Evidence>, usize) {
    let mut kept = Vec::with_capacity(evidence.len());
    let mut empty = 0;
    for evidence in evidence {
        let is_empty = match &evidence.content {
            EvidenceContent::Text(text) => text.trim().is_empty(),
            EvidenceContent::Image(image) => image.jpeg.is_empty(),
        };
        if is_empty {
            empty += 1;
        } else {
            kept.push(evidence);
        }
    }
    (kept, empty)
}

/// Sort by the declared tier, keeping the caller's order within a tier (the executor's ranking).
fn rank(evidence: Vec<Evidence>) -> Vec<(Tier, Evidence)> {
    let mut ranked: Vec<(Tier, Evidence)> = evidence
        .into_iter()
        .map(|evidence| (evidence.tier, evidence))
        .collect();
    ranked.sort_by_key(|(tier, _)| *tier);
    ranked
}

/// Drop exact duplicates, keeping the first in rank order. Not recorded as an issue: the same
/// content is still reachable through the kept item's handle.
fn dedupe(items: Vec<(Tier, Evidence)>) -> (Vec<(Tier, Evidence)>, usize) {
    let mut seen: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut kept: Vec<(Tier, Evidence)> = Vec::new();
    let mut dropped = 0;
    for (tier, evidence) in items {
        let digest = fingerprint(&evidence);
        let duplicate = seen.get(&digest).is_some_and(|indices| {
            indices
                .iter()
                .any(|&index| kept[index].1.content == evidence.content)
        });
        if duplicate {
            dropped += 1;
            continue;
        }
        seen.entry(digest).or_default().push(kept.len());
        kept.push((tier, evidence));
    }
    (kept, dropped)
}

/// A hash narrows the comparison; only matching hashes are compared byte for byte, so a
/// collision can never drop distinct content.
fn fingerprint(evidence: &Evidence) -> u64 {
    let mut hasher = DefaultHasher::new();
    match &evidence.content {
        EvidenceContent::Text(text) => {
            0u8.hash(&mut hasher);
            text.hash(&mut hasher);
        }
        EvidenceContent::Image(image) => {
            1u8.hash(&mut hasher);
            image.jpeg.hash(&mut hasher);
        }
    }
    hasher.finish()
}

/// A tier's name for an issue message.
fn tier_label(tier: Tier) -> &'static str {
    match tier {
        Tier::Text => "text",
        Tier::UiTree => "UI tree",
        Tier::Ocr => "OCR",
        Tier::Crop => "crop",
        Tier::Screenshot => "screenshot",
    }
}

/// Keep what fits, truncate text when some room is left, drop the rest. Returns the kept evidence
/// in rank order, the notes for what was lost, and the estimated token count.
fn fit(
    items: Vec<(Tier, Evidence)>,
    budget: Budget,
    target: TargetModel,
) -> (Vec<Evidence>, Vec<Issue>, u64) {
    let mut kept = Vec::new();
    let mut issues = Vec::new();
    let mut used = 0;
    let mut left = budget.tokens;
    for (tier, mut evidence) in items {
        let image = matches!(&evidence.content, EvidenceContent::Image(_));
        if image && !target.supports_images {
            issues.push(Issue::new(
                IssueKind::Unsupported,
                format!(
                    "the target model takes no images; dropped {} ({})",
                    evidence.handle.0,
                    tier_label(tier)
                ),
            ));
            continue;
        }
        let estimate = estimate(&evidence, target);
        let Some(available) = left else {
            used += estimate;
            settle(&mut evidence, estimate);
            kept.push(evidence);
            continue;
        };
        if estimate <= available {
            left = Some(available - estimate);
            used += estimate;
            settle(&mut evidence, estimate);
            kept.push(evidence);
            continue;
        }
        if available > 0
            && let Some((original, shortened, reduced)) = truncate_to(&mut evidence, available)
        {
            debug_assert!(reduced <= available);
            left = Some(available - reduced);
            used += reduced;
            settle(&mut evidence, reduced);
            issues.push(Issue::new(
                IssueKind::OverBudget,
                format!(
                    "truncated {} from {original} to {shortened} characters to fit the token budget",
                    evidence.handle.0
                ),
            ));
            kept.push(evidence);
            continue;
        }
        issues.push(Issue::new(
            IssueKind::OverBudget,
            format!(
                "the token budget is full; dropped {} ({}, ~{estimate} tokens)",
                evidence.handle.0,
                tier_label(tier)
            ),
        ));
    }
    (kept, issues, used)
}

/// What an item costs. Text is always priced here: the admission check and [`truncate`] must
/// share one basis, so a producer's characters-per-token guess could only disagree with the
/// budget it is measured against. An image is priced by its producer's estimate when it set one
/// (its cost depends on dimensions and region, #12), else by the target's conservative cost.
fn estimate(evidence: &Evidence, target: TargetModel) -> u64 {
    match &evidence.content {
        EvidenceContent::Text(text) => text_tokens(text),
        EvidenceContent::Image(_) => evidence
            .estimate_tokens
            .unwrap_or(target.image_tokens)
            .max(MIN_IMAGE_TOKENS),
    }
}

/// Cut the item's text to `available` tokens. Returns the original character count, the new one
/// and the tokens it now costs, or `None` when the item is not text.
fn truncate_to(evidence: &mut Evidence, available: u64) -> Option<(usize, usize, u64)> {
    let EvidenceContent::Text(text) = &mut evidence.content else {
        return None;
    };
    let original = text.chars().count();
    *text = truncate(text, available);
    Some((original, text.chars().count(), text_tokens(text)))
}

/// The item as it is emitted states what it was charged: an image carries the price the budget
/// used (its producer's estimate may have been floored), and text carries none — a stale
/// producer number would contradict either the budget or a truncation.
fn settle(evidence: &mut Evidence, charged: u64) {
    evidence.estimate_tokens = match &evidence.content {
        EvidenceContent::Text(_) => None,
        EvidenceContent::Image(_) => Some(charged),
    };
}

fn text_tokens(text: &str) -> u64 {
    text_quarters(text).div_ceil(QUARTERS_PER_TOKEN)
}

/// A character's cost in quarters: Latin text packs four characters into a token; CJK, emoji and
/// other non-ASCII characters cost about one token each.
fn char_quarters(c: char) -> u64 {
    if c.is_ascii() { 1 } else { QUARTERS_PER_TOKEN }
}

fn text_quarters(text: &str) -> u64 {
    text.chars().map(char_quarters).sum()
}

/// Cut `text` to at most `available` tokens, ending in [`TRUNCATION`]. The marker is accounted for
/// first and every kept character through [`char_quarters`], so the result's [`text_tokens`]
/// cannot exceed what it was given. The caller has checked that `available` is not zero.
fn truncate(text: &str, available: u64) -> String {
    let room = available.saturating_mul(QUARTERS_PER_TOKEN);
    let mut used = char_quarters(TRUNCATION);
    debug_assert!(used <= room, "a non-empty budget has room for the marker");
    let mut truncated = String::new();
    for c in text.chars() {
        let cost = char_quarters(c);
        if used.saturating_add(cost) > room {
            break;
        }
        used += cost;
        truncated.push(c);
    }
    truncated.push(TRUNCATION);
    truncated
}

#[cfg(test)]
mod tests {
    use super::*;
    use tweakie_contracts::{
        CaptureMethod, Confidence, EvidenceHandle, Image, ImageRegion, Provenance, Redaction,
        RedactionStatus, Trust,
    };

    fn evidence(tier: Tier, tool: &str, handle: &str, content: EvidenceContent) -> Evidence {
        Evidence {
            handle: EvidenceHandle(handle.into()),
            tier,
            content,
            provenance: Provenance {
                tool: tool.into(),
                source: None,
                at: SystemTime::UNIX_EPOCH,
                method: CaptureMethod::Sensor,
                confidence: Confidence::High,
            },
            trust: Trust::Untrusted,
            redaction: Redaction {
                status: RedactionStatus::None,
            },
            cost: Budget::default(),
            estimate_tokens: None,
        }
    }

    fn text(tier: Tier, tool: &str, handle: &str, body: &str) -> Evidence {
        evidence(tier, tool, handle, EvidenceContent::Text(body.into()))
    }

    fn image(tier: Tier, tool: &str, handle: &str, bytes: &[u8]) -> Evidence {
        let image = Image {
            jpeg: bytes.to_vec(),
            width: 1,
            height: 1,
            display: None,
            region: ImageRegion::FullDisplay,
            cursor: None,
        };
        evidence(tier, tool, handle, EvidenceContent::Image(image))
    }

    fn budget(tokens: u64) -> Budget {
        Budget {
            tokens: Some(tokens),
            ..Budget::default()
        }
    }

    fn handles(outcome: &HuntOutcome) -> Vec<&str> {
        outcome
            .bundle
            .evidence
            .iter()
            .map(|evidence| evidence.handle.0.as_str())
            .collect()
    }

    #[test]
    fn ranks_the_ladder_and_keeps_input_order_within_a_tier() {
        let evidence = vec![
            image(Tier::Screenshot, "screenshot", "s1", b"jpeg"),
            text(Tier::UiTree, "ui_tree", "u1", "tree"),
            text(Tier::Text, "selected_text", "t2", "second"),
            text(Tier::Text, "selected_text", "t1", "first"),
            image(Tier::Crop, "crop", "c1", b"crop"),
        ];
        let outcome = assemble(evidence, Budget::default(), TargetModel::default());
        assert_eq!(handles(&outcome), ["t2", "t1", "u1", "c1", "s1"]);
        assert!(outcome.issues.is_empty());
    }

    #[test]
    fn the_declared_tier_ranks_the_item_not_its_tool() {
        // A tool name the assembler has never heard of is neither special-cased nor guessed at:
        // a text item declared as the screenshot tier ranks last.
        let evidence = vec![
            text(Tier::Screenshot, "mystery", "t1", "text"),
            text(Tier::Text, "mystery", "t2", "more text"),
        ];
        let outcome = assemble(evidence, Budget::default(), TargetModel::default());
        assert_eq!(handles(&outcome), ["t2", "t1"]);
    }

    #[test]
    fn an_images_producer_estimate_wins_over_the_target_fallback() {
        let mut cheap = image(Tier::Crop, "crop", "c1", b"crop");
        cheap.estimate_tokens = Some(10);
        let mut dear = image(Tier::Crop, "crop", "c2", b"other");
        dear.estimate_tokens = Some(40);
        // The target's per-image cost (1,600) is never consulted: the producer priced both.
        let outcome = assemble(vec![cheap, dear], budget(20), TargetModel::default());
        assert_eq!(handles(&outcome), ["c1"]);
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);
        assert!(outcome.issues[0].message.contains("~40 tokens"));
        assert!(outcome.trace[1].message.contains("~10 of 20 tokens"));
        assert_eq!(
            outcome.bundle.evidence[0].estimate_tokens,
            Some(10),
            "the emitted item states what it was charged"
        );
    }

    #[test]
    fn a_text_estimate_never_moves_the_text_budget() {
        // An over-estimate must not cut text that fits: the text pricing says 2 tokens.
        let mut over = text(Tier::Text, "document", "a", "abcdefgh");
        over.estimate_tokens = Some(1_000);
        let outcome = assemble(vec![over], budget(2), TargetModel::default());
        assert_eq!(handles(&outcome), ["a"]);
        assert!(outcome.issues.is_empty());
        assert_eq!(
            outcome.bundle.evidence[0].content,
            EvidenceContent::Text("abcdefgh".into())
        );

        // An under-estimate must not admit text the budget cannot pay for.
        let mut under = text(Tier::Text, "document", "b", "abcdefgh");
        under.estimate_tokens = Some(0);
        let outcome = assemble(vec![under], budget(1), TargetModel::default());
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);
        assert!(outcome.trace[1].message.contains("~1 of 1 tokens"));

        // A zero estimate cannot buy a zero budget.
        let mut zero = text(Tier::Text, "document", "c", "abcdefgh");
        zero.estimate_tokens = Some(0);
        let outcome = assemble(vec![zero], budget(0), TargetModel::default());
        assert!(outcome.bundle.evidence.is_empty());
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);
    }

    #[test]
    fn an_image_is_never_free() {
        // A zero estimate cannot buy a place in a spent budget…
        let mut free = image(Tier::Crop, "crop", "c1", b"crop");
        free.estimate_tokens = Some(0);
        let outcome = assemble(vec![free], budget(0), TargetModel::default());
        assert!(outcome.bundle.evidence.is_empty());
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);

        // …but one token admits it, and both the trace and the item say so.
        let mut cheap = image(Tier::Crop, "crop", "c2", b"other");
        cheap.estimate_tokens = Some(0);
        let outcome = assemble(vec![cheap], budget(1), TargetModel::default());
        assert_eq!(handles(&outcome), ["c2"]);
        assert!(outcome.trace[1].message.contains("~1 of 1 tokens"));
        assert_eq!(outcome.bundle.evidence[0].estimate_tokens, Some(1));

        // A target configured for zero is floored too.
        let zero_target = TargetModel {
            image_tokens: 0,
            ..TargetModel::default()
        };
        let outcome = assemble(
            vec![image(Tier::Screenshot, "screenshot", "s1", b"jpeg")],
            budget(0),
            zero_target,
        );
        assert!(outcome.bundle.evidence.is_empty());

        let outcome = assemble(
            vec![image(Tier::Screenshot, "screenshot", "s2", b"jpeg")],
            budget(1),
            zero_target,
        );
        assert_eq!(outcome.bundle.evidence[0].estimate_tokens, Some(1));
    }

    #[test]
    fn a_text_item_never_carries_a_producer_estimate() {
        let mut whole = text(Tier::Text, "document", "a", "abcdefgh"); // 2 tokens, fits
        whole.estimate_tokens = Some(3);
        let mut cut = text(Tier::Text, "document", "b", &"x".repeat(40)); // 10 tokens, cut to 5
        cut.estimate_tokens = Some(3);
        let outcome = assemble(vec![whole, cut], budget(7), TargetModel::default());
        assert_eq!(handles(&outcome), ["a", "b"]);
        assert!(
            outcome
                .bundle
                .evidence
                .iter()
                .all(|evidence| evidence.estimate_tokens.is_none())
        );
    }

    #[test]
    fn drops_empty_items_without_an_issue() {
        let evidence = vec![
            text(Tier::Text, "selected_text", "empty", "   "),
            image(Tier::Screenshot, "screenshot", "none", b""),
            text(Tier::Text, "selected_text", "real", "hello"),
        ];
        let outcome = assemble(evidence, Budget::default(), TargetModel::default());
        assert_eq!(handles(&outcome), ["real"]);
        assert!(outcome.issues.is_empty());
        assert!(outcome.trace[0].message.contains("dropped 2 empty"));
    }

    #[test]
    fn dedupes_identical_content_and_keeps_the_first_ranked_item() {
        let evidence = vec![
            text(Tier::Text, "selected_text", "a", "same"),
            text(Tier::UiTree, "ui_tree", "b", "same"),
            image(Tier::Screenshot, "screenshot", "c", b"jpeg"),
            image(Tier::Screenshot, "screenshot", "d", b"jpeg"),
        ];
        let outcome = assemble(evidence, Budget::default(), TargetModel::default());
        assert_eq!(handles(&outcome), ["a", "c"]);
        assert!(outcome.trace[0].message.contains("2 duplicate"));
    }

    #[test]
    fn no_token_limit_keeps_everything() {
        let evidence = vec![
            text(Tier::Text, "selected_text", "a", &"x".repeat(10_000)),
            image(Tier::Screenshot, "screenshot", "b", b"jpeg"),
        ];
        let outcome = assemble(evidence, Budget::default(), TargetModel::default());
        assert_eq!(handles(&outcome), ["a", "b"]);
        assert!(outcome.trace[1].message.contains("no token limit"));
    }

    #[test]
    fn text_only_target_drops_images() {
        let evidence = vec![
            text(Tier::Text, "selected_text", "a", "hello"),
            image(Tier::Screenshot, "screenshot", "b", b"jpeg"),
        ];
        let target = TargetModel {
            supports_images: false,
            ..TargetModel::default()
        };
        let outcome = assemble(evidence, Budget::default(), target);
        assert_eq!(handles(&outcome), ["a"]);
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].kind, IssueKind::Unsupported);
        assert!(outcome.issues[0].message.contains('b'));
    }

    #[test]
    fn drops_text_when_the_budget_is_exactly_spent() {
        let evidence = vec![
            text(Tier::Text, "selected_text", "a", "abcdefgh"), // 2 tokens
            text(Tier::Text, "selected_text", "b", "ijklmnop"), // 2 tokens, no room left
        ];
        let outcome = assemble(evidence, budget(2), TargetModel::default());
        assert_eq!(handles(&outcome), ["a"]);
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);
        assert!(outcome.issues[0].message.contains("dropped b"));
    }

    #[test]
    fn truncates_text_to_the_remaining_tokens() {
        let evidence = vec![text(Tier::Text, "selected_text", "a", &"x".repeat(40))]; // 10 tokens
        let outcome = assemble(evidence, budget(5), TargetModel::default());
        let EvidenceContent::Text(text) = &outcome.bundle.evidence[0].content else {
            panic!("text evidence");
        };
        // Four characters per token, minus the marker's own token.
        assert_eq!(text.chars().count(), 17);
        assert!(text.ends_with(TRUNCATION));
        assert_eq!(text_tokens(text), 5);
        assert_eq!(outcome.issues.len(), 1);
        assert!(outcome.issues[0].message.contains("from 40 to 17"));
        assert!(outcome.trace[1].message.contains("~5 of 5 tokens"));
    }

    #[test]
    fn truncation_leaves_earlier_items_intact() {
        let evidence = vec![
            text(Tier::Text, "selected_text", "a", "abcdefgh"), // 2 tokens
            text(Tier::Text, "selected_text", "b", &"x".repeat(40)), // 10 tokens, 3 left
        ];
        let outcome = assemble(evidence, budget(5), TargetModel::default());
        assert_eq!(handles(&outcome), ["a", "b"]);
        let EvidenceContent::Text(b) = &outcome.bundle.evidence[1].content else {
            panic!("text evidence");
        };
        assert!(b.chars().count() <= 12);
        assert_eq!(outcome.issues.len(), 1);
    }

    #[test]
    fn a_zero_budget_drops_text_and_images() {
        let evidence = vec![
            text(Tier::Text, "selected_text", "a", "hello"),
            image(Tier::Screenshot, "screenshot", "b", b"jpeg"),
        ];
        let outcome = assemble(evidence, budget(0), TargetModel::default());
        assert!(outcome.bundle.evidence.is_empty());
        assert_eq!(outcome.issues.len(), 2);
        assert!(
            outcome
                .issues
                .iter()
                .all(|issue| issue.kind == IssueKind::OverBudget)
        );
    }

    #[test]
    fn image_tokens_come_from_the_target() {
        let over = TargetModel {
            image_tokens: 51,
            ..TargetModel::default()
        };
        let outcome = assemble(
            vec![image(Tier::Screenshot, "screenshot", "shot", b"jpeg")],
            budget(50),
            over,
        );
        assert!(handles(&outcome).is_empty());
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);

        let fits = TargetModel {
            image_tokens: 50,
            ..TargetModel::default()
        };
        let outcome = assemble(
            vec![image(Tier::Screenshot, "screenshot", "shot", b"jpeg")],
            budget(50),
            fits,
        );
        assert_eq!(handles(&outcome), ["shot"]);
    }

    #[test]
    fn non_latin_text_costs_about_a_token_a_character() {
        assert_eq!(text_tokens("abcdefgh"), 2); // Latin: four characters per token
        assert_eq!(text_tokens("中文测试"), 4); // CJK: one character per token
        assert_eq!(text_tokens("中文测试abcdefgh"), 6); // mixed: 4 + 2
    }

    #[test]
    fn a_mostly_non_latin_text_fits_its_budget() {
        let body = format!("{} abc", "中".repeat(40)); // 41 tokens: 40 + space and three letters
        let fits = assemble(
            vec![text(Tier::Text, "selected_text", "a", &body)],
            budget(41),
            TargetModel::default(),
        );
        assert_eq!(handles(&fits), ["a"]);
        assert!(fits.issues.is_empty());

        let tight = assemble(
            vec![text(Tier::Text, "selected_text", "a", &body)],
            budget(40),
            TargetModel::default(),
        );
        let EvidenceContent::Text(cut) = &tight.bundle.evidence[0].content else {
            panic!("text evidence");
        };
        assert!(cut.ends_with(TRUNCATION));
        assert_eq!(text_tokens(cut), 40); // the marker and 39 CJK characters
        assert_eq!(tight.issues.len(), 1);
    }

    #[test]
    fn the_trace_estimate_matches_the_bundle_it_describes() {
        let evidence = vec![
            text(Tier::Text, "selected_text", "a", &"x".repeat(40)), // 10 tokens; cut to 7
            text(Tier::UiTree, "ui_tree", "b", "日本語のテキスト"),  // 8 tokens; no room left
        ];
        let outcome = assemble(evidence, budget(7), TargetModel::default());
        let emitted: u64 = outcome
            .bundle
            .evidence
            .iter()
            .map(|evidence| match &evidence.content {
                EvidenceContent::Text(text) => text_tokens(text),
                EvidenceContent::Image(_) => 0,
            })
            .sum();
        assert!(emitted <= 7);
        assert!(
            outcome.trace[1]
                .message
                .contains(&format!("~{emitted} of 7 tokens"))
        );
    }

    #[test]
    fn empty_text_is_dropped_even_with_a_zero_budget() {
        let outcome = assemble(
            vec![text(Tier::Text, "selected_text", "empty-text", "")],
            budget(0),
            TargetModel::default(),
        );
        assert!(outcome.bundle.evidence.is_empty());
        assert!(outcome.trace[0].message.contains("dropped 1 empty"));
    }
}
