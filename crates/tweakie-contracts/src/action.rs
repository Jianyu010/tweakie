use serde::{Deserialize, Serialize};

use crate::{EvidenceHandle, Issue};

/// What the agent asks Tweakie's `act` tool to do (ADR-0004). The Tweaker's normalizer turns it
/// into the engine-neutral form its router reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionRequest {
    /// What to do, e.g. "click", "type", "set-value".
    pub verb: String,
    pub target: Option<ActionTarget>,
    pub args: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActionTarget {
    Evidence(EvidenceHandle),
    /// An accessibility path.
    AxPath(String),
    /// Fractions (0..=1) of the display, origin top-left.
    Point {
        x: f64,
        y: f64,
    },
}

/// Where an action runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActMode {
    /// The user's foreground window, with a visible cursor.
    #[default]
    Inline,
    /// Background windows, a headless browser or a virtual display.
    Background,
}

/// Names an action waiting for the user's yes; the Runtime hands it back to `confirm`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConfirmTicket(pub String);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ActionOutcome {
    /// It ran. `rung` is the engine ladder rung used; `verified` whether the Verifier saw the
    /// effect.
    Done { rung: String, verified: bool },
    /// Irreversible or outside a grant: the user must confirm first.
    NeedsConfirmation(ConfirmTicket),
    /// Nothing changed, and why.
    NotDone(Issue),
}
