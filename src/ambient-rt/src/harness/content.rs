//! The model-facing content tools (W): `workspace.current`, `content.read` and `content.edit`.
//!
//! The names are part of the catalog from this build on, so the model sees one fixed six-tool
//! surface and no adapter invents its own. `workspace.current` answers from the injected
//! metadata read and never renders body text; `content.read` answers from the injected bounded
//! read with the 2,000-token cap owned here. `content.edit` is still answered with an
//! `Unsupported` note — never fabricated content and never a silent success.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::SystemTime;

use common::tokens::text_tokens;
use common::{Cancel, one_line};
use contracts::{
    Budget, CaptureMethod, Confidence, ContentNode, ContentRef, ContentTarget, ContextBundle,
    Evidence, EvidenceContent, EvidenceHandle, Issue, IssueKind, Provenance, Redaction,
    RedactionStatus, SideEffect, Tier, ToolCall, ToolResult, Trust, TweakieTool, WorkspaceId,
    WorkspaceInfo,
};
use model_call::api::AgentToolSpec;

use crate::harness::tool_dispatch::ToolDispatchPort;

pub use contracts::{CONTENT_EDIT, CONTENT_READ, WORKSPACE_CURRENT};

/// The most tokens one `content.read` result may spend, header and text together.
pub const MAX_CONTENT_READ_TOKENS: u64 = 2_000;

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

/// One bounded-read request, exactly as the model asked it.
#[derive(Debug, Clone, PartialEq)]
pub struct ContentReadRequest {
    pub workspace: Option<WorkspaceId>,
    pub target: Option<ContentTarget>,
    pub reference: Option<ContentRef>,
    pub cursor: Option<String>,
}

/// What one bounded read returned: at most a few nodes whose whole text is already bounded by
/// the adapter, a cursor when the target continues, and whether a rule masked anything.
#[derive(Debug, Clone, PartialEq)]
pub struct ContentReadResult {
    pub nodes: Vec<ContentNode>,
    pub cursor: Option<String>,
    pub redacted: bool,
    /// `None` when the app could not report it.
    pub dirty: Option<bool>,
}

/// What `content.read` found.
#[derive(Debug, Clone, PartialEq)]
pub enum ContentRead {
    Nodes(ContentReadResult),
    Empty,
    NoDocument,
    NotWorkspace,
    Failed(Issue),
}

