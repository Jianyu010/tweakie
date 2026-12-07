//! Assembler: evidence → `ContextBundle`, ranked, deduplicated and fitted to the caller's token
//! budget (#4, #107).
//!
//! The tier ladder is extracted text → UI tree → OCR → crop → screenshot. The producer declares
//! the tier on the item (#12); the assembler ranks by it and never guesses one from
//! `provenance.tool`. Fencing and redaction, diffing against a previous bundle and the
//! model-backed compressor are later slices.
//!
//! Evidence that does not fit is never silently lost: a truncation or budget drop becomes an
//! `Issue` carrying the item's handle, so a caller can still resolve the item whole. Every item
//! that survives the empty and duplicate checks is stored in the evidence cache in full before
//! the fit, and the handle the cache mints is the one the bundle carries (#4, slice E). The
//! model no longer sees a drill-down tool for these handles (#492); the cache keeps them for
//! internal reads.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::SystemTime;

use common::tokens::{QUARTERS_PER_TOKEN, char_quarters, image_tokens};
use contracts::{
    Budget, ContextBundle, Evidence, EvidenceContent, HuntOutcome, Issue, IssueKind, TargetModel,
    Tier, TraceEvent,
};

use crate::plan::tier_label;
use crate::ports::EvidenceCachePort;

/// The shared text basis, re-exported so existing `probe::api::text_tokens` callers keep working
/// while the implementation lives in `common::tokens` (#301).
pub use common::tokens::text_tokens;

/// Appended to text that had to shrink; counts against the tokens it was allowed.
const TRUNCATION: char = '…';

/// No image is free. A producer's estimate may price a crop below a display, but a zero (or a
/// target configured for zero) would let an image into a spent budget and make the accounting
/// lie; one token is the floor.
const MIN_IMAGE_TOKENS: u64 = 1;

/// Compile `evidence` into a bundle that fits `budget`, storing every item in `cache` in full
/// under the session the ask began in, and carrying the handle the cache mints for it.
///
/// The compiler without a hunt: the evaluation's `assembler` arm feeds fixture evidence straight
/// in, and [`v0_bundle`](crate::v0::bundle_from_packet) builds a complete bundle for callers that
/// have no catalog (#4, slice G). Callers that do have a catalog use `Hunter::hunt`.
pub fn assemble(
    evidence: Vec<Evidence>,
    budget: Budget,
    target: TargetModel,
    cache: &dyn EvidenceCachePort,
    session: u64,
) -> HuntOutcome {
    let total = evidence.len();
    let (evidence, empty) = drop_empty(evidence);
    let ranked_total = total - empty;
    let ranked = rank(evidence);
    let (mut ranked, duplicates) = dedupe(ranked);
    // Store before the fit, so a text item the budget truncates — or one it drops whole — is
    // still in the cache untouched, under the handle its issue names. Empty and duplicate items
    // never reach this point: no handle names content that was never emitted or is reachable
    // through another item's handle. One batch, so the cache admits the whole assembly and never
    // evicts its own highest-ranked items; a hunt abandoned by a session switch gets no handles
    // and cannot write into the next session.
    let refs: Vec<&Evidence> = ranked.iter().map(|(_, evidence)| evidence).collect();
    let handles = cache.insert_all(session, &refs);
    for ((_, evidence), handle) in ranked.iter_mut().zip(handles) {
        if let Some(handle) = handle {
            evidence.handle = handle;
        }
    }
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

/// Return a cached item to the caller, re-trimmed to `budget` by the same fit the hunt uses
/// (#4, slice E). The item keeps the handle it was cached under, so a second expand of the same
/// handle still works; the cache is not written again.
pub(crate) fn expand(item: Evidence, budget: Budget, target: TargetModel) -> HuntOutcome {
    let handle = item.handle.clone();
    let tier = item.tier;
    let (kept, issues, tokens) = fit(vec![(tier, item)], budget, target);
    let at = SystemTime::now();
    let message = match budget.tokens {
        Some(limit) => format!(
            "expanded {}: kept {} of 1 item, ~{tokens} of {limit} tokens",
            handle.0,
            kept.len()
        ),
        None => format!(
            "expanded {}: kept {} of 1 item, ~{tokens} tokens, no token limit",
            handle.0,
            kept.len()
        ),
    };
    HuntOutcome {
        bundle: ContextBundle {
            evidence: kept,
            return_tail: None,
        },
        issues,
        trace: vec![TraceEvent {
            at,
            source: "hunter.expand".into(),
            message,
        }],
    }
}

/// Drop items that carry nothing: a tool that found no tree, an empty selection.
fn drop_empty(evidence: Vec<Evidence>) -> (Vec<Evidence>, usize) {
    let mut kept = Vec::with_capacity(evidence.len());
    let mut empty = 0;
    for evidence in evidence {
        if is_empty(&evidence) {
            empty += 1;
        } else {
            kept.push(evidence);
        }
    }
    (kept, empty)
}

/// Whether an item carries no content. Shared with the executor, which treats an empty tier as a
/// reason to try the next one.
pub(crate) fn is_empty(evidence: &Evidence) -> bool {
    match &evidence.content {
        EvidenceContent::Text(text) => text.trim().is_empty(),
        EvidenceContent::Image(image) => image.jpeg.is_empty(),
    }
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
            issues.push(
                Issue::new(
                    IssueKind::Unsupported,
                    format!(
                        "the target model takes no images; dropped {} ({})",
                        evidence.handle.0,
                        tier_label(tier)
                    ),
                )
                .with_handle(evidence.handle.clone()),
            );
            continue;
        }
        let estimate = estimate_tokens(&evidence, target);
        if image && priced_by_fallback(&evidence) {
            issues.push(
                Issue::new(
                    IssueKind::Downgraded,
                    format!(
                        "priced {} at the target's fixed {estimate} tokens: its real dimensions \
                         are unknown",
                        evidence.handle.0
                    ),
                )
                .with_handle(evidence.handle.clone()),
            );
        }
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
            issues.push(
                Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "truncated {} from {original} to {shortened} characters to fit the token \
                         budget",
                        evidence.handle.0
                    ),
                )
                .with_handle(evidence.handle.clone()),
            );
            kept.push(evidence);
            continue;
        }
        issues.push(
            Issue::new(
                IssueKind::OverBudget,
                format!(
                    "the token budget is full; dropped {} ({}, ~{estimate} tokens)",
                    evidence.handle.0,
                    tier_label(tier)
                ),
            )
            .with_handle(evidence.handle.clone()),
        );
    }
    (kept, issues, used)
}

