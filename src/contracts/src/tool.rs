use serde::{Deserialize, Serialize};

use crate::Tier;
use crate::{
    ActMode, ActionRequest, ActionSummary, ContentEditRequest, ContentRef, ContentTarget,
    ContextBundle, Issue, NodeRef, WorkspaceId,
};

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

/// Every tool name Tweakie offers the model, in one catalog (#430, #431). The provider
/// declaration, the parse, the echo, the dispatcher and the policy all read names from here, so
/// no layer keeps its own copy. v1 offers seven (R2): three content tools over the bound
/// workspace and four desktop tools as the CUA fallback. The old `context.*` tools and the bare
/// `act` name are gone; there is no second spelling for any tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ToolName {
    /// The workspace this ask is bound to: identity, attention and capabilities.
    WorkspaceCurrent,
    /// A bounded read of the bound workspace, from an optional ref or cursor.
    ContentRead,
    /// A proposal or an apply of a replacement or insertion in the bound workspace.
    ContentEdit,
    DesktopSnapshot,
    DesktopRead,
    /// The bound app's top-level windows: identity, title, existence and foreground flag.
    DesktopWindows,
    /// The one desktop write tool: an action on the captured window, behind Guard.
    DesktopAct,
}

impl ToolName {
    /// Every name this build offers, in declaration order.
    pub const ALL: [Self; 7] = [
        Self::WorkspaceCurrent,
        Self::ContentRead,
        Self::ContentEdit,
        Self::DesktopSnapshot,
        Self::DesktopRead,
        Self::DesktopWindows,
        Self::DesktopAct,
    ];

    /// The name a provider sees on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorkspaceCurrent => "workspace.current",
            Self::ContentRead => "content.read",
            Self::ContentEdit => "content.edit",
            Self::DesktopSnapshot => "desktop.snapshot",
            Self::DesktopRead => "desktop.read",
            Self::DesktopWindows => "desktop.windows",
            Self::DesktopAct => "desktop.act",
        }
    }

    /// The catalog entry for a provider-supplied name, if Tweakie offers it.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|tool| tool.as_str() == name)
    }
}

/// The provider-facing name of `workspace.current`.
pub const WORKSPACE_CURRENT: &str = ToolName::WorkspaceCurrent.as_str();
/// The provider-facing name of `content.read`.
pub const CONTENT_READ: &str = ToolName::ContentRead.as_str();
/// The provider-facing name of `content.edit`.
pub const CONTENT_EDIT: &str = ToolName::ContentEdit.as_str();
/// The provider-facing name of `desktop.snapshot`.
pub const DESKTOP_SNAPSHOT: &str = ToolName::DesktopSnapshot.as_str();
/// The provider-facing name of `desktop.read`.
pub const DESKTOP_READ: &str = ToolName::DesktopRead.as_str();
/// The provider-facing name of `desktop.windows`.
pub const DESKTOP_WINDOWS: &str = ToolName::DesktopWindows.as_str();
/// The provider-facing name of `desktop.act`.
pub const DESKTOP_ACT: &str = ToolName::DesktopAct.as_str();

/// The typed tool surface (#430). A provider's JSON arguments are parsed into one of these at
/// the adapter boundary; an unknown name or a malformed argument is a tool error, never a
/// free-form command. `desktop.act`'s JSON arguments have no `Eq`/`Hash`, so neither does the
/// surface.
#[derive(Debug, Clone, PartialEq)]
pub enum TweakieTool {
    /// The bound workspace's identity, attention and capabilities. Read-only.
    WorkspaceCurrent,
    /// Read the bound workspace from a target, a ref or a cursor. Read-only and bounded; a
    /// missing adapter is `Unsupported`, never fabricated content.
    ContentRead {
        workspace: Option<WorkspaceId>,
        /// The part to read when no ref or cursor names one; the selection by default.
        target: Option<ContentTarget>,
        /// A spreadsheet rectangle in A1 notation, used with the range target.
        range: Option<String>,
        /// The node to read, as returned by an earlier read. Opaque.
        reference: Option<ContentRef>,
        cursor: Option<String>,
    },
    /// Propose or apply an edit to one node. A proposal has no external effect; an apply names
    /// the read it is based on and is gated by Guard in a later step.
    ContentEdit { request: ContentEditRequest },
    /// Read the captured (or bound) window's accessibility tree and make its nodes addressable
    /// inside one snapshot. Read-only: no screenshot, pixel or focus read. A background read
    /// reads the bound window while another window may be in front; it needs a bound window.
    DesktopSnapshot {
        scope: SnapshotScope,
        background: bool,
    },
    /// Read one node by a reference from the current snapshot. Read-only and bounded; an
    /// expired, ambiguous or missing reference is a note, never a positional guess. Background
    /// reads the bound window without the foreground rule.
    DesktopRead {
        reference: NodeRef,
        background: bool,
    },
    /// List the bound app's top-level windows. Read-only: it names each window, whether it
    /// still exists and whether it is in front, and never raises, focuses or screenshots one.
    DesktopWindows,
    /// Act on the captured window through the quiet accessibility engine, behind Guard (P6).
    /// The model names a verb, a target and explicitly the mode; it never names an engine or
    /// confirms its own action.
    DesktopAct {
        request: ActionRequest,
        mode: ActMode,
    },
    /// A bounded batch of semantic actions under one confirmation card. Every step runs through
    /// the same Guard and audit path a single action does; the first failure stops the rest.
    /// One mode covers the whole batch.
    DesktopActBatch {
        steps: Vec<ActionRequest>,
        mode: ActMode,
    },
    /// A call this run does not offer (or whose arguments did not parse). It is never executed:
    /// the dispatcher answers it with an error result the model can correct, and the original
    /// name and raw arguments are echoed back unchanged (#431). `problem` is the specific reason
    /// the call did not parse, so the result can name the field to correct.
    Unknown {
        name: String,
        input: String,
        problem: String,
    },
}

