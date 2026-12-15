use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{AttentionClip, AttentionTail, Budget, Evidence, Issue, TextBudget, Tier, TraceEvent};

/// The default `proactive.text-floor-tokens` rule (spec §2.4.1②, §2.6): below this estimated
/// token amount the hunt still takes the fallback screenshot, whatever confidence the earlier
/// rungs gave.
pub const DEFAULT_TEXT_FLOOR: TextBudget = TextBudget::from_tokens(200);

/// What the Runtime asks the Hunter for: the question, the clip taken before any Tweakie UI
/// appeared, and what the model that receives the bundle can take.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HuntRequest {
    pub question: String,
    /// Shared, not copied: a clip holds the recorder's frames (up to ~15 MB) and the Runtime
    /// keeps the conversation's clip for the Attention step (#4).
    pub clip: Arc<AttentionClip>,
    pub target: TargetModel,
    /// Evidence the Runtime already holds when the hunt starts, which no ladder rung produces:
    /// the packet's metadata, selection, recent activity, earlier screens and the post tail
    /// (#4). The assembler ranks and fits it with the hunted evidence under the same budget, so
    /// a rung that replaces the screen (a UI tree) does not remove what was always sent.
    #[serde(default)]
    pub seed: Vec<Evidence>,
    /// The `proactive.text-floor-tokens` rule for this hunt: when the reader body costs less
    /// than this, the executor forces the screenshot rung even if a later tier already answered
    /// (spec §2.4.1②). Zero turns the floor off. The ask and the proactive look share the rule.
    #[serde(default = "text_floor_default")]
    pub text_floor: TextBudget,
    /// Keep the screen when a text tier answers first. A rung that finds a richer read normally
    /// replaces the screenshot, but the ask path serves its pre-read as a text rung and still
    /// sends the screen it was on, as it did before the pre-read existed. When true, the executor
    /// gathers the screenshot rung after an early text answer, whatever body length it found;
    /// a text-only target still gets no image.
    #[serde(default)]
    pub keep_screen: bool,
}

impl Default for HuntRequest {
    fn default() -> Self {
        Self {
            question: String::new(),
            clip: Arc::default(),
            target: TargetModel::default(),
            seed: Vec::new(),
            text_floor: DEFAULT_TEXT_FLOOR,
            keep_screen: false,
        }
    }
}

/// `serde` needs a function, and the deserialized default must match [`HuntRequest::default`].
fn text_floor_default() -> TextBudget {
    DEFAULT_TEXT_FLOOR
}

/// The model receiving the assembled bundle (#4). The assembler drops tiers the model cannot
/// take and counts an image against the token budget from its real dimensions; `image_tokens`
/// is the documented fallback for an image whose size is unknown (#404).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetModel {
    /// Text-only models get no image evidence: crop and screenshot items are dropped.
    pub supports_images: bool,
    /// Conservative price for one image whose dimensions are unknown, in tokens. A known size
    /// is always priced by its `w × h / 750` formula instead.
    pub image_tokens: u64,
}

impl Default for TargetModel {
    fn default() -> Self {
        Self {
            supports_images: true,
            image_tokens: 1_600,
        }
    }
}

/// The Strategist's plan: a small DAG of catalog steps. Data, validated before anything runs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HuntPlan {
    pub steps: Vec<HuntStep>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HuntStep {
    pub id: u32,
    /// A `ToolManifest::name` from the catalog.
    pub tool: String,
    /// The tier the tool declares, copied from its manifest at planning time (#4, #170
    /// principle 2). The executor reads it to decide whether to stop or to try the next rung.
    pub tier: Tier,
    pub args: serde_json::Value,
    pub reason: String,
    /// Steps that must finish first.
    pub after: Vec<u32>,
    pub budget: Budget,
    /// When to stop early, in words the validator and executor read.
    pub stop_rule: String,
}

/// Ranked, budgeted, redacted evidence for the agent, with drill-down handles. Today's
/// `ContextPacket` is the Quick lane's minimal bundle until the Hunter is built.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextBundle {
    pub evidence: Vec<Evidence>,
    /// Where the user went right after asking (ADR-0003; `kind` is always `Return`): set by the
    /// Runtime when the tail settles, after the hunt. The Agent Bridge renders it as its own
    /// labelled block, fenced as untrusted data like page evidence (spec §6 rule 10): titles,
    /// URLs and elements come from pages. Only its last frame is sent; the Runtime holds one
    /// image's price back from the hunt's budget for it, and the block's bounded text is rendered
    /// after the fit.
    pub return_tail: Option<AttentionTail>,
}

/// What `hunt` and `expand` return: partial results plus issues, never a hard failure.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HuntOutcome {
    pub bundle: ContextBundle,
    pub issues: Vec<Issue>,
    pub trace: Vec<TraceEvent>,
}

impl HuntOutcome {
    /// An empty outcome carrying one issue.
    pub fn issue(issue: Issue) -> Self {
        Self {
            issues: vec![issue],
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_floor_defaults_to_the_rule_value() {
        assert_eq!(DEFAULT_TEXT_FLOOR.tokens(), 200);
        assert_eq!(HuntRequest::default().text_floor, DEFAULT_TEXT_FLOOR);
        // A request serialized before the field existed keeps the rule default.
        let mut value = serde_json::to_value(HuntRequest::default()).unwrap();
        value.as_object_mut().unwrap().remove("text_floor");
        let back: HuntRequest = serde_json::from_value(value).unwrap();
        assert_eq!(back.text_floor, DEFAULT_TEXT_FLOOR);
        // Zero is an explicit "no floor", not "missing".
        let value = serde_json::json!({
            "question": "",
            "clip": serde_json::to_value(AttentionClip::default()).unwrap(),
            "target": TargetModel::default(),
            "text_floor": 0,
        });
        let explicit: HuntRequest = serde_json::from_value(value).unwrap();
        assert_eq!(explicit.text_floor.tokens(), 0);
        assert!(!explicit.keep_screen, "the screen is kept only when asked");
    }
}
