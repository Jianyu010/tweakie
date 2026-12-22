//! The model-facing content tools (W): `workspace.current`, `content.read` and `content.edit`.
//!
//! The names are part of the catalog from this build on, so the model sees one fixed six-tool
//! surface and no adapter invents its own. `workspace.current` answers from the injected
//! metadata read and never renders body text; `content.read` answers from the injected bounded
//! read with the 2,000-token cap owned here. `content.edit(mode=propose)` re-reads the target,
//! checks the version the model saw and holds a bounded proposal in this run. `mode=apply`
//! resolves a proposal id or the ref the model passed, then hands the edit to the injected
//! write port, which checks the target against the read it issued for that ref, relocates by
//! text when offsets moved, writes one range and returns the new version. A target whose text
//! changed is `NotDone`/`Conflict`, never overwritten — no fabricated content and no silent
//! success.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use common::tokens::text_tokens;
use common::{Cancel, one_line};
use contracts::{
    ActionEffects, ActionSummary, Budget, CaptureMethod, Confidence, ContentEditRequest,
    ContentKind, ContentNode, ContentRef, ContentSource, ContentTarget, ContextBundle, EditMode,
    EditOp, Evidence, EvidenceContent, EvidenceHandle, InsertPosition, Issue, IssueKind,
    Provenance, Redaction, RedactionStatus, SideEffect, TargetVersion, Tier, ToolCall, ToolResult,
    Trust, TweakieTool, WorkspaceId, WorkspaceInfo,
};
use model_call::api::AgentToolSpec;

use crate::harness::tool_dispatch::ToolDispatchPort;
use crate::tool_eval::{CallNote, ToolOutcome};

pub use contracts::{CONTENT_EDIT, CONTENT_READ, WORKSPACE_CURRENT};

/// The most tokens one `content.read` result may spend, header and text together.
pub const MAX_CONTENT_READ_TOKENS: u64 = 2_000;

/// How long a proposal stays usable before the runtime drops it.
pub const PROPOSAL_TTL: Duration = Duration::from_secs(10 * 60);

/// The most proposals one run holds; the oldest makes room for a new one.
pub const MAX_PROPOSALS: usize = 32;

/// The most characters of removed and added text one proposal receipt carries.
pub const MAX_DIFF_CHARS: usize = 2_000;

/// The most characters one held proposal may carry. The receipt trims its diff, but the stored
/// value is what an apply would write, so it is capped here rather than left to the model.
pub const MAX_PROPOSAL_CHARS: usize = 4_000;

/// What `workspace.current` found. An absent workspace or document is an ordinary answer; only
/// an unreadable app is an error. `Found` carries the adapter's non-fatal notes so a partial
/// read reaches the model beside the metadata it degraded.
#[derive(Debug, Clone, PartialEq)]
pub enum WorkspaceRead {
    Found {
        info: WorkspaceInfo,
        issues: Vec<Issue>,
    },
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
    /// A spreadsheet rectangle in A1 notation, used with the range target.
    pub range: Option<String>,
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

/// One apply the runtime resolved. The ref names the read it came from; the write port checks
/// freshness against the read it issued for that ref. `expected_version` is informational only
/// (the proposal's version, or the model's echo when it sent one).
#[derive(Debug, Clone, PartialEq)]
pub struct ContentApplyRequest {
    pub reference: ContentRef,
    pub op: EditOp,
    pub value: String,
    /// For `insert`: before (default) or after the referenced slice.
    pub position: InsertPosition,
    pub expected_version: Option<TargetVersion>,
}

/// What a write left around the edit. Measured, not assumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentApplyEffects {
    pub focus_changed: bool,
    /// Whether the app reported its selection after the write.
    pub selection_known: bool,
    pub selection_start: u32,
    pub selection_end: u32,
}

/// One applied edit, with nothing that shows document text.
#[derive(Debug, Clone, PartialEq)]
pub struct ContentApplied {
    pub reference: ContentRef,
    /// The new version, when a fresh read after the write could supply it. The previous version
    /// is stale from this moment on.
    pub version: Option<TargetVersion>,
    pub source: ContentSource,
    /// The mechanism the port applied through, shown to the user ("word-range", "excel-typing").
    pub rung: String,
    /// Whether the adapter proved the replacement landed, not merely that a write ran.
    pub verified: bool,
    /// Whether the write is one undo step. Word exposes no record id; the closed record is the
    /// evidence a single Ctrl+Z takes the whole edit back. An Excel typed entry is one native
    /// edit in the app's undo history for the same reason.
    pub undo_record_closed: bool,
    pub effects: ContentApplyEffects,
}

/// What one apply found.
#[derive(Debug, Clone, PartialEq)]
pub enum ContentApply {
    Applied(ContentApplied),
    /// The target moved or changed since it was read; nothing is claimed as written. Kept apart
    /// from other refusals so the evaluation does not count every refusal as a conflict.
    Conflict(Issue),
    /// The edit was refused or failed; nothing is claimed as written.
    NotDone(Issue),
    /// The edit needs the user's authorization; nothing was read or written. The harness keeps
    /// the resolved request for the panel, and the model is told the write is waiting.
    NeedsAuthorization {
        app: String,
    },
    NotWorkspace,
}

impl ContentApply {
    /// How the evaluation counts this apply. A target change is its own outcome, so a refusal
    /// for another reason never reads as a conflict and an Unsupported refusal stays explicit.
    pub fn outcome(&self) -> ToolOutcome {
        match self {
            Self::Applied(_) => ToolOutcome::Ok,
            Self::Conflict(_) => ToolOutcome::Conflict,
            // A real authorization card is the `NeedsAuthorization` variant below; every other
            // write-port refusal (a foreground/idle or confirmation refusal, an uneditable
            // target) is a write that was not done, not a hard failure.
            Self::NotDone(issue) => match issue.kind {
                IssueKind::Unsupported => ToolOutcome::Unsupported,
                _ => ToolOutcome::NotDone,
            },
            Self::NeedsAuthorization { .. } => ToolOutcome::NeedsAuthorization,
            Self::NotWorkspace => ToolOutcome::Unsupported,
        }
    }
}

/// The one content write waiting for the user's authorization, for the panel only. It carries
/// the resolved request, so the click runs exactly the write the model asked for, and it never
/// enters a `ToolResult`, an `AgentMessage`, history or provider serialization.
#[derive(Debug, Clone, PartialEq)]
pub struct ContentOffer {
    pub request: ContentApplyRequest,
    pub app: String,
}

/// Writes one edit a read named. The adapter maps the opaque ref to its own offsets, re-reads
/// the target and compares the version before writing; the tool owns only the request shape and
/// the receipt wording.
pub trait ContentWritePort: Send + Sync {
    fn apply(&self, request: &ContentApplyRequest, cancel: &Cancel) -> ContentApply;

    /// Runs a write the user just authorized with a click on the card. The click is the
    /// consent, so the port may skip checks that exist to refuse a write behind the user's back;
    /// every check that proves the target still matches the read stays.
    fn apply_authorized(&self, request: &ContentApplyRequest, cancel: &Cancel) -> ContentApply {
        self.apply(request, cancel)
    }
}

/// One proposal the run holds: the target it was made against, the op and the full value. A
/// proposal writes nothing; an apply (a later build) consumes it.
#[derive(Debug, Clone, PartialEq)]
struct Proposal {
    id: String,
    reference: ContentRef,
    op: EditOp,
    value: String,
    position: InsertPosition,
    version: TargetVersion,
    /// Monotonic, so a wall-clock step cannot expire a fresh proposal or keep an old one.
    created_at: Instant,
}

/// The run's proposals, pruned by age and bounded in count so a model cannot grow them without
/// limit.
#[derive(Debug)]
struct ProposalStore {
    next: u64,
    entries: VecDeque<Proposal>,
}

impl ProposalStore {
    fn new() -> Self {
        Self {
            next: 0,
            entries: VecDeque::new(),
        }
    }

    /// Drop expired proposals and any held proposal for the same target, then return a fresh id
    /// for the new one: a target has at most one live proposal, so a superseded one cannot be
    /// applied against a target the newer proposal was built from.
    fn insert(
        &mut self,
        reference: ContentRef,
        op: EditOp,
        value: String,
        position: InsertPosition,
        version: TargetVersion,
        now: Instant,
    ) -> String {
        self.prune(now);
        // The ref names the read target, so one cell read through a selection and through the
        // used region has two refs. Comparing the version's document and anchor instead keeps
        // one live proposal per cell.
        self.entries
            .retain(|proposal| !same_cell(&proposal.version, &version));
        while self.entries.len() >= MAX_PROPOSALS {
            self.entries.pop_front();
        }
        self.next += 1;
        let id = format!("proposal-{}", self.next);
        self.entries.push_back(Proposal {
            id: id.clone(),
            reference,
            op,
            value,
            position,
            version,
            created_at: now,
        });
        id
    }

    /// The proposal an apply validates against, read without spending it: a refused write must
    /// leave it held so the model can fix its request and retry the same id.
    fn peek(&mut self, id: &str, now: Instant) -> Option<Proposal> {
        self.prune(now);
        self.entries
            .iter()
            .find(|proposal| proposal.id == id)
            .cloned()
    }

    /// Spend a proposal once its write landed. One spend, so a second apply cannot replay the
    /// same id.
    fn take(&mut self, id: &str, now: Instant) -> Option<Proposal> {
        self.prune(now);
        let at = self.entries.iter().position(|proposal| proposal.id == id)?;
        self.entries.remove(at)
    }

    /// Drop every proposal for a cell that has just been written: their versions are stale,
    /// whichever read target produced the ref.
    fn invalidate(&mut self, version: &TargetVersion) {
        self.entries
            .retain(|proposal| !same_cell(&proposal.version, version));
    }

    /// Drop every proposal built on a ref that has just been written.
    fn invalidate_reference(&mut self, reference: &ContentRef) {
        self.entries
            .retain(|proposal| &proposal.reference != reference);
    }

    fn prune(&mut self, now: Instant) {
        self.entries
            .retain(|proposal| now.saturating_duration_since(proposal.created_at) < PROPOSAL_TTL);
    }
}

