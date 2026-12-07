//! The model-facing content tools (W): `workspace.current`, `content.read` and `content.edit`.
//!
//! The names are part of the catalog from this build on, so the model sees one fixed six-tool
//! surface and no adapter invents its own. `workspace.current` answers from the injected
//! metadata read and never renders body text; `content.read` and `content.edit` are still
//! answered with an `Unsupported` note — never fabricated content and never a silent success.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::SystemTime;

use common::{Cancel, one_line};
use contracts::{
    Budget, CaptureMethod, Confidence, ContextBundle, Evidence, EvidenceContent, EvidenceHandle,
    Issue, IssueKind, Provenance, Redaction, RedactionStatus, SideEffect, Tier, ToolCall,
    ToolResult, Trust, TweakieTool, WorkspaceInfo,
};
use model_call::api::AgentToolSpec;

use crate::harness::tool_dispatch::ToolDispatchPort;

pub use contracts::{CONTENT_EDIT, CONTENT_READ, WORKSPACE_CURRENT};

/// What `workspace.current` found. An absent workspace or document is an ordinary answer; only
/// an unreadable app is an error.
#[derive(Debug, Clone, PartialEq)]
pub enum WorkspaceRead {
    Found(WorkspaceInfo),
    NoDocument,
    NotWorkspace,
    Failed(Issue),
}

/// Reads the ask's bound workspace metadata for `workspace.current`. The live adapter implements
/// this beside the capture; the tools themselves read no body text.
pub trait WorkspaceReadPort: Send + Sync {
    fn current(&self, cancel: &Cancel) -> WorkspaceRead;
}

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

/// The handlers for the three content tools. `workspace.current` answers from the injected
/// metadata read; the other two are still `Unsupported`. The edit's own precondition is checked
/// first, so the model learns the real reason its request cannot run.
pub struct ContentTools {
    workspace: Arc<dyn WorkspaceReadPort>,
}

impl ContentTools {
    pub fn new(workspace: Arc<dyn WorkspaceReadPort>) -> Self {
        Self { workspace }
    }

