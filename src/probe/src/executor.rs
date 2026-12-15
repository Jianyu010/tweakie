//! Executor: walks the Quick lane's ladder over the tool registry (#4, slice C).
//!
//! The plan holds one step per tier, cheapest first, chained in order. The executor runs them
//! until one yields evidence it can rely on, so a complete UI tree never also pays for a
//! screenshot. A step may yield several items (the reader rung runs every reader at once); all
//! of them are kept, and the step answers if any of them is medium or high confidence. The
//! fallback verdicts are #170 §3's:
//!
//! - **Empty** or **failed** (unsupported, denied, any error): keep what earlier rungs found,
//!   note why, and try the next rung. The tool's own issue keeps its kind, next to a
//!   [`IssueKind::Downgraded`] note, so a missing permission still reaches the user. The note is
//!   written only when the next rung actually runs; a rung left by a budget stop is explained by
//!   its own `OverBudget` note, and the last tier has nowhere to fall, so it earns no note.
//! - **Low confidence**: keep the item *and* try the next rung; the assembler ranks both.
//! - **A short body still gets pixels**: when a rung answered early but the reader body the walk
//!   kept is shorter than the hunt's `text-floor-tokens`, the screenshot rung is forced even
//!   though the answer was confident (spec §2.4.1②). A login wall is the case: the page body is
//!   empty, the UI tree is medium confidence, and without this the image never comes back. The
//!   forced step
//!   is budgeted like any other; confidence is deliberately not consulted. A ladder with no
//!   reader rung has only the UI tree as text, so that text is what the floor measures: a thin
//!   tree gets the pixels too, while a text-rich tree needs no image.
//! - **The ask keeps its screen**: with `keep_screen`, the screenshot rung is forced after an
//!   early text answer whatever the body length: the ask's pre-read adds text beside the screen
//!   rather than replacing it.
//! - **Over budget**: stop, and every rung that was not tried gets an [`IssueKind::OverBudget`]
//!   note, so "not done" is explainable. An image whose real price is above what is left is not
//!   kept, and the walk goes on: the assembler cannot truncate an image.
//! - **Cancelled**: stop, with one [`IssueKind::Cancelled`] note and a trace naming the rungs left
//!   untried.
//!
//! A tool's cost and actions are charged as soon as it returns, kept or not: an empty read, a
//! discarded image and a failed call that reports what it spent before failing all cost what they
//! cost, and a walk that forgot them could exceed the hunt's cap.
//!
//! The walk is sequential: a fallback ladder cannot run its rungs in parallel. The parallel DAG
//! over independent steps waits for the Strategist (#53). The walk does not do the final fit: it
//! tracks what is left of the caller's budget so no step is given more than the hunt was, and
//! drops an image whose real price does not fit once the producer reports it; the assembler
//! decides what the bundle actually holds.

use std::time::{Instant, SystemTime};

use common::Cancel;
use contracts::{
    Budget, Confidence, Evidence, EvidenceContent, HuntPlan, HuntStep, Issue, IssueKind,
    TargetModel, TextBudget, Tier, TraceEvent,
};

use crate::assembler;
use crate::plan::tier_label;
use crate::ports::{ToolFailure, ToolRegistryPort};
use crate::readers::body_tokens;

/// What the walk produced: the items to assemble, what it could not do, and the trail.
#[derive(Default)]
pub(crate) struct Execution {
    pub evidence: Vec<Evidence>,
    pub issues: Vec<Issue>,
    pub trace: Vec<TraceEvent>,
}

impl Execution {
    fn note(&mut self, message: String) {
        self.trace.push(TraceEvent {
            at: SystemTime::now(),
            source: "hunter.executor".into(),
            message,
        });
    }
}

/// A trace that is only true once the next rung runs, so it is written at the top of that
/// iteration and dropped when the walk stops instead. A composite rung can earn both kinds in
/// one pass, so the walk keeps them all rather than one slot.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pending {
    /// The rung after the low-confidence items at `tier`; `None` when they were of more than one
    /// tier, so naming either would misdescribe the rest.
    LowConfidence { tier: Option<Tier> },
    /// The rung after index `from` dropped an image of `tier` (`None` once images of several
    /// tiers were dropped there) whose real price did not fit.
    Overspent { from: usize, tier: Option<Tier> },
}

/// Why the walk stopped before the end of the plan.
#[derive(Clone, Copy)]
enum Stop {
    Cancelled,
    OutOfTime,
    OutOfTokens,
    OutOfCost,
    OutOfActions,
}

