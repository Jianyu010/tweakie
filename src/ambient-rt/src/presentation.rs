//! Presentation Arbiter (RFC #198, issue #195): turns analysis results into
//! [`PresentationCommand`]s at most at their [`OutputGrade`], enforces the Persona quota from
//! `rules::PersonaRules`, drops stale results whose scene identity no longer matches, and owns
//! the read-only highlight lifecycle (follow across frames, clear on scene change or TTL).
//!
//! The arbiter never calls a model: Persona-flavoured bubbles pass through template text
//! verbatim (`persona_rewrite_requires_model == false` holds by construction — there is no
//! rewrite port). It is pure logic over injected time (`now_ms`), deterministic in tests.

use contracts::{
    AvatarAnimate, Issue, IssueKind, OutputGrade, PresentationCommand, RaiseChatbox, ScreenRect,
    ShowBubble, ShowHighlight,
};
use rules::PersonaRules;

/// A highlight the analysis wants drawn: read-only, over `target`, cleared after `ttl_ms`.
#[derive(Debug, Clone, PartialEq)]
pub struct HighlightRequest {
    pub target: ScreenRect,
    pub label: Option<String>,
    pub ttl_ms: u64,
}

/// An analysis result offered to the arbiter, with the scene identity it was produced for.
#[derive(Debug, Clone, PartialEq)]
pub struct AnalysisResult {
    /// The theme/scene fingerprint the result belongs to; mismatches are dropped as stale.
    pub scene: String,
    /// How much the result may say; the arbiter never renders above this on its own.
    pub grade: OutputGrade,
    /// Bubble text (or the chatbox's pre-filled question at `RaisedChatbox`).
    pub text: Option<String>,
    /// The Persona voice; `None` is neutral and is not quota-limited.
    pub persona: Option<String>,
    /// Animation name, used at `Animation` grade and as the persona-quota downgrade.
    pub animation: Option<String>,
    pub duration_ms: u64,
    pub ttl_ms: u64,
    /// Read-only highlight to show while the result stands.
    pub highlight: Option<HighlightRequest>,
}

impl AnalysisResult {
    /// A minimal result of `grade` for `scene`.
    pub fn of(scene: &str, grade: OutputGrade) -> Self {
        Self {
            scene: scene.into(),
            grade,
            text: None,
            persona: None,
            animation: None,
            duration_ms: 600,
            ttl_ms: 5_000,
            highlight: None,
        }
    }
}

/// One cycle's output: pure commands for the UI layer, plus notes for what was dropped or
/// downgraded (errors are notes, never hard failures).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArbiterOutput {
    pub commands: Vec<PresentationCommand>,
    pub issues: Vec<Issue>,
}

/// Decides what may appear on the Persistence surfaces. Holds the current scene identity, the
/// Persona bubble quota for the work session, the active highlight, and any multi-window
/// `AttentionWorkingSet` scenes + cognitive flow state.
#[derive(Debug, Clone)]
pub struct PresentationArbiter {
    persona_rules: PersonaRules,
    persona_bubbles_used: u32,
    scene: Option<String>,
    working_set_scenes: Vec<String>,
    cognitive_flow_active: bool,
    highlight: Option<ActiveHighlight>,
    chatbox_raised: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct ActiveHighlight {
    scene: String,
    target: ScreenRect,
    label: Option<String>,
    expires_at_ms: u64,
}

impl PresentationArbiter {
    pub fn new(persona_rules: PersonaRules) -> Self {
        Self {
            persona_rules,
            persona_bubbles_used: 0,
            scene: None,
            working_set_scenes: Vec::new(),
            cognitive_flow_active: false,
            highlight: None,
            chatbox_raised: false,
        }
    }

    /// Replaces the persona rules, so a settings save applies without a restart.
    pub fn set_persona_rules(&mut self, persona_rules: PersonaRules) {
        self.persona_rules = persona_rules;
    }

