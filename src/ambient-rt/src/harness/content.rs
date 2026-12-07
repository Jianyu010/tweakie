//! The model-facing content tools (W): `workspace.current`, `content.read` and `content.edit`.
//!
//! The names are part of the catalog from this build on, so the model sees one fixed six-tool
//! surface and no adapter invents its own. Their behavior arrives with the workspace readers:
//! until one is wired, each call is answered with an `Unsupported` note — never fabricated
//! content and never a silent success.

use common::Cancel;
use contracts::{Issue, IssueKind, SideEffect, ToolCall, ToolResult, TweakieTool};
use model_call::api::AgentToolSpec;

use crate::harness::tool_dispatch::ToolDispatchPort;

pub use contracts::{CONTENT_EDIT, CONTENT_READ, WORKSPACE_CURRENT};

/// The provider-facing declaration of `workspace.current`.
pub fn workspace_current_spec() -> AgentToolSpec {
    AgentToolSpec {
        name: WORKSPACE_CURRENT.into(),
        description: "Return the document or page this ask is working in: its kind and stable \
                      identity, whether it has unsaved changes, the current selection and caret \
                      as metadata (not text), and which actions it supports. Read-only: it \
                      reads no body text, changes no selection and takes no screen capture."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {}
        }),
        side_effect: SideEffect::ReadsUserState,
    }
}

/// The provider-facing declaration of `content.read`.
pub fn content_read_spec() -> AgentToolSpec {
    AgentToolSpec {
        name: CONTENT_READ.into(),
        description: "Read a bounded slice of the current workspace: the selection when no \
                      reference is given, otherwise the node a previous read returned. Returns \
                      nodes with an opaque ref, the actions each supports, a version and the \
                      channel used. Large targets are paged by cursor and truncated with a \
                      marker, never returned whole. Read-only."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "workspace": {
                    "type": "string",
                    "description": "The workspace id from workspace.current; omit for this ask's workspace."
                },
                "ref": {
                    "type": "string",
                    "description": "A node ref from an earlier read; omit to read the current selection."
                },
                "cursor": {
                    "type": "string",
                    "description": "The cursor from a truncated read, to continue it."
                }
            }
        }),
        side_effect: SideEffect::ReadsUserState,
    }
}

/// The provider-facing declaration of `content.edit`.
pub fn content_edit_spec() -> AgentToolSpec {
    AgentToolSpec {
        name: CONTENT_EDIT.into(),
        description: "Propose or apply a replacement or insertion in the current workspace. \
                      mode=propose returns a proposal id and a diff and changes nothing; \
                      mode=apply writes and must name the read it is based on, either as \
                      expected_version or as a proposal_id. An edit whose target changed since \
                      that read is refused instead of overwriting. A write may ask the user to \
                      authorize it."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "ref": {
                    "type": "string",
                    "description": "The node ref returned by content.read."
                },
                "op": { "type": "string", "enum": ["replace", "insert"] },
                "value": { "type": "string" },
                "mode": { "type": "string", "enum": ["propose", "apply"] },
                "expected_version": {
                    "type": "object",
                    "description": "The version returned beside the ref by content.read.",
                    "properties": {
                        "workspace_id": { "type": "string" },
                        "document_id": { "type": "string" },
                        "target_anchor": { "type": "string" },
                        "target_hash": { "type": "string" }
                    },
                    "required": ["workspace_id", "document_id", "target_anchor", "target_hash"]
                },
                "proposal_id": {
                    "type": "string",
                    "description": "A proposal id from an earlier mode=propose call."
                }
            },
            "required": ["ref", "op", "value", "mode"]
        }),
        side_effect: SideEffect::Mutates,
    }
}

/// The handlers for the three content tools. They own no adapter yet, so every call is answered
/// with `Unsupported`; the edit's own precondition is still checked first, so the model learns
/// the real reason its request cannot run.
pub struct ContentTools;

impl ToolDispatchPort for ContentTools {
    fn call(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult {
        if cancel.is_cancelled() {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Cancelled,
                    "the run was cancelled before the tool ran",
                ),
            );
        }
        if let TweakieTool::ContentEdit { request } = &call.tool
            && let Some(refusal) = request.refusal()
        {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(IssueKind::Failed, refusal.message()),
            );
        }
        let name = call.tool.name();
        ToolResult::failed(
            call.id.clone(),
            Issue::new(
                IssueKind::Unsupported,
                format!(
                    "`{name}` has no content adapter in this build; the desktop tools still \
                     read the captured window"
                ),
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use contracts::{ContentEditRequest, ContentRef, EditMode, EditOp, ToolCall, ToolCallId};

    use super::*;

    fn edit(request: ContentEditRequest) -> ToolCall {
        ToolCall {
            id: ToolCallId("call-1".into()),
            tool: TweakieTool::ContentEdit { request },
        }
    }

    fn apply_without_version() -> ContentEditRequest {
        ContentEditRequest {
            reference: ContentRef("r-1".into()),
            op: EditOp::Replace,
            value: "shorter".into(),
            mode: EditMode::Apply,
            expected_version: None,
            proposal_id: None,
        }
    }

    #[test]
    fn the_three_specs_carry_the_catalog_names_and_side_effects() {
        assert_eq!(workspace_current_spec().name, WORKSPACE_CURRENT);
        assert_eq!(content_read_spec().name, CONTENT_READ);
        assert_eq!(content_edit_spec().name, CONTENT_EDIT);
        assert_eq!(
            workspace_current_spec().side_effect,
            SideEffect::ReadsUserState
        );
        assert_eq!(content_read_spec().side_effect, SideEffect::ReadsUserState);
        assert_eq!(content_edit_spec().side_effect, SideEffect::Mutates);
        assert_eq!(
            content_edit_spec().input_schema["required"],
            serde_json::json!(["ref", "op", "value", "mode"])
        );
    }

    #[test]
    fn an_unwired_content_tool_answers_unsupported_instead_of_fabricating() {
        let call = ToolCall {
            id: ToolCallId("call-1".into()),
            tool: TweakieTool::WorkspaceCurrent,
        };
        let result = ContentTools.call(&call, &Cancel::default());
        assert_eq!(result.id, call.id);
        assert!(result.bundle.evidence.is_empty());
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(result.issues[0].message.contains("workspace.current"));
    }

    #[test]
    fn an_apply_without_a_prior_read_is_refused_before_the_adapter_note() {
        let result = ContentTools.call(&edit(apply_without_version()), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Failed);
        assert!(result.issues[0].message.contains("expected_version"));
    }

    #[test]
    fn a_cancelled_run_runs_no_content_tool() {
        let cancel = Cancel::default();
        cancel.cancel();
        let call = ToolCall {
            id: ToolCallId("call-1".into()),
            tool: TweakieTool::WorkspaceCurrent,
        };
        let result = ContentTools.call(&call, &cancel);
        assert_eq!(result.issues[0].kind, IssueKind::Cancelled);
    }
}