/// Runs `plan`'s steps in order and returns what they found.
///
/// `text_floor` is the hunt's `proactive.text-floor-tokens` (spec §2.4.1②): a reader body
/// costing less than this forces the screenshot rung after an early answer, whatever confidence
/// answered. Zero turns the floor off. `keep_screen` forces that rung after an early text answer
/// regardless of the body, for a caller whose request always carries the screen.
pub(crate) fn run(
    plan: &HuntPlan,
    tools: &dyn ToolRegistryPort,
    target: TargetModel,
    budget: Budget,
    cancel: &Cancel,
    text_floor: TextBudget,
    keep_screen: bool,
) -> Execution {
    let mut execution = Execution::default();
    // A duration too large to add is no practical deadline, never a panic on the ask path.
    let deadline = budget
        .time
        .and_then(|time| Instant::now().checked_add(time));
    // What is left of the hunt's budget. The assembler fits the tokens again at the end; the walk
    // tracks them only to stop when nothing is left, and never gives a step more than the caller
    // gave the hunt (spec §6 rule 9).
    let mut left_tokens = budget.tokens;
    let mut left_cost = budget.cost_micro_usd;
    let mut left_actions = budget.actions;
    let mut stop = None;
    let mut untried_from = 0;
    // A descent we have not announced yet: the rung it left, the kind of note, and why. It is
    // written only once the next rung passes its checks and actually runs, so a note never
    // promises a tier that a spent budget or a cancel then skips.
    let mut descent: Option<(usize, IssueKind, String)> = None;
    // Traces that are only true once the next rung runs: a low-confidence item is followed by it,
    // or an image did not fit and the walk moves on (F9, F11).
    let mut pending: Vec<Pending> = Vec::new();
    // The rung that answered and what it answered with, once one did; the walk is finalised after
    // the loop so the floor can force a screenshot before the answer is summarised.
    let mut answered: Option<(usize, Tier, usize)> = None;

    for (index, step) in plan.steps.iter().enumerate() {
        untried_from = index;
        if cancel.is_cancelled() {
            stop = Some(Stop::Cancelled);
            break;
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            stop = Some(Stop::OutOfTime);
            break;
        }
        // With no tokens left, not even a text item could be kept. An image's reserve is only an
        // upper bound: its producer may price it lower, so the walk lets it run and the
        // `overspent` check drops it if its real price does not fit (F8).
        if left_tokens == Some(0) {
            stop = Some(Stop::OutOfTokens);
            break;
        }
        if left_cost == Some(0) {
            stop = Some(Stop::OutOfCost);
            break;
        }
        if left_actions == Some(0) {
            stop = Some(Stop::OutOfActions);
            break;
        }

        // The next rung is about to run: now the earlier descent can be announced, and a
        // low-confidence item can be said to be followed by this tier.
        if let Some((from, kind, reason)) = descent.take() {
            execution.issues.push(Issue::new(
                kind,
                format!(
                    "the {} tier {reason}; trying the {} tier",
                    tier_label(plan.steps[from].tier),
                    tier_label(step.tier)
                ),
            ));
        }
        for pending in pending.drain(..) {
            let next = tier_label(step.tier);
            // Each note names the tier of the item that caused it, not the step's declared one:
            // a composite rung's items may be of another tier, and images always are. A mixed
            // rung omits the tier rather than pick one item's.
            match pending {
                Pending::LowConfidence { tier: Some(tier) } => execution.note(format!(
                    "trying the {next} tier after a low-confidence item at the {} tier",
                    tier_label(tier)
                )),
                Pending::LowConfidence { tier: None } => {
                    execution.note(format!("trying the {next} tier after low-confidence items"))
                }
                Pending::Overspent {
                    tier: Some(tier), ..
                } => execution.note(format!(
                    "trying the {next} tier after an image that did not fit at the {} tier",
                    tier_label(tier)
                )),
                Pending::Overspent { tier: None, .. } => execution.note(format!(
                    "trying the {next} tier after an image that did not fit"
                )),
            }
        }

        match tools.invoke(
            &step.tool,
            &step.args,
            narrowed(step, left_tokens, left_cost, left_actions, deadline),
            cancel,
        ) {
            Ok(outcome) => {
                // A step may yield several items: the reader rung runs every reader at once.
                // Its notes say what could not be read without failing the step; work that
                // failed after spending is charged like a failed call's.
                execution.issues.extend(outcome.issues);
                charge(&outcome.spent, &mut left_cost, &mut left_actions);
                let mut kept: Vec<Evidence> = Vec::new();
                // An outcome with no item at all is the step having run and found nothing,
                // exactly as an item with an empty body is.
                let mut found_nothing = outcome.evidence.is_empty();
                // An item that did not fit the budget is not "nothing found": its own note and
                // OverBudget issue explain why the rung contributed no kept item (F17).
                let mut dropped_for_size = false;
                // The rung answers when it yields any medium- or high-confidence item; it only
                // descends when every item it kept was low (a composite rung can mix those).
                let mut all_low = true;
                for evidence in outcome.evidence {
                    // The tool ran and spent what it spent for every item it produced, even one
                    // it cannot keep.
                    charge(&evidence.cost, &mut left_cost, &mut left_actions);
                    if assembler::is_empty(&evidence) {
                        found_nothing = true;
                        continue;
                    }
                    // An image above what is left cannot be kept: the assembler fits text by
                    // truncation but drops an image, which would end the walk with nothing.
                    if let Some((cost, left)) = overspent(left_tokens, &evidence, target) {
                        dropped_for_size = true;
                        let tier = tier_label(evidence.tier);
                        execution.note(format!(
                            "{}: an image costing ~{cost} tokens does not fit the ~{left} left",
                            step.tool
                        ));
                        // The fact is recorded at once: whether the walk can go on does not
                        // change that this image was dropped (F11). Only the "trying the next
                        // tier" trace waits for that tier to run.
                        let mut message = format!(
                            "the {tier} tier's image needs ~{cost} tokens, more than the ~{left} left"
                        );
                        if plan.steps.get(index + 1).is_some() {
                            // Several images can be dropped in one rung; one note is enough.
                            // Images of different tiers make it omit the tier.
                            match pending.iter_mut().find(
                                |item| matches!(item, Pending::Overspent { from, .. } if *from == index),
                            ) {
                                Some(Pending::Overspent { tier, .. }) => {
                                    if *tier != Some(evidence.tier) {
                                        *tier = None;
                                    }
                                }
                                _ => pending.push(Pending::Overspent {
                                    from: index,
                                    tier: Some(evidence.tier),
                                }),
                            }
                        } else {
                            message.push_str("; it was the last tier");
                        }
                        execution
                            .issues
                            .push(Issue::new(IssueKind::OverBudget, message));
                        continue;
                    }
                    left_tokens = spend(left_tokens, assembler::estimate_tokens(&evidence, target));
                    all_low &= evidence.provenance.confidence == Confidence::Low;
                    kept.push(evidence);
                }
                if kept.is_empty() {
                    // Finding nothing on the last tier is not a downgrade: there is nowhere to
                    // fall. An image that did not fit already left its own note and issue, and
                    // "found nothing" would contradict it.
                    if found_nothing && !dropped_for_size {
                        execution.note(format!("{}: found nothing", step.tool));
                        if plan.steps.get(index + 1).is_some() {
                            descent = Some((index, IssueKind::Downgraded, "found nothing".into()));
                        }
                    }
                    continue;
                }
                if all_low {
                    // The kept items are facts; "trying the next tier" is announced only once that
                    // tier actually runs (F9), and the last tier has none. One note names the
                    // whole rung: every item here is low and comes from the same tool.
                    if let Some(first) = kept.first() {
                        let tier = tier_label(first.tier);
                        // Items of one tier are named; a rung that mixed tiers is described
                        // without naming the first one's, which would be wrong for the rest. The
                        // descent note below follows the same rule.
                        let mixed = kept.iter().any(|item| tier_label(item.tier) != tier);
                        if kept.len() == 1 {
                            execution
                                .note(format!("{}: kept a low-confidence {tier} item", step.tool));
                        } else if mixed {
                            execution.note(format!(
                                "{}: kept {} low-confidence items",
                                step.tool,
                                kept.len()
                            ));
                        } else {
                            execution.note(format!(
                                "{}: kept {} low-confidence {tier} items",
                                step.tool,
                                kept.len()
                            ));
                        }
                        if plan.steps.get(index + 1).is_some() {
                            pending.push(Pending::LowConfidence {
                                tier: (!mixed).then_some(first.tier),
                            });
                        }
                    }
                    execution.evidence.extend(kept);
                } else {
                    // The tier named is the one that answered, which a composite rung's low
                    // items need not share.
                    let answering = kept
                        .iter()
                        .find(|item| item.provenance.confidence != Confidence::Low)
                        .unwrap_or(&kept[0]);
                    let tier = answering.tier;
                    let count = kept.len();
                    execution.evidence.extend(kept);
                    answered = Some((index, tier, count));
                    break;
                }
            }
            Err(ToolFailure { issue, spent }) => {
                execution.note(format!("{}: {}", step.tool, issue.message));
                let cancelled = issue.kind == IssueKind::Cancelled;
                execution.issues.push(issue);
                // The attempt may have spent cost or actions before it failed; what it reports
                // is debited like a kept item, so failing calls cannot exceed the hunt's cap.
                charge(&spent, &mut left_cost, &mut left_actions);
                if cancelled {
                    // The rung's own Cancelled issue is the record of this cancellation; the
                    // walk stops here rather than adding a second one for the tiers it never
                    // reached (F12).
                    execution.note(format!(
                        "cancelled; {} tier(s) not tried",
                        plan.steps.len() - index - 1
                    ));
                    return execution;
                }
                // A failure on the last tier has nowhere to fall, so it is not a downgrade.
                if plan.steps.get(index + 1).is_some() {
                    descent = Some((index, IssueKind::Downgraded, "failed".into()));
                }
            }
        }
    }

    if let Some((index, tier, count)) = answered {
        // The floor is checked after the whole answer is kept, on the reader body as rendered.
        // The assembler can still truncate that text under a tight budget; the executor cannot
        // see that, and explaining it is assembly's job (S3-5).
        let forced = force_screenshot(
            plan,
            tools,
            target,
            text_floor,
            keep_screen,
            index,
            &mut left_tokens,
            &mut left_cost,
            &mut left_actions,
            deadline,
            cancel,
            &mut execution,
        );
        // Every tier after the answering one was skipped by the early answer except the forced
        // screenshot; the note counts them from the answer, not from the forced rung, so the
        // rungs between the two are not silently reported as tried.
        // `as` rather than `usize::from`: the workspace's MSRV is 1.88, and the conversion's
        // availability on that toolchain is not worth relying on for one bit.
        let forced_ran = forced.is_some() as usize;
        let untried = plan.steps.len() - index - 1 - forced_ran;
        let tool = &plan.steps[index].tool;
        let mut message = if count == 1 {
            format!("{tool}: answered at the {} tier", tier_label(tier))
        } else {
            format!(
                "{tool}: answered at the {} tier with {count} items",
                tier_label(tier)
            )
        };
        message.push_str(&format!("; {untried} later tier(s) not tried"));
        execution.note(message);
        return execution;
    }

    let Some(stop) = stop else {
        return execution;
    };
    let untried = &plan.steps[untried_from..];
    let Some(first) = untried.first() else {
        return execution;
    };
    match stop {
        Stop::Cancelled => {
            execution.issues.push(Issue::new(
                IssueKind::Cancelled,
                format!(
                    "the hunt was cancelled before the {} tier",
                    tier_label(first.tier)
                ),
            ));
            execution.note(format!("cancelled; {} tier(s) not tried", untried.len()));
        }
        Stop::OutOfTime => {
            for step in untried {
                execution.issues.push(Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "the hunt's time budget ran out before the {} tier was tried",
                        tier_label(step.tier)
                    ),
                ));
            }
            execution.note(format!("out of time; {} tier(s) not tried", untried.len()));
        }
        Stop::OutOfTokens => {
            for step in untried {
                execution.issues.push(Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "the token budget is spent; the {} tier was not tried",
                        tier_label(step.tier)
                    ),
                ));
            }
            execution.note(format!(
                "out of tokens; {} tier(s) not tried",
                untried.len()
            ));
        }
        Stop::OutOfCost => {
            for step in untried {
                execution.issues.push(Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "the hunt's cost budget is spent; the {} tier was not tried",
                        tier_label(step.tier)
                    ),
                ));
            }
            execution.note(format!("out of cost; {} tier(s) not tried", untried.len()));
        }
        Stop::OutOfActions => {
            for step in untried {
                execution.issues.push(Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "the hunt's action budget is spent; the {} tier was not tried",
                        tier_label(step.tier)
                    ),
                ));
            }
            execution.note(format!(
                "out of actions; {} tier(s) not tried",
                untried.len()
            ));
        }
    }
    execution
}