    /// Updates the set of co-present scenes/windows in the active `AttentionWorkingSet`.
    /// When focus switches between two scenes that both belong to `working_set_scenes`, an
    /// active highlight on the reference window is retained instead of cleared.
    pub fn set_working_set_scenes(&mut self, scenes: Vec<String>) {
        self.working_set_scenes = scenes;
    }

    /// Marks whether the user is in a high-frequency cognitive flow state (rapid ping-pong
    /// switching or active typing burst), during which non-urgent bubbles downgrade to
    /// animation without spending persona quota.
    pub fn set_cognitive_flow(&mut self, active: bool) {
        self.cognitive_flow_active = active;
    }

    /// The scene changed: adopt it and clear the highlight unless both the highlighted scene
    /// and the newly focused scene remain co-present in `working_set_scenes`. Re-announcing
    /// the current scene is a no-op, so a caller that reports the scene on every evaluation
    /// does not wipe the highlight's follow/TTL lifecycle. Returns `ClearHighlight` when one
    /// was cleared.
    pub fn scene_changed(&mut self, scene: impl Into<String>) -> ArbiterOutput {
        let scene = scene.into();
        if self.scene.as_deref() == Some(scene.as_str()) {
            return ArbiterOutput::default();
        }
        self.scene = Some(scene.clone());
        let retain = self.highlight.as_ref().is_some_and(|hl| {
            self.working_set_scenes.iter().any(|s| s == &hl.scene)
                && self.working_set_scenes.iter().any(|s| s == &scene)
        });
        if retain {
            return ArbiterOutput::default();
        }
        match self.highlight.take() {
            Some(_) => ArbiterOutput {
                commands: vec![PresentationCommand::ClearHighlight],
                issues: Vec::new(),
            },
            None => ArbiterOutput::default(),
        }
    }

    /// Offer a result. `escalation` is the caller's explicit ask (e.g. the user asked a
    /// question → `Some(OutputGrade::RaisedChatbox)`); without it the result renders at most
    /// at its own grade.
    pub fn submit(
        &mut self,
        now_ms: u64,
        result: AnalysisResult,
        escalation: Option<OutputGrade>,
    ) -> ArbiterOutput {
        let mut out = ArbiterOutput::default();
        let in_working_set = self.working_set_scenes.iter().any(|s| s == &result.scene);
        if let Some(current) = &self.scene
            && *current != result.scene
            && !in_working_set
        {
            out.issues.push(Issue::new(
                IssueKind::Expired,
                format!(
                    "dropped stale result for scene {:?}: current scene is {:?}",
                    result.scene, current
                ),
            ));
            return out;
        }
        if self.scene.is_none() {
            self.scene = Some(result.scene.clone());
        }
        let grade = escalation
            .map(|e| e.max(result.grade))
            .unwrap_or(result.grade);
        match grade {
            OutputGrade::Silent => {}
            OutputGrade::Animation => {
                if let Some(animation) = &result.animation {
                    out.commands
                        .push(PresentationCommand::AvatarAnimate(AvatarAnimate {
                            animation: animation.clone(),
                            duration_ms: result.duration_ms,
                        }));
                }
            }
            OutputGrade::Bubble => {
                if self.cognitive_flow_active && escalation.is_none() {
                    out.issues.push(Issue::new(
                        IssueKind::OverBudget,
                        "cognitive flow active; bubble downgraded to animation",
                    ));
                    if let Some(animation) = &result.animation {
                        out.commands
                            .push(PresentationCommand::AvatarAnimate(AvatarAnimate {
                                animation: animation.clone(),
                                duration_ms: result.duration_ms,
                            }));
                    }
                } else {
                    self.show_bubble(&result, &mut out);
                }
            }
            OutputGrade::RaisedChatbox => {
                out.commands
                    .push(PresentationCommand::RaiseChatbox(RaiseChatbox {
                        question: result.text.clone(),
                    }));
                self.chatbox_raised = true;
            }
        }
        if grade > OutputGrade::Silent
            && let Some(hl) = result.highlight
        {
            self.highlight = Some(ActiveHighlight {
                scene: result.scene,
                target: hl.target,
                label: hl.label.clone(),
                expires_at_ms: now_ms.saturating_add(hl.ttl_ms),
            });
            out.commands
                .push(PresentationCommand::ShowHighlight(ShowHighlight {
                    target: hl.target,
                    label: hl.label,
                    ttl_ms: hl.ttl_ms,
                }));
        }
        out
    }

