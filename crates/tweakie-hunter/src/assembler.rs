//! Assembler: evidence → `ContextBundle`, ranked, deduplicated and fitted to the caller's token
//! budget (#4, #107).
//!
//! The tier ladder is extracted text → UI tree → OCR → crop → screenshot. For this slice the tier
//! comes from `provenance.tool` (and the content type for unknown tools); a tool manifest declares
//! it once the registry lands (#6). Fencing and redaction, diffing against a previous bundle and
//! the model-backed compressor are later slices.
//!
//! Evidence that does not fit is never silently lost: a truncation or budget drop becomes an
//! `Issue` carrying the item's handle, so the brain can ask for more through `context.expand`.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::SystemTime;

use tweakie_contracts::{
    Budget, ContextBundle, Evidence, EvidenceContent, HuntOutcome, Issue, IssueKind, TargetModel,
    TraceEvent,
};

/// Conservative text estimate: four characters per token. Calibrated on the evaluation set
/// (#15), not a tokenizer.
const CHARS_PER_TOKEN: u64 = 4;

/// Appended to text that had to shrink; counts against the tokens it was allowed.
const TRUNCATION: char = '…';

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

/// The tier ladder, lowest (most preferred) first. The enum order is the rank order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    Text,
    UiTree,
    Ocr,
    Crop,
    Screenshot,
}

impl Tier {
    fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::UiTree => "UI tree",
            Self::Ocr => "OCR",
            Self::Crop => "crop",
            Self::Screenshot => "screenshot",
        }
    }
}

/// Drop items that carry nothing: a tool that found no tree, an empty selection.
fn drop_empty(evidence: Vec<Evidence>) -> (Vec<Evidence>, usize) {
    let mut kept = Vec::with_capacity(evidence.len());
    let mut empty = 0;
    for evidence in evidence {
        let is_empty = match &evidence.content {
            EvidenceContent::Text(text) => text.trim().is_empty(),
            EvidenceContent::Jpeg(bytes) => bytes.is_empty(),
        };
        if is_empty {
            empty += 1;
        } else {
            kept.push(evidence);
        }
    }
    (kept, empty)
}

/// Sort by tier, keeping the caller's order within a tier (the executor's ranking).
fn rank(evidence: Vec<Evidence>) -> Vec<(Tier, Evidence)> {
    let mut ranked: Vec<(Tier, Evidence)> = evidence
        .into_iter()
        .map(|evidence| (tier_for(&evidence), evidence))
        .collect();
    ranked.sort_by_key(|(tier, _)| *tier);
    ranked
}

fn tier_for(evidence: &Evidence) -> Tier {
    match evidence.provenance.tool.as_str() {
        "selected_text" | "browser_url" | "focused_app" | "document" | "file" | "transcript"
        | "adapter" => Tier::Text,
        "ui_tree" | "ax_tree" | "dom" => Tier::UiTree,
        "ocr" | "vision_ocr" => Tier::Ocr,
        "crop" | "region" => Tier::Crop,
        "screenshot" | "frame" => Tier::Screenshot,
        // A tool the policy does not know yet: text is cheap, so prefer it; an image is the
        // fallback tier. The manifest will name the tier once tools declare one (#6).
        _ => match &evidence.content {
            EvidenceContent::Text(_) => Tier::Text,
            EvidenceContent::Jpeg(_) => Tier::Screenshot,
        },
    }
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
        EvidenceContent::Jpeg(bytes) => {
            1u8.hash(&mut hasher);
            bytes.hash(&mut hasher);
        }
    }
    hasher.finish()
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
        let image = matches!(&evidence.content, EvidenceContent::Jpeg(_));
        if image && !target.supports_images {
            issues.push(Issue::new(
                IssueKind::Unsupported,
                format!(
                    "the target model takes no images; dropped {} ({})",
                    evidence.handle.0,
                    tier.label()
                ),
            ));
            continue;
        }
        let estimate = estimate(&evidence, target);
        let Some(available) = left else {
            used += estimate;
            kept.push(evidence);
            continue;
        };
        if estimate <= available {
            left = Some(available - estimate);
            used += estimate;
            kept.push(evidence);
            continue;
        }
        if available > 0 {
            if let EvidenceContent::Text(text) = &mut evidence.content {
                let original = text.chars().count();
                let keep =
                    usize::try_from(available.saturating_mul(CHARS_PER_TOKEN).saturating_sub(1))
                        .unwrap_or(usize::MAX);
                let mut truncated: String = text.chars().take(keep).collect();
                truncated.push(TRUNCATION);
                *text = truncated;
                let reduced = text_tokens(text);
                debug_assert!(reduced <= available);
                left = Some(available - reduced);
                used += reduced;
                issues.push(Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "truncated {} from {original} to {} characters to fit the token budget",
                        evidence.handle.0,
                        keep.saturating_add(1)
                    ),
                ));
                kept.push(evidence);
                continue;
            }
        }
        issues.push(Issue::new(
            IssueKind::OverBudget,
            format!(
                "the token budget is full; dropped {} ({}, ~{estimate} tokens)",
                evidence.handle.0,
                tier.label()
            ),
        ));
    }
    (kept, issues, used)
}

fn estimate(evidence: &Evidence, target: TargetModel) -> u64 {
    match &evidence.content {
        EvidenceContent::Text(text) => text_tokens(text),
        EvidenceContent::Jpeg(_) => target.image_tokens,
    }
}