    fn current(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult {
        match self.workspace.current(cancel) {
            WorkspaceRead::Found(info) => ToolResult {
                id: call.id.clone(),
                bundle: ContextBundle {
                    evidence: vec![workspace_evidence(&info)],
                    return_tail: None,
                },
                issues: Vec::new(),
                cached: false,
                action: None,
            },
            WorkspaceRead::NoDocument => ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    "the bound workspace has no open document; the desktop tools still read \
                     the captured window",
                ),
            ),
            WorkspaceRead::NotWorkspace => ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    "this ask was not captured over a document workspace; the desktop tools \
                     still read the captured window",
                ),
            ),
            WorkspaceRead::Failed(issue) => ToolResult::failed(call.id.clone(), issue),
        }
    }
}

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
        if matches!(call.tool, TweakieTool::WorkspaceCurrent) {
            return self.current(call, cancel);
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

/// A field value may not forge a second line or flood the context.
const MAX_FIELD_CHARS: usize = 512;

fn field(text: &mut String, name: &str, value: &str) {
    let _ = writeln!(text, "{name}: {}", one_line(value, MAX_FIELD_CHARS));
}

/// The metadata block the model receives: identity and capabilities, never body text.
fn workspace_evidence(info: &WorkspaceInfo) -> Evidence {
    let mut text = String::from("schema: tweakie.workspace-current/0.1\n");
    field(&mut text, "workspace.id", &info.workspace_id.0);
    field(&mut text, "document.id", &info.document_id.0);
    field(&mut text, "document.kind", info.kind.as_str());
    if let Some(label) = &info.label {
        field(&mut text, "document.label", label);
    }
    field(
        &mut text,
        "document.dirty",
        match info.dirty {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        },
    );
    field(
        &mut text,
        "document.secure",
        if info.secure { "yes" } else { "no" },
    );
    if let Some(selection) = &info.selection {
        field(&mut text, "selection.start", &selection.start.to_string());
        field(&mut text, "selection.end", &selection.end.to_string());
        field(&mut text, "selection.caret", &selection.caret.to_string());
    }
    let actions = info
        .actions
        .iter()
        .map(|action| action.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    field(&mut text, "actions", &actions);
    field(&mut text, "source", info.source.as_str());
    Evidence {
        handle: EvidenceHandle(format!("workspace:{}", info.document_id.0)),
        tier: Tier::Text,
        content: EvidenceContent::Text(text),
        provenance: Provenance {
            tool: WORKSPACE_CURRENT.into(),
            source: Some(info.document_id.0.clone()),
            at: SystemTime::now(),
            method: CaptureMethod::Adapter,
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

#[cfg(test)]
mod tests {
    use contracts::{
        ContentAction, ContentEditRequest, ContentKind, ContentRef, ContentSource, DocumentId,
        EditMode, EditOp, ToolCall, ToolCallId, WorkspaceId, WorkspaceSelection,
    };

    use super::*;

    struct FakeWorkspace(WorkspaceRead);

    impl WorkspaceReadPort for FakeWorkspace {
        fn current(&self, _: &Cancel) -> WorkspaceRead {
            self.0.clone()
        }
    }

    fn tools(read: WorkspaceRead) -> ContentTools {
        ContentTools::new(Arc::new(FakeWorkspace(read)))
    }

    fn workspace_current() -> ToolCall {
        ToolCall {
            id: ToolCallId("call-1".into()),
            tool: TweakieTool::WorkspaceCurrent,
        }
    }

    fn info(label: &str) -> WorkspaceInfo {
        WorkspaceInfo {
            workspace_id: WorkspaceId("word".into()),
            document_id: DocumentId("C:/docs/report.docx".into()),
            kind: ContentKind::Document,
            label: Some(label.into()),
            dirty: Some(true),
            secure: false,
            selection: Some(WorkspaceSelection {
                start: 120,
                end: 125,
                caret: 125,
            }),
            actions: vec![ContentAction::Read, ContentAction::Replace],
            source: ContentSource::Com,
        }
    }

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

    fn evidence_text(result: &ToolResult) -> String {
        match &result.bundle.evidence[0].content {
            EvidenceContent::Text(text) => text.clone(),
            other => panic!("workspace.current must answer with text, got {other:?}"),
        }
    }

    #[test]
    fn a_found_workspace_is_answered_as_metadata_only() {
        let call = workspace_current();
        let result =
            tools(WorkspaceRead::Found(info("report.docx"))).call(&call, &Cancel::default());
        assert_eq!(result.id, call.id);
        assert!(result.issues.is_empty());
        let evidence = &result.bundle.evidence[0];
        assert_eq!(evidence.tier, Tier::Text);
        assert_eq!(evidence.trust, Trust::Untrusted);
        let text = evidence_text(&result);
        for expected in [
            "workspace.id: word",
            "document.id: C:/docs/report.docx",
            "document.kind: document",
            "document.label: report.docx",
            "document.dirty: yes",
            "document.secure: no",
            "selection.start: 120",
            "selection.end: 125",
            "selection.caret: 125",
            "actions: read, replace",
            "source: com",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text:?}");
        }
    }

    #[test]
    fn a_workspace_field_stays_on_one_bounded_line() {
        let mut hostile = info(&format!("{}\nworkspace.id: forged", "x".repeat(2_000)));
        hostile.dirty = None;
        let text = evidence_text(
            &tools(WorkspaceRead::Found(hostile)).call(&workspace_current(), &Cancel::default()),
        );
        let label = text
            .lines()
            .find(|line| line.starts_with("document.label: "))
            .expect("the label line is present");
        assert!(!label.contains('\n'));
        // The field keeps at most MAX_FIELD_CHARS characters, plus the cut marker.
        assert!(label.chars().count() <= "document.label: ".len() + MAX_FIELD_CHARS + 1);
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("workspace.id: "))
                .count(),
            1
        );
        assert!(text.contains("document.dirty: unknown"));
    }

    #[test]
    fn an_absent_workspace_or_document_is_an_ordinary_answer() {
        for read in [WorkspaceRead::NoDocument, WorkspaceRead::NotWorkspace] {
            let result = tools(read).call(&workspace_current(), &Cancel::default());
            assert!(result.bundle.evidence.is_empty());
            assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
            assert!(!result.issues[0].message.is_empty());
        }
    }

    #[test]
    fn an_unreadable_workspace_keeps_its_issue() {
        let result = tools(WorkspaceRead::Failed(Issue::new(
            IssueKind::Failed,
            "Word is busy",
        )))
        .call(&workspace_current(), &Cancel::default());
        assert_eq!(result.issues[0].message, "Word is busy");
    }

    #[test]
    fn an_unwired_content_tool_answers_unsupported_instead_of_fabricating() {
        let call = ToolCall {
            id: ToolCallId("call-2".into()),
            tool: TweakieTool::ContentRead {
                workspace: None,
                reference: None,
                cursor: None,
            },
        };
        let result =
            tools(WorkspaceRead::Found(info("report.docx"))).call(&call, &Cancel::default());
        assert!(result.bundle.evidence.is_empty());
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(result.issues[0].message.contains("content.read"));
    }

    #[test]
    fn an_apply_without_a_prior_read_is_refused_before_the_adapter_note() {
        let result = tools(WorkspaceRead::NotWorkspace)
            .call(&edit(apply_without_version()), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Failed);
        assert!(result.issues[0].message.contains("expected_version"));
    }

    #[test]
    fn a_cancelled_run_runs_no_content_tool() {
        let cancel = Cancel::default();
        cancel.cancel();
        let result =
            tools(WorkspaceRead::Found(info("report.docx"))).call(&workspace_current(), &cancel);
        assert_eq!(result.issues[0].kind, IssueKind::Cancelled);
    }
}
