//! The Quick lane's deterministic plan (#4, slice C).
//!
//! There is no Strategist yet (#53), so the plan is the ladder itself: one step per tier the
//! catalog provides, most preferred first. Which tool sits on a rung comes from the manifest's
//! declared `tier` (#170 principle 2), never from a tool's name, so a new producer joins the
//! ladder by declaring where it belongs.
//!
//! The question and the clip are not read yet. Telling a browser or a PDF from an app needs the
//! adapters (#14), and choosing between two tools on one rung needs the Strategist; until then the
//! first tool of a tier in catalog order is the one planned (#170 §3).
//!
//! A tier with no tool, an image tier a text-only target cannot take, or a rung whose only tools
//! mutate the user's state is left out with a trace event rather than a silent gap. A step that
//! *runs* and finds nothing is the executor's business, not the plan's.

use std::time::SystemTime;

use tweakie_contracts::{
    Budget, HuntPlan, HuntStep, SideEffect, TargetModel, Tier, ToolManifest, TraceEvent,
};

/// The ladder in walk order (#170 §3): cheapest and most precise first, a full screenshot last.
const LADDER: [Tier; 5] = [
    Tier::Text,
    Tier::UiTree,
    Tier::Ocr,
    Tier::Crop,
    Tier::Screenshot,
];

/// What the plan says when a step has done its job; the executor implements it.
const STOP_RULE: &str = "stop when this tier yields content with medium or high confidence";

/// A plan and the notes about the rungs it left out.
pub(crate) struct Planned {
    pub plan: HuntPlan,
    pub trace: Vec<TraceEvent>,
}

/// The ladder's steps for `catalog`, leaving out what the target cannot take.
pub(crate) fn build(catalog: &[ToolManifest], target: TargetModel) -> Planned {
    let at = SystemTime::now();
    let mut trace = Vec::new();
    let mut steps: Vec<HuntStep> = Vec::new();
    for tier in LADDER {
        if is_image(tier) && !target.supports_images {
            trace.push(TraceEvent {
                at,
                source: "hunter.plan".into(),
                message: format!(
                    "left out the {} tier: the target model takes no images",
                    tier_label(tier)
                ),
            });
            continue;
        }
        let on_tier: Vec<&ToolManifest> = catalog
            .iter()
            .filter(|manifest| manifest.tier == tier)
            .collect();
        let Some(manifest) = on_tier
            .iter()
            .copied()
            .find(|manifest| manifest.side_effect <= SideEffect::MutatesShadowView)
        else {
            trace.push(TraceEvent {
                at,
                source: "hunter.plan".into(),
                message: if on_tier.is_empty() {
                    format!("no tool in the catalog provides the {} tier", tier_label(tier))
                } else {
                    // A hunt is read-only by construction (spec §6 rule 6): a tool that changes
                    // the user's own state is never scheduled, however useful its tier.
                    format!(
                        "every tool on the {} tier mutates the user's state; the Hunter may use up to MutatesShadowView",
                        tier_label(tier)
                    )
                },
            });
            continue;
        };
        let id = steps.len() as u32 + 1;
        let after = if steps.is_empty() {
            Vec::new()
        } else {
            vec![id - 1]
        };
        steps.push(HuntStep {
            id,
            tool: manifest.name.clone(),
            tier,
            // The deterministic planner cannot fill a tool's arguments; the tool applies its own
            // defaults until the Strategist reads `input_schema` (#53).
            args: serde_json::json!({}),
            reason: format!(
                "the {} tier is the next rung the catalog provides",
                tier_label(tier)
            ),
            after,
            // An image step reserves one image's worth of tokens; text is priced after it runs.
            budget: Budget {
                tokens: is_image(tier).then_some(target.image_tokens),
                ..Budget::default()
            },
            stop_rule: STOP_RULE.into(),
        });
    }
    Planned {
        plan: HuntPlan { steps },
        trace,
    }
}

/// Whether a tier's evidence is an image, which a text-only target cannot take and which the
/// budget must reserve before it is gathered.
pub(crate) fn is_image(tier: Tier) -> bool {
    matches!(tier, Tier::Crop | Tier::Screenshot)
}

/// A tier's name for a note the user can read.
pub(crate) fn tier_label(tier: Tier) -> &'static str {
    match tier {
        Tier::Text => "text",
        Tier::UiTree => "UI tree",
        Tier::Ocr => "OCR",
        Tier::Crop => "crop",
        Tier::Screenshot => "screenshot",
    }
}

#[cfg(test)]
mod tests {
    use tweakie_contracts::SideEffect;

    use super::*;