    /// Per-frame upkeep: expire the highlight on TTL and follow the tracked rect when the UI
    /// reports it moved. `tracked` is the current position of the highlighted target, if known.
    pub fn tick(&mut self, now_ms: u64, tracked: Option<ScreenRect>) -> ArbiterOutput {
        let mut out = ArbiterOutput::default();
        let Some(hl) = self.highlight.clone() else {
            return out;
        };
        if now_ms >= hl.expires_at_ms {
            self.highlight = None;
            out.commands.push(PresentationCommand::ClearHighlight);
            return out;
        }
        if let Some(rect) = tracked
            && rect != hl.target
        {
            let expires_at_ms = hl.expires_at_ms;
            self.highlight = Some(ActiveHighlight {
                scene: hl.scene,
                target: rect,
                label: hl.label.clone(),
                expires_at_ms,
            });
            out.commands
                .push(PresentationCommand::ShowHighlight(ShowHighlight {
                    target: rect,
                    label: hl.label.clone(),
                    ttl_ms: expires_at_ms - now_ms,
                }));
        }
        out
    }

    /// Lower the chatbox back to the tray; a no-op when it is not raised.
    pub fn dismiss_chatbox(&mut self) -> ArbiterOutput {
        match self.chatbox_raised {
            true => {
                self.chatbox_raised = false;
                ArbiterOutput {
                    commands: vec![PresentationCommand::DismissChatbox],
                    issues: Vec::new(),
                }
            }
            false => ArbiterOutput::default(),
        }
    }

    /// A new work session: the Persona bubble quota starts over.
    pub fn reset_session(&mut self) {
        self.persona_bubbles_used = 0;
    }

