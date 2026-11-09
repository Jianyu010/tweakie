use serde::{Deserialize, Serialize};

use crate::Tier;

/// What a hunt tool declares about itself: MCP-shaped (name, description, input schema), the tier
/// its evidence occupies and its side-effect class (spec §6 rule 7). The rest of the manifest is
/// open (spec §10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolManifest {
    pub name: String,
    pub description: String,
    /// JSON Schema of the tool's arguments.
    pub input_schema: serde_json::Value,
    /// Which rung of the ladder this tool's evidence is (#4). The plan reads it; a tool's name
    /// says nothing, and nothing guesses a tier from a string (#170 principle 2).
    pub tier: Tier,
    pub side_effect: SideEffect,
}

/// How far a tool reaches into the user's state. The Hunter may use up to `MutatesShadowView`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SideEffect {
    Pure,
    ReadsUserState,
    /// Changes a copy (a hidden window, a headless browser), never the user's own window.
    MutatesShadowView,
    Mutates,
}
