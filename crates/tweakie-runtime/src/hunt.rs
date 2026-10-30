//! The ask flow's hunt (#4, slice D): the Runtime runs `Hunter::hunt` over the packet captured
//! before any Tweakie UI appeared, while the tail grace runs beside it.
//!
//! No producer beyond the screen exists yet (a UI tree, OCR and adapters come with M2), so the
//! registry has one tool: the screen the user was on, which is the screenshot rung. The packet's
//! always-on pieces — metadata, selection, recent activity, earlier screens, the post tail — are
//! the hunt's seed, not a rung: a rung that finds a richer read (a UI tree) replaces the screen
//! without removing them. The return tail arrives after the hunt and is set on the bundle by the
//! session, not gathered here (it is rendered as its own block).

use std::sync::Arc;
use std::time::Duration;

use tweakie_common::Cancel;
use tweakie_contracts::{
    AttentionClip, Budget, ContextPacket, Evidence, HuntOutcome, HuntRequest, Issue, SideEffect,
    Tier, ToolManifest,
};
use tweakie_hunter::api::{
    Hunter, ModelPort, Ports, RecorderPort, ToolFailure, ToolRegistryPort, v0_screen, v0_seed,
};

use crate::lanes::Lane;

/// Runs the lane's hunt over `packet` and returns the assembled bundle plus its issues and trace.
///
/// `recording` matters to the budget: a return tail may attach one more screen after the fit, so
/// its price stays unspent while the recorder can produce one.
pub fn hunt(
    packet: &ContextPacket,
    clip: &AttentionClip,
    question: &str,
    lane: Lane,
    supports_images: bool,
    recording: bool,
    cancel: Cancel,
) -> HuntOutcome {
    let target = lane.target(supports_images);
    let mut budget = lane.budget();
    if recording {
        // The session sets the return tail after the hunt, and the bridge attaches its last
        // frame; hold one image's worth of the budget so the bundle still fits.
        budget.tokens = budget
            .tokens
            .map(|tokens| tokens.saturating_sub(target.image_tokens));
    }
    let tools = Arc::new(PacketTools {
        screen: v0_screen(packet),
    });
    let hunter = Hunter::new(Ports {
        model: Arc::new(NoModel),
        tools,
        recorder: Arc::new(NoRecorder),
    });
    hunter.hunt(
        HuntRequest {
            question: question.into(),
            clip: clip.clone(),
            target,
            seed: v0_seed(packet),
        },
        budget,
        cancel,
    )
}

/// The read-only tools over the captured packet. Only the screen exists today; the catalog
/// therefore offers just the screenshot rung.
struct PacketTools {
    screen: Option<Evidence>,
}

impl ToolRegistryPort for PacketTools {
    fn catalog(&self) -> Vec<ToolManifest> {
        self.screen
            .is_some()
            .then(|| ToolManifest {
                name: "screenshot".into(),
                description: "the screen the user was on when they asked, captured before any \
                              Tweakie UI appeared"
                    .into(),
                input_schema: serde_json::json!({"type": "object", "properties": {}}),
                tier: Tier::Screenshot,
                side_effect: SideEffect::ReadsUserState,
            })
            .into_iter()
            .collect()
    }

    fn invoke(
        &self,
        tool: &str,
        _: &serde_json::Value,
        _: Budget,
        _: &Cancel,
    ) -> Result<Evidence, ToolFailure> {
        match (&self.screen, tool) {
            // Already in memory: no OS call, nothing to spend, nothing to cancel.
            (Some(screen), "screenshot") => Ok(screen.clone()),
            _ => Err(Issue::unsupported("runtime.tools.invoke").into()),
        }
    }
}

/// No model leaf runs in the Quick lane yet (#53): the planner is deterministic.
struct NoModel;

impl ModelPort for NoModel {
    fn infer(
        &self,
        _: &str,
        _: &[Vec<u8>],
        _: &serde_json::Value,
    ) -> Result<serde_json::Value, Issue> {
        Err(Issue::unsupported("runtime.hunt.model"))
    }
}

/// Attention comes from the clip the app captured; the hunt itself does not read the recorder.
struct NoRecorder;

impl RecorderPort for NoRecorder {
    fn snapshot(&self, _: Duration) -> AttentionClip {
        AttentionClip::default()
    }
}

#[cfg(test)]
mod tests {
    use tweakie_contracts::{Confidence, EvidenceContent, IssueKind};

    use super::*;

    fn packet() -> ContextPacket {
        ContextPacket {
            app_name: Some("Safari".into()),
            window_title: Some("Paper".into()),
            selected_text: Some("the fold".into()),
            screenshot_jpeg: Some(vec![9]),
            ..Default::default()
        }
    }

    fn run(packet: &ContextPacket, supports_images: bool, recording: bool) -> HuntOutcome {
        hunt(
            packet,
            &AttentionClip::default(),
            "What is this?",
            Lane::Quick,
            supports_images,
            recording,
            Cancel::default(),
        )
    }

    #[test]
    fn a_quick_hunt_keeps_the_packets_text_and_its_screen() {
        let out = run(&packet(), true, false);
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        let tools: Vec<&str> = out
            .bundle
            .evidence
            .iter()
            .map(|e| e.provenance.tool.as_str())
            .collect();
        assert!(tools.contains(&"sensors"), "{tools:?}");
        assert!(tools.contains(&"selected_text"), "{tools:?}");
        assert_eq!(
            out.bundle
                .evidence
                .iter()
                .filter(|e| matches!(e.content, EvidenceContent::Image(_)))
                .count(),
            1,
            "the screen is gathered once, by the screenshot rung"
        );
        assert!(
            out.trace
                .iter()
                .any(|event| event.source == "hunter.executor"),
            "the executors trail reaches the outcome"
        );
    }

    #[test]
    fn a_capture_without_a_screen_still_sends_its_text() {
        let mut packet = packet();
        packet.screenshot_jpeg = None;
        let out = run(&packet, true, false);
        assert!(
            out.issues.is_empty(),
            "a seed is context, not a missing tool: {:?}",
            out.issues
        );
        assert!(out.bundle.evidence.iter().all(|e| e.tier == Tier::Text));
    }

    #[test]
    fn a_text_only_model_gets_no_screen() {
        let out = run(&packet(), false, false);
        assert!(out.bundle.evidence.iter().all(|e| e.tier == Tier::Text));
        assert!(
            out.trace
                .iter()
                .any(|event| event.message.contains("takes no images"))
        );
    }

    #[test]
    fn the_screen_keeps_its_capture_facts() {
        let packet = packet();
        let out = run(&packet, true, false);
        let screen = out
            .bundle
            .evidence
            .iter()
            .find(|e| matches!(e.content, EvidenceContent::Image(_)))
            .unwrap();
        assert_eq!(screen.tier, Tier::Screenshot);
        assert_eq!(
            screen.provenance.at, packet.captured_at,
            "the capture's own time, not the hunt's"
        );
        assert_eq!(screen.provenance.confidence, Confidence::High);
    }

    #[test]
    fn an_unknown_tool_is_an_unsupported_note() {
        let tools = PacketTools {
            screen: v0_screen(&packet()),
        };
        let failure = tools
            .invoke(
                "ui_tree",
                &serde_json::json!({}),
                Budget::default(),
                &Cancel::default(),
            )
            .unwrap_err();
        assert_eq!(failure.issue.kind, IssueKind::Unsupported);
        assert_eq!(
            failure.spent,
            Budget::default(),
            "nothing ran, nothing spent"
        );
        assert_eq!(tools.catalog().len(), 1, "only the screen is offered");
    }
}