    fn show_bubble(&mut self, result: &AnalysisResult, out: &mut ArbiterOutput) {
        let text = result.text.as_deref().unwrap_or_default().trim();
        if text.is_empty() {
            out.issues.push(Issue::new(
                IssueKind::Failed,
                "empty bubble text; not shown",
            ));
            return;
        }
        let persona = result.persona.is_some();
        if persona && self.persona_bubbles_used >= self.persona_rules.bubble_comments_per_session {
            out.issues.push(Issue::new(
                IssueKind::OverBudget,
                "persona bubble quota spent for this session; downgraded to animation",
            ));
            if let Some(animation) = &result.animation {
                out.commands
                    .push(PresentationCommand::AvatarAnimate(AvatarAnimate {
                        animation: animation.clone(),
                        duration_ms: result.duration_ms,
                    }));
            }
            return;
        }
        if persona {
            self.persona_bubbles_used += 1;
        }
        out.commands
            .push(PresentationCommand::ShowBubble(ShowBubble {
                text: text.to_string(),
                persona: result.persona.clone(),
                grade: OutputGrade::Bubble,
                ttl_ms: result.ttl_ms,
            }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> ScreenRect {
        ScreenRect {
            x,
            y,
            width,
            height,
        }
    }

    fn bubble(scene: &str, persona: Option<&str>, text: &str) -> AnalysisResult {
        AnalysisResult {
            text: Some(text.into()),
            persona: persona.map(str::to_string),
            animation: Some("nod".into()),
            grade: OutputGrade::Bubble,
            ..AnalysisResult::of(scene, OutputGrade::Bubble)
        }
    }

    fn highlight_request() -> HighlightRequest {
        HighlightRequest {
            target: rect(10.0, 20.0, 100.0, 30.0),
            label: Some("here".into()),
            ttl_ms: 1_000,
        }
    }

    fn has_bubble(out: &ArbiterOutput) -> bool {
        out.commands
            .iter()
            .any(|c| matches!(c, PresentationCommand::ShowBubble(_)))
    }

    #[test]
    fn silent_results_produce_nothing() {
        let mut arbiter = PresentationArbiter::new(PersonaRules::default());
        arbiter.scene_changed("scene-a");
        let out = arbiter.submit(0, AnalysisResult::of("scene-a", OutputGrade::Silent), None);
        assert!(out.commands.is_empty());
        assert!(out.issues.is_empty());
    }

    #[test]
    fn escalation_only_happens_when_the_caller_asks() {
        let mut arbiter = PresentationArbiter::new(PersonaRules::default());
        arbiter.scene_changed("scene-a");
        let silent = AnalysisResult::of("scene-a", OutputGrade::Silent);
        assert!(arbiter.submit(0, silent.clone(), None).commands.is_empty());
        let out = arbiter.submit(0, silent, Some(OutputGrade::RaisedChatbox));
        assert_eq!(
            out.commands,
            vec![PresentationCommand::RaiseChatbox(RaiseChatbox {
                question: None
            })]
        );
        assert!(arbiter.dismiss_chatbox().commands.len() == 1);
        // Lowering a chatbox that is not raised is a no-op.
        assert!(arbiter.dismiss_chatbox().commands.is_empty());
    }

    #[test]
    fn grade_ordering_is_enforced_per_result() {
        let mut arbiter = PresentationArbiter::new(PersonaRules::default());
        arbiter.scene_changed("scene-a");
        let animation = AnalysisResult {
            animation: Some("glance".into()),
            ..AnalysisResult::of("scene-a", OutputGrade::Animation)
        };
        let out = arbiter.submit(0, animation, None);
        assert_eq!(
            out.commands,
            vec![PresentationCommand::AvatarAnimate(AvatarAnimate {
                animation: "glance".into(),
                duration_ms: 600,
            })]
        );
        // No bubble, no chatbox at Animation grade.
        assert!(!has_bubble(&out));
    }

    #[test]
    fn persona_quota_allows_n_bubbles_then_downgrades() {
        let mut arbiter = PresentationArbiter::new(PersonaRules::default());
        arbiter.scene_changed("scene-a");
        // Default quota is exactly 1.
        let first = arbiter.submit(0, bubble("scene-a", Some("muse"), "paused again"), None);
        assert!(has_bubble(&first));
        assert!(first.issues.is_empty());
        let second = arbiter.submit(1_000, bubble("scene-a", Some("muse"), "still here"), None);
        assert!(!has_bubble(&second));
        assert!(
            second
                .issues
                .iter()
                .any(|i| i.kind == IssueKind::OverBudget)
        );
        // The downgrade lands on the template animation.
        assert!(
            second
                .commands
                .iter()
                .any(|c| matches!(c, PresentationCommand::AvatarAnimate(_)))
        );
        // A new work session restores the quota.
        arbiter.reset_session();
        let third = arbiter.submit(
            2_000,
            bubble("scene-a", Some("muse"), "fresh session"),
            None,
        );
        assert!(has_bubble(&third));
    }

    #[test]
    fn set_persona_rules_applies_a_new_bubble_quota() {
        let mut arbiter = PresentationArbiter::new(PersonaRules {
            bubble_comments_per_session: 0,
            ..PersonaRules::default()
        });
        arbiter.scene_changed("scene-a");
        let blocked = arbiter.submit(0, bubble("scene-a", Some("muse"), "hello"), None);
        assert!(!has_bubble(&blocked));
        arbiter.set_persona_rules(PersonaRules {
            bubble_comments_per_session: 2,
            ..PersonaRules::default()
        });
        let allowed = arbiter.submit(1_000, bubble("scene-a", Some("muse"), "hello"), None);
        assert!(has_bubble(&allowed));
    }

    #[test]
    fn neutral_bubbles_are_not_quota_limited() {
        let mut arbiter = PresentationArbiter::new(PersonaRules::default());
        arbiter.scene_changed("scene-a");
        for i in 0..3 {
            let out = arbiter.submit(i * 1_000, bubble("scene-a", None, "neutral note"), None);
            assert!(has_bubble(&out), "neutral bubble {i} was blocked");
        }
    }

    #[test]
    fn persona_text_is_template_only_never_rewritten() {
        // persona_rewrite_requires_model == false holds by construction: the arbiter has no
        // rewrite port, so a persona bubble carries the template text through verbatim.
        let mut rules = PersonaRules::default();
        assert!(!rules.persona_rewrite_requires_model);
        rules.bubble_comments_per_session = 10;
        let mut arbiter = PresentationArbiter::new(rules);
        arbiter.scene_changed("scene-a");
        let out = arbiter.submit(
            0,
            bubble("scene-a", Some("muse"), "template line, verbatim"),
            None,
        );
        let Some(PresentationCommand::ShowBubble(b)) = out.commands.first() else {
            panic!("expected a bubble, got {:?}", out.commands);
        };
        assert_eq!(b.text, "template line, verbatim");
        assert_eq!(b.persona.as_deref(), Some("muse"));
    }

    #[test]
    fn stale_results_are_dropped_with_an_issue() {
        let mut arbiter = PresentationArbiter::new(PersonaRules::default());
        arbiter.scene_changed("scene-a");
        let accepted = arbiter.submit(0, bubble("scene-a", None, "on scene"), None);
        assert!(has_bubble(&accepted));
        // The scene changes while a result for the old one is in flight.
        arbiter.scene_changed("scene-b");
        let stale = arbiter.submit(100, bubble("scene-a", None, "too late"), None);
        assert!(stale.commands.is_empty());
        assert!(stale.issues.iter().any(|i| i.kind == IssueKind::Expired));
        // The current scene still works.
        let current = arbiter.submit(200, bubble("scene-b", None, "new scene"), None);
        assert!(has_bubble(&current));
    }

    #[test]
    fn highlight_follows_the_target_across_frames() {
        let mut arbiter = PresentationArbiter::new(PersonaRules::default());
        arbiter.scene_changed("scene-a");
        let result = AnalysisResult {
            grade: OutputGrade::Animation,
            highlight: Some(highlight_request()),
            ..AnalysisResult::of("scene-a", OutputGrade::Animation)
        };
        let shown = arbiter.submit(0, result, None);
        assert!(
            shown
                .commands
                .iter()
                .any(|c| matches!(c, PresentationCommand::ShowHighlight(_)))
        );
        // The target moved; the overlay follows with the remaining TTL.
        let moved = rect(50.0, 80.0, 100.0, 30.0);
        let out = arbiter.tick(400, Some(moved));
        assert_eq!(
            out.commands,
            vec![PresentationCommand::ShowHighlight(ShowHighlight {
                target: moved,
                label: Some("here".into()),
                ttl_ms: 600,
            })]
        );
    }

    #[test]
    fn highlight_clears_on_ttl_and_on_scene_change() {
        let mut arbiter = PresentationArbiter::new(PersonaRules::default());
        arbiter.scene_changed("scene-a");
        let result = AnalysisResult {
            grade: OutputGrade::Animation,
            highlight: Some(highlight_request()),
            ..AnalysisResult::of("scene-a", OutputGrade::Animation)
        };
        arbiter.submit(0, result, None);
        // TTL (1 s from t=0) expires: cleared exactly once.
        let out = arbiter.tick(1_000, Some(rect(10.0, 20.0, 100.0, 30.0)));
        assert_eq!(out.commands, vec![PresentationCommand::ClearHighlight]);
        let again = arbiter.tick(1_100, None);
        assert!(again.commands.is_empty());
        // Scene change clears an active highlight immediately.
        let result = AnalysisResult {
            grade: OutputGrade::Animation,
            highlight: Some(highlight_request()),
            ..AnalysisResult::of("scene-b", OutputGrade::Animation)
        };
        arbiter.scene_changed("scene-b");
        arbiter.submit(2_000, result, None);
        let out = arbiter.scene_changed("scene-c");
        assert_eq!(out.commands, vec![PresentationCommand::ClearHighlight]);
    }

    #[test]
    fn silent_results_never_show_a_highlight() {
        let mut arbiter = PresentationArbiter::new(PersonaRules::default());
        arbiter.scene_changed("scene-a");
        let result = AnalysisResult {
            highlight: Some(highlight_request()),
            ..AnalysisResult::of("scene-a", OutputGrade::Silent)
        };
        let out = arbiter.submit(0, result, None);
        assert!(out.commands.is_empty());
    }

    #[test]
    fn reannouncing_the_current_scene_keeps_the_highlight() {
        // F3: a caller that reports the scene on every evaluation must not wipe the overlay.
        let mut arbiter = PresentationArbiter::new(PersonaRules::default());
        arbiter.scene_changed("scene-a");
        let result = AnalysisResult {
            grade: OutputGrade::Animation,
            highlight: Some(highlight_request()),
            ..AnalysisResult::of("scene-a", OutputGrade::Animation)
        };
        arbiter.submit(0, result, None);
        let out = arbiter.scene_changed("scene-a");
        assert!(out.commands.is_empty());
        // The follow/TTL lifecycle is intact: the overlay still tracks the target.
        let moved = rect(50.0, 80.0, 100.0, 30.0);
        let out = arbiter.tick(400, Some(moved));
        assert!(
            out.commands
                .iter()
                .any(|c| matches!(c, PresentationCommand::ShowHighlight(h) if h.target == moved))
        );
    }

    #[test]
    fn empty_bubble_text_is_dropped_without_burning_quota() {
        // F4: a Bubble result with no text renders nothing and spends no persona quota.
        let mut arbiter = PresentationArbiter::new(PersonaRules::default());
        arbiter.scene_changed("scene-a");
        let empty = AnalysisResult {
            persona: Some("muse".into()),
            animation: Some("nod".into()),
            grade: OutputGrade::Bubble,
            ..AnalysisResult::of("scene-a", OutputGrade::Bubble)
        };
        let out = arbiter.submit(0, empty, None);
        assert!(!has_bubble(&out));
        assert!(out.issues.iter().any(|i| i.kind == IssueKind::Failed));
        // The once-per-session persona bubble is still available.
        let out = arbiter.submit(1_000, bubble("scene-a", Some("muse"), "real comment"), None);
        assert!(has_bubble(&out));
        assert!(out.issues.is_empty());
    }

    #[test]
    fn working_set_retains_highlight_across_co_present_window_switches() {
        let mut arbiter = PresentationArbiter::new(PersonaRules::default());
        arbiter.set_working_set_scenes(vec!["IDE".into(), "Docs".into()]);
        arbiter.scene_changed("Docs");
        let result = AnalysisResult {
            grade: OutputGrade::Animation,
            highlight: Some(highlight_request()),
            ..AnalysisResult::of("Docs", OutputGrade::Animation)
        };
        arbiter.submit(0, result, None);
        // Switching focus to co-present IDE in the working set retains the Docs highlight!
        let out = arbiter.scene_changed("IDE");
        assert!(
            out.commands.is_empty(),
            "highlight on co-present working-set window must not be cleared: {out:?}"
        );
        // Switching to an unrelated window outside the working set clears it immediately.
        let out = arbiter.scene_changed("ChatApp");
        assert_eq!(out.commands, vec![PresentationCommand::ClearHighlight]);
    }

    #[test]
    fn cognitive_flow_downgrades_bubble_to_animation_without_spending_quota() {
        let mut arbiter = PresentationArbiter::new(PersonaRules::default());
        arbiter.scene_changed("scene-a");
        arbiter.set_cognitive_flow(true);
        let first = arbiter.submit(0, bubble("scene-a", Some("muse"), "wait"), None);
        assert!(!has_bubble(&first));
        assert!(
            first
                .commands
                .iter()
                .any(|c| matches!(c, PresentationCommand::AvatarAnimate(_)))
        );
        // Once cognitive flow ends, the persona quota is still unspent.
        arbiter.set_cognitive_flow(false);
        let second = arbiter.submit(1_000, bubble("scene-a", Some("muse"), "now ready"), None);
        assert!(has_bubble(&second));
    }
}
