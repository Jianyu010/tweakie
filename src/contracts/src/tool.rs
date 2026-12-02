use serde::{Deserialize, Serialize};

use crate::Tier;
use crate::{ContextBundle, EvidenceHandle, Issue, NodeRef};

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

/// The provider's id for one tool call, echoed back with its result.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ToolCallId(pub String);

/// Which window a `desktop.snapshot` may read (P5). Only the window the ask captured is open;
/// the model cannot name an arbitrary window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SnapshotScope {
    /// The app and window the ask captured.
    Foreground,
    /// The window the capture bound to, explicitly.
    BoundWindow,
}

/// Every tool name Tweakie offers, in one catalog (#430, #431). The provider declaration, the
/// parse, the echo, the dispatcher and the policy all read names from here, so no layer keeps
/// its own copy. Adding a tool adds one variant here and its handler; nothing else matches on a
/// name string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolName {
    ContextExpand,
    DesktopSnapshot,
    DesktopRead,
}

impl ToolName {
    /// Every name this build offers, in declaration order.
    pub const ALL: [Self; 3] = [
        Self::ContextExpand,
        Self::DesktopSnapshot,
        Self::DesktopRead,
    ];

    /// The name a provider sees on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ContextExpand => "context.expand",
            Self::DesktopSnapshot => "desktop.snapshot",
            Self::DesktopRead => "desktop.read",
        }
    }

    /// The catalog entry for a provider-supplied name, if Tweakie offers it.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.as_str() == name)
    }
}

/// The provider-facing name of `context.expand`.
pub const CONTEXT_EXPAND: &str = ToolName::ContextExpand.as_str();
/// The provider-facing name of `desktop.snapshot`.
pub const DESKTOP_SNAPSHOT: &str = ToolName::DesktopSnapshot.as_str();
/// The provider-facing name of `desktop.read`.
pub const DESKTOP_READ: &str = ToolName::DesktopRead.as_str();

/// The typed tool surface (#430). A provider's JSON arguments are parsed into one of these at
/// the adapter boundary; an unknown name or a malformed argument is a tool error, never a
/// free-form command.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TweakieTool {
    /// Return the full cached item behind an evidence handle, re-fitted to the budget.
    Expand { handle: EvidenceHandle },
    /// Read the captured (or bound) window's accessibility tree and make its nodes addressable
    /// inside one snapshot. Read-only: no screenshot, pixel or focus read.
    DesktopSnapshot { scope: SnapshotScope },
    /// Read one node by a reference from the current snapshot. Read-only and bounded; an
    /// expired, ambiguous or missing reference is a note, never a positional guess.
    DesktopRead { reference: NodeRef },
    /// A call this run does not offer (or whose arguments did not parse). It is never executed:
    /// the dispatcher answers it with an error result the model can correct, and the original
    /// name and raw arguments are echoed back unchanged (#431).
    Unknown { name: String, input: String },
    // P6: Act { request: ActionRequest }
}

impl TweakieTool {
    /// The name this call travels under: the catalog name for a typed call, or the name the
    /// provider sent for a call that did not parse.
    pub fn name(&self) -> &str {
        match self {
            Self::Expand { .. } => CONTEXT_EXPAND,
            Self::DesktopSnapshot { .. } => DESKTOP_SNAPSHOT,
            Self::DesktopRead { .. } => DESKTOP_READ,
            Self::Unknown { name, .. } => name,
        }
    }
}

/// One tool call the model asked for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ToolCall {
    pub id: ToolCallId,
    pub tool: TweakieTool,
}

/// A tool's answer: the assembled, fenced bundle plus its own notes. `cached` says the result
/// came from the ask's evidence cache rather than a new capture.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    pub id: ToolCallId,
    pub bundle: ContextBundle,
    pub issues: Vec<Issue>,
    pub cached: bool,
}

impl ToolResult {
    /// A refused or failed call: no evidence, one note. The model may correct or finalize.
    pub fn failed(id: ToolCallId, issue: Issue) -> Self {
        Self {
            id,
            bundle: ContextBundle::default(),
            issues: vec![issue],
            cached: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_is_the_only_source_of_tool_names() {
        assert_eq!(ToolName::ALL.len(), 3);
        for name in ToolName::ALL {
            assert_eq!(ToolName::parse(name.as_str()), Some(name));
        }
        assert_eq!(ToolName::parse("web.search"), None);
        assert_eq!(CONTEXT_EXPAND, "context.expand");
        assert_eq!(DESKTOP_SNAPSHOT, "desktop.snapshot");
        assert_eq!(DESKTOP_READ, "desktop.read");
    }

    #[test]
    fn a_typed_call_echoes_its_catalog_name() {
        let expand = TweakieTool::Expand {
            handle: EvidenceHandle("h-1".into()),
        };
        assert_eq!(expand.name(), CONTEXT_EXPAND);
        assert_eq!(
            ToolName::parse(expand.name()),
            Some(ToolName::ContextExpand)
        );
        let snapshot = TweakieTool::DesktopSnapshot {
            scope: SnapshotScope::Foreground,
        };
        assert_eq!(snapshot.name(), DESKTOP_SNAPSHOT);
        let read = TweakieTool::DesktopRead {
            reference: NodeRef {
                snapshot: crate::SnapshotId("s-1".into()),
                node: crate::NodeId("n-1".into()),
            },
        };
        assert_eq!(read.name(), DESKTOP_READ);
        // An unparsed call keeps the provider's own name so the result can echo it.
        let unknown = TweakieTool::Unknown {
            name: "web.search".into(),
            input: "{}".into(),
        };
        assert_eq!(unknown.name(), "web.search");
    }
}