/// The physical cell a version names, independent of the target it was read through.
fn same_cell(left: &TargetVersion, right: &TargetVersion) -> bool {
    left.workspace_id == right.workspace_id
        && left.document_id == right.document_id
        && left.target_anchor == right.target_anchor
}

/// Reads one bounded slice of the ask's bound workspace. The adapter owns paging and the
/// per-node cap; the tool owns the token cap and the evidence wording.
pub trait ContentReadPort: Send + Sync {
    fn read(&self, request: &ContentReadRequest, cancel: &Cancel) -> ContentRead;

    /// A validation read backs an internal check (such as building a proposal diff) and must not
    /// refresh the refs or hashes a model-facing read issued. Defaults to [`Self::read`].
    fn validate(&self, request: &ContentReadRequest, cancel: &Cancel) -> ContentRead {
        self.read(request, cancel)
    }
}

/// The provider-facing declaration of `workspace.current`.
pub fn workspace_current_spec() -> AgentToolSpec {
    AgentToolSpec {
        name: WORKSPACE_CURRENT.into(),
        description: "Return metadata about the document or page this ask is working in: its \
                      kind and stable identity, whether it has unsaved changes, the current \
                      location inside it (such as a spreadsheet sheet), the selection and caret \
                      as metadata (not text), and which actions it supports. Optional: \
                      content.read and content.edit address the bound workspace directly. \
                      Read-only: it reads no body text, changes no selection and takes no \
                      screen capture."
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
        description: "Read a bounded slice of the bound document workspace: the selection by \
                      default (an empty selection falls back to the current page), or the \
                      paragraph, page, spreadsheet region or spreadsheet range (with `range`) \
                      `target` names, or the node a previous read returned by `ref`. Returns \
                      nodes with an opaque ref, the actions each supports, a version and the \
                      channel used; pass the ref unchanged into content.edit to edit that \
                      node. A paragraph may be empty when the caret sits in a blank paragraph; \
                      read target=page for the surrounding text. A range read with \
                      target=range and range (A1 notation, up to 100 cells) returns the \
                      non-empty cells and a range node whose ref fills the whole rectangle \
                      with one value when the range is empty. Large targets are paged by \
                      cursor and truncated with a marker, never returned whole. Read-only."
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
                    "enum": ["selection", "paragraph", "page", "region", "range"],
                    "description": "What to read when no ref or cursor is given: the selection (default), its paragraph, the current page, a spreadsheet's used region, or a spreadsheet range named by `range`."
                },
                "range": {
                    "type": "string",
                    "description": "A spreadsheet rectangle in A1 notation such as C1:D5; read with target=range (up to 100 cells)."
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
                      ref, op, value and mode are required. mode=propose returns a proposal id \
                      and a diff and changes nothing; mode=apply writes to the slice the ref \
                      names: pass the ref that content.read returned, unchanged. When applying \
                      by proposal_id, send that proposal's own ref, op and value. If the user \
                      has not said what text to write, ask them instead of applying a guess. \
                      The edit is refused only when the referenced text itself changed since \
                      it was read; changes elsewhere in the document do not invalidate the \
                      ref. An insert lands before the referenced slice unless position=after \
                      names the slice's end; there is no caret or arbitrary offset. A \
                      successful apply ends the run. A write may ask the user to authorize it."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "ref": {
                    "type": "string",
                    "description": "The node ref returned by content.read; copy it exactly."
                },
                "op": {
                    "type": "string",
                    "enum": ["replace", "insert"],
                    "description": "replace rewrites the referenced slice; insert adds the value beside it."
                },
                "value": {
                    "type": "string",
                    "description": "The text to write. Ask the user when they have not supplied it."
                },
                "mode": {
                    "type": "string",
                    "enum": ["propose", "apply"],
                    "description": "propose previews without writing; apply writes to the slice the ref names."
                },
                "position": {
                    "type": "string",
                    "enum": ["before", "after"],
                    "description": "For op=insert: where the value lands relative to the referenced slice; before (default) or after. Ignored for replace."
                },
                "proposal_id": {
                    "type": "string",
                    "description": "A proposal id from an earlier mode=propose call; an apply still sends that proposal's own ref, op and value."
                }
            },
            "required": ["ref", "op", "value", "mode"]
        }),
        side_effect: SideEffect::Mutates,
    }
}

/// The handlers for the three content tools. `workspace.current` and `content.read` answer from
/// the injected reads; `content.edit(mode=propose)` answers from the same bounded read and holds
/// the proposal here; an apply resolves the version and delegates the write. The edit's own
/// precondition is checked first, so the model learns the real reason it cannot run.
pub struct ContentTools {
    workspace: Arc<dyn WorkspaceReadPort>,
    content: Arc<dyn ContentReadPort>,
    write: Arc<dyn ContentWritePort>,
    proposals: std::sync::Mutex<ProposalStore>,
    /// The UI-only side channel: the apply waiting for the user's authorization. One run may
    /// write once, so at most one offer is recorded.
    offer: Arc<std::sync::Mutex<Option<ContentOffer>>>,
}