/// What an item costs. Text is always priced here: the admission check and [`truncate`] must
/// share one basis, so a producer's characters-per-token guess could only disagree with the
/// budget it is measured against. An image is priced from its real dimensions by the shared
/// `w × h / 750` rule (#404); failing those, by a producer's explicit estimate (#12); failing
/// both, by the target's conservative cost, and [`priced_by_fallback`] lets the fit say so. The
/// executor tracks its running budget with the same function, so the walk and the fit agree.
pub(crate) fn estimate_tokens(evidence: &Evidence, target: TargetModel) -> u64 {
    match &evidence.content {
        EvidenceContent::Text(text) => text_tokens(text),
        EvidenceContent::Image(image) => image_tokens(image.width, image.height)
            .or(evidence.estimate_tokens)
            .unwrap_or(target.image_tokens)
            .max(MIN_IMAGE_TOKENS),
    }
}

/// Whether [`estimate_tokens`] had to use the target's fixed price: an image that records
/// neither its dimensions nor a producer estimate. The fit notes it, so a fixed 1600 is never
/// silent (#404).
fn priced_by_fallback(evidence: &Evidence) -> bool {
    matches!(
        &evidence.content,
        EvidenceContent::Image(image)
            if image_tokens(image.width, image.height).is_none()
                && evidence.estimate_tokens.is_none()
    )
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
    use contracts::{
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
        image_sized(tier, tool, handle, bytes, 1, 1)
    }

    /// An image whose capture did not record its size: the fallback paths' subject.
    fn unsized_image(tier: Tier, tool: &str, handle: &str, bytes: &[u8]) -> Evidence {
        image_sized(tier, tool, handle, bytes, 0, 0)
    }

    fn image_sized(
        tier: Tier,
        tool: &str,
        handle: &str,
        bytes: &[u8],
        width: u32,
        height: u32,
    ) -> Evidence {
        let image = Image {
            jpeg: bytes.to_vec(),
            width,
            height,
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

    /// The flat assembler tests keep each producer's handle, so they read the same either way:
    /// minting has its own tests below, against the store's real cache.
    struct KeepHandles;

    impl EvidenceCachePort for KeepHandles {
        fn session(&self) -> u64 {
            0
        }

        fn insert_all(&self, _: u64, items: &[&Evidence]) -> Vec<Option<EvidenceHandle>> {
            items
                .iter()
                .map(|evidence| Some(evidence.handle.clone()))
                .collect()
        }

        fn get(&self, _: &EvidenceHandle) -> Option<Evidence> {
            None
        }
    }

    fn assemble_with(evidence: Vec<Evidence>, budget: Budget, target: TargetModel) -> HuntOutcome {
        assemble(evidence, budget, target, &KeepHandles, 0)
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
        let outcome = assemble_with(evidence, Budget::default(), TargetModel::default());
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
        let outcome = assemble_with(evidence, Budget::default(), TargetModel::default());
        assert_eq!(handles(&outcome), ["t2", "t1"]);
    }

    #[test]
    fn a_producer_estimate_prices_an_image_without_dimensions() {
        // Older media can carry an estimate but no size; the estimate then wins over the target.
        let mut cheap = unsized_image(Tier::Crop, "crop", "c1", b"crop");
        cheap.estimate_tokens = Some(10);
        let mut dear = unsized_image(Tier::Crop, "crop", "c2", b"other");
        dear.estimate_tokens = Some(40);
        // The target's per-image cost (1,600) is never consulted: the producer priced both.
        let outcome = assemble_with(vec![cheap, dear], budget(20), TargetModel::default());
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
        let outcome = assemble_with(vec![over], budget(2), TargetModel::default());
        assert_eq!(handles(&outcome), ["a"]);
        assert!(outcome.issues.is_empty());
        assert_eq!(
            outcome.bundle.evidence[0].content,
            EvidenceContent::Text("abcdefgh".into())
        );

        // An under-estimate must not admit text the budget cannot pay for.
        let mut under = text(Tier::Text, "document", "b", "abcdefgh");
        under.estimate_tokens = Some(0);
        let outcome = assemble_with(vec![under], budget(1), TargetModel::default());
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);
        assert!(outcome.trace[1].message.contains("~1 of 1 tokens"));

        // A zero estimate cannot buy a zero budget.
        let mut zero = text(Tier::Text, "document", "c", "abcdefgh");
        zero.estimate_tokens = Some(0);
        let outcome = assemble_with(vec![zero], budget(0), TargetModel::default());
        assert!(outcome.bundle.evidence.is_empty());
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);
    }

    #[test]
    fn an_image_is_never_free() {
        // A zero estimate cannot buy a place in a spent budget…
        let mut free = image(Tier::Crop, "crop", "c1", b"crop");
        free.estimate_tokens = Some(0);
        let outcome = assemble_with(vec![free], budget(0), TargetModel::default());
        assert!(outcome.bundle.evidence.is_empty());
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);

        // …but one token admits it, and both the trace and the item say so.
        let mut cheap = image(Tier::Crop, "crop", "c2", b"other");
        cheap.estimate_tokens = Some(0);
        let outcome = assemble_with(vec![cheap], budget(1), TargetModel::default());
        assert_eq!(handles(&outcome), ["c2"]);
        assert!(outcome.trace[1].message.contains("~1 of 1 tokens"));
        assert_eq!(outcome.bundle.evidence[0].estimate_tokens, Some(1));

        // A target configured for zero is floored too.
        let zero_target = TargetModel {
            image_tokens: 0,
            ..TargetModel::default()
        };
        let outcome = assemble_with(
            vec![image(Tier::Screenshot, "screenshot", "s1", b"jpeg")],
            budget(0),
            zero_target,
        );
        assert!(outcome.bundle.evidence.is_empty());

        let outcome = assemble_with(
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
        let outcome = assemble_with(vec![whole, cut], budget(7), TargetModel::default());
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
        let outcome = assemble_with(evidence, Budget::default(), TargetModel::default());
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
        let outcome = assemble_with(evidence, Budget::default(), TargetModel::default());
        assert_eq!(handles(&outcome), ["a", "c"]);
        assert!(outcome.trace[0].message.contains("2 duplicate"));
    }

    #[test]
    fn no_token_limit_keeps_everything() {
        let evidence = vec![
            text(Tier::Text, "selected_text", "a", &"x".repeat(10_000)),
            image(Tier::Screenshot, "screenshot", "b", b"jpeg"),
        ];
        let outcome = assemble_with(evidence, Budget::default(), TargetModel::default());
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
        let outcome = assemble_with(evidence, Budget::default(), target);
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
        let outcome = assemble_with(evidence, budget(2), TargetModel::default());
        assert_eq!(handles(&outcome), ["a"]);
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);
        assert!(outcome.issues[0].message.contains("dropped b"));
    }

    #[test]
    fn truncates_text_to_the_remaining_tokens() {
        let evidence = vec![text(Tier::Text, "selected_text", "a", &"x".repeat(40))]; // 10 tokens
        let outcome = assemble_with(evidence, budget(5), TargetModel::default());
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
        let outcome = assemble_with(evidence, budget(5), TargetModel::default());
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
        let outcome = assemble_with(evidence, budget(0), TargetModel::default());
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
    fn image_tokens_fall_back_to_the_target_when_the_size_is_unknown() {
        let over = TargetModel {
            image_tokens: 51,
            ..TargetModel::default()
        };
        let outcome = assemble_with(
            vec![unsized_image(
                Tier::Screenshot,
                "screenshot",
                "shot",
                b"jpeg",
            )],
            budget(50),
            over,
        );
        assert!(handles(&outcome).is_empty());
        assert_eq!(outcome.issues[0].kind, IssueKind::Downgraded);
        assert!(outcome.issues[0].message.contains("fixed 51 tokens"));
        assert!(outcome.issues[0].message.contains("dimensions are unknown"));
        assert_eq!(outcome.issues[0].handle.as_ref().unwrap().0, "shot");
        assert_eq!(outcome.issues[1].kind, IssueKind::OverBudget);

        let fits = TargetModel {
            image_tokens: 50,
            ..TargetModel::default()
        };
        let outcome = assemble_with(
            vec![unsized_image(
                Tier::Screenshot,
                "screenshot",
                "shot",
                b"jpeg",
            )],
            budget(50),
            fits,
        );
        assert_eq!(handles(&outcome), ["shot"]);
        assert_eq!(outcome.bundle.evidence[0].estimate_tokens, Some(50));
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].kind, IssueKind::Downgraded);
    }

    #[test]
    fn an_images_own_size_prices_it_by_the_spec_formula() {
        // Small, large and cropped: the price is the image's own w × h / 750, rounded up.
        let small = image_sized(Tier::Crop, "crop", "small", b"a", 800, 600); // 640
        let large = image_sized(Tier::Screenshot, "screenshot", "large", b"b", 1512, 982); // 1980
        let outcome = assemble_with(vec![small, large], budget(640), TargetModel::default());
        assert_eq!(handles(&outcome), ["small"]);
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);
        assert!(outcome.issues[0].message.contains("~1980 tokens"));
        assert!(outcome.trace[1].message.contains("~640 of 640 tokens"));

        let small = image_sized(Tier::Crop, "crop", "small", b"a", 800, 600);
        let large = image_sized(Tier::Screenshot, "screenshot", "large", b"b", 1512, 982);
        let outcome = assemble_with(vec![small, large], budget(2_620), TargetModel::default());
        assert_eq!(handles(&outcome), ["small", "large"]);
        assert_eq!(
            outcome.bundle.evidence[1].estimate_tokens,
            Some(1_980),
            "the emitted item states the formula price it was charged"
        );
    }

    #[test]
    fn an_oversized_capture_is_dropped_at_its_real_price() {
        // A native 4K image really does cost 11,060 tokens, above Quick's 10k fit. The capture
        // path scales first (1568 for the ask's screen, 1280 for frames), so this is media the
        // pipeline does not produce today; if it arrives, the fit says so rather than
        // under-pricing it.
        let native = image_sized(Tier::Screenshot, "screenshot", "4k", b"jpeg", 3_840, 2_160);
        let outcome = assemble_with(vec![native], budget(10_000), TargetModel::default());
        assert!(handles(&outcome).is_empty());
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);
        assert!(outcome.issues[0].message.contains("~11060 tokens"));
    }

    #[test]
    fn the_fixed_fallback_price_is_never_silent() {
        let outcome = assemble_with(
            vec![unsized_image(
                Tier::Screenshot,
                "screenshot",
                "shot",
                b"jpeg",
            )],
            Budget::default(),
            TargetModel::default(),
        );
        assert_eq!(handles(&outcome), ["shot"]);
        let notes: Vec<&Issue> = outcome
            .issues
            .iter()
            .filter(|issue| issue.kind == IssueKind::Downgraded)
            .collect();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].message.contains("fixed 1600 tokens"));
        assert_eq!(notes[0].handle.as_ref().unwrap().0, "shot");
        assert_eq!(outcome.bundle.evidence[0].estimate_tokens, Some(1_600));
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
        let fits = assemble_with(
            vec![text(Tier::Text, "selected_text", "a", &body)],
            budget(41),
            TargetModel::default(),
        );
        assert_eq!(handles(&fits), ["a"]);
        assert!(fits.issues.is_empty());

        let tight = assemble_with(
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
        let outcome = assemble_with(evidence, budget(7), TargetModel::default());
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
        let outcome = assemble_with(
            vec![text(Tier::Text, "selected_text", "empty-text", "")],
            budget(0),
            TargetModel::default(),
        );
        assert!(outcome.bundle.evidence.is_empty());
        assert!(outcome.trace[0].message.contains("dropped 1 empty"));
    }

    #[test]
    fn every_emitted_item_is_stored_under_the_handle_it_carries() {
        let cache = media_manager::api::EvidenceCache::new();
        let outcome = assemble(
            vec![
                text(Tier::Text, "selected_text", "t1", "first"),
                text(Tier::Text, "selected_text", "t2", "second"),
            ],
            Budget::default(),
            TargetModel::default(),
            &cache,
            cache.session(),
        );
        for (item, body) in outcome.bundle.evidence.iter().zip(["first", "second"]) {
            assert_ne!(item.handle.0, "t1", "the producer's handle is replaced");
            assert_eq!(
                cache.get(&item.handle).unwrap().content,
                EvidenceContent::Text(body.into()),
                "the cache holds the item the bundle names"
            );
        }
    }

    #[test]
    fn a_truncated_item_expands_to_its_whole_text() {
        let cache = media_manager::api::EvidenceCache::new();
        let body = "a".repeat(40);
        let outcome = assemble(
            vec![text(Tier::Text, "selected_text", "t", &body)],
            budget(5),
            TargetModel::default(),
            &cache,
            cache.session(),
        );
        let emitted = &outcome.bundle.evidence[0];
        let EvidenceContent::Text(shortened) = &emitted.content else {
            panic!("the item is text");
        };
        assert!(shortened.chars().count() < body.len());
        assert_eq!(outcome.issues[0].kind, IssueKind::OverBudget);
        assert_eq!(
            cache.get(&emitted.handle).unwrap().content,
            EvidenceContent::Text(body),
            "the cache kept what the bundle had to cut"
        );
    }

    #[test]
    fn a_dropped_item_is_reachable_through_the_handle_its_issue_names() {
        let cache = media_manager::api::EvidenceCache::new();
        let body = "x".repeat(400);
        let outcome = assemble(
            vec![text(Tier::Text, "selected_text", "t", &body)],
            budget(0),
            TargetModel::default(),
            &cache,
            cache.session(),
        );
        assert!(outcome.bundle.evidence.is_empty());
        let handle = outcome
            .issues
            .iter()
            .flat_map(|issue| issue.message.split_whitespace())
            .find(|word| word.starts_with("h-"))
            .expect("the drop note names the handle");
        assert_eq!(
            cache.get(&EvidenceHandle(handle.into())).unwrap().content,
            EvidenceContent::Text(body),
            "the whole item is still there to expand"
        );
    }

    #[test]
    fn empty_and_duplicate_items_never_take_a_handle() {
        let cache = media_manager::api::EvidenceCache::new();
        let outcome = assemble(
            vec![
                text(Tier::Text, "selected_text", "empty", ""),
                text(Tier::Text, "selected_text", "a", "same"),
                text(Tier::Text, "selected_text", "b", "same"),
            ],
            Budget::default(),
            TargetModel::default(),
            &cache,
            cache.session(),
        );
        assert_eq!(outcome.bundle.evidence.len(), 1);
        assert!(
            outcome.bundle.evidence[0].handle.0.ends_with("-1"),
            "the one surviving item was the cache's first insert: {}",
            outcome.bundle.evidence[0].handle.0
        );
    }
}