/// Force the screenshot rung when the early answer's reader body is below `text_floor` (spec
/// §2.4.1②), or unconditionally when `keep_screen` says the request carries the screen. Returns
/// the index of the rung it ran, or `None` when neither applies.
///
/// Confidence is deliberately not consulted: a login wall can answer at the UI tree tier with a
/// medium-confidence tree and an empty page body, and that is exactly the case this exists for.
/// The body measured is the reader body when the ladder has a reader rung (spec §2.4.1②); a
/// ladder without one has only the UI tree as text, and that is measured instead. The forced step
/// is bounded like any other — a cancellation skips it, and a spent budget is explained, never
/// exceeded.
#[allow(clippy::too_many_arguments)]
fn force_screenshot(
    plan: &HuntPlan,
    tools: &dyn ToolRegistryPort,
    target: TargetModel,
    text_floor: TextBudget,
    keep_screen: bool,
    answered_at: usize,
    left_tokens: &mut Option<u64>,
    left_cost: &mut Option<u64>,
    left_actions: &mut Option<u32>,
    deadline: Option<Instant>,
    cancel: &Cancel,
    execution: &mut Execution,
) -> Option<usize> {
    let floor = text_floor.tokens() as u64;
    if (floor == 0 && !keep_screen) || !target.supports_images || cancel.is_cancelled() {
        return None;
    }
    let reader = plan.steps.iter().any(|step| step.tier == Tier::Text);
    let body = best_body(&execution.evidence, reader);
    if body >= floor && !keep_screen {
        return None;
    }
    let index = plan
        .steps
        .iter()
        .enumerate()
        .find(|(index, step)| *index > answered_at && step.tier == Tier::Screenshot)
        .map(|(index, _)| index)?;
    let step = &plan.steps[index];
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        execution.issues.push(Issue::new(
            IssueKind::OverBudget,
            "the hunt's time budget ran out before the screenshot a short body needs",
        ));
        return None;
    }
    let spent = [
        (*left_tokens == Some(0)).then_some("token"),
        (*left_cost == Some(0)).then_some("cost"),
        (*left_actions == Some(0)).then_some("action"),
    ]
    .into_iter()
    .flatten()
    .next();
    if let Some(axis) = spent {
        execution.issues.push(Issue::new(
            IssueKind::OverBudget,
            format!(
                "the hunt's {axis} budget is spent; the screenshot a short body needs was not taken"
            ),
        ));
        return None;
    }
    if keep_screen {
        execution.note(format!(
            "the request keeps the screen; forcing the {} tier",
            tier_label(Tier::Screenshot)
        ));
    } else {
        execution.note(format!(
            "the body is ≈{body} tokens, below the floor of {floor}; forcing the {} tier",
            tier_label(Tier::Screenshot)
        ));
    }
    match tools.invoke(
        &step.tool,
        &step.args,
        narrowed(step, *left_tokens, *left_cost, *left_actions, deadline),
        cancel,
    ) {
        Ok(outcome) => {
            execution.issues.extend(outcome.issues);
            charge(&outcome.spent, left_cost, left_actions);
            let mut kept = 0usize;
            let mut dropped = false;
            for evidence in outcome.evidence {
                charge(&evidence.cost, left_cost, left_actions);
                if assembler::is_empty(&evidence) {
                    continue;
                }
                if let Some((cost, left)) = overspent(*left_tokens, &evidence, target) {
                    dropped = true;
                    execution.issues.push(Issue::new(
                        IssueKind::OverBudget,
                        format!(
                            "the screenshot a short body needs costs ~{cost} tokens, more than the ~{left} left"
                        ),
                    ));
                    continue;
                }
                *left_tokens = spend(*left_tokens, assembler::estimate_tokens(&evidence, target));
                kept += 1;
                execution.evidence.push(evidence);
            }
            if kept > 0 {
                execution.note(format!(
                    "{}: kept the screenshot a short body needs",
                    step.tool
                ));
            } else if !dropped {
                execution.note(format!("{}: found nothing for the short body", step.tool));
            }
        }
        Err(ToolFailure { issue, spent }) => {
            execution.note(format!("{}: {}", step.tool, issue.message));
            let cancelled = issue.kind == IssueKind::Cancelled;
            execution.issues.push(issue);
            charge(&spent, left_cost, left_actions);
            if cancelled {
                execution.note("the hunt was cancelled while the forced screenshot ran".into());
            }
        }
    }
    Some(index)
}

/// The costliest body the walk kept, in estimated tokens; zero when it kept no text. `reader` is
/// whether the ladder has a reader rung: then only its body counts, because a JS-only page's UI
/// tree can be full of chrome while the page body is empty — exactly what the floor exists to
/// catch. A ladder without a reader rung has no page body, so its UI tree's text is what the
/// bundle carries and what the floor measures.
fn best_body(evidence: &[Evidence], reader: bool) -> u64 {
    evidence
        .iter()
        .filter(|item| !reader || item.tier == Tier::Text)
        .filter_map(|item| match &item.content {
            EvidenceContent::Text(text) => Some(body_tokens(text)),
            EvidenceContent::Image(_) => None,
        })
        .max()
        .unwrap_or(0)
}

/// The budget one step may see: the tightest of what the step allows and what the hunt has left,
/// on every axis. A text step gets the whole token remainder as a hint (its own cost is known only
/// after it runs); an image step is capped by its reserve.
fn narrowed(
    step: &HuntStep,
    left_tokens: Option<u64>,
    left_cost: Option<u64>,
    left_actions: Option<u32>,
    deadline: Option<Instant>,
) -> Budget {
    Budget {
        time: tightest(
            step.budget.time,
            deadline.map(|deadline| deadline.saturating_duration_since(Instant::now())),
        ),
        tokens: match (step.budget.tokens, left_tokens) {
            (Some(reserve), Some(left)) => Some(reserve.min(left)),
            (Some(reserve), None) => Some(reserve),
            (None, left) => left,
        },
        cost_micro_usd: tightest(step.budget.cost_micro_usd, left_cost),
        actions: tightest(step.budget.actions, left_actions),
    }
}

/// The smaller of two optional limits; `None` means unlimited, so the other one wins.
fn tightest<T: Ord>(limit: Option<T>, left: Option<T>) -> Option<T> {
    match (limit, left) {
        (Some(limit), Some(left)) => Some(limit.min(left)),
        (limit, None) => limit,
        (None, left) => left,
    }
}

/// Subtract what a kept item costs from the remaining token budget.
fn spend(left: Option<u64>, spent: u64) -> Option<u64> {
    left.map(|left| left.saturating_sub(spent))
}

/// Debit what a tool spent, whether or not its item is kept: an empty read, an image too large to
/// keep and a kept item all cost the same to gather, and a step that ignores that could exhaust
/// the hunt's cost or actions without the walk ever noticing.
fn charge(cost: &Budget, left_cost: &mut Option<u64>, left_actions: &mut Option<u32>) {
    *left_cost = left_cost.map(|left| left.saturating_sub(cost.cost_micro_usd.unwrap_or(0)));
    *left_actions = left_actions.map(|left| left.saturating_sub(cost.actions.unwrap_or(0)));
}