impl ContentTools {
    pub fn new(
        workspace: Arc<dyn WorkspaceReadPort>,
        content: Arc<dyn ContentReadPort>,
        write: Arc<dyn ContentWritePort>,
    ) -> Self {
        Self {
            workspace,
            content,
            write,
            proposals: std::sync::Mutex::new(ProposalStore::new()),
            offer: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Takes the write waiting for the panel, if any. Only the UI calls this.
    pub fn take_offer(&self) -> Option<ContentOffer> {
        self.offer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    fn current(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult {
        match self.workspace.current(cancel) {
            WorkspaceRead::Found { info, issues } => ToolResult {
                id: call.id.clone(),
                bundle: ContextBundle {
                    evidence: vec![workspace_evidence(&info)],
                    return_tail: None,
                },
                issues,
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
        self.read_inner(call, cancel)
    }

    fn read_inner(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult {
        let TweakieTool::ContentRead {
            workspace,
            target,
            range,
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
            range: range.clone(),
            reference: reference.clone(),
            cursor: cursor.clone(),
        };
        let read = self.content.read(&request, cancel);
        // A collapsed caret makes the default selection read empty; the current page is what the
        // ask meant, so read it in the same call instead of spending another round on the retry.
        let default_selection = matches!(request.target, None | Some(ContentTarget::Selection))
            && request.reference.is_none()
            && request.cursor.is_none();
        if default_selection && matches!(read, ContentRead::Empty) {
            let page = ContentReadRequest {
                workspace: request.workspace,
                target: Some(ContentTarget::Page),
                range: None,
                reference: None,
                cursor: None,
            };
            let read = self.content.read(&page, cancel);
            if let ContentRead::Nodes(result) = read {
                return nodes_result(
                    call,
                    result,
                    Some("the selection is empty; the current page was read instead"),
                );
            }
            if let Some(result) = read_failure(call, &read) {
                return result;
            }
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    "the selection is empty and the current page has no text; read \
                     target=paragraph for the caret's paragraph, or target=region for a \
                     spreadsheet",
                ),
            );
        }
        match read {
            ContentRead::Nodes(result) => nodes_result(call, result, None),
            ContentRead::Empty => ToolResult::failed(
                call.id.clone(),
                Issue::new(IssueKind::Unsupported, empty_read_message(&request)),
            ),
            other => read_failure(call, &other).expect("a non-node, non-empty read has a refusal"),
        }
    }

    fn edit(
        &self,
        call: &ToolCall,
        request: &ContentEditRequest,
        cancel: &Cancel,
    ) -> (ToolResult, CallNote) {
        match request.mode {
            EditMode::Propose => (
                self.propose(call, request, cancel),
                CallNote {
                    outcome: None,
                    detail: Some("propose"),
                    undo_closed: None,
                },
            ),
            EditMode::Apply => self.apply(call, request, cancel),
        }
    }

    /// Resolve which read the apply is based on, then let the write port re-check the target and
    /// write it. A proposal is one-shot, but only a write spends it: a refused apply leaves it
    /// held for a corrected retry, and a successful write also drops every other proposal for
    /// the same target.
    fn apply(
        &self,
        call: &ToolCall,
        request: &ContentEditRequest,
        cancel: &Cancel,
    ) -> (ToolResult, CallNote) {
        // Pin the arm that answered: validation returns before the write and stays Failed.
        let pinned: std::cell::Cell<(ToolOutcome, Option<bool>)> =
            std::cell::Cell::new((ToolOutcome::Failed, None));
        let result = self.apply_inner(call, request, cancel, &pinned);
        let (outcome, undo) = pinned.get();
        (
            result,
            CallNote {
                outcome: Some(outcome),
                detail: Some("apply"),
                undo_closed: undo,
            },
        )
    }

    fn apply_inner(
        &self,
        call: &ToolCall,
        request: &ContentEditRequest,
        cancel: &Cancel,
        pinned: &std::cell::Cell<(ToolOutcome, Option<bool>)>,
    ) -> ToolResult {
        if request.op == EditOp::Insert && request.value.is_empty() {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Failed,
                    "the inserted text is empty; nothing would be written",
                ),
            );
        }
        let now = Instant::now();
        let resolved = if let Some(id) = request.proposal_id.as_deref() {
            let proposal = self
                .proposals
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .peek(id, now);
            let Some(proposal) = proposal else {
                return ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Failed,
                        format!(
                            "`{id}` is not a held proposal; it may have expired or already been \
                             applied. Propose again or apply with the ref"
                        ),
                    ),
                );
            };
            if proposal.reference != request.reference
                || proposal.op != request.op
                || proposal.value != request.value
                || (proposal.op == EditOp::Insert && proposal.position != request.position)
            {
                return ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Failed,
                        "the proposal id names a different ref, op, value or insert position than \
                         this request; send the proposal's own fields, or apply with the ref",
                    ),
                );
            }
            (
                proposal.reference,
                proposal.op,
                proposal.value,
                proposal.position,
                Some(proposal.version),
                Some(id.to_string()),
            )
        } else {
            // The ref alone names the read; the write port checks the target against what it
            // issued for that ref, so no echoed version is needed.
            (
                request.reference.clone(),
                request.op,
                request.value.clone(),
                request.position,
                request.expected_version.clone(),
                None,
            )
        };
        let (reference, op, value, position, expected_version, proposal_id) = resolved;
        let written = expected_version.clone();
        let apply_request = ContentApplyRequest {
            reference: reference.clone(),
            op,
            value,
            position,
            expected_version,
        };
        let outcome = self.write.apply(&apply_request, cancel);
        match &outcome {
            ContentApply::Applied(applied) => {
                pinned.set((ToolOutcome::Ok, Some(applied.undo_record_closed)));
                // The write landed, so the proposal is spent and the target changed under every
                // other proposal for it.
                {
                    let mut proposals = self
                        .proposals
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(id) = &proposal_id {
                        proposals.take(id, now);
                    }
                    for version in [written.as_ref(), applied.version.as_ref()]
                        .into_iter()
                        .flatten()
                    {
                        proposals.invalidate(version);
                    }
                    proposals.invalidate_reference(&applied.reference);
                    proposals.invalidate_reference(&reference);
                }
                let text = apply_receipt(applied, op, position, proposal_id.as_deref());
                let mut issues = Vec::new();
                if applied.version.is_none() {
                    issues.push(Issue::new(
                        IssueKind::Downgraded,
                        "the edit was applied, but a fresh version could not be read; read the \
                         target again before the next edit",
                    ));
                }
                if !applied.verified {
                    issues.push(Issue::new(
                        IssueKind::Downgraded,
                        "the edit was applied, but the replacement could not be read back; read \
                         the target again before the next edit",
                    ));
                }
                if !applied.undo_record_closed {
                    let note = match applied.source {
                        ContentSource::Input => {
                            "the edit was applied, but the typed cell edit could not be shown to \
                             be one undo step"
                        }
                        _ => {
                            "the edit was applied, but Word did not close its undo record; it may \
                             not be one undo step"
                        }
                    };
                    issues.push(Issue::new(IssueKind::Downgraded, note));
                }
                ToolResult {
                    id: call.id.clone(),
                    bundle: ContextBundle {
                        evidence: vec![Evidence {
                            handle: EvidenceHandle(format!("edit:{}", applied.reference.0)),
                            tier: Tier::Text,
                            content: EvidenceContent::Text(text),
                            provenance: Provenance {
                                tool: CONTENT_EDIT.into(),
                                source: applied
                                    .version
                                    .as_ref()
                                    .map(|version| version.document_id.0.clone()),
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
                        }],
                        return_tail: None,
                    },
                    issues,
                    cached: false,
                    // The write happened; the action summary belongs to the tool's own result.
                    action: None,
                }
            }
            ContentApply::NeedsAuthorization { app } => {
                pinned.set((ToolOutcome::NeedsAuthorization, None));
                // The panel answers this one; the model is told the write is waiting rather
                // than retrying it. The resolved request is what the click runs.
                *self
                    .offer
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(ContentOffer {
                    request: apply_request,
                    app: app.clone(),
                });
                // The summary marks the write as waiting, so the run spends its one write here
                // rather than letting the model queue another apply behind the panel.
                let mut result = ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::PermissionDenied,
                        format!(
                            "the edit needs the user's authorization for `{app}`; the panel is \
                             asking, and nothing has been written yet"
                        ),
                    ),
                );
                result.action = Some(ActionSummary {
                    verb: CONTENT_EDIT.into(),
                    rung: None,
                    dispatched: false,
                    verified: false,
                    effects: ActionEffects::default(),
                    needs_confirmation: false,
                    needs_authorization: true,
                    snapshot: None,
                    steps: Vec::new(),
                    remaining: 0,
                });
                result
            }
            ContentApply::Conflict(issue) | ContentApply::NotDone(issue) => {
                pinned.set((outcome.outcome(), None));
                ToolResult::failed(call.id.clone(), issue.clone())
            }
            ContentApply::NotWorkspace => {
                pinned.set((ToolOutcome::Unsupported, None));
                ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Unsupported,
                        "this ask was not captured over a document workspace",
                    ),
                )
            }
        }
    }

    /// Build a proposal from a fresh bounded read of the target. The read checks the ref was one
    /// `content.read` returned, so a made-up or foreign ref never produces a diff.
    fn propose(
        &self,
        call: &ToolCall,
        request: &ContentEditRequest,
        cancel: &Cancel,
    ) -> ToolResult {
        self.propose_inner(call, request, cancel)
    }

    fn propose_inner(
        &self,
        call: &ToolCall,
        request: &ContentEditRequest,
        cancel: &Cancel,
    ) -> ToolResult {
        if request.op == EditOp::Insert && request.value.is_empty() {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Failed,
                    "the proposed insert is empty; nothing would be inserted",
                ),
            );
        }
        if request.value.chars().count() > MAX_PROPOSAL_CHARS {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Failed,
                    format!(
                        "the proposed value is {} characters; a proposal holds at most \
                         {MAX_PROPOSAL_CHARS}",
                        request.value.chars().count()
                    ),
                ),
            );
        }
        if let Some(version) = &request.expected_version
            && !version.is_well_formed()
        {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Failed,
                    "the expected_version of a proposal must name a workspace, document, anchor \
                     and hash",
                ),
            );
        }
        let read = self.content.validate(
            &ContentReadRequest {
                workspace: None,
                target: None,
                range: None,
                reference: Some(request.reference.clone()),
                cursor: None,
            },
            cancel,
        );
        let result = match read {
            ContentRead::Nodes(result) => result,
            ContentRead::Empty => {
                return ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Unsupported,
                        "the target is empty; there is no text to edit",
                    ),
                );
            }
            ContentRead::NoDocument => {
                return ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Unsupported,
                        "the bound workspace has no open document",
                    ),
                );
            }
            ContentRead::NotWorkspace => {
                return ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Unsupported,
                        "this ask was not captured over a document workspace",
                    ),
                );
            }
            ContentRead::Failed(issue) => return ToolResult::failed(call.id.clone(), issue),
        };
        // A range read returns its cells before its descriptor, so pick the node the request
        // named rather than the first one. Only a non-Excel ref may resolve to a canonical node
        // in a single-node read; an Excel ref already names its cell exactly, so another node
        // there is an unrelated cell left after the referenced one became empty.
        let node = result
            .nodes
            .iter()
            .find(|node| node.reference.0 == request.reference.0)
            .or_else(|| {
                (result.nodes.len() == 1 && !request.reference.0.starts_with("excel:"))
                    .then(|| &result.nodes[0])
            });
        let Some(node) = node else {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    if result.nodes.is_empty() {
                        "the target returned no node".to_owned()
                    } else {
                        "the target read returned nodes that do not include the requested ref"
                            .to_owned()
                    },
                ),
            );
        };
        if !node.declares(request.op.action()) {
            if node.kind == ContentKind::Range && request.op == EditOp::Replace {
                let message = if node.text.is_some() {
                    "the range holds non-empty cells; edit a cell by its own ref or read an \
                     empty range"
                } else {
                    "the workbook is read-only or protected, so the range cannot be written"
                };
                return ToolResult::failed(
                    call.id.clone(),
                    Issue::new(IssueKind::Unsupported, message),
                );
            }
            let actions = node
                .actions
                .iter()
                .map(|action| action.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    format!(
                        "the target does not declare `{}`; it declares {actions}",
                        request.op.action().as_str()
                    ),
                ),
            );
        }
        if let Some(expected) = &request.expected_version
            && !expected.matches(&node.version)
        {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Failed,
                    "the target changed since expected_version was read; read it again and \
                     propose again",
                ),
            );
        }
        let original = match request.op {
            EditOp::Replace => match node.text.clone() {
                Some(text) => text,
                // An empty range descriptor offers Replace with no text; its original is empty.
                None if node.kind == ContentKind::Range => String::new(),
                None => {
                    return ToolResult::failed(
                        call.id.clone(),
                        Issue::new(
                            IssueKind::Unsupported,
                            "the target carries no text to replace",
                        ),
                    );
                }
            },
            EditOp::Insert => String::new(),
        };
        if request.op == EditOp::Replace && original == request.value {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Failed,
                    "the proposed text is identical to the target; nothing would change",
                ),
            );
        }
        let (diff, truncated) = diff_block(&original, &request.value);
        let id = self
            .proposals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                // The read may resolve the request ref to a child or canonical node; the stored
                // binding must name the same slice as the version and the receipt.
                node.reference.clone(),
                request.op,
                request.value.clone(),
                request.position,
                node.version.clone(),
                Instant::now(),
            );
        let text = proposal_receipt(&id, node, request.op, request.position, &diff);
        ToolResult {
            id: call.id.clone(),
            bundle: ContextBundle {
                evidence: vec![Evidence {
                    handle: EvidenceHandle(format!("proposal:{id}")),
                    tier: Tier::Text,
                    content: EvidenceContent::Text(text),
                    provenance: Provenance {
                        tool: CONTENT_EDIT.into(),
                        source: Some(node.version.document_id.0.clone()),
                        at: SystemTime::now(),
                        method: CaptureMethod::Adapter,
                        confidence: Confidence::High,
                    },
                    trust: Trust::Untrusted,
                    // The proposal is built from the same read the receipt's text came from, so
                    // it reports the same masking: a redacted target does not become unredacted
                    // by being proposed against.
                    redaction: if result.redacted {
                        Redaction {
                            status: RedactionStatus::Applied {
                                rule: common::redact::RULE.into(),
                            },
                        }
                    } else {
                        Redaction {
                            status: RedactionStatus::None,
                        }
                    },
                    cost: Budget::default(),
                    estimate_tokens: None,
                }],
                return_tail: None,
            },
            issues: truncated
                .then(|| {
                    Issue::new(
                        IssueKind::Downgraded,
                        "the diff was cut at its size limit; the proposal id still names the \
                         full value, so an apply would write it whole",
                    )
                })
                .into_iter()
                .collect(),
            cached: false,
            // A proposal grants nothing: an apply is a separate, authorized action.
            action: None,
        }
    }
}

/// The parts of the original and the value between their common start and end, so a small edit
/// in a long target shows as a small diff.
fn trim_common(original: &str, value: &str) -> (String, String) {
    let old: Vec<char> = original.chars().collect();
    let new: Vec<char> = value.chars().collect();
    let mut prefix = 0;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old.len() - prefix
        && suffix < new.len() - prefix
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }
    (
        old[prefix..old.len() - suffix].iter().collect(),
        new[prefix..new.len() - suffix].iter().collect(),
    )
}