fn text_tokens(text: &str) -> u64 {
    (text.chars().count() as u64).div_ceil(CHARS_PER_TOKEN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tweakie_contracts::{EvidenceHandle, Provenance};

    fn text(tool: &str, handle: &str, body: &str) -> Evidence {
        Evidence {
            handle: EvidenceHandle(handle.into()),
            content: EvidenceContent::Text(body.into()),
            provenance: Provenance {
                tool: tool.into(),
                source: None,
                at: SystemTime::UNIX_EPOCH,
            },
            trusted: false,
            cost: Budget::default(),
        }
    }

    fn image(tool: &str, handle: &str, bytes: &[u8]) -> Evidence {
        Evidence {
            handle: EvidenceHandle(handle.into()),
            content: EvidenceContent::Jpeg(bytes.to_vec()),
            provenance: Provenance {
                tool: tool.into(),
                source: None,
                at: SystemTime::UNIX_EPOCH,
            },
            trusted: false,
            cost: Budget::default(),
        }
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
            image("screenshot", "s1", b"jpeg"),
            text("ui_tree", "u1", "tree"),
            text("selected_text", "t2", "second"),
            text("selected_text", "t1", "first"),
            image("crop", "c1", b"crop"),
        ];
        let outcome = assemble(evidence, Budget::default(), TargetModel::default());
        assert_eq!(handles(&outcome), ["t2", "t1", "u1", "c1", "s1"]);
        assert!(outcome.issues.is_empty());
    }

    #[test]
    fn unknown_tools_fall_back_to_their_content_type() {
        let evidence = vec![
            image("mystery", "i1", b"jpeg"),
            text("mystery", "t1", "text"),
        ];
        let outcome = assemble(evidence, Budget::default(), TargetModel::default());
        assert_eq!(handles(&outcome), ["t1", "i1"]);
    }

    #[test]
    fn drops_empty_items_without_an_issue() {
        let evidence = vec![
            text("selected_text", "empty", "   "),
            image("screenshot", "none", b""),
            text("selected_text", "real", "hello"),
        ];
        let outcome = assemble(evidence, Budget::default(), TargetModel::default());
        assert_eq!(handles(&outcome), ["real"]);
        assert!(outcome.issues.is_empty());
        assert!(outcome.trace[0].message.contains("dropped 2 empty"));
    }

    #[test]
    fn dedupes_identical_content_and_keeps_the_first_ranked_item() {
        let evidence = vec![
            text("selected_text", "a", "same"),
            text("ui_tree", "b", "same"),
            image("screenshot", "c", b"jpeg"),
            image("screenshot", "d", b"jpeg"),
        ];
        let outcome = assemble(evidence, Budget::default(), TargetModel::default());
        assert_eq!(handles(&outcome), ["a", "c"]);
        assert!(outcome.trace[0].message.contains("2 duplicate"));
    }

    #[test]
    fn no_token_limit_keeps_everything() {
        let evidence = vec![
            text("selected_text", "a", &"x".repeat(10_000)),
            image("screenshot", "b", b"jpeg"),
        ];
        let outcome = assemble(evidence, Budget::default(), TargetModel::default());
        assert_eq!(handles(&outcome), ["a", "b"]);
        assert!(outcome.trace[1].message.contains("no token limit"));
    }

    #[test]
    fn text_only_target_drops_images() {
        let evidence = vec![
            text("selected_text", "a", "hello"),
            image("screenshot", "b", b"jpeg"),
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
            text("selected_text", "a", "abcdefgh"), // 2 tokens
            text("selected_text", "b", "ijklmnop"), // 2 tokens, no room left
        ];
        let outcome = assemble(evidence, budget(2), TargetModel::default());
        assert_eq!(handles(&outcome), ["a"]);
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);
        assert!(outcome.issues[0].message.contains("dropped b"));
    }

    #[test]
    fn truncates_text_to_the_remaining_tokens() {
        let evidence = vec![text("selected_text", "a", &"x".repeat(40))]; // 10 tokens
        let outcome = assemble(evidence, budget(5), TargetModel::default());
        let EvidenceContent::Text(text) = &outcome.bundle.evidence[0].content else {
            panic!("text evidence");
        };
        assert_eq!(text.chars().count(), 20);
        assert!(text.ends_with(TRUNCATION));
        assert!(text_tokens(text) <= 5);
        assert_eq!(outcome.issues.len(), 1);
        assert!(outcome.issues[0].message.contains("from 40 to 20"));
        assert!(outcome.trace[1].message.contains("~5 of 5 tokens"));
    }

    #[test]
    fn truncation_leaves_earlier_items_intact() {
        let evidence = vec![
            text("selected_text", "a", "abcdefgh"),      // 2 tokens
            text("selected_text", "b", &"x".repeat(40)), // 10 tokens, 3 left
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
            text("selected_text", "a", "hello"),
            image("screenshot", "b", b"jpeg"),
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
        let outcome = assemble(vec![image("screenshot", "shot", b"jpeg")], budget(50), over);
        assert!(handles(&outcome).is_empty());
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);

        let fits = TargetModel {
            image_tokens: 50,
            ..TargetModel::default()
        };
        let outcome = assemble(vec![image("screenshot", "shot", b"jpeg")], budget(50), fits);
        assert_eq!(handles(&outcome), ["shot"]);
    }

    #[test]
    fn empty_text_is_dropped_even_with_a_zero_budget() {
        let outcome = assemble(
            vec![text("selected_text", "empty-text", "")],
            budget(0),
            TargetModel::default(),
        );
        assert!(outcome.bundle.evidence.is_empty());
        assert!(outcome.trace[0].message.contains("dropped 1 empty"));
    }
}