    fn manifest(name: &str, tier: Tier) -> ToolManifest {
        ToolManifest {
            name: name.into(),
            description: format!("the {name} tool"),
            input_schema: serde_json::json!({}),
            tier,
            side_effect: SideEffect::ReadsUserState,
        }
    }

    fn catalog() -> Vec<ToolManifest> {
        vec![
            manifest("ui_tree", Tier::UiTree),
            manifest("screenshot", Tier::Screenshot),
            manifest("crop", Tier::Crop),
        ]
    }

    fn tools(planned: &Planned) -> Vec<&str> {
        planned
            .plan
            .steps
            .iter()
            .map(|step| step.tool.as_str())
            .collect()
    }

    fn notes(planned: &Planned) -> String {
        planned
            .trace
            .iter()
            .map(|event| event.message.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn one_step_per_tier_in_ladder_order() {
        let planned = build(&catalog(), TargetModel::default());
        assert_eq!(tools(&planned), ["ui_tree", "crop", "screenshot"]);
        let steps = &planned.plan.steps;
        assert_eq!(
            steps.iter().map(|step| step.id).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(steps[0].after, Vec::<u32>::new());
        assert_eq!(steps[1].after, [1], "the ladder is a chain, not a DAG");
        assert_eq!(steps[2].after, [2]);
        assert_eq!(steps[1].tier, Tier::Crop, "the step carries its rung");
    }

    #[test]
    fn the_first_tool_on_a_rung_wins() {
        let mut catalog = catalog();
        catalog.push(manifest("dom", Tier::UiTree));
        let planned = build(&catalog, TargetModel::default());
        assert_eq!(tools(&planned)[0], "ui_tree", "catalog order decides");
    }

    #[test]
    fn a_tool_that_mutates_is_never_planned() {
        let mut mutating = manifest("applescript", Tier::UiTree);
        mutating.side_effect = SideEffect::Mutates;
        let catalog = vec![mutating, manifest("ui_tree", Tier::UiTree)];
        let planned = build(&catalog, TargetModel::default());
        assert_eq!(tools(&planned)[0], "ui_tree", "the read-only tool wins");
    }

    #[test]
    fn a_shadow_view_tool_is_allowed_on_the_ladder() {
        let mut shadow = manifest("ocr_copy", Tier::Ocr);
        shadow.side_effect = SideEffect::MutatesShadowView;
        let planned = build(&[shadow], TargetModel::default());
        assert_eq!(
            tools(&planned),
            ["ocr_copy"],
            "rule 7 allows a copy, never the user's own window"
        );
    }

    #[test]
    fn a_rung_with_only_mutating_tools_is_left_out() {
        let mut mutating = manifest("applescript", Tier::UiTree);
        mutating.side_effect = SideEffect::Mutates;
        let planned = build(&[mutating], TargetModel::default());
        assert!(planned.plan.steps.is_empty());
        assert!(
            notes(&planned).contains("mutates the user's state"),
            "{}",
            notes(&planned)
        );
    }

    #[test]
    fn a_tier_with_no_tool_is_traced() {
        let planned = build(&catalog(), TargetModel::default());
        let notes = notes(&planned);
        assert!(notes.contains("no tool in the catalog provides the text tier"));
        assert!(notes.contains("no tool in the catalog provides the OCR tier"));
        assert!(
            !notes.contains("UI tree tier"),
            "a provided tier is not noted"
        );
    }

    #[test]
    fn a_text_only_target_gets_no_image_steps() {
        let target = TargetModel {
            supports_images: false,
            ..TargetModel::default()
        };
        let planned = build(&catalog(), target);
        assert_eq!(tools(&planned), ["ui_tree"]);
        let notes = notes(&planned);
        assert!(notes.contains("the target model takes no images"));
        assert!(notes.contains("crop") && notes.contains("screenshot"));
    }

    #[test]
    fn an_image_step_reserves_one_image_and_a_text_step_reserves_nothing() {
        let mut catalog = catalog();
        catalog.push(manifest("document", Tier::Text));
        let planned = build(&catalog, TargetModel::default());
        let budgets: Vec<Option<u64>> = planned
            .plan
            .steps
            .iter()
            .map(|step| step.budget.tokens)
            .collect();
        // text, UI tree, crop, screenshot: only the two image rungs reserve an image.
        assert_eq!(budgets, [None, None, Some(1_600), Some(1_600)]);
    }

    #[test]
    fn an_empty_catalog_plans_nothing_but_says_why() {
        let planned = build(&[], TargetModel::default());
        assert!(planned.plan.steps.is_empty());
        assert_eq!(planned.trace.len(), LADDER.len());
    }
}