fn cut_chars(text: &str, max: usize) -> (String, bool) {
    if text.chars().count() <= max {
        return (text.to_owned(), false);
    }
    let mut cut: String = text.chars().take(max).collect();
    cut.push_str(" [...]");
    (cut, true)
}

fn push_side(out: &mut String, marker: &str, text: &str) {
    for line in text.split('\n') {
        let _ = writeln!(out, "{marker}{line}");
    }
}

/// The removed and added text, each side cut at its half of [`MAX_DIFF_CHARS`].
fn diff_block(original: &str, value: &str) -> (String, bool) {
    let (removed, added) = trim_common(original, value);
    let mut out = String::new();
    let mut truncated = false;
    if !removed.is_empty() {
        let (text, cut) = cut_chars(&removed, MAX_DIFF_CHARS / 2);
        push_side(&mut out, "- ", &text);
        truncated |= cut;
    }
    if !added.is_empty() {
        let (text, cut) = cut_chars(&added, MAX_DIFF_CHARS / 2);
        push_side(&mut out, "+ ", &text);
        truncated |= cut;
    }
    (out, truncated)
}

/// The receipt the model reads after a write: the new ref and version, what was verified, how
/// the app around it moved, and whether one undo step covers the edit.
fn apply_receipt(
    applied: &ContentApplied,
    op: EditOp,
    position: InsertPosition,
    proposal_id: Option<&str>,
) -> String {
    let mut text = String::from("schema: tweakie.content-edit/0.1\n");
    field(&mut text, "mode", EditMode::Apply.as_str());
    field(&mut text, "op", op.as_str());
    if op == EditOp::Insert {
        field(&mut text, "position", position.as_str());
    }
    if let Some(id) = proposal_id {
        field(&mut text, "proposal.id", id);
    }
    field(&mut text, "result", "applied");
    field(&mut text, "ref", &applied.reference.0);
    match &applied.version {
        Some(version) => {
            field(&mut text, "workspace.id", &version.workspace_id.0);
            field(&mut text, "document.id", &version.document_id.0);
            field(&mut text, "anchor", &version.target_anchor.0);
            field(&mut text, "version.hash", &version.target_hash.0);
        }
        None => {
            field(&mut text, "document.id", "unknown");
            field(&mut text, "new_version", "unavailable");
        }
    }
    field(&mut text, "source", applied.source.as_str());
    field(
        &mut text,
        "verified",
        if applied.verified { "yes" } else { "no" },
    );
    field(
        &mut text,
        "undo.record",
        if applied.undo_record_closed {
            "closed"
        } else {
            "open"
        },
    );
    field(
        &mut text,
        "undo.id",
        match applied.source {
            // A typed cell entry is its own record; neither app exposes a record id.
            ContentSource::Input => "none (one native cell edit)",
            _ => "none (Word groups the edit in one record)",
        },
    );
    field(
        &mut text,
        "effects.focus",
        if applied.effects.focus_changed {
            "changed"
        } else {
            "unchanged"
        },
    );
    if applied.effects.selection_known {
        field(
            &mut text,
            "effects.selection",
            &format!(
                "{}..{}",
                applied.effects.selection_start, applied.effects.selection_end
            ),
        );
    } else {
        field(&mut text, "effects.selection", "unknown");
    }
    text
}

/// The receipt the model reads for a proposal: what it is bound to and what would change.
fn proposal_receipt(
    id: &str,
    node: &ContentNode,
    op: EditOp,
    position: InsertPosition,
    diff: &str,
) -> String {
    let mut text = String::from("schema: tweakie.content-edit/0.1\n");
    field(&mut text, "proposal.id", id);
    field(&mut text, "mode", EditMode::Propose.as_str());
    field(&mut text, "op", op.as_str());
    if op == EditOp::Insert {
        field(&mut text, "position", position.as_str());
    }
    field(&mut text, "workspace.id", &node.version.workspace_id.0);
    field(&mut text, "document.id", &node.version.document_id.0);
    field(&mut text, "ref", &node.reference.0);
    field(&mut text, "anchor", &node.version.target_anchor.0);
    field(&mut text, "version.hash", &node.version.target_hash.0);
    field(&mut text, "source", node.source.as_str());
    field(&mut text, "effects", "none");
    text.push_str("diff:\n");
    text.push_str(diff);
    text
}

/// The sub-operation an edit call names in the evaluation timeline.
fn edit_detail(mode: EditMode) -> &'static str {
    match mode {
        EditMode::Propose => "propose",
        EditMode::Apply => "apply",
    }
}

impl ContentTools {
    /// Dispatches one content call and returns what the handler classified beyond the result:
    /// the sub-operation (`propose` / `apply`) and, for an apply, its outcome and whether the
    /// single undo record closed. The plain `call` path keeps only the result.
    pub(crate) fn call_noted(
        &self,
        call: &ToolCall,
        cancel: &Cancel,
    ) -> (ToolResult, Option<CallNote>) {
        if cancel.is_cancelled() {
            // The sub-operation is known before anything runs; keep it so a cancelled propose or
            // apply still lands in its own row.
            let note = match &call.tool {
                TweakieTool::ContentEdit { request } => Some(CallNote {
                    outcome: None,
                    detail: Some(edit_detail(request.mode)),
                    undo_closed: None,
                }),
                _ => None,
            };
            return (
                ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Cancelled,
                        "the run was cancelled before the tool ran",
                    ),
                ),
                note,
            );
        }
        match &call.tool {
            TweakieTool::WorkspaceCurrent => (self.current(call, cancel), None),
            TweakieTool::ContentRead { .. } => (self.read(call, cancel), None),
            TweakieTool::ContentEdit { request } => {
                let (result, note) = self.edit(call, request, cancel);
                (result, Some(note))
            }
            _ => {
                let name = call.tool.name();
                (
                    ToolResult::failed(
                        call.id.clone(),
                        Issue::new(
                            IssueKind::Unsupported,
                            format!(
                                "`{name}` has no content adapter in this build; the desktop tools \
                                 still read the captured window"
                            ),
                        ),
                    ),
                    None,
                )
            }
        }
    }
}

impl ToolDispatchPort for ContentTools {
    fn call(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult {
        self.call_noted(call, cancel).0
    }
}

/// The tool result for a read that returned nodes, with an optional note explaining a fallback.
fn nodes_result(call: &ToolCall, result: ContentReadResult, note: Option<&str>) -> ToolResult {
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
    let mut issues: Vec<Issue> = note
        .map(|message| Issue::new(IssueKind::Downgraded, message))
        .into_iter()
        .collect();
    if truncated {
        issues.push(Issue::new(
            IssueKind::Downgraded,
            "the read was cut at its token limit; a node was dropped and no cursor continues \
             past it, so read a narrower target",
        ));
    }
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
        issues,
        cached: false,
        action: None,
    }
}

/// The refusal for a read that did not return nodes and is not an empty result: no document,
/// not a workspace, or the adapter's own failure (including cancellation). `None` for `Nodes`
/// and `Empty`, which the caller answers itself.
fn read_failure(call: &ToolCall, read: &ContentRead) -> Option<ToolResult> {
    match read {
        ContentRead::NoDocument => Some(ToolResult::failed(
            call.id.clone(),
            Issue::new(
                IssueKind::Unsupported,
                "the bound workspace has no open document",
            ),
        )),
        ContentRead::NotWorkspace => Some(ToolResult::failed(
            call.id.clone(),
            Issue::new(
                IssueKind::Unsupported,
                "this ask was not captured over a document workspace; the desktop tools still \
                 read the captured window",
            ),
        )),
        ContentRead::Failed(issue) => Some(ToolResult::failed(call.id.clone(), issue.clone())),
        ContentRead::Nodes(_) | ContentRead::Empty => None,
    }
}

/// The refusal for a read that came back empty, naming what the model asked for and what to
/// read instead.
fn empty_read_message(request: &ContentReadRequest) -> &'static str {
    if request.cursor.is_some() {
        "the cursor has no more text to read"
    } else if request.reference.is_some() {
        "the referenced node has no text; read target=page for a document, target=region for a \
         spreadsheet, or read the selection again"
    } else {
        empty_target_message(request.target)
    }
}