impl TweakieTool {
    /// The name this call travels under: the catalog name for a typed call, or the name the
    /// provider sent for a call that did not parse.
    pub fn name(&self) -> &str {
        match self {
            Self::WorkspaceCurrent => WORKSPACE_CURRENT,
            Self::ContentRead { .. } => CONTENT_READ,
            Self::ContentEdit { .. } => CONTENT_EDIT,
            Self::DesktopSnapshot { .. } => DESKTOP_SNAPSHOT,
            Self::DesktopRead { .. } => DESKTOP_READ,
            Self::DesktopWindows => DESKTOP_WINDOWS,
            Self::DesktopAct { .. } | Self::DesktopActBatch { .. } => DESKTOP_ACT,
            Self::Unknown { name, .. } => name,
        }
    }
}

/// One tool call the model asked for.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub id: ToolCallId,
    pub tool: TweakieTool,
}

/// A tool's answer: the assembled, fenced bundle plus its own notes. `cached` says the result
/// came from the ask's evidence cache rather than a new capture. A `desktop.act` call also
/// carries the ticket-free [`ActionSummary`]; the full report and its ticket stay on the UI side.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    pub id: ToolCallId,
    pub bundle: ContextBundle,
    pub issues: Vec<Issue>,
    pub cached: bool,
    pub action: Option<ActionSummary>,
}

impl ToolResult {
    /// A refused or failed call: no evidence, one note. The model may correct or finalize.
    pub fn failed(id: ToolCallId, issue: Issue) -> Self {
        Self {
            id,
            bundle: ContextBundle::default(),
            issues: vec![issue],
            cached: false,
            action: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_is_the_only_source_of_tool_names() {
        assert_eq!(ToolName::ALL.len(), 7);
        for name in ToolName::ALL {
            assert_eq!(ToolName::parse(name.as_str()), Some(name));
        }
        assert_eq!(
            ToolName::ALL.map(ToolName::as_str),
            [
                "workspace.current",
                "content.read",
                "content.edit",
                "desktop.snapshot",
                "desktop.read",
                "desktop.windows",
                "desktop.act",
            ]
        );
        // The old names are gone, not aliased: one tool, one spelling.
        for retired in ["act", "context.expand", "context.hunt", "web.search"] {
            assert_eq!(ToolName::parse(retired), None, "{retired} is not offered");
        }
        assert_eq!(WORKSPACE_CURRENT, "workspace.current");
        assert_eq!(CONTENT_READ, "content.read");
        assert_eq!(CONTENT_EDIT, "content.edit");
        assert_eq!(DESKTOP_SNAPSHOT, "desktop.snapshot");
        assert_eq!(DESKTOP_READ, "desktop.read");
        assert_eq!(DESKTOP_WINDOWS, "desktop.windows");
        assert_eq!(DESKTOP_ACT, "desktop.act");
    }

    #[test]
    fn a_typed_call_echoes_its_catalog_name() {
        let current = TweakieTool::WorkspaceCurrent;
        assert_eq!(current.name(), WORKSPACE_CURRENT);
        let read = TweakieTool::ContentRead {
            target: None,
            range: None,
            workspace: None,
            reference: Some(ContentRef("r-1".into())),
            cursor: None,
        };
        assert_eq!(read.name(), CONTENT_READ);
        assert_eq!(ToolName::parse(read.name()), Some(ToolName::ContentRead));
        let snapshot = TweakieTool::DesktopSnapshot {
            scope: SnapshotScope::Foreground,
            background: false,
        };
        assert_eq!(snapshot.name(), DESKTOP_SNAPSHOT);
        let node = TweakieTool::DesktopRead {
            reference: NodeRef {
                snapshot: crate::SnapshotId("s-1".into()),
                node: crate::NodeId("n-1".into()),
            },
            background: false,
        };
        assert_eq!(node.name(), DESKTOP_READ);
        let act = TweakieTool::DesktopAct {
            request: crate::ActionRequest {
                verb: "invoke".into(),
                target: None,
                args: serde_json::json!({}),
            },
            mode: crate::ActMode::Inline,
        };
        assert_eq!(act.name(), DESKTOP_ACT);
        // An unparsed call keeps the provider's own name so the result can echo it.
        let unknown = TweakieTool::Unknown {
            name: "web.search".into(),
            input: "{}".into(),
            problem: "not offered".into(),
        };
        assert_eq!(unknown.name(), "web.search");
    }
}