/// An image whose price is above what is left, as `(cost, left)`. The assembler can truncate text
/// but not an image, so keeping one would lose the evidence without a fallback.
fn overspent(left: Option<u64>, evidence: &Evidence, target: TargetModel) -> Option<(u64, u64)> {
    let EvidenceContent::Image(_) = &evidence.content else {
        return None;
    };
    let left = left?;
    let cost = assembler::estimate_tokens(evidence, target);
    (cost > left).then_some((cost, left))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use contracts::{
        Budget, CaptureMethod, EvidenceContent, EvidenceHandle, Image, ImageRegion, IssueKind,
        Provenance, Redaction, RedactionStatus, Tier, ToolManifest, Trust,
    };

    use super::*;
    use crate::plan::is_image;
    use crate::ports::ToolOutcome;

    type Answer = Box<dyn Fn(&str) -> Result<Evidence, ToolFailure> + Send + Sync>;

    /// A registry that answers every tool through one closure and records the calls and budgets.
    struct Registry {
        answer: Answer,
        calls: Mutex<Vec<String>>,
        budgets: Mutex<Vec<Budget>>,
    }

    impl Registry {
        fn new(
            answer: impl Fn(&str) -> Result<Evidence, ToolFailure> + Send + Sync + 'static,
        ) -> Self {
            Self {
                answer: Box::new(answer),
                calls: Mutex::new(Vec::new()),
                budgets: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn budgets(&self) -> Vec<Budget> {
            self.budgets.lock().unwrap().clone()
        }
    }

    impl ToolRegistryPort for Registry {
        fn catalog(&self) -> Vec<ToolManifest> {
            Vec::new()
        }

        fn invoke(
            &self,
            tool: &str,
            _: &serde_json::Value,
            budget: Budget,
            _: &Cancel,
        ) -> Result<ToolOutcome, ToolFailure> {
            self.calls.lock().unwrap().push(tool.into());
            self.budgets.lock().unwrap().push(budget);
            (self.answer)(tool).map(ToolOutcome::one)
        }
    }

    fn step(id: u32, tier: Tier, tool: &str) -> HuntStep {
        HuntStep {
            id,
            tool: tool.into(),
            tier,
            args: serde_json::json!({}),
            reason: "test".into(),
            after: if id == 1 { Vec::new() } else { vec![id - 1] },
            budget: Budget {
                tokens: is_image(tier).then_some(1_600),
                ..Budget::default()
            },
            stop_rule: "test".into(),
        }
    }

    fn plan(steps: Vec<HuntStep>) -> HuntPlan {
        HuntPlan { steps }
    }

    fn evidence(tier: Tier, tool: &str, confidence: Confidence, body: &str) -> Evidence {
        Evidence {
            handle: EvidenceHandle(format!("h-{tool}")),
            tier,
            content: EvidenceContent::Text(body.into()),
            provenance: Provenance {
                tool: tool.into(),
                source: None,
                at: SystemTime::UNIX_EPOCH,
                method: CaptureMethod::UiTree,
                confidence,
            },
            trust: Trust::Untrusted,
            redaction: Redaction {
                status: RedactionStatus::None,
            },
            cost: Budget::default(),
            estimate_tokens: None,
        }
    }

    fn image(tier: Tier, tool: &str) -> Evidence {
        Evidence {
            handle: EvidenceHandle(format!("h-{tool}")),
            tier,
            content: EvidenceContent::Image(Image {
                jpeg: vec![1],
                // Unknown size: these tests price images with the producer's estimate or the
                // target's fallback, not with the dimensions rule.
                width: 0,
                height: 0,
                display: None,
                region: ImageRegion::FullDisplay,
                cursor: None,
            }),
            provenance: Provenance {
                tool: tool.into(),
                source: None,
                at: SystemTime::UNIX_EPOCH,
                method: CaptureMethod::Screenshot,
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

    fn ladder() -> HuntPlan {
        plan(vec![
            step(1, Tier::UiTree, "ui_tree"),
            step(2, Tier::Crop, "crop"),
            step(3, Tier::Screenshot, "screenshot"),
        ])
    }

    fn run_plan(
        plan: &HuntPlan,
        registry: &Registry,
        budget: Budget,
        cancel: &Cancel,
    ) -> Execution {
        // The floor has its own tests below; the ladder tests keep it off.
        run(
            plan,
            registry,
            TargetModel::default(),
            budget,
            cancel,
            TextBudget::from_tokens(0),
            false,
        )
    }

    #[test]
    fn the_first_sure_tier_ends_the_walk() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => Ok(evidence(Tier::UiTree, "ui_tree", Confidence::High, "tree")),
            other => panic!("{other} must not run"),
        });
        let execution = run_plan(&ladder(), &registry, Budget::default(), &Cancel::default());
        assert_eq!(registry.calls(), ["ui_tree"]);
        assert_eq!(execution.evidence.len(), 1);
        assert!(execution.issues.is_empty());
        assert!(
            execution
                .trace
                .iter()
                .any(|event| event.message.contains("2 later tier(s) not tried"))
        );
    }

    /// A registry that answers one call with a whole outcome, for a rung that yields several
    /// items (the composite reader rung).
    struct Multi {
        outcome: Mutex<Option<Result<ToolOutcome, ToolFailure>>>,
    }

    impl Multi {
        fn new(evidence: Vec<Evidence>) -> Self {
            Self::outcome(ToolOutcome {
                evidence,
                ..ToolOutcome::default()
            })
        }

        fn outcome(outcome: ToolOutcome) -> Self {
            Self {
                outcome: Mutex::new(Some(Ok(outcome))),
            }
        }
    }

    impl ToolRegistryPort for Multi {
        fn catalog(&self) -> Vec<ToolManifest> {
            Vec::new()
        }

        fn invoke(
            &self,
            _: &str,
            _: &serde_json::Value,
            _: Budget,
            _: &Cancel,
        ) -> Result<ToolOutcome, ToolFailure> {
            // One rung runs once; a later rung has nothing to answer with.
            self.outcome
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| Err(Issue::unsupported("multi.invoke.after.first").into()))
        }
    }

    #[test]
    fn a_rung_with_several_items_keeps_them_all_and_ends_the_walk() {
        let registry = Multi::new(vec![
            evidence(Tier::Text, "readers", Confidence::High, "pdf body"),
            evidence(Tier::Text, "readers", Confidence::High, "page body"),
        ]);
        let plan = plan(vec![
            step(1, Tier::Text, "readers"),
            step(2, Tier::UiTree, "ui_tree"),
        ]);
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            Budget::default(),
            &Cancel::default(),
            TextBudget::from_tokens(0),
            false,
        );
        assert_eq!(execution.evidence.len(), 2, "every reader's item is kept");
        assert!(
            execution.trace.iter().any(|event| event
                .message
                .contains("with 2 items; 1 later tier(s) not tried")),
            "{:?}",
            execution.trace
        );
    }

    #[test]
    fn an_empty_item_and_an_oversized_image_are_not_reported_as_nothing() {
        // The rung produced items; one was empty and one did not fit. No kept item remains, but
        // the OverBudget issue explains the image, so "found nothing" would contradict it (F17).
        let registry = Multi::new(vec![
            evidence(Tier::Text, "readers", Confidence::High, ""),
            image(Tier::Screenshot, "readers"),
        ]);
        let plan = plan(vec![
            step(1, Tier::Text, "readers"),
            step(2, Tier::UiTree, "ui_tree"),
        ]);
        let budget = Budget {
            tokens: Some(10),
            ..Budget::default()
        };
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            budget,
            &Cancel::default(),
            TextBudget::from_tokens(0),
            false,
        );
        assert!(execution.evidence.is_empty());
        assert!(
            execution
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::OverBudget),
            "{:?}",
            execution.issues
        );
        assert!(
            execution
                .issues
                .iter()
                .all(|issue| !issue.message.contains("found nothing")),
            "{:?}",
            execution.issues
        );
        assert!(
            execution
                .trace
                .iter()
                .all(|event| !event.message.contains("found nothing")),
            "{:?}",
            execution.trace
        );
    }

    #[test]
    fn one_sure_item_ends_the_walk_even_beside_a_low_confidence_one() {
        let registry = Multi::new(vec![
            evidence(Tier::Text, "readers", Confidence::Low, "unsaved body"),
            evidence(Tier::Text, "readers", Confidence::High, "page body"),
        ]);
        let plan = plan(vec![
            step(1, Tier::Text, "readers"),
            step(2, Tier::UiTree, "ui_tree"),
        ]);
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            Budget::default(),
            &Cancel::default(),
            TextBudget::from_tokens(0),
            false,
        );
        assert_eq!(execution.evidence.len(), 2);
        assert!(
            execution
                .trace
                .iter()
                .any(|event| event.message.contains("answered at the text tier")),
            "{:?}",
            execution.trace
        );
    }

    #[test]
    fn a_rung_with_only_low_items_falls_through() {
        let registry = Multi::new(vec![
            evidence(Tier::Text, "readers", Confidence::Low, "unsaved body"),
            evidence(Tier::Text, "readers", Confidence::Low, "stale body"),
        ]);
        let plan = plan(vec![
            step(1, Tier::Text, "readers"),
            step(2, Tier::UiTree, "ui_tree"),
        ]);
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            Budget::default(),
            &Cancel::default(),
            TextBudget::from_tokens(0),
            false,
        );
        assert_eq!(execution.evidence.len(), 2, "the low items are kept too");
        assert!(
            execution.trace.iter().any(|event| event.message
                == "trying the UI tree tier after a low-confidence item at the text tier"),
            "{:?}",
            execution.trace
        );
    }

    #[test]
    fn an_empty_tier_falls_through_with_a_downgrade_note() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => Ok(evidence(Tier::UiTree, "ui_tree", Confidence::High, "  ")),
            _ => Ok(image(Tier::Crop, "crop")),
        });
        let execution = run_plan(&ladder(), &registry, Budget::default(), &Cancel::default());
        assert_eq!(registry.calls(), ["ui_tree", "crop"]);
        assert_eq!(execution.evidence.len(), 1, "only the crop is kept");
        assert_eq!(execution.issues.len(), 1);
        assert_eq!(execution.issues[0].kind, IssueKind::Downgraded);
        assert!(
            execution.issues[0]
                .message
                .contains("the UI tree tier found nothing; trying the crop tier")
        );
    }

    #[test]
    fn a_rung_that_returns_no_item_falls_through_with_a_downgrade_note() {
        // The composite reader rung ran and no reader applied: an empty outcome is "found
        // nothing", not a silently skipped step.
        let registry = Multi::new(Vec::new());
        let plan = plan(vec![
            step(1, Tier::Text, "readers"),
            step(2, Tier::UiTree, "ui_tree"),
        ]);
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            Budget::default(),
            &Cancel::default(),
            TextBudget::from_tokens(0),
            false,
        );
        assert!(
            execution
                .trace
                .iter()
                .any(|event| event.message == "readers: found nothing"),
            "{:?}",
            execution.trace
        );
        assert!(
            execution
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Downgraded
                    && issue
                        .message
                        .contains("the text tier found nothing; trying the UI tree tier")),
            "{:?}",
            execution.issues
        );
    }

    #[test]
    fn work_a_rung_reports_spending_is_charged_even_when_it_keeps_nothing() {
        // Failed readers did their work and returned only notes; their spend must still count,
        // or a failure-heavy rung could spend past the hunt's cap.
        let registry = Multi::outcome(ToolOutcome {
            spent: Budget {
                cost_micro_usd: Some(5),
                ..Budget::default()
            },
            ..ToolOutcome::default()
        });
        let plan = plan(vec![
            step(1, Tier::Text, "readers"),
            step(2, Tier::UiTree, "ui_tree"),
        ]);
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            Budget {
                cost_micro_usd: Some(5),
                ..Budget::default()
            },
            &Cancel::default(),
            TextBudget::from_tokens(0),
            false,
        );
        assert!(
            execution
                .trace
                .iter()
                .any(|event| event.message == "out of cost; 1 tier(s) not tried"),
            "{:?}",
            execution.trace
        );
        assert!(
            execution
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::OverBudget),
            "{:?}",
            execution.issues
        );
    }

    #[test]
    fn a_composite_rung_names_its_low_items_once() {
        let registry = Multi::new(vec![
            evidence(Tier::Text, "readers", Confidence::Low, "unsaved body"),
            evidence(Tier::Text, "readers", Confidence::Low, "stale body"),
        ]);
        let plan = plan(vec![
            step(1, Tier::Text, "readers"),
            step(2, Tier::UiTree, "ui_tree"),
        ]);
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            Budget::default(),
            &Cancel::default(),
            TextBudget::from_tokens(0),
            false,
        );
        let notes = execution
            .trace
            .iter()
            .filter(|event| event.message == "readers: kept 2 low-confidence text items")
            .count();
        assert_eq!(notes, 1, "one note names the rung: {:?}", execution.trace);
    }

    #[test]
    fn a_rung_with_low_items_of_two_tiers_names_neither_tier() {
        // The executor is generic: a composite rung may keep low items of different tiers, and
        // naming the first one's tier would misdescribe the rest.
        let registry = Multi::new(vec![
            evidence(Tier::Text, "readers", Confidence::Low, "unsaved body"),
            evidence(Tier::UiTree, "readers", Confidence::Low, "partial tree"),
        ]);
        let plan = plan(vec![
            step(1, Tier::Text, "readers"),
            step(2, Tier::Screenshot, "screenshot"),
        ]);
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            Budget::default(),
            &Cancel::default(),
            TextBudget::from_tokens(0),
            false,
        );
        assert!(
            execution
                .trace
                .iter()
                .any(|event| event.message == "readers: kept 2 low-confidence items"),
            "{:?}",
            execution.trace
        );
        // The descent note follows the same rule: naming either tier would misdescribe the
        // other item.
        assert!(
            execution
                .trace
                .iter()
                .any(|event| event.message
                    == "trying the screenshot tier after low-confidence items"),
            "{:?}",
            execution.trace
        );
    }

    #[test]
    fn the_answer_names_the_tier_of_the_item_that_answered() {
        let registry = Multi::new(vec![
            evidence(Tier::Text, "readers", Confidence::Low, "unsaved body"),
            evidence(Tier::UiTree, "readers", Confidence::High, "tree"),
        ]);
        let plan = plan(vec![
            step(1, Tier::Text, "readers"),
            step(2, Tier::Screenshot, "screenshot"),
        ]);
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            Budget::default(),
            &Cancel::default(),
            TextBudget::from_tokens(0),
            false,
        );
        assert!(
            execution.trace.iter().any(|event| event
                .message
                .contains("answered at the UI tree tier with 2 items")),
            "{:?}",
            execution.trace
        );
    }

    #[test]
    fn a_rung_that_dropped_an_image_and_kept_a_low_item_notes_both() {
        let registry = Multi::new(vec![
            image(Tier::Screenshot, "readers"),
            evidence(Tier::Text, "readers", Confidence::Low, "unsaved body"),
        ]);
        let plan = plan(vec![
            step(1, Tier::Text, "readers"),
            step(2, Tier::UiTree, "ui_tree"),
        ]);
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            Budget {
                tokens: Some(1_500),
                ..Budget::default()
            },
            &Cancel::default(),
            TextBudget::from_tokens(0),
            false,
        );
        let messages: Vec<&str> = execution
            .trace
            .iter()
            .map(|event| event.message.as_str())
            .collect();
        // The image's own tier, not the step's declared one; the low item's tier matches the step
        // here, and both notes must be true of the item each is about.
        assert!(
            messages.contains(
                &"trying the UI tree tier after an image that did not fit at the screenshot tier"
            ),
            "{messages:?}"
        );
        assert!(
            messages
                .contains(&"trying the UI tree tier after a low-confidence item at the text tier"),
            "{messages:?}"
        );
    }

    #[test]
    fn an_unsupported_tool_keeps_its_kind_and_the_walk_goes_on() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => Err(Issue::unsupported("ui_tree").into()),
            _ => Ok(image(Tier::Crop, "crop")),
        });
        let execution = run_plan(&ladder(), &registry, Budget::default(), &Cancel::default());
        assert_eq!(execution.evidence.len(), 1);
        assert_eq!(execution.issues[0].kind, IssueKind::Unsupported);
        assert_eq!(execution.issues[1].kind, IssueKind::Downgraded);
        assert!(
            execution.issues[1]
                .message
                .contains("the UI tree tier failed; trying the crop tier")
        );
    }

    #[test]
    fn a_permission_denial_keeps_its_kind() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => {
                Err(Issue::new(IssueKind::PermissionDenied, "Accessibility is off").into())
            }
            _ => Ok(image(Tier::Crop, "crop")),
        });
        let execution = run_plan(&ladder(), &registry, Budget::default(), &Cancel::default());
        assert_eq!(execution.issues[0].kind, IssueKind::PermissionDenied);
        assert_eq!(execution.issues[1].kind, IssueKind::Downgraded);
    }

    #[test]
    fn a_low_confidence_item_is_kept_and_the_next_tier_tried() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => Ok(evidence(
                Tier::UiTree,
                "ui_tree",
                Confidence::Low,
                "partial tree",
            )),
            _ => Ok(image(Tier::Crop, "crop")),
        });
        let execution = run_plan(&ladder(), &registry, Budget::default(), &Cancel::default());
        assert_eq!(registry.calls(), ["ui_tree", "crop"]);
        assert_eq!(
            execution
                .evidence
                .iter()
                .map(|evidence| evidence.tier)
                .collect::<Vec<_>>(),
            [Tier::UiTree, Tier::Crop]
        );
        assert!(
            execution.issues.is_empty(),
            "a partial read is not an error"
        );
        assert!(
            execution.trace.iter().any(|event| event
                .message
                .contains("trying the crop tier after a low-confidence item at the UI tree tier")),
            "the trail names the retry once it runs"
        );
    }

    #[test]
    fn a_low_confidence_last_tier_does_not_promise_another() {
        let registry = Registry::new(|_| {
            Ok(evidence(
                Tier::Screenshot,
                "screenshot",
                Confidence::Low,
                "partial",
            ))
        });
        let plan = plan(vec![step(1, Tier::Screenshot, "screenshot")]);
        let execution = run_plan(&plan, &registry, Budget::default(), &Cancel::default());
        assert_eq!(execution.evidence.len(), 1);
        assert!(execution.trace.iter().any(|event| {
            event
                .message
                .contains("kept a low-confidence screenshot item")
        }));
        assert!(
            !execution
                .trace
                .iter()
                .any(|event| event.message.contains("trying the")),
            "there is no next tier to promise"
        );
    }

    #[test]
    fn a_low_confidence_item_whose_next_tier_stops_does_not_promise_it() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => {
                let mut item = evidence(Tier::UiTree, "ui_tree", Confidence::Low, "tree");
                item.cost.cost_micro_usd = Some(1);
                Ok(item)
            }
            other => panic!("{other} must not run"),
        });
        let budget = Budget {
            cost_micro_usd: Some(1),
            ..Budget::default()
        };
        let execution = run_plan(&ladder(), &registry, budget, &Cancel::default());
        assert_eq!(registry.calls(), ["ui_tree"]);
        assert!(
            execution
                .trace
                .iter()
                .any(|event| event.message.contains("kept a low-confidence UI tree item"))
        );
        assert!(
            !execution
                .trace
                .iter()
                .any(|event| event.message.contains("trying the")),
            "the cost budget stopped the next tier: {:?}",
            execution.trace
        );
    }

    #[test]
    fn a_failure_keeps_its_issue_and_the_last_tier_has_no_downgrade() {
        let registry =
            Registry::new(|_| Err(Issue::new(IssueKind::Failed, "the driver hung").into()));
        let execution = run_plan(&ladder(), &registry, Budget::default(), &Cancel::default());
        assert!(execution.evidence.is_empty());
        // Each tier keeps the tool's own issue; the first two also explain the fallback.
        assert_eq!(execution.issues.len(), 5);
        assert_eq!(
            execution
                .issues
                .iter()
                .map(|issue| issue.kind)
                .collect::<Vec<_>>(),
            [
                IssueKind::Failed,
                IssueKind::Downgraded,
                IssueKind::Failed,
                IssueKind::Downgraded,
                IssueKind::Failed,
            ]
        );
    }

    #[test]
    fn an_image_the_budget_cannot_pay_for_falls_through() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => Ok(evidence(Tier::UiTree, "ui_tree", Confidence::Low, "tree")),
            "crop" => Ok(image(Tier::Crop, "crop")),
            "screenshot" => Ok(image(Tier::Screenshot, "screenshot")),
            other => panic!("{other}"),
        });
        let budget = Budget {
            tokens: Some(10),
            ..Budget::default()
        };
        let execution = run_plan(&ladder(), &registry, budget, &Cancel::default());
        // The reserve is an upper bound, so each image is gathered and then dropped for its real
        // price; the walk does not stop before seeing what the producer charges (F8).
        assert_eq!(registry.calls(), ["ui_tree", "crop", "screenshot"]);
        assert_eq!(
            execution.evidence.len(),
            1,
            "only the low-confidence text is kept"
        );
        let over: Vec<&Issue> = execution
            .issues
            .iter()
            .filter(|issue| issue.kind == IssueKind::OverBudget)
            .collect();
        assert_eq!(over.len(), 2);
        assert!(
            over[0]
                .message
                .contains("needs ~1600 tokens, more than the ~9 left"),
            "{}",
            over[0].message
        );
        assert!(over[1].message.contains("it was the last tier"));
    }

    #[test]
    fn a_cheap_image_fits_even_below_its_reserve() {
        let registry = Registry::new(|tool| match tool {
            "crop" => {
                let mut item = image(Tier::Crop, "crop");
                item.estimate_tokens = Some(100);
                Ok(item)
            }
            other => panic!("{other}"),
        });
        let plan = plan(vec![step(1, Tier::Crop, "crop")]);
        let budget = Budget {
            tokens: Some(1_000),
            ..Budget::default()
        };
        let execution = run_plan(&plan, &registry, budget, &Cancel::default());
        assert_eq!(
            registry.calls(),
            ["crop"],
            "the 1,600 reserve is an upper bound, not a price"
        );
        assert_eq!(execution.evidence.len(), 1);
        assert!(execution.issues.is_empty(), "{:?}", execution.issues);
    }

    #[test]
    fn running_out_of_time_marks_every_untried_tier() {
        let registry = Registry::new(|_| panic!("nothing must run"));
        let budget = Budget {
            time: Some(Duration::ZERO),
            ..Budget::default()
        };
        let execution = run_plan(&ladder(), &registry, budget, &Cancel::default());
        assert!(registry.calls().is_empty());
        assert_eq!(execution.issues.len(), 3);
        assert!(
            execution
                .issues
                .iter()
                .all(|issue| issue.kind == IssueKind::OverBudget)
        );
        assert!(execution.issues[0].message.contains("time budget"));
    }

    #[test]
    fn an_absurd_time_budget_does_not_panic() {
        let registry =
            Registry::new(|_| Ok(evidence(Tier::UiTree, "ui_tree", Confidence::High, "tree")));
        let budget = Budget {
            time: Some(Duration::MAX),
            ..Budget::default()
        };
        let execution = run_plan(&ladder(), &registry, budget, &Cancel::default());
        assert_eq!(execution.evidence.len(), 1);
    }

    #[test]
    fn a_cancelled_hunt_stops_and_says_why() {
        let registry = Registry::new(|_| panic!("nothing must run"));
        let cancel = Cancel::default();
        cancel.cancel();
        let execution = run_plan(&ladder(), &registry, Budget::default(), &cancel);
        assert!(registry.calls().is_empty());
        assert_eq!(execution.issues.len(), 1);
        assert_eq!(execution.issues[0].kind, IssueKind::Cancelled);
        assert!(
            execution.issues[0]
                .message
                .contains("before the UI tree tier")
        );
        assert!(
            execution
                .trace
                .iter()
                .any(|event| event.message.contains("3 tier(s) not tried"))
        );
    }

    #[test]
    fn a_rung_cancelled_mid_run_records_one_issue() {
        let cancel = Cancel::default();
        let rung_cancel = cancel.clone();
        let registry = Registry::new(move |tool| match tool {
            "ui_tree" => {
                rung_cancel.cancel();
                Err(ToolFailure {
                    issue: Issue::new(IssueKind::Cancelled, "cancelled while running"),
                    spent: Budget::default(),
                })
            }
            other => panic!("{other} must not run"),
        });
        let execution = run_plan(&ladder(), &registry, Budget::default(), &cancel);
        assert_eq!(registry.calls(), ["ui_tree"]);
        assert_eq!(
            execution.issues.len(),
            1,
            "one cancellation, one issue: {:?}",
            execution.issues
        );
        assert_eq!(execution.issues[0].kind, IssueKind::Cancelled);
        assert!(
            execution
                .issues
                .iter()
                .all(|issue| !issue.message.contains("before the")),
            "the rung's own issue is the record: {:?}",
            execution.issues
        );
        assert!(
            execution
                .trace
                .iter()
                .any(|event| event.message.contains("2 tier(s) not tried"))
        );
    }

    #[test]
    fn an_image_step_is_capped_by_its_reserve_and_the_time_left() {
        let registry = Registry::new(|_| Ok(image(Tier::Crop, "crop")));
        let plan = plan(vec![step(1, Tier::Crop, "crop")]);
        let budget = Budget {
            tokens: Some(2_000),
            time: Some(Duration::from_secs(30)),
            ..Budget::default()
        };
        run_plan(&plan, &registry, budget, &Cancel::default());
        let seen = registry.budgets()[0];
        assert_eq!(seen.tokens, Some(1_600), "the step's own reservation");
        assert!(
            seen.time
                .is_some_and(|time| time <= Duration::from_secs(30))
        );
    }

    #[test]
    fn a_spent_token_budget_stops_before_a_text_tier() {
        let registry = Registry::new(|_| panic!("nothing must run"));
        let plan = plan(vec![step(1, Tier::Text, "document")]);
        let budget = Budget {
            tokens: Some(0),
            ..Budget::default()
        };
        let execution = run_plan(&plan, &registry, budget, &Cancel::default());
        assert!(registry.calls().is_empty());
        assert_eq!(execution.issues.len(), 1);
        assert_eq!(execution.issues[0].kind, IssueKind::OverBudget);
        assert!(
            execution.issues[0]
                .message
                .contains("token budget is spent"),
            "{}",
            execution.issues[0].message
        );
    }

    #[test]
    fn a_low_confidence_item_can_spend_the_last_tokens() {
        let registry = Registry::new(|tool| match tool {
            // "abcd" prices at one token, the whole budget.
            "document" => Ok(evidence(Tier::Text, "document", Confidence::Low, "abcd")),
            other => panic!("{other} must not run"),
        });
        let plan = plan(vec![
            step(1, Tier::Text, "document"),
            step(2, Tier::Text, "notes"),
        ]);
        let budget = Budget {
            tokens: Some(1),
            ..Budget::default()
        };
        let execution = run_plan(&plan, &registry, budget, &Cancel::default());
        assert_eq!(registry.calls(), ["document"]);
        assert_eq!(execution.evidence.len(), 1);
        assert!(
            execution.issues.iter().any(|issue| issue
                .message
                .contains("token budget is spent; the text tier")),
            "{:?}",
            execution.issues
        );
    }

    #[test]
    fn a_step_sees_the_hunt_cost_actions_and_its_own_time_limit() {
        let registry =
            Registry::new(|_| Ok(evidence(Tier::UiTree, "ui_tree", Confidence::High, "tree")));
        let mut step = step(1, Tier::UiTree, "ui_tree");
        step.budget.time = Some(Duration::from_secs(5));
        let plan = plan(vec![step]);
        let budget = Budget {
            time: Some(Duration::from_secs(30)),
            cost_micro_usd: Some(500),
            actions: Some(2),
            ..Budget::default()
        };
        run_plan(&plan, &registry, budget, &Cancel::default());
        let seen = registry.budgets()[0];
        assert_eq!(
            seen.cost_micro_usd,
            Some(500),
            "the hunt's cost cap reaches the tool"
        );
        assert_eq!(
            seen.actions,
            Some(2),
            "the hunt's action cap reaches the tool"
        );
        assert!(
            seen.time.is_some_and(|time| time <= Duration::from_secs(5)),
            "the step's own limit is the tighter one"
        );
    }

    #[test]
    fn a_failed_tool_debits_what_it_spent() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => Err(ToolFailure::spent(
                Issue::new(IssueKind::Failed, "the fetch timed out"),
                Budget {
                    cost_micro_usd: Some(300),
                    actions: Some(1),
                    ..Budget::default()
                },
            )),
            "crop" => Ok(image(Tier::Crop, "crop")),
            other => panic!("{other}"),
        });
        let budget = Budget {
            cost_micro_usd: Some(500),
            actions: Some(3),
            ..Budget::default()
        };
        run_plan(&ladder(), &registry, budget, &Cancel::default());
        let seen = registry.budgets()[1];
        assert_eq!(
            seen.cost_micro_usd,
            Some(200),
            "a failed call that reports its spend is debited"
        );
        assert_eq!(seen.actions, Some(2));
    }

    #[test]
    fn running_out_of_actions_marks_every_untried_tier() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => {
                let mut item = evidence(Tier::UiTree, "ui_tree", Confidence::Low, "tree");
                item.cost.actions = Some(1);
                Ok(item)
            }
            other => panic!("{other} must not run"),
        });
        let budget = Budget {
            actions: Some(1),
            ..Budget::default()
        };
        let execution = run_plan(&ladder(), &registry, budget, &Cancel::default());
        assert_eq!(registry.calls(), ["ui_tree"]);
        let over: Vec<&Issue> = execution
            .issues
            .iter()
            .filter(|issue| issue.kind == IssueKind::OverBudget)
            .collect();
        assert_eq!(over.len(), 2);
        assert!(
            over[0].message.contains("action budget"),
            "{}",
            over[0].message
        );
    }

    #[test]
    fn a_step_limits_its_own_cost_and_actions() {
        let registry =
            Registry::new(|_| Ok(evidence(Tier::UiTree, "ui_tree", Confidence::High, "tree")));
        let mut step = step(1, Tier::UiTree, "ui_tree");
        step.budget.cost_micro_usd = Some(100);
        step.budget.actions = Some(1);
        let budget = Budget {
            cost_micro_usd: Some(500),
            actions: Some(2),
            ..Budget::default()
        };
        run_plan(&plan(vec![step]), &registry, budget, &Cancel::default());
        let seen = registry.budgets()[0];
        assert_eq!(seen.cost_micro_usd, Some(100), "the step's own cap wins");
        assert_eq!(seen.actions, Some(1));
    }

    #[test]
    fn spending_cost_narrows_the_next_step() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => {
                let mut item = evidence(Tier::UiTree, "ui_tree", Confidence::Low, "tree");
                item.cost.cost_micro_usd = Some(300);
                Ok(item)
            }
            "crop" => Ok(image(Tier::Crop, "crop")),
            other => panic!("{other}"),
        });
        let budget = Budget {
            cost_micro_usd: Some(500),
            ..Budget::default()
        };
        run_plan(&ladder(), &registry, budget, &Cancel::default());
        assert_eq!(registry.budgets()[1].cost_micro_usd, Some(200));
    }

    #[test]
    fn a_sure_image_that_cannot_fit_falls_through() {
        let registry = Registry::new(|tool| match tool {
            "crop" => {
                let mut item = image(Tier::Crop, "crop");
                item.estimate_tokens = Some(2_500);
                Ok(item)
            }
            "screenshot" => Ok(image(Tier::Screenshot, "screenshot")),
            other => panic!("{other}"),
        });
        let plan = plan(vec![
            step(1, Tier::Crop, "crop"),
            step(2, Tier::Screenshot, "screenshot"),
        ]);
        let budget = Budget {
            tokens: Some(2_000),
            ..Budget::default()
        };
        let execution = run_plan(&plan, &registry, budget, &Cancel::default());
        assert_eq!(registry.calls(), ["crop", "screenshot"]);
        assert_eq!(execution.evidence.len(), 1);
        assert_eq!(execution.evidence[0].tier, Tier::Screenshot);
        assert_eq!(execution.issues[0].kind, IssueKind::OverBudget);
        assert!(
            execution.issues[0]
                .message
                .contains("needs ~2500 tokens, more than the ~2000 left"),
            "{}",
            execution.issues[0].message
        );
        assert!(
            !execution.issues[0].message.contains("trying"),
            "the fact does not promise a rung: {}",
            execution.issues[0].message
        );
        assert!(
            execution.trace.iter().any(|event| event
                .message
                .contains("trying the screenshot tier after an image that did not fit")),
            "{:?}",
            execution.trace
        );
    }

    #[test]
    fn an_overspent_image_is_explained_even_when_the_walk_stops() {
        let registry = Registry::new(|tool| match tool {
            "crop" => {
                let mut item = image(Tier::Crop, "crop");
                item.estimate_tokens = Some(2_500);
                item.cost.cost_micro_usd = Some(500);
                Ok(item)
            }
            other => panic!("{other} must not run"),
        });
        let plan = plan(vec![
            step(1, Tier::Crop, "crop"),
            step(2, Tier::Screenshot, "screenshot"),
        ]);
        let budget = Budget {
            tokens: Some(2_000),
            cost_micro_usd: Some(500),
            ..Budget::default()
        };
        let execution = run_plan(&plan, &registry, budget, &Cancel::default());
        assert_eq!(
            registry.calls(),
            ["crop"],
            "the dropped crop's cost stops the screenshot"
        );
        assert!(
            execution
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::OverBudget
                    && issue.message.contains("needs ~2500 tokens")),
            "the drop is explained even though the walk stops: {:?}",
            execution.issues
        );
        assert!(
            !execution
                .trace
                .iter()
                .any(|event| event.message.contains("trying the screenshot")),
            "no trace promises a rung that never runs"
        );
    }

    #[test]
    fn a_dropped_image_still_spends_its_cost_and_actions() {
        let registry = Registry::new(|tool| match tool {
            "crop" => {
                let mut item = image(Tier::Crop, "crop");
                item.estimate_tokens = Some(2_500);
                item.cost.cost_micro_usd = Some(400);
                item.cost.actions = Some(1);
                Ok(item)
            }
            "screenshot" => Ok(image(Tier::Screenshot, "screenshot")),
            other => panic!("{other}"),
        });
        let plan = plan(vec![
            step(1, Tier::Crop, "crop"),
            step(2, Tier::Screenshot, "screenshot"),
        ]);
        let budget = Budget {
            tokens: Some(2_000),
            cost_micro_usd: Some(500),
            actions: Some(2),
            ..Budget::default()
        };
        run_plan(&plan, &registry, budget, &Cancel::default());
        let seen = registry.budgets()[1];
        assert_eq!(
            seen.cost_micro_usd,
            Some(100),
            "the dropped crop still cost"
        );
        assert_eq!(seen.actions, Some(1), "and still used an action");
        assert_eq!(seen.tokens, Some(1_600), "no tokens for an item not kept");
    }

    #[test]
    fn an_empty_tier_still_spends_its_cost() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => {
                let mut item = evidence(Tier::UiTree, "ui_tree", Confidence::High, "  ");
                item.cost.cost_micro_usd = Some(300);
                Ok(item)
            }
            "crop" => Ok(image(Tier::Crop, "crop")),
            other => panic!("{other}"),
        });
        let budget = Budget {
            cost_micro_usd: Some(500),
            ..Budget::default()
        };
        run_plan(&ladder(), &registry, budget, &Cancel::default());
        assert_eq!(registry.budgets()[1].cost_micro_usd, Some(200));
    }

    #[test]
    fn a_last_tier_finding_nothing_is_not_a_downgrade() {
        let registry = Registry::new(|_| {
            Ok(evidence(
                Tier::Screenshot,
                "screenshot",
                Confidence::High,
                "",
            ))
        });
        let plan = plan(vec![step(1, Tier::Screenshot, "screenshot")]);
        let execution = run_plan(&plan, &registry, Budget::default(), &Cancel::default());
        assert!(execution.evidence.is_empty());
        assert!(
            execution.issues.is_empty(),
            "there is nowhere to fall: {:?}",
            execution.issues
        );
    }

    #[test]
    fn a_downgrade_note_is_not_made_when_the_next_tier_never_runs() {
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => {
                let mut item = evidence(Tier::UiTree, "ui_tree", Confidence::High, "  ");
                item.cost.cost_micro_usd = Some(1);
                Ok(item)
            }
            other => panic!("{other} must not run"),
        });
        let budget = Budget {
            cost_micro_usd: Some(1),
            ..Budget::default()
        };
        let execution = run_plan(&ladder(), &registry, budget, &Cancel::default());
        assert_eq!(registry.calls(), ["ui_tree"]);
        assert!(
            execution
                .issues
                .iter()
                .all(|issue| issue.kind == IssueKind::OverBudget),
            "no note promises a crop the budget stops: {:?}",
            execution.issues
        );
    }

    #[test]
    fn a_text_step_sees_the_whole_remaining_budget() {
        let registry = Registry::new(|_| {
            Ok(evidence(
                Tier::Text,
                "document",
                Confidence::High,
                "some text",
            ))
        });
        let plan = plan(vec![step(1, Tier::Text, "document")]);
        let budget = Budget {
            tokens: Some(100),
            ..Budget::default()
        };
        run_plan(&plan, &registry, budget, &Cancel::default());
        assert_eq!(registry.budgets()[0].tokens, Some(100));
    }

    #[test]
    fn an_empty_plan_does_nothing() {
        let registry = Registry::new(|_| panic!("nothing must run"));
        let execution = run_plan(
            &plan(Vec::new()),
            &registry,
            Budget::default(),
            &Cancel::default(),
        );
        assert!(execution.evidence.is_empty());
        assert!(execution.issues.is_empty());
        assert!(execution.trace.is_empty());
    }

    /// A reader block shaped like `ReaderReport::render`: metadata, the delimiter, the body.
    /// The body count is reported in `content.included_chars`, as the real block does.
    fn block(body: &str, confidence: Confidence) -> Evidence {
        let chars = body.chars().count();
        let mut text = format!(
            "schema: {}\nkind: webpage\nlocator.type: url\n\
             locator.value: https://example.com/login\ncontent.freshness: live\n\
             content.origin: live\ncontent.chars: {chars}\ncontent.included_chars: {chars}\n\
             content.truncated: false\n---\n",
            protocols::api::READER_BLOCK_SCHEMA,
        );
        text.push_str(body);
        evidence(Tier::Text, "readers", confidence, &text)
    }

    fn has_image(execution: &Execution) -> bool {
        execution
            .evidence
            .iter()
            .any(|item| matches!(&item.content, EvidenceContent::Image(_)))
    }

    fn answered_plan() -> HuntPlan {
        plan(vec![
            step(1, Tier::Text, "readers"),
            step(2, Tier::UiTree, "ui_tree"),
            step(3, Tier::Screenshot, "screenshot"),
        ])
    }

    #[test]
    fn a_body_below_the_floor_forces_the_screenshot_after_a_sure_answer() {
        // The login-wall case (spec §2.4.1②): the page body is empty, the UI tree is confident,
        // and without the floor the ladder stops before the screenshot and the image never comes.
        let registry = Registry::new(|tool| match tool {
            "readers" => Ok(block("", Confidence::Low)),
            "ui_tree" => Ok(evidence(
                Tier::UiTree,
                "ui_tree",
                Confidence::High,
                "Sign in\nEmail\nPassword",
            )),
            "screenshot" => Ok(image(Tier::Screenshot, "screenshot")),
            other => panic!("{other} must not run"),
        });
        let execution = run(
            &answered_plan(),
            &registry,
            TargetModel::default(),
            Budget::default(),
            &Cancel::default(),
            TextBudget::from_tokens(200),
            false,
        );
        assert_eq!(registry.calls(), ["readers", "ui_tree", "screenshot"]);
        assert!(has_image(&execution), "{:?}", execution.evidence);
        assert!(
            execution.trace.iter().any(|event| event.message.contains(
                "the body is ≈0 tokens, below the floor of 200; forcing the screenshot tier"
            )),
            "{:?}",
            execution.trace
        );
        assert!(
            execution.trace.iter().any(|event| event.message
                == "ui_tree: answered at the UI tree tier; 0 later tier(s) not tried"),
            "the answer note counts the forced rung as tried: {:?}",
            execution.trace
        );
    }

    #[test]
    fn the_forced_rung_does_not_hide_the_middle_tiers_it_skipped() {
        // The answer lands at the UI tree; the forced screenshot jumps over the ocr and crop
        // rungs. Those were never tried, and the answer note must say so instead of counting
        // everything up to the screenshot as tried.
        let registry = Registry::new(|tool| match tool {
            "readers" => Ok(block("", Confidence::Low)),
            "ui_tree" => Ok(evidence(
                Tier::UiTree,
                "ui_tree",
                Confidence::High,
                "Sign in\nEmail\nPassword",
            )),
            "screenshot" => Ok(image(Tier::Screenshot, "screenshot")),
            other => panic!("{other} must not run"),
        });
        let plan = plan(vec![
            step(1, Tier::Text, "readers"),
            step(2, Tier::UiTree, "ui_tree"),
            step(3, Tier::Ocr, "ocr"),
            step(4, Tier::Crop, "crop"),
            step(5, Tier::Screenshot, "screenshot"),
        ]);
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            Budget::default(),
            &Cancel::default(),
            TextBudget::from_tokens(200),
            false,
        );
        assert_eq!(registry.calls(), ["readers", "ui_tree", "screenshot"]);
        assert!(
            execution.trace.iter().any(|event| event.message
                == "ui_tree: answered at the UI tree tier; 2 later tier(s) not tried"),
            "{:?}",
            execution.trace
        );
    }

    #[test]
    fn a_body_at_the_floor_does_not_force_a_screenshot() {
        // 200 estimated tokens at the all-Latin rate.
        let long = "a".repeat(800);
        let registry = Registry::new(move |tool| match tool {
            "readers" => Ok(block(&long, Confidence::High)),
            other => panic!("{other} must not run"),
        });
        let plan = plan(vec![
            step(1, Tier::Text, "readers"),
            step(2, Tier::Screenshot, "screenshot"),
        ]);
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            Budget::default(),
            &Cancel::default(),
            TextBudget::from_tokens(200),
            false,
        );
        assert_eq!(registry.calls(), ["readers"]);
        assert!(!has_image(&execution));
    }

    #[test]
    fn a_failed_reader_still_forces_the_fallback_image() {
        // JS-only pages: the reader cannot fetch the body, the UI tree answers, and the image
        // must still come back.
        let registry = Registry::new(|tool| match tool {
            "readers" => Err(Issue::new(IssueKind::Failed, "the fetch timed out").into()),
            "ui_tree" => Ok(evidence(
                Tier::UiTree,
                "ui_tree",
                Confidence::High,
                "Loading",
            )),
            "screenshot" => Ok(image(Tier::Screenshot, "screenshot")),
            other => panic!("{other} must not run"),
        });
        let execution = run(
            &answered_plan(),
            &registry,
            TargetModel::default(),
            Budget::default(),
            &Cancel::default(),
            TextBudget::from_tokens(200),
            false,
        );
        assert_eq!(registry.calls(), ["readers", "ui_tree", "screenshot"]);
        assert!(has_image(&execution), "{:?}", execution.evidence);
    }

    #[test]
    fn a_readerless_ladder_still_gets_pixels_for_a_thin_tree() {
        // Without a reader rung the UI tree is the only text the bundle carries. The login-wall
        // shape must not lose its image just because no reader was available to measure.
        let registry = Registry::new(|tool| match tool {
            "ui_tree" => Ok(evidence(
                Tier::UiTree,
                "ui_tree",
                Confidence::High,
                "Sign in\nEmail\nPassword",
            )),
            "screenshot" => Ok(image(Tier::Screenshot, "screenshot")),
            other => panic!("{other} must not run"),
        });
        let plan = plan(vec![
            step(1, Tier::UiTree, "ui_tree"),
            step(2, Tier::Screenshot, "screenshot"),
        ]);
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            Budget::default(),
            &Cancel::default(),
            TextBudget::from_tokens(200),
            false,
        );
        assert_eq!(registry.calls(), ["ui_tree", "screenshot"]);
        assert!(has_image(&execution), "{:?}", execution.evidence);
    }

    #[test]
    fn a_readerless_ladder_with_a_full_tree_needs_no_image() {
        // A native app's tree is its text: when it is rich enough, the image is not forced.
        // 200 estimated tokens at the all-Latin rate.
        let full = "t".repeat(800);
        let registry = Registry::new(move |tool| match tool {
            "ui_tree" => Ok(evidence(Tier::UiTree, "ui_tree", Confidence::High, &full)),
            other => panic!("{other} must not run"),
        });
        let plan = plan(vec![
            step(1, Tier::UiTree, "ui_tree"),
            step(2, Tier::Screenshot, "screenshot"),
        ]);
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            Budget::default(),
            &Cancel::default(),
            TextBudget::from_tokens(200),
            false,
        );
        assert_eq!(registry.calls(), ["ui_tree"]);
        assert!(!has_image(&execution));
    }

    #[test]
    fn a_screenshot_the_ladder_already_tried_is_not_repeated() {
        // The short text rung falls through to the screenshot, whose image is the answer:
        // forcing it again would pay for a second capture.
        let registry = Registry::new(|tool| match tool {
            "readers" => Ok(block("", Confidence::Low)),
            "screenshot" => Ok(image(Tier::Screenshot, "screenshot")),
            other => panic!("{other} must not run"),
        });
        let plan = plan(vec![
            step(1, Tier::Text, "readers"),
            step(2, Tier::Screenshot, "screenshot"),
        ]);
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            Budget::default(),
            &Cancel::default(),
            TextBudget::from_tokens(200),
            false,
        );
        assert_eq!(registry.calls(), ["readers", "screenshot"]);
        assert!(has_image(&execution));
    }

    #[test]
    fn a_spent_budget_explains_the_missing_forced_image() {
        let readers = block("", Confidence::Low);
        let tree = evidence(Tier::UiTree, "ui_tree", Confidence::High, "tree");
        let spent = assembler::estimate_tokens(&readers, TargetModel::default())
            + assembler::estimate_tokens(&tree, TargetModel::default());
        let registry = Registry::new(move |tool| match tool {
            "readers" => Ok(readers.clone()),
            "ui_tree" => Ok(tree.clone()),
            other => panic!("{other} must not run"),
        });
        let plan = plan(vec![
            step(1, Tier::Text, "readers"),
            step(2, Tier::UiTree, "ui_tree"),
            step(3, Tier::Screenshot, "screenshot"),
        ]);
        let budget = Budget {
            tokens: Some(spent),
            ..Budget::default()
        };
        let execution = run(
            &plan,
            &registry,
            TargetModel::default(),
            budget,
            &Cancel::default(),
            TextBudget::from_tokens(200),
            false,
        );
        assert_eq!(registry.calls(), ["readers", "ui_tree"]);
        assert!(
            execution
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::OverBudget
                    && issue
                        .message
                        .contains("screenshot a short body needs was not taken")),
            "{:?}",
            execution.issues
        );
    }
}