/// The refusal for a target read that came back empty, naming what to read instead.
fn empty_target_message(target: Option<ContentTarget>) -> &'static str {
    match target {
        None | Some(ContentTarget::Selection) => {
            "the selection is empty; read target=page for a document, target=region for a \
             spreadsheet, or select text and read again"
        }
        Some(ContentTarget::Paragraph) => {
            "the paragraph is empty; read target=page to see the surrounding text"
        }
        Some(ContentTarget::Page) => "the page has no text; read the selection or a paragraph",
        Some(ContentTarget::Region) => {
            "the region has no text; read the selection or a node ref from an earlier read"
        }
        Some(ContentTarget::Range) => {
            "the range has no cells to read; name the range in A1 notation with target=range"
        }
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
        match node.text.as_deref() {
            Some(text) if !text.trim().is_empty() => part.push_str(text),
            _ if node.kind == ContentKind::Paragraph => {
                part.push_str("(empty paragraph; read target=page to see the surrounding text)")
            }
            _ if node.kind == ContentKind::Range => {
                part.push_str("(empty range; every cell in it is empty)")
            }
            _ => part.push_str("(empty)"),
        }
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
    if let Some(location) = &info.location {
        field(&mut text, "document.location", location);
    }
    if let Some(selection) = &info.selection {
        field(&mut text, "selection.start", &selection.start.to_string());
        field(&mut text, "selection.end", &selection.end.to_string());
        field(&mut text, "selection.caret", &selection.caret.to_string());
    }
    if let Some(address) = &info.selection_address {
        field(&mut text, "selection.address", address);
    }
    if let Some(region) = &info.used_region {
        field(&mut text, "document.used_region", region);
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
    use std::collections::VecDeque;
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

    /// An empty selection whose page has text: `Empty` for the selection, nodes for a page read.
    struct PageFallback {
        seen: Mutex<Vec<ContentReadRequest>>,
    }

    impl ContentReadPort for PageFallback {
        fn read(&self, request: &ContentReadRequest, _: &Cancel) -> ContentRead {
            self.seen.lock().unwrap().push(request.clone());
            match request.target {
                Some(ContentTarget::Page) => ContentRead::Nodes(ContentReadResult {
                    nodes: vec![node("page text")],
                    cursor: None,
                    redacted: false,
                    dirty: None,
                }),
                _ => ContentRead::Empty,
            }
        }
    }

    /// Scripted answers in call order, so the selection read and the page probe can differ.
    struct SequenceContent {
        answers: Mutex<VecDeque<ContentRead>>,
        seen: Mutex<Vec<ContentReadRequest>>,
    }

    impl SequenceContent {
        fn new(answers: Vec<ContentRead>) -> Arc<Self> {
            Arc::new(Self {
                answers: Mutex::new(answers.into()),
                seen: Mutex::new(Vec::new()),
            })
        }
    }

    impl ContentReadPort for SequenceContent {
        fn read(&self, request: &ContentReadRequest, _: &Cancel) -> ContentRead {
            self.seen.lock().unwrap().push(request.clone());
            self.answers
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(ContentRead::Empty)
        }
    }

    /// Counts which port method a proposal's re-read used.
    struct ValidateContent {
        reads: Mutex<usize>,
        validates: Mutex<usize>,
    }

    impl ContentReadPort for ValidateContent {
        fn read(&self, _: &ContentReadRequest, _: &Cancel) -> ContentRead {
            *self.reads.lock().unwrap() += 1;
            ContentRead::Empty
        }

        fn validate(&self, _: &ContentReadRequest, _: &Cancel) -> ContentRead {
            *self.validates.lock().unwrap() += 1;
            ContentRead::Nodes(ContentReadResult {
                nodes: vec![node("hello world")],
                cursor: None,
                redacted: false,
                dirty: Some(true),
            })
        }
    }

    struct FakeWrite {
        answer: ContentApply,
        seen: Mutex<Option<ContentApplyRequest>>,
        calls: Mutex<usize>,
    }

    impl FakeWrite {
        fn with(answer: ContentApply) -> Arc<Self> {
            Arc::new(Self {
                answer,
                seen: Mutex::new(None),
                calls: Mutex::new(0),
            })
        }

        fn unreachable() -> Arc<Self> {
            Self::with(ContentApply::NotWorkspace)
        }
    }

    impl ContentWritePort for FakeWrite {
        fn apply(&self, request: &ContentApplyRequest, _: &Cancel) -> ContentApply {
            *self.seen.lock().unwrap() = Some(request.clone());
            *self.calls.lock().unwrap() += 1;
            self.answer.clone()
        }
    }

    fn content_tools(read: ContentRead) -> ContentTools {
        ContentTools::new(
            Arc::new(FakeWorkspace(WorkspaceRead::NotWorkspace)),
            Arc::new(FakeContent {
                read,
                seen: Mutex::new(None),
            }),
            FakeWrite::unreachable(),
        )
    }

    fn tools(read: WorkspaceRead) -> ContentTools {
        ContentTools::new(
            Arc::new(FakeWorkspace(read)),
            Arc::new(FakeContent {
                read: ContentRead::NotWorkspace,
                seen: Mutex::new(None),
            }),
            FakeWrite::unreachable(),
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
            location: None,
            selection_address: None,
            used_region: None,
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
            position: InsertPosition::Before,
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
        let result = tools(WorkspaceRead::Found {
            info: info("report.docx"),
            issues: Vec::new(),
        })
        .call(&call, &Cancel::default());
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
    fn a_grid_workspace_answers_its_location_and_addressed_selection() {
        let mut workspace = info("Book1");
        workspace.workspace_id = WorkspaceId("excel".into());
        workspace.document_id = DocumentId("Book1".into());
        workspace.kind = ContentKind::Document;
        workspace.selection = None;
        workspace.location = Some("Sheet1".into());
        workspace.selection_address = Some("$B$2:$D$8".into());
        workspace.used_region = Some("$A$1:$F$120".into());
        workspace.actions = vec![ContentAction::Read];
        let text = evidence_text(
            &tools(WorkspaceRead::Found {
                info: workspace,
                issues: Vec::new(),
            })
            .call(&workspace_current(), &Cancel::default()),
        );
        for expected in [
            "document.location: Sheet1",
            "selection.address: $B$2:$D$8",
            "document.used_region: $A$1:$F$120",
            "actions: read",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text:?}");
        }
        assert!(!text.contains("selection.start"));
    }

    #[test]
    fn a_workspace_note_reaches_the_tool_result() {
        let note = Issue::new(
            IssueKind::Downgraded,
            "the active Excel selection is not a cell range; its address was not read",
        );
        let result = tools(WorkspaceRead::Found {
            info: info("report.docx"),
            issues: vec![note.clone()],
        })
        .call(&workspace_current(), &Cancel::default());
        assert_eq!(result.issues, vec![note]);
        assert!(!result.bundle.evidence.is_empty());
    }

    #[test]
    fn a_workspace_field_stays_on_one_bounded_line() {
        let mut hostile = info(&format!("{}\nworkspace.id: forged", "x".repeat(2_000)));
        hostile.dirty = None;
        let text = evidence_text(
            &tools(WorkspaceRead::Found {
                info: hostile,
                issues: Vec::new(),
            })
            .call(&workspace_current(), &Cancel::default()),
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
                range: None,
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
            FakeWrite::unreachable(),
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
                range: None,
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
    fn an_empty_selection_falls_back_to_the_current_page_in_one_call() {
        for (target, call) in [
            (None, read_call(None, None)),
            (
                Some(ContentTarget::Selection),
                ToolCall {
                    id: ToolCallId("call-read".into()),
                    tool: TweakieTool::ContentRead {
                        target: Some(ContentTarget::Selection),
                        range: None,
                        workspace: None,
                        reference: None,
                        cursor: None,
                    },
                },
            ),
        ] {
            let port = Arc::new(PageFallback {
                seen: Mutex::new(Vec::new()),
            });
            let tools = ContentTools::new(
                Arc::new(FakeWorkspace(WorkspaceRead::NotWorkspace)),
                port.clone(),
                FakeWrite::unreachable(),
            );
            let result = tools.call(&call, &Cancel::default());
            let seen = port.seen.lock().unwrap().clone();
            assert_eq!(seen.len(), 2, "the selection read, then the page read");
            assert_eq!(seen[0].target, target);
            assert_eq!(seen[1].target, Some(ContentTarget::Page));
            assert_eq!(result.issues.len(), 1);
            assert_eq!(result.issues[0].kind, IssueKind::Downgraded);
            assert!(
                result.issues[0]
                    .message
                    .contains("current page was read instead")
            );
            assert!(evidence_text(&result).contains("page text"));
        }
    }

    #[test]
    fn a_failed_page_probe_keeps_the_adapters_own_outcome() {
        for (page_read, expected_kind, expected) in [
            (
                ContentRead::Failed(Issue::new(IssueKind::Failed, "Word is busy")),
                IssueKind::Failed,
                "Word is busy",
            ),
            (
                ContentRead::NoDocument,
                IssueKind::Unsupported,
                "no open document",
            ),
            (
                ContentRead::NotWorkspace,
                IssueKind::Unsupported,
                "not captured over a document workspace",
            ),
        ] {
            let port = SequenceContent::new(vec![ContentRead::Empty, page_read]);
            let tools = ContentTools::new(
                Arc::new(FakeWorkspace(WorkspaceRead::NotWorkspace)),
                port.clone(),
                FakeWrite::unreachable(),
            );
            let result = tools.call(&read_call(None, None), &Cancel::default());
            assert_eq!(result.issues.len(), 1, "{:?}", result.issues);
            assert_eq!(result.issues[0].kind, expected_kind);
            assert!(
                result.issues[0].message.contains(expected),
                "the adapter's outcome survives: {:?}",
                result.issues[0].message
            );
            assert!(
                !result.issues[0].message.contains("target=page"),
                "the refusal does not send the model back to the failed call: {:?}",
                result.issues[0].message
            );
            let seen = port.seen.lock().unwrap().clone();
            assert_eq!(seen.len(), 2);
            assert_eq!(seen[1].target, Some(ContentTarget::Page));
        }
    }

    #[test]
    fn a_ref_or_cursor_read_that_is_empty_is_not_called_a_selection() {
        let by_ref = content_tools(ContentRead::Empty).call(
            &read_call(Some("word:ref:page:0"), None),
            &Cancel::default(),
        );
        assert_eq!(by_ref.issues[0].kind, IssueKind::Unsupported);
        assert!(
            by_ref.issues[0].message.contains("referenced node"),
            "{:?}",
            by_ref.issues[0].message
        );
        assert!(!by_ref.issues[0].message.contains("selection is empty"));

        let by_cursor = content_tools(ContentRead::Empty)
            .call(&read_call(None, Some("page:1")), &Cancel::default());
        assert_eq!(by_cursor.issues[0].kind, IssueKind::Unsupported);
        assert!(
            by_cursor.issues[0].message.contains("cursor"),
            "{:?}",
            by_cursor.issues[0].message
        );
        assert!(!by_cursor.issues[0].message.contains("selection"));
    }

    #[test]
    fn an_explicitly_empty_paragraph_or_page_says_what_to_read_instead() {
        let read = |target| ToolCall {
            id: ToolCallId("call-read".into()),
            tool: TweakieTool::ContentRead {
                target: Some(target),
                range: None,
                workspace: None,
                reference: None,
                cursor: None,
            },
        };
        let paragraph = content_tools(ContentRead::Empty)
            .call(&read(ContentTarget::Paragraph), &Cancel::default());
        assert_eq!(paragraph.issues[0].kind, IssueKind::Unsupported);
        assert!(paragraph.issues[0].message.contains("paragraph is empty"));
        assert!(paragraph.issues[0].message.contains("target=page"));

        let page =
            content_tools(ContentRead::Empty).call(&read(ContentTarget::Page), &Cancel::default());
        assert_eq!(page.issues[0].kind, IssueKind::Unsupported);
        assert!(page.issues[0].message.contains("page has no text"));
        assert!(page.issues[0].message.contains("selection"));
    }

    #[test]
    fn a_blank_paragraph_node_is_labelled_empty_and_keeps_its_ref() {
        for blank in ["", "\r\n"] {
            let mut node = node(blank);
            node.kind = ContentKind::Paragraph;
            let result = content_tools(ContentRead::Nodes(ContentReadResult {
                nodes: vec![node],
                cursor: None,
                redacted: false,
                dirty: None,
            }))
            .call(&read_call(None, None), &Cancel::default());
            let text = evidence_text(&result);
            assert!(text.contains("kind: paragraph"), "{text}");
            assert!(
                text.contains("(empty paragraph; read target=page to see the surrounding text)"),
                "{text}"
            );
            assert!(text.contains("ref: word:ref:selection:120"), "{text}");
            assert!(!text.contains("(empty)\n"), "{text}");
        }
    }

    #[test]
    fn an_apply_needs_only_its_ref_and_reaches_the_write_port() {
        let result = tools(WorkspaceRead::NotWorkspace)
            .call(&edit(apply_without_version()), &Cancel::default());
        // FakeWrite::unreachable answers NotWorkspace -> Unsupported; the call was not refused
        // before dispatch for lacking a model-echoed version.
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(result.issues[0].message.contains("document workspace"));
    }

    #[test]
    fn a_cancelled_run_runs_no_content_tool() {
        let cancel = Cancel::default();
        cancel.cancel();
        let result = tools(WorkspaceRead::Found {
            info: info("report.docx"),
            issues: Vec::new(),
        })
        .call(&workspace_current(), &cancel);
        assert_eq!(result.issues[0].kind, IssueKind::Cancelled);
    }

    fn propose_request(value: &str) -> ContentEditRequest {
        ContentEditRequest {
            reference: ContentRef("word:ref:selection:120".into()),
            op: EditOp::Replace,
            value: value.into(),
            mode: EditMode::Propose,
            position: InsertPosition::Before,
            expected_version: None,
            proposal_id: None,
        }
    }

    fn nodes_tools(text: &str) -> (ContentTools, Arc<FakeContent>) {
        let port = Arc::new(FakeContent {
            read: ContentRead::Nodes(ContentReadResult {
                nodes: vec![node(text)],
                cursor: None,
                redacted: false,
                dirty: Some(true),
            }),
            seen: Mutex::new(None),
        });
        let tools = ContentTools::new(
            Arc::new(FakeWorkspace(WorkspaceRead::NotWorkspace)),
            port.clone(),
            FakeWrite::unreachable(),
        );
        (tools, port)
    }

    #[test]
    fn a_proposal_re_reads_through_the_validation_port() {
        let port = Arc::new(ValidateContent {
            reads: Mutex::new(0),
            validates: Mutex::new(0),
        });
        let tools = ContentTools::new(
            Arc::new(FakeWorkspace(WorkspaceRead::NotWorkspace)),
            port.clone(),
            FakeWrite::unreachable(),
        );
        let result = tools.call(&edit(propose_request("hello there")), &Cancel::default());
        assert!(result.issues.is_empty());
        assert_eq!(
            *port.reads.lock().unwrap(),
            0,
            "a model-facing read would refresh the refs the model holds"
        );
        assert_eq!(*port.validates.lock().unwrap(), 1);
    }

    #[test]
    fn a_proposal_returns_an_id_a_bounded_diff_and_no_effect() {
        let (tools, port) = nodes_tools("hello world");
        let result = tools.call(&edit(propose_request("hello there")), &Cancel::default());
        assert!(result.issues.is_empty());
        assert!(result.action.is_none(), "a proposal grants nothing");
        let text = evidence_text(&result);
        for expected in [
            "proposal.id: proposal-1",
            "mode: propose",
            "op: replace",
            "ref: word:ref:selection:120",
            "anchor: text_range:120",
            "version.hash: sha1:raw",
            "effects: none",
            "- world",
            "+ there",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text:?}");
        }
        // The proposal re-reads through the ref the model sent, never a fresh target.
        assert_eq!(
            *port.seen.lock().unwrap(),
            Some(ContentReadRequest {
                workspace: None,
                target: None,
                range: None,
                reference: Some(ContentRef("word:ref:selection:120".into())),
                cursor: None,
            })
        );
    }

    fn range_like_node(
        reference: &str,
        kind: ContentKind,
        text: Option<&str>,
        actions: Vec<ContentAction>,
    ) -> ContentNode {
        let mut node = node(text.unwrap_or(""));
        node.reference = ContentRef(reference.into());
        node.kind = kind;
        node.text = text.map(str::to_owned);
        node.actions = actions;
        node
    }

    #[test]
    fn a_range_descriptor_proposal_is_refused_when_the_range_holds_cells() {
        let cell = range_like_node(
            "excel:book:range:range:Data:1:1:2:2:1:1",
            ContentKind::Cell,
            Some("a"),
            vec![ContentAction::Read, ContentAction::Replace],
        );
        let descriptor = range_like_node(
            "excel:book:range:range:Data:1:1:2:2",
            ContentKind::Range,
            Some("1 non-empty cell(s) in this range"),
            vec![ContentAction::Read],
        );
        let tools = content_tools(ContentRead::Nodes(ContentReadResult {
            nodes: vec![cell.clone(), descriptor.clone()],
            cursor: None,
            redacted: false,
            dirty: None,
        }));
        let mut request = propose_request("x");
        request.reference = descriptor.reference.clone();
        let result = tools.call(&edit(request), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(
            result.issues[0].message.contains("non-empty"),
            "{:?}",
            result.issues
        );
        assert!(result.bundle.evidence.is_empty());
        assert!(tools.proposals.lock().unwrap().entries.is_empty());
    }

    #[test]
    fn a_proposal_for_a_range_cell_binds_that_cell_not_the_first_node() {
        let other = range_like_node(
            "excel:book:range:range:Data:1:1:2:2:1:1",
            ContentKind::Cell,
            Some("first"),
            vec![ContentAction::Read, ContentAction::Replace],
        );
        let target = range_like_node(
            "excel:book:range:range:Data:1:1:2:2:2:2",
            ContentKind::Cell,
            Some("second"),
            vec![ContentAction::Read, ContentAction::Replace],
        );
        let descriptor = range_like_node(
            "excel:book:range:range:Data:1:1:2:2",
            ContentKind::Range,
            Some("2 non-empty cell(s) in this range"),
            vec![ContentAction::Read],
        );
        let tools = content_tools(ContentRead::Nodes(ContentReadResult {
            nodes: vec![other, target.clone(), descriptor],
            cursor: None,
            redacted: false,
            dirty: None,
        }));
        let mut request = propose_request("changed");
        request.reference = target.reference.clone();
        let result = tools.call(&edit(request), &Cancel::default());
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        assert!(evidence_text(&result).contains("ref: excel:book:range:range:Data:1:1:2:2:2:2"));
        let store = tools.proposals.lock().unwrap();
        assert_eq!(store.entries.front().unwrap().reference, target.reference);
    }

    #[test]
    fn an_empty_range_descriptor_proposal_is_stored_against_the_descriptor() {
        let descriptor = range_like_node(
            "excel:book:range:range:Data:1:1:2:2",
            ContentKind::Range,
            None,
            vec![ContentAction::Read, ContentAction::Replace],
        );
        let tools = content_tools(ContentRead::Nodes(ContentReadResult {
            nodes: vec![descriptor.clone()],
            cursor: None,
            redacted: false,
            dirty: None,
        }));
        let mut request = propose_request("hello");
        request.reference = descriptor.reference.clone();
        let result = tools.call(&edit(request), &Cancel::default());
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        let text = evidence_text(&result);
        assert!(text.contains("ref: excel:book:range:range:Data:1:1:2:2"));
        assert!(text.contains("+ hello"), "{text:?}");
        let store = tools.proposals.lock().unwrap();
        assert_eq!(
            store.entries.front().unwrap().reference,
            descriptor.reference
        );
    }

    #[test]
    fn a_multi_node_read_without_the_requested_ref_is_refused() {
        let first = range_like_node(
            "excel:book:range:range:Data:1:1:2:2:1:1",
            ContentKind::Cell,
            Some("a"),
            vec![ContentAction::Read, ContentAction::Replace],
        );
        let second = range_like_node(
            "excel:book:range:range:Data:1:1:2:2:1:2",
            ContentKind::Cell,
            Some("b"),
            vec![ContentAction::Read, ContentAction::Replace],
        );
        let tools = content_tools(ContentRead::Nodes(ContentReadResult {
            nodes: vec![first, second],
            cursor: None,
            redacted: false,
            dirty: None,
        }));
        let mut request = propose_request("x");
        request.reference = ContentRef("excel:book:range:range:Data:9:9:9:9:9:9".into());
        let result = tools.call(&edit(request), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(result.bundle.evidence.is_empty());
        assert!(tools.proposals.lock().unwrap().entries.is_empty());
    }

    #[test]
    fn an_excel_ref_does_not_fall_back_to_an_unrelated_single_node() {
        let later = range_like_node(
            "excel:book:range:range:Data:1:1:2:2:1:2",
            ContentKind::Cell,
            Some("b"),
            vec![ContentAction::Read, ContentAction::Replace],
        );
        let tools = content_tools(ContentRead::Nodes(ContentReadResult {
            nodes: vec![later],
            cursor: None,
            redacted: false,
            dirty: None,
        }));
        let mut request = propose_request("x");
        request.reference = ContentRef("excel:book:range:range:Data:1:1:2:2:1:1".into());
        let result = tools.call(&edit(request), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(result.bundle.evidence.is_empty());
        assert!(tools.proposals.lock().unwrap().entries.is_empty());
    }

    #[test]
    fn an_empty_read_only_range_descriptor_reports_read_only_not_content() {
        let descriptor = range_like_node(
            "excel:book:range:range:Data:1:1:2:2",
            ContentKind::Range,
            None,
            vec![ContentAction::Read],
        );
        let tools = content_tools(ContentRead::Nodes(ContentReadResult {
            nodes: vec![descriptor.clone()],
            cursor: None,
            redacted: false,
            dirty: None,
        }));
        let mut request = propose_request("hello");
        request.reference = descriptor.reference.clone();
        let result = tools.call(&edit(request), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(
            result.issues[0].message.contains("read-only")
                && !result.issues[0].message.contains("non-empty"),
            "{:?}",
            result.issues
        );
        assert!(result.bundle.evidence.is_empty());
        assert!(tools.proposals.lock().unwrap().entries.is_empty());
    }

    #[test]
    fn a_proposal_binds_the_ref_the_read_resolved() {
        let mut resolved = node("hello world");
        resolved.reference = ContentRef("word:ref:canonical:120".into());
        let tools = content_tools(ContentRead::Nodes(ContentReadResult {
            nodes: vec![resolved],
            cursor: None,
            redacted: false,
            dirty: None,
        }));
        let result = tools.call(&edit(propose_request("hello there")), &Cancel::default());
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        assert!(evidence_text(&result).contains("ref: word:ref:canonical:120"));
        let store = tools.proposals.lock().unwrap();
        let held = store.entries.front().expect("one proposal");
        assert_eq!(held.reference.0, "word:ref:canonical:120");
    }

    #[test]
    fn each_proposal_gets_a_new_id() {
        let (tools, _) = nodes_tools("hello world");
        let first =
            evidence_text(&tools.call(&edit(propose_request("hello there")), &Cancel::default()));
        let second =
            evidence_text(&tools.call(&edit(propose_request("hello again")), &Cancel::default()));
        assert!(first.contains("proposal.id: proposal-1"));
        assert!(second.contains("proposal.id: proposal-2"));
        assert!(second.contains("+ again"));
    }

    #[test]
    fn a_second_proposal_for_the_same_target_replaces_the_first() {
        let (tools, _) = nodes_tools("hello world");
        let first =
            evidence_text(&tools.call(&edit(propose_request("hello there")), &Cancel::default()));
        assert!(first.contains("proposal.id: proposal-1"));
        let second =
            evidence_text(&tools.call(&edit(propose_request("hello again")), &Cancel::default()));
        assert!(second.contains("proposal.id: proposal-2"));
        {
            let store = tools.proposals.lock().unwrap();
            assert_eq!(store.entries.len(), 1, "one live proposal per target");
            assert_eq!(store.entries.front().unwrap().id, "proposal-2");
        }
        let mut apply = apply_without_version();
        apply.proposal_id = Some("proposal-1".into());
        let result = tools.call(&edit(apply), &Cancel::default());
        assert!(result.issues[0].message.contains("not a held proposal"));
    }

    fn node_version() -> TargetVersion {
        node("hello").version
    }

    #[test]
    fn a_proposal_echoing_the_current_version_is_accepted_and_a_stale_one_is_refused() {
        let (tools, _) = nodes_tools("hello");
        let mut matching = propose_request("bye");
        matching.expected_version = Some(node_version());
        let result = tools.call(&edit(matching), &Cancel::default());
        assert!(result.issues.is_empty(), "{:?}", result.issues);

        let mut stale = propose_request("bye");
        stale.expected_version = Some(TargetVersion {
            target_hash: TargetHash("sha1:old".into()),
            ..node_version()
        });
        let result = tools.call(&edit(stale), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Failed);
        assert!(result.issues[0].message.contains("changed"));
        assert!(result.bundle.evidence.is_empty());
    }

    #[test]
    fn a_malformed_expected_version_is_refused_before_the_read() {
        let (tools, port) = nodes_tools("hello");
        let mut request = propose_request("bye");
        request.expected_version = Some(TargetVersion {
            target_hash: TargetHash(" ".into()),
            ..node_version()
        });
        let result = tools.call(&edit(request), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Failed);
        assert!(result.issues[0].message.contains("must name"));
        assert!(port.seen.lock().unwrap().is_none(), "the read never ran");
    }

    #[test]
    fn a_proposal_for_an_undeclared_action_is_refused() {
        let mut read_only = node("hello");
        read_only.actions = vec![ContentAction::Read];
        let tools = content_tools(ContentRead::Nodes(ContentReadResult {
            nodes: vec![read_only],
            cursor: None,
            redacted: false,
            dirty: None,
        }));
        let result = tools.call(&edit(propose_request("bye")), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(result.issues[0].message.contains("replace"));
        assert!(result.bundle.evidence.is_empty());
    }

    #[test]
    fn an_identical_replacement_and_an_empty_insert_propose_nothing() {
        let (tools, _) = nodes_tools("hello");
        let result = tools.call(&edit(propose_request("hello")), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Failed);
        assert!(result.issues[0].message.contains("identical"));

        let mut insert = propose_request("");
        insert.op = EditOp::Insert;
        let result = tools.call(&edit(insert), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Failed);
        assert!(result.issues[0].message.contains("empty"));
    }

    #[test]
    fn an_insert_proposes_only_added_text() {
        let mut insertable = node("hello");
        insertable.actions.push(ContentAction::Insert);
        let tools = content_tools(ContentRead::Nodes(ContentReadResult {
            nodes: vec![insertable],
            cursor: None,
            redacted: false,
            dirty: None,
        }));
        let mut request = propose_request("world");
        request.op = EditOp::Insert;
        let text = evidence_text(&tools.call(&edit(request), &Cancel::default()));
        assert!(text.contains("op: insert"));
        assert!(text.contains("+ world"));
        assert!(!text.contains("\n- "));
    }

    #[test]
    fn a_pure_deletion_shows_no_empty_added_line() {
        let (tools, _) = nodes_tools("The quick brown fox.");
        let text = evidence_text(&tools.call(
            &edit(propose_request("The quick brown fox")),
            &Cancel::default(),
        ));
        assert!(text.contains("- ."), "{text:?}");
        assert!(
            !text.contains("\n+ "),
            "a pure deletion has no added side: {text:?}"
        );
    }

    #[test]
    fn a_proposal_on_a_redacted_target_reports_the_masking() {
        let port = Arc::new(FakeContent {
            read: ContentRead::Nodes(ContentReadResult {
                nodes: vec![node("hello")],
                cursor: None,
                redacted: true,
                dirty: None,
            }),
            seen: Mutex::new(None),
        });
        let tools = ContentTools::new(
            Arc::new(FakeWorkspace(WorkspaceRead::NotWorkspace)),
            port,
            FakeWrite::unreachable(),
        );
        let result = tools.call(&edit(propose_request("bye")), &Cancel::default());
        assert_eq!(
            result.bundle.evidence[0].redaction.status,
            RedactionStatus::Applied {
                rule: common::redact::RULE.into()
            }
        );
    }

    #[test]
    fn an_oversized_value_is_refused_before_the_read() {
        let (tools, port) = nodes_tools("hello");
        let big = "x".repeat(MAX_PROPOSAL_CHARS + 1);
        let result = tools.call(&edit(propose_request(&big)), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Failed);
        assert!(result.issues[0].message.contains("at most"));
        assert_eq!(*port.seen.lock().unwrap(), None, "nothing was read");
    }

    #[test]
    fn a_large_diff_is_cut_at_its_size_limit_and_still_held() {
        let (tools, _) = nodes_tools("short");
        let big = "word ".repeat(250);
        let result = tools.call(&edit(propose_request(&big)), &Cancel::default());
        let text = evidence_text(&result);
        assert!(text.contains("[...]"));
        assert!(text.chars().count() < MAX_DIFF_CHARS + 1_000);
        assert_eq!(result.issues[0].kind, IssueKind::Downgraded);
        assert!(text.contains("proposal.id: proposal-1"));
    }

    #[test]
    fn an_empty_target_and_a_missing_document_are_ordinary_notes() {
        for read in [
            ContentRead::Empty,
            ContentRead::NoDocument,
            ContentRead::NotWorkspace,
        ] {
            let result =
                content_tools(read).call(&edit(propose_request("bye")), &Cancel::default());
            assert!(result.bundle.evidence.is_empty());
            assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        }
    }

    #[test]
    fn proposals_expire_and_the_store_stays_bounded() {
        let mut store = ProposalStore::new();
        let now = Instant::now();
        let version = node_version();
        let expired_at = now
            .checked_sub(PROPOSAL_TTL + Duration::from_secs(1))
            .unwrap();
        let expired = store.insert(
            ContentRef("r-1".into()),
            EditOp::Replace,
            "v".into(),
            InsertPosition::Before,
            version.clone(),
            expired_at,
        );
        assert!(store.take(&expired, now).is_none());
        assert!(store.take("proposal-unknown", now).is_none());

        let held = store.insert(
            ContentRef("r-2".into()),
            EditOp::Replace,
            "v".into(),
            InsertPosition::Before,
            version.clone(),
            now,
        );
        assert_eq!(store.take(&held, now).map(|p| p.value), Some("v".into()));
        assert!(
            store.take(&held, now).is_none(),
            "a spent proposal cannot be replayed"
        );
        let held = store.insert(
            ContentRef("r-2".into()),
            EditOp::Replace,
            "v".into(),
            InsertPosition::Before,
            version.clone(),
            now,
        );
        store.invalidate(&version);
        assert!(store.take(&held, now).is_none(), "the cell was written");
        for index in 0..=MAX_PROPOSALS {
            // Each proposal names a different cell; one cell would replace the previous one.
            let mut cell = version.clone();
            cell.target_anchor = TargetAnchor(format!("cell-{index}"));
            store.insert(
                ContentRef(format!("r-3-{index}")),
                EditOp::Replace,
                "v".into(),
                InsertPosition::Before,
                cell,
                now,
            );
        }
        assert_eq!(store.entries.len(), MAX_PROPOSALS);
    }

    #[test]
    fn one_cell_read_through_two_targets_keeps_one_proposal() {
        let mut store = ProposalStore::new();
        let now = Instant::now();
        let version = node_version();
        let through_selection = store.insert(
            ContentRef("excel:book:selection:Sheet1!A1".into()),
            EditOp::Replace,
            "first".into(),
            InsertPosition::Before,
            version.clone(),
            now,
        );
        let through_region = store.insert(
            ContentRef("excel:book:region:Sheet1!A1".into()),
            EditOp::Replace,
            "second".into(),
            InsertPosition::Before,
            version.clone(),
            now,
        );
        assert!(
            store.take(&through_selection, now).is_none(),
            "the newer proposal supersedes the same cell read through another target"
        );
        assert!(store.take(&through_region, now).is_some());

        let held = store.insert(
            ContentRef("excel:book:region:Sheet1!A1".into()),
            EditOp::Replace,
            "third".into(),
            InsertPosition::Before,
            version.clone(),
            now,
        );
        store.invalidate(&version);
        assert!(
            store.take(&held, now).is_none(),
            "a write to the cell drops every proposal for it"
        );
    }

    fn write_tools(read: ContentRead, write: Arc<FakeWrite>) -> ContentTools {
        ContentTools::new(
            Arc::new(FakeWorkspace(WorkspaceRead::NotWorkspace)),
            Arc::new(FakeContent {
                read,
                seen: Mutex::new(None),
            }),
            write,
        )
    }

    fn applied(reference: &str, hash: &str) -> ContentApplied {
        ContentApplied {
            reference: ContentRef(reference.into()),
            version: Some(TargetVersion {
                workspace_id: WorkspaceId("word".into()),
                document_id: DocumentId("C:/docs/report.docx".into()),
                target_anchor: TargetAnchor("text_range:120".into()),
                target_hash: TargetHash(hash.into()),
            }),
            source: ContentSource::Com,
            rung: "word-range".into(),
            verified: true,
            undo_record_closed: true,
            effects: ContentApplyEffects {
                focus_changed: false,
                selection_known: true,
                selection_start: 125,
                selection_end: 125,
            },
        }
    }

    #[test]
    fn an_apply_with_a_version_writes_once_and_returns_the_new_version() {
        let write = FakeWrite::with(ContentApply::Applied(applied(
            "word:ref:selection:120",
            "sha1:new",
        )));
        let tools = write_tools(ContentRead::NotWorkspace, write.clone());
        let mut request = apply_without_version();
        request.expected_version = Some(node_version());
        let result = tools.call(&edit(request), &Cancel::default());
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        assert_eq!(*write.calls.lock().unwrap(), 1);
        assert_eq!(
            *write.seen.lock().unwrap(),
            Some(ContentApplyRequest {
                reference: ContentRef("r-1".into()),
                op: EditOp::Replace,
                value: "shorter".into(),
                position: InsertPosition::Before,
                expected_version: Some(node_version()),
            })
        );
        let text = evidence_text(&result);
        for expected in [
            "mode: apply",
            "op: replace",
            "result: applied",
            "ref: word:ref:selection:120",
            "workspace.id: word",
            "document.id: C:/docs/report.docx",
            "anchor: text_range:120",
            "version.hash: sha1:new",
            "source: com",
            "verified: yes",
            "undo.record: closed",
            "effects.focus: unchanged",
            "effects.selection: 125..125",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text:?}");
        }
    }

    #[test]
    fn a_proposal_apply_consumes_the_proposal_and_stales_its_siblings() {
        let write = FakeWrite::with(ContentApply::Applied(applied(
            "word:ref:selection:120",
            "sha1:new",
        )));
        let tools = write_tools(
            ContentRead::Nodes(ContentReadResult {
                nodes: vec![node("hello")],
                cursor: None,
                redacted: false,
                dirty: Some(true),
            }),
            write.clone(),
        );
        let proposed = tools.call(&edit(propose_request("hello there")), &Cancel::default());
        assert!(evidence_text(&proposed).contains("proposal.id: proposal-1"));
        let mut request = propose_request("hello there");
        request.mode = EditMode::Apply;
        request.proposal_id = Some("proposal-1".into());
        let result = tools.call(&edit(request.clone()), &Cancel::default());
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        assert_eq!(
            evidence_text(&result)
                .matches("proposal.id: proposal-1")
                .count(),
            1
        );
        let seen = write.seen.lock().unwrap().clone().expect("the write ran");
        assert_eq!(seen.expected_version, Some(node_version()));

        let replay = tools.call(&edit(request), &Cancel::default());
        assert_eq!(replay.issues[0].kind, IssueKind::Failed);
        assert!(replay.issues[0].message.contains("not a held proposal"));
        assert_eq!(
            *write.calls.lock().unwrap(),
            1,
            "a spent id never writes twice"
        );
    }

    #[test]
    fn a_proposal_apply_with_a_different_edit_is_refused_without_writing() {
        let write = FakeWrite::unreachable();
        let tools = write_tools(
            ContentRead::Nodes(ContentReadResult {
                nodes: vec![node("hello")],
                cursor: None,
                redacted: false,
                dirty: Some(true),
            }),
            write.clone(),
        );
        tools.call(&edit(propose_request("hello there")), &Cancel::default());
        let mut request = propose_request("other text");
        request.mode = EditMode::Apply;
        request.proposal_id = Some("proposal-1".into());
        let result = tools.call(&edit(request), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Failed);
        assert!(result.issues[0].message.contains("different"));
        assert_eq!(*write.calls.lock().unwrap(), 0);
    }

    #[test]
    fn a_refused_proposal_apply_keeps_the_proposal_for_a_retry() {
        let write = FakeWrite::with(ContentApply::NotDone(Issue::new(
            IssueKind::Failed,
            "the target changed since it was read; it was not written",
        )));
        let tools = write_tools(
            ContentRead::Nodes(ContentReadResult {
                nodes: vec![node("hello")],
                cursor: None,
                redacted: false,
                dirty: Some(true),
            }),
            write.clone(),
        );
        tools.call(&edit(propose_request("hello there")), &Cancel::default());
        let mut request = propose_request("hello there");
        request.mode = EditMode::Apply;
        request.proposal_id = Some("proposal-1".into());
        let refused = tools.call(&edit(request.clone()), &Cancel::default());
        assert!(refused.issues[0].message.contains("was not written"));

        let retry = tools.call(&edit(request), &Cancel::default());
        assert!(
            retry.issues[0].message.contains("was not written"),
            "the held proposal is still the one the write refused: {:?}",
            retry.issues[0].message
        );
        assert_eq!(
            *write.calls.lock().unwrap(),
            2,
            "a retry re-checks the target"
        );
    }

    #[test]
    fn a_not_done_apply_returns_its_issue() {
        let write = FakeWrite::with(ContentApply::NotDone(Issue::new(
            IssueKind::Failed,
            "the target changed since it was read; it was not written",
        )));
        let tools = write_tools(ContentRead::NotWorkspace, write);
        let mut request = apply_without_version();
        request.expected_version = Some(node_version());
        let result = tools.call(&edit(request), &Cancel::default());
        assert!(result.bundle.evidence.is_empty());
        assert!(result.issues[0].message.contains("was not written"));
    }

    #[test]
    fn only_a_target_change_counts_as_a_conflict() {
        assert_eq!(
            ContentApply::Applied(applied("r-1", "sha1:new")).outcome(),
            ToolOutcome::Ok
        );
        assert_eq!(
            ContentApply::Conflict(Issue::new(IssueKind::Failed, "no")).outcome(),
            ToolOutcome::Conflict
        );
        // A refusal for another reason stays explicit, is not a conflict, and is a write that
        // was not done rather than a hard failure.
        assert_eq!(
            ContentApply::NotDone(Issue::new(IssueKind::Unsupported, "no")).outcome(),
            ToolOutcome::Unsupported
        );
        assert_eq!(
            ContentApply::NotDone(Issue::new(IssueKind::Failed, "no")).outcome(),
            ToolOutcome::NotDone
        );
        assert_eq!(
            ContentApply::NotDone(Issue::new(IssueKind::PermissionDenied, "no")).outcome(),
            ToolOutcome::NotDone
        );
        assert_eq!(
            ContentApply::NeedsAuthorization { app: "Word".into() }.outcome(),
            ToolOutcome::NeedsAuthorization
        );
        assert_eq!(
            ContentApply::NotWorkspace.outcome(),
            ToolOutcome::Unsupported
        );
    }

    #[test]
    fn an_apply_awaiting_authorization_offers_the_resolved_request_to_the_panel() {
        let write = FakeWrite::with(ContentApply::NeedsAuthorization { app: "Word".into() });
        let tools = write_tools(ContentRead::NotWorkspace, write.clone());
        let mut request = apply_without_version();
        request.expected_version = Some(node_version());
        let result = tools.call(&edit(request), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::PermissionDenied);
        assert!(
            result.issues[0]
                .message
                .contains("nothing has been written yet")
        );
        assert!(result.bundle.evidence.is_empty(), "no write is claimed");
        let offer = tools.take_offer().expect("the panel is offered the write");
        assert_eq!(offer.app, "Word");
        assert_eq!(
            offer.request,
            ContentApplyRequest {
                reference: ContentRef("r-1".into()),
                op: EditOp::Replace,
                value: "shorter".into(),
                position: InsertPosition::Before,
                expected_version: Some(node_version()),
            },
            "the click reruns exactly the resolved request"
        );
        assert!(
            tools.take_offer().is_none(),
            "one offer is spent by the panel"
        );
        assert_eq!(*write.calls.lock().unwrap(), 1);
    }

    #[test]
    fn an_empty_insert_and_an_unverifiable_write_are_reported() {
        let write = FakeWrite::unreachable();
        let tools = write_tools(ContentRead::NotWorkspace, write.clone());
        let mut request = apply_without_version();
        request.op = EditOp::Insert;
        request.value = String::new();
        request.expected_version = Some(node_version());
        let result = tools.call(&edit(request), &Cancel::default());
        assert_eq!(result.issues[0].kind, IssueKind::Failed);
        assert!(result.issues[0].message.contains("empty"));
        assert_eq!(*write.calls.lock().unwrap(), 0);

        let unverified = FakeWrite::with(ContentApply::Applied(ContentApplied {
            version: None,
            verified: false,
            ..applied("word:ref:selection:120", "sha1:new")
        }));
        let tools = write_tools(ContentRead::NotWorkspace, unverified);
        let mut request = apply_without_version();
        request.expected_version = Some(node_version());
        let result = tools.call(&edit(request), &Cancel::default());
        assert_eq!(result.issues.len(), 2);
        let text = evidence_text(&result);
        assert!(text.contains("verified: no"));
        assert!(text.contains("new_version: unavailable"));
    }
}