/// Reads one bounded slice of the ask's bound workspace. The adapter owns paging and the
/// per-node cap; the tool owns the token cap and the evidence wording.
pub trait ContentReadPort: Send + Sync {
    fn read(&self, request: &ContentReadRequest, cancel: &Cancel) -> ContentRead;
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
        description: "Read a bounded slice of the current workspace: the selection by default, \
                      otherwise the paragraph or page `target` names, or the node a previous \
                      read returned. Returns nodes with an opaque ref, the actions each supports, \
                      a version and the channel used. Large targets are paged by cursor and \
                      truncated with a marker, never returned whole. Read-only."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "workspace": {
                    "type": "string",
                    "description": "The workspace id from workspace.current; omit for this ask's workspace."
                },
                "target": {
                    "type": "string",
                    "enum": ["selection", "paragraph", "page"],
                    "description": "What to read when no ref or cursor is given: the selection (default), its paragraph, or the current page."
                },
                "ref": {
                    "type": "string",
                    "description": "A node ref from an earlier read; omit to read the selection or the target."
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

/// The handlers for the three content tools. `workspace.current` and `content.read` answer from
/// the injected reads; `content.edit` is still `Unsupported` until its adapter lands. The edit's
/// own precondition is checked first, so the model learns the real reason it cannot run.
pub struct ContentTools {
    workspace: Arc<dyn WorkspaceReadPort>,
    content: Arc<dyn ContentReadPort>,
}

impl ContentTools {
    pub fn new(workspace: Arc<dyn WorkspaceReadPort>, content: Arc<dyn ContentReadPort>) -> Self {
        Self { workspace, content }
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

    fn read(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult {
        let TweakieTool::ContentRead {
            workspace,
            target,
            reference,
            cursor,
        } = &call.tool
        else {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Failed,
                    "`content.read` was not the call that arrived",
                ),
            );
        };
        let request = ContentReadRequest {
            workspace: workspace.clone(),
            target: *target,
            reference: reference.clone(),
            cursor: cursor.clone(),
        };
        match self.content.read(&request, cancel) {
            ContentRead::Nodes(result) => {
                let (text, truncated) = content_block(&result);
                let redaction = if result.redacted {
                    Redaction {
                        status: RedactionStatus::Applied {
                            rule: common::redact::RULE.into(),
                        },
                    }
                } else {
                    Redaction {
                        status: RedactionStatus::None,
                    }
                };
                ToolResult {
                    id: call.id.clone(),
                    bundle: ContextBundle {
                        evidence: vec![Evidence {
                            handle: EvidenceHandle(format!(
                                "content:{}",
                                result
                                    .nodes
                                    .first()
                                    .map(|node| node.reference.0.as_str())
                                    .unwrap_or("empty")
                            )),
                            tier: Tier::Text,
                            content: EvidenceContent::Text(text),
                            provenance: Provenance {
                                tool: CONTENT_READ.into(),
                                source: result
                                    .nodes
                                    .first()
                                    .map(|node| node.version.document_id.0.clone()),
                                at: SystemTime::now(),
                                method: CaptureMethod::Adapter,
                                confidence: Confidence::High,
                            },
                            trust: Trust::Untrusted,
                            redaction,
                            cost: Budget::default(),
                            estimate_tokens: None,
                        }],
                        return_tail: None,
                    },
                    issues: truncated
                        .then(|| {
                            Issue::new(
                                IssueKind::Downgraded,
                                "the read was cut at its token limit; a node was dropped and no \
                                 cursor continues past it, so read a narrower target",
                            )
                        })
                        .into_iter()
                        .collect(),
                    cached: false,
                    action: None,
                }
            }
            ContentRead::Empty => ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    "the selection is empty; read a paragraph or the current page instead",
                ),
            ),
            ContentRead::NoDocument => ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    "the bound workspace has no open document",
                ),
            ),
            ContentRead::NotWorkspace => ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    "this ask was not captured over a document workspace; the desktop tools still \
                     read the captured window",
                ),
            ),
            ContentRead::Failed(issue) => ToolResult::failed(call.id.clone(), issue),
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
        match call.tool {
            TweakieTool::WorkspaceCurrent => return self.current(call, cancel),
            TweakieTool::ContentRead { .. } => return self.read(call, cancel),
            _ => {}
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

/// The text the model receives for one read: node metadata, then the node's text unchanged.
/// The text is untrusted document content and the assembler fences it; only the header fields
/// are one-lined. Nodes are added until the token cap, and the caller is told when one was cut.
fn content_block(result: &ContentReadResult) -> (String, bool) {
    let mut block = String::from("schema: tweakie.content-read/0.1\n");
    // The continuation only follows the last node shown; a node the cap drops has no cursor of
    // its own, and its position is not skippable — the model re-reads with the ref it sent.
    let mut suffix = String::new();
    if let Some(cursor) = &result.cursor {
        let _ = writeln!(suffix, "cursor: {}", one_line(cursor, MAX_FIELD_CHARS));
        suffix.push_str("more: yes\n");
    }
    let suffix_cost = text_tokens(&suffix);
    let mut spent = text_tokens(&block);
    let mut dropped = false;
    // The continuation line is dropped before the node it follows: a node that fits alone must
    // not vanish because the cursor tail does not fit beside it.
    let mut cursor_withheld = false;
    for node in &result.nodes {
        let mut part = String::new();
        let _ = writeln!(
            part,
            "workspace.id: {}",
            one_line(&node.version.workspace_id.0, MAX_FIELD_CHARS)
        );
        let _ = writeln!(
            part,
            "document.id: {}",
            one_line(&node.version.document_id.0, MAX_FIELD_CHARS)
        );
        let _ = writeln!(part, "kind: {}", node.kind.as_str());
        let _ = writeln!(
            part,
            "ref: {}",
            one_line(&node.reference.0, MAX_FIELD_CHARS)
        );
        let _ = writeln!(
            part,
            "anchor: {}",
            one_line(&node.version.target_anchor.0, MAX_FIELD_CHARS)
        );
        let _ = writeln!(
            part,
            "version.hash: {}",
            one_line(&node.version.target_hash.0, MAX_FIELD_CHARS)
        );
        let actions = node
            .actions
            .iter()
            .map(|action| action.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let _ = writeln!(part, "actions: {actions}");
        let _ = writeln!(part, "source: {}", node.source.as_str());
        let _ = writeln!(
            part,
            "document.dirty: {}",
            match result.dirty {
                Some(true) => "yes",
                Some(false) => "no",
                None => "unknown",
            }
        );
        let _ = writeln!(part, "freshness: live");
        let _ = writeln!(part, "text:");
        part.push_str(node.text.as_deref().unwrap_or("(empty)"));
        part.push('\n');
        let cost = text_tokens(&part);
        let after = spent.saturating_add(cost);
        if after > MAX_CONTENT_READ_TOKENS {
            dropped = true;
            break;
        }
        if !cursor_withheld && after.saturating_add(suffix_cost) > MAX_CONTENT_READ_TOKENS {
            cursor_withheld = true;
        }
        spent = after;
        block.push_str(&part);
    }
    if !dropped && !cursor_withheld {
        block.push_str(&suffix);
    }
    if cursor_withheld {
        block.push_str("more: withheld (token limit)\n");
    }
    if dropped {
        block.push_str("truncated: yes (token limit)\n");
    }
    (block, dropped)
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
    use std::sync::Mutex;

    use contracts::{
        ContentAction, ContentEditRequest, ContentKind, ContentRef, ContentSource, DocumentId,
        EditMode, EditOp, TargetAnchor, TargetHash, TargetVersion, ToolCall, ToolCallId,
        WorkspaceId, WorkspaceSelection,
    };

    use super::*;

    struct FakeWorkspace(WorkspaceRead);

    impl WorkspaceReadPort for FakeWorkspace {
        fn current(&self, _: &Cancel) -> WorkspaceRead {
            self.0.clone()
        }
    }

    struct FakeContent {
        read: ContentRead,
        seen: Mutex<Option<ContentReadRequest>>,
    }

    impl ContentReadPort for FakeContent {
        fn read(&self, request: &ContentReadRequest, _: &Cancel) -> ContentRead {
            *self.seen.lock().unwrap() = Some(request.clone());
            self.read.clone()
        }
    }

    fn content_tools(read: ContentRead) -> ContentTools {
        ContentTools::new(
            Arc::new(FakeWorkspace(WorkspaceRead::NotWorkspace)),
            Arc::new(FakeContent {
                read,
                seen: Mutex::new(None),
            }),
        )
    }

    fn tools(read: WorkspaceRead) -> ContentTools {
        ContentTools::new(
            Arc::new(FakeWorkspace(read)),
            Arc::new(FakeContent {
                read: ContentRead::NotWorkspace,
                seen: Mutex::new(None),
            }),
        )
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

    fn read_call(reference: Option<&str>, cursor: Option<&str>) -> ToolCall {
        ToolCall {
            id: ToolCallId("call-read".into()),
            tool: TweakieTool::ContentRead {
                target: None,
                workspace: None,
                reference: reference.map(|value| ContentRef(value.into())),
                cursor: cursor.map(str::to_owned),
            },
        }
    }

    fn node(text: &str) -> ContentNode {
        ContentNode {
            reference: ContentRef("word:ref:selection:120".into()),
            kind: ContentKind::TextRange,
            text: Some(text.into()),
            value: None,
            actions: vec![ContentAction::Read, ContentAction::Replace],
            version: TargetVersion {
                workspace_id: WorkspaceId("word".into()),
                document_id: DocumentId("C:/docs/report.docx".into()),
                target_anchor: TargetAnchor("text_range:120".into()),
                target_hash: TargetHash("sha1:raw".into()),
            },
            source: ContentSource::Com,
            revision: None,
            children: Vec::new(),
        }
    }

    #[test]
    fn a_bounded_read_is_answered_with_ref_anchor_and_text() {
        let call = read_call(Some("word:ref:selection:120"), None);
        let result = content_tools(ContentRead::Nodes(ContentReadResult {
            nodes: vec![node("hello world")],
            cursor: None,
            redacted: false,
            dirty: Some(true),
        }))
        .call(&call, &Cancel::default());
        assert_eq!(result.id, call.id);
        assert!(result.issues.is_empty());
        let evidence = &result.bundle.evidence[0];
        assert_eq!(evidence.tier, Tier::Text);
        assert_eq!(evidence.trust, Trust::Untrusted);
        assert_eq!(evidence.redaction.status, RedactionStatus::None);
        let text = evidence_text(&result);
        for expected in [
            "document.id: C:/docs/report.docx",
            "kind: text_range",
            "ref: word:ref:selection:120",
            "anchor: text_range:120",
            "version.hash: sha1:raw",
            "actions: read, replace",
            "source: com",
            "document.dirty: yes",
            "freshness: live",
            "hello world",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text:?}");
        }
        assert!(!text.contains("more: yes"));
    }

    #[test]
    fn a_cursor_and_a_redaction_are_reported() {
        let result = content_tools(ContentRead::Nodes(ContentReadResult {
            nodes: vec![node("masked")],
            cursor: Some("selection:1620".into()),
            redacted: true,
            dirty: None,
        }))
        .call(&read_call(None, None), &Cancel::default());
        assert_eq!(
            result.bundle.evidence[0].redaction.status,
            RedactionStatus::Applied {
                rule: common::redact::RULE.into()
            }
        );
        let text = evidence_text(&result);
        assert!(text.contains("cursor: selection:1620"));
        assert!(text.contains("more: yes"));
        assert!(text.contains("document.dirty: unknown"));
    }

    #[test]
    fn a_read_passes_the_ref_and_cursor_through_unchanged() {
        let port = Arc::new(FakeContent {
            read: ContentRead::Empty,
            seen: Mutex::new(None),
        });
        let tools = ContentTools::new(
            Arc::new(FakeWorkspace(WorkspaceRead::NotWorkspace)),
            port.clone(),
        );
        tools.call(
            &read_call(Some("word:ref:page:0"), Some("page:42")),
            &Cancel::default(),
        );
        assert_eq!(
            *port.seen.lock().unwrap(),
            Some(ContentReadRequest {
                workspace: None,
                target: None,
                reference: Some(ContentRef("word:ref:page:0".into())),
                cursor: Some("page:42".into()),
            })
        );
    }

    #[test]
    fn the_token_cap_drops_later_nodes_and_says_so() {
        let big = "中".repeat(1_400);
        let result = content_tools(ContentRead::Nodes(ContentReadResult {
            nodes: vec![node(&big), node(&big)],
            cursor: Some("selection:1620".into()),
            redacted: false,
            dirty: None,
        }))
        .call(&read_call(None, None), &Cancel::default());
        let text = evidence_text(&result);
        assert_eq!(text.matches("kind: text_range").count(), 1);
        assert!(text.contains("truncated: yes (token limit)"));
        // The adapter's cursor continues past the dropped node, so it is withheld.
        assert!(!text.contains("more: yes"));
        assert_eq!(result.issues[0].kind, IssueKind::Downgraded);
    }

    #[test]
    fn a_node_that_fits_without_the_cursor_is_still_shown() {
        // Size the body from an empty node's block, so the difference is exactly the CJK text.
        let bare = content_tools(ContentRead::Nodes(ContentReadResult {
            nodes: vec![node("")],
            cursor: None,
            redacted: false,
            dirty: None,
        }))
        .call(&read_call(None, None), &Cancel::default());
        let baseline = text_tokens(&evidence_text(&bare));
        let cursor = "c".repeat(200);
        let suffix_cost = text_tokens(&format!("cursor: {cursor}\nmore: yes\n"));
        assert!(suffix_cost > 1);
        let fits = MAX_CONTENT_READ_TOKENS - baseline - 1;
        assert!(fits > 100, "the test needs room under the cap");
        let result = content_tools(ContentRead::Nodes(ContentReadResult {
            nodes: vec![node(&"中".repeat(fits as usize))],
            cursor: Some(cursor),
            redacted: false,
            dirty: None,
        }))
        .call(&read_call(None, None), &Cancel::default());
        let text = evidence_text(&result);
        assert_eq!(text.matches("kind: text_range").count(), 1);
        assert!(text.contains("more: withheld (token limit)"));
        assert!(!text.contains("truncated: yes"));
        assert!(result.issues.is_empty());
    }

    #[test]
    fn an_empty_selection_and_absent_workspace_are_notes_not_content() {
        for read in [
            ContentRead::Empty,
            ContentRead::NoDocument,
            ContentRead::NotWorkspace,
        ] {
            let result = content_tools(read).call(&read_call(None, None), &Cancel::default());
            assert!(result.bundle.evidence.is_empty());
            assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
            assert!(!result.issues[0].message.is_empty());
        }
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
