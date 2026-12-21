//! Commands the panel and Settings pages call.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ambient_rt::api::{
    ActionOffer, ActionOutcomeView, ActionStepView, ActionView, AgentRun, AgentSessionPort,
    BubbleOutcome, Cancel, CancelReason, CardKind, CardOutcome, Consent, ContentApplied,
    ContentApply, ContentApplyEffects, ContentApplyRequest, ContentOffer, ContentRead,
    ContentReadPort, ContentReadRequest, ContentReadResult, ContentWritePort, ContextEngine,
    GrantBudgetView, HuntInput, Lane, LookObservation, ModelMode, ModelRouter, PanelState,
    RunLimits, RunState, RunStep, Session, ToolDispatchPort, ToolHost, ToolOutcome, ToolPolicyPort,
    UsageTotals, WorkspaceRead, WorkspaceReadPort, encode_timeline, encode_tool_calls, fallback,
    hour_start, hunt, tool_specs,
};
use common::tokens::text_tokens;
use contracts::{
    ActMode, ActionBatchReport, ActionOutcome, ActionPolicy, ActionReport, ActionRequest,
    ActionTarget, Budget, ConfirmTicket, ContentAction, ContentNode, ContentRef, ContentSource,
    ContextBundle, ContextPacket, DocumentId, EvidenceContent, ImageConsent, ImagePart, Issue,
    IssueKind, NodeVerb, TargetAnchor, TargetHash, TargetModel, TargetVersion, TextBudget,
    ToolCall, ToolName, ToolResult, UsageMode, UsageOutcome, UsageTrigger, WorkspaceId,
};
use driver::{Permission, PermissionState};
use engines::api::Engines;
use guard::api::{AuthorizationScope, DEFAULT_AUTHORIZATION_BUDGET, Guard, GuardVerdict, Subject};
use media_manager::api::{EvidenceCachePort, HistoryErase};
use model_call::api::{
    AgentChoice, AgentError, AgentOutput, AgentProvider, AgentRound, AnswerStream,
    ClaudeCodeProvider, ModelConfig,
};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, LogicalSize, Manager, State};

use crate::companion::{
    AvatarView, BubbleAction, BubbleOrigin, BubbleView, CompanionAnalysisInput, HighlightView,
};
use crate::export::ExportDirView;
use crate::i18n::{LanguageSetting, fill, tr};
use crate::settings::{
    AllowedApp, HotKeyPreset, MAX_ALLOWED_APP_CHARS, MAX_ALLOWED_APPS, Settings, looks_like_path,
    normalize_path_id,
};
use crate::{App, PANEL, PANEL_WIDTH, PendingAction, PendingCard, PendingContent, lock};

// ---- panel ---------------------------------------------------------------------------------

pub fn emit_panel(app: &AppHandle) {
    let state = app.state::<App>();
    // Notes and snapshot under one lock: notes for one run never show under another.
    let snapshot = state.panel_snapshot();
    let _ = app.emit_to(PANEL, "panel-state", snapshot);
}

pub fn abort_task(state: &App) {
    if let Some(task) = lock(&state.task).take() {
        task.abort();
    }
}

/// The UI's streaming adapter: `ModelRouter::open_agent` opens the lane and the provider owns
/// the stream. `commands.rs` never calls `provider.ask` directly, so the router stays the one
/// execution seam.
struct ProviderAgentPort {
    provider: Arc<dyn AgentProvider>,
}

impl AgentSessionPort for ProviderAgentPort {
    fn open(&self, round: AgentRound) -> Result<AnswerStream, Issue> {
        Ok(self.provider.ask_round(round))
    }
}

/// The pre-dispatch catalog check (#432): a call to a name Tweakie does not offer is refused
/// before dispatch; an offered name is let through, including a malformed one so the dispatcher
/// can say exactly what was wrong (#431 review F1). `act` is not a permission here — Guard gates
/// it inside the engine registry, so a granted verb is still required for it to run.
struct ToolCatalog;

/// How recently the user must have touched the keyboard or mouse for a write to be refused
/// (#502). Best effort: a driver that cannot report idle time is treated as no signal.
const WRITE_IDLE_GUARD: Duration = Duration::from_millis(500);

/// Whether a content write may start (#502): the captured app must be the foreground app, and
/// the user must have paused. A different foreground app would make this a background write; a
/// recent keystroke or click means the target may change under the write. An unreadable focus is
/// refused rather than assumed; unreadable idle time is no signal.
///
/// A write the user just authorized is exempt: the click that granted it is itself a recent
/// input and puts Tweakie's panel in front, so both checks would refuse every authorized write.
/// The editor's span, document and IME checks still gate it.
fn write_ready(
    focused: driver::Result<driver::FocusedApp>,
    idle: driver::Result<Option<Duration>>,
    captured_app: Option<&str>,
    user_initiated: bool,
) -> Result<(), Issue> {
    if user_initiated {
        return Ok(());
    }
    match focused {
        Ok(focused) if focused.id.as_deref() == captured_app => {}
        Ok(_) => {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "the captured app is not in the foreground; nothing was written",
            ));
        }
        Err(_) => {
            return Err(Issue::new(
                IssueKind::Failed,
                "could not confirm the foreground app; nothing was written",
            ));
        }
    }
    if let Ok(Some(idle)) = idle
        && idle < WRITE_IDLE_GUARD
    {
        return Err(Issue::new(
            IssueKind::Failed,
            "the user is typing or using the mouse; nothing was written",
        ));
    }
    Ok(())
}

/// The ask's live workspace metadata, bounded content reads and the one write path: the Word
/// document or Excel workbook in the app this conversation captured. All three use the same
/// bounded STA workers as the other live Office reads; a capture without a workspace channel
/// answers `NotWorkspace` without a COM call. The write port asks Guard, the foreground and the
/// idle time before it reads or writes.
struct LiveWorkspace {
    reader: protocols::api::OfficeWorkspaceReader,
    content: protocols::api::OfficeContentReader,
    browser: protocols::api::LiveTextContentReader,
    browser_workspace: protocols::api::BrowserWorkspaceReader,
    word_editor: protocols::api::WordEditor,
    excel_editor: protocols::api::ExcelEditor,
    context: protocols::api::ReaderContext,
    driver: Arc<dyn driver::OsDriver>,
    guard: Arc<Guard>,
}

impl LiveWorkspace {
    fn for_packet(
        packet: &contracts::ContextPacket,
        live: Option<protocols::api::LiveHandle>,
        driver: Arc<dyn driver::OsDriver>,
        guard: Arc<Guard>,
    ) -> Self {
        Self {
            reader: protocols::api::OfficeWorkspaceReader::new(),
            content: protocols::api::OfficeContentReader::new(),
            browser: protocols::api::LiveTextContentReader::new(Arc::clone(&driver)),
            browser_workspace: protocols::api::BrowserWorkspaceReader::new(),
            word_editor: protocols::api::WordEditor::new(),
            excel_editor: protocols::api::ExcelEditor::new(),
            context: protocols::api::context_from_capture(packet, live),
            driver,
            guard,
        }
    }
}

impl WorkspaceReadPort for LiveWorkspace {
    fn current(&self, cancel: &Cancel) -> WorkspaceRead {
        if let protocols::api::BrowserWorkspaceRead::Workspace(info) =
            self.browser_workspace.read(&self.context)
        {
            return WorkspaceRead::Found {
                info: *info,
                issues: Vec::new(),
            };
        }
        match self.reader.read(&self.context, None, cancel) {
            Ok(protocols::api::OfficeWorkspaceRead::Document { workspace, issues }) => {
                WorkspaceRead::Found {
                    info: *workspace,
                    issues,
                }
            }
            Ok(protocols::api::OfficeWorkspaceRead::NoDocument) => WorkspaceRead::NoDocument,
            Ok(protocols::api::OfficeWorkspaceRead::NotWorkspace) => WorkspaceRead::NotWorkspace,
            Err(issue) => WorkspaceRead::Failed(issue),
        }
    }
}

impl ContentReadPort for LiveWorkspace {
    fn read(&self, request: &ContentReadRequest, cancel: &Cancel) -> ContentRead {
        // Word and Excel keep their channels; WPS Writer then serves its own read-only
        // Word-compatible channel. Any other app with a captured window goes through the generic
        // live-text read, so its channel never guesses at another app's document.
        if protocols::api::OfficeContentReader::applies(&self.context) {
            return self.read_office(request, cancel, true);
        }
        self.read_live_text(request, cancel)
    }

    fn validate(&self, request: &ContentReadRequest, cancel: &Cancel) -> ContentRead {
        if protocols::api::OfficeContentReader::applies(&self.context) {
            return self.read_office(request, cancel, false);
        }
        self.read_live_text(request, cancel)
    }
}

impl LiveWorkspace {
    fn read_office(
        &self,
        request: &ContentReadRequest,
        cancel: &Cancel,
        remember: bool,
    ) -> ContentRead {
        let reference = request
            .reference
            .as_ref()
            .map(|reference| reference.0.as_str());
        let read = if remember {
            self.content.read(
                &self.context,
                request.target,
                reference,
                request.cursor.as_deref(),
                None,
                cancel,
            )
        } else {
            self.content.read_validation(
                &self.context,
                request.target,
                reference,
                request.cursor.as_deref(),
                None,
                cancel,
            )
        };
        match read {
            Ok(protocols::api::OfficeContentRead::Word(
                protocols::api::WordContentRead::Slice(slice),
            )) => {
                let dirty = slice.document.saved.map(|saved| !saved);
                let next = slice.next;
                let cursor = next.map(|next| protocols::api::word_cursor(slice.target, next));
                let redacted = slice.redacted;
                ContentRead::Nodes(ContentReadResult {
                    nodes: vec![word_content_node(slice)],
                    cursor,
                    redacted,
                    dirty,
                })
            }
            Ok(protocols::api::OfficeContentRead::Word(protocols::api::WordContentRead::Empty)) => {
                ContentRead::Empty
            }
            Ok(protocols::api::OfficeContentRead::Word(
                protocols::api::WordContentRead::NoDocument,
            )) => ContentRead::NoDocument,
            Ok(protocols::api::OfficeContentRead::Word(
                protocols::api::WordContentRead::NotWord,
            ))
            | Ok(protocols::api::OfficeContentRead::NotWorkspace) => ContentRead::NotWorkspace,
            Ok(protocols::api::OfficeContentRead::Wps(protocols::api::WordContentRead::Slice(
                slice,
            ))) => {
                let next = slice.next;
                let cursor = next.map(|next| protocols::api::word_cursor(slice.target, next));
                let redacted = slice.redacted;
                ContentRead::Nodes(ContentReadResult {
                    nodes: vec![wps_content_node(slice)],
                    cursor,
                    redacted,
                    dirty: None,
                })
            }
            Ok(protocols::api::OfficeContentRead::Wps(protocols::api::WordContentRead::Empty)) => {
                ContentRead::Empty
            }
            Ok(protocols::api::OfficeContentRead::Wps(
                protocols::api::WordContentRead::NoDocument,
            )) => ContentRead::NoDocument,
            Ok(protocols::api::OfficeContentRead::Wps(
                protocols::api::WordContentRead::NotWord,
            )) => ContentRead::NotWorkspace,
            Ok(protocols::api::OfficeContentRead::Excel(
                protocols::api::ExcelContentRead::Cells(result),
            )) => ContentRead::Nodes(ContentReadResult {
                nodes: result.nodes,
                cursor: result.cursor,
                redacted: result.redacted,
                dirty: result.dirty,
            }),
            Ok(protocols::api::OfficeContentRead::Excel(
                protocols::api::ExcelContentRead::Empty,
            )) => ContentRead::Empty,
            Ok(protocols::api::OfficeContentRead::Excel(
                protocols::api::ExcelContentRead::NoDocument,
            )) => ContentRead::NoDocument,
            Ok(protocols::api::OfficeContentRead::Excel(
                protocols::api::ExcelContentRead::NotExcel,
            )) => ContentRead::NotWorkspace,
            Err(issue) => ContentRead::Failed(issue),
        }
    }

    fn read_live_text(&self, request: &ContentReadRequest, cancel: &Cancel) -> ContentRead {
        let target = match request.target {
            None => None,
            Some(contracts::ContentTarget::Selection) => {
                Some(protocols::api::LiveTextTarget::Selection)
            }
            Some(contracts::ContentTarget::Page) => Some(protocols::api::LiveTextTarget::Page),
            Some(contracts::ContentTarget::Paragraph | contracts::ContentTarget::Region) => {
                return ContentRead::Failed(Issue::new(
                    IssueKind::Unsupported,
                    "the live-text channel exposes a selection or a page; that target is not read",
                ));
            }
        };
        match self.browser.read(
            &self.context,
            target,
            request
                .reference
                .as_ref()
                .map(|reference| reference.0.as_str()),
            request.cursor.as_deref(),
            None,
            cancel,
        ) {
            Ok(protocols::api::LiveTextRead::Slice(slice)) => {
                let cursor = slice.next.map(|next| {
                    protocols::api::live_text_cursor(&slice.fingerprint, slice.target, next)
                });
                let redacted = slice.redacted;
                ContentRead::Nodes(ContentReadResult {
                    nodes: vec![live_text_content_node(*slice)],
                    cursor,
                    redacted,
                    dirty: None,
                })
            }
            Ok(protocols::api::LiveTextRead::Empty) => ContentRead::Empty,
            Ok(protocols::api::LiveTextRead::NotLive) => ContentRead::NotWorkspace,
            Err(issue) => ContentRead::Failed(issue),
        }
    }
}

impl ContentWritePort for LiveWorkspace {
    fn apply(&self, request: &ContentApplyRequest, cancel: &Cancel) -> ContentApply {
        self.write(request, cancel, false)
    }

    fn apply_authorized(&self, request: &ContentApplyRequest, cancel: &Cancel) -> ContentApply {
        self.write(request, cancel, true)
    }
}

impl LiveWorkspace {
    /// The one write path. `user_initiated` marks the rerun the card's click starts, which is
    /// the user's authorization and therefore exempt from the hands gate.
    fn write(
        &self,
        request: &ContentApplyRequest,
        cancel: &Cancel,
        user_initiated: bool,
    ) -> ContentApply {
        let Some(app) = self.context.app.as_ref().and_then(|app| app.id.as_deref()) else {
            return ContentApply::NotWorkspace;
        };
        // Only Word and Excel are writable. A WPS Writer, browser or generic live-text ref
        // cannot name an editable target, so the request is refused before Guard would offer a
        // card for it.
        if !protocols::api::OfficeContentReader::writable(&self.context) {
            return ContentApply::NotDone(Issue::new(
                IssueKind::Unsupported,
                "this channel is read-only; only Word and Excel content can be edited; nothing \
                 was written",
            ));
        }
        let edit = protocols::api::OfficeContentEdit {
            reference: request.reference.0.clone(),
            op: request.op,
            value: request.value.clone(),
            position: request.position,
            user_initiated,
        };
        // Pre-flight: a doomed edit is refused before Guard offers a card or spends a grant.
        match self.content.check(&self.context, &edit, None, cancel) {
            Ok(None) => {}
            Ok(Some(protocols::api::OfficeContentApply::Word(applied))) => {
                return word_content_apply(applied);
            }
            Ok(Some(protocols::api::OfficeContentApply::Excel(applied))) => {
                return excel_content_apply(applied);
            }
            Ok(Some(protocols::api::OfficeContentApply::NotWorkspace)) => {
                return ContentApply::NotWorkspace;
            }
            Err(issue) => return ContentApply::NotDone(issue),
        }
        // The user's hands (#502) guard typed entry: Excel types into its window, so it needs
        // the app in the foreground and the user paused. Word writes through a detached Range
        // and needs neither; the editor re-checks IME and the span inside the undo record.
        let needs_foreground = protocols::api::OfficeContentReader::needs_foreground(&self.context);
        let ready = |user_initiated: bool| {
            write_ready(
                self.driver.focused_app(),
                self.driver.idle_time(),
                self.context.app.as_ref().and_then(|app| app.id.as_deref()),
                user_initiated,
            )
        };
        // A model-initiated typed write that cannot start neither asks Guard (which would spend
        // a grant on a write refused before it begins) nor refuses flat: the authorization card
        // still comes up, and its click rerun is exempt and brings Excel forward to type.
        if needs_foreground && !user_initiated && ready(false).is_err() {
            return ContentApply::NeedsAuthorization {
                app: app.to_owned(),
            };
        }
        // Guard comes first: an unauthorized apply makes no write. NeedsAuthorization is the
        // panel's card, and a granted card reruns the held request.
        let action = ActionRequest {
            verb: "content.edit".into(),
            target: None,
            args: serde_json::Value::Null,
        };
        match self.guard.check(Subject::Action {
            request: &action,
            app,
            mode: ActMode::Inline,
        }) {
            Ok(GuardVerdict::Allow) => {}
            Ok(GuardVerdict::NeedsAuthorization) => {
                // The panel offers the card; the click grants and reruns the held request.
                return ContentApply::NeedsAuthorization {
                    app: app.to_owned(),
                };
            }
            Ok(GuardVerdict::NeedsConfirmation(_)) => {
                return ContentApply::NotDone(Issue::new(
                    IssueKind::PermissionDenied,
                    "the edit needs the user's confirmation; nothing was written",
                ));
            }
            Err(issue) => return ContentApply::NotDone(issue),
        }
        if needs_foreground && let Err(issue) = ready(user_initiated) {
            return ContentApply::NotDone(issue);
        }
        match self.content.apply(
            &self.context,
            &self.word_editor,
            &self.excel_editor,
            &edit,
            None,
            cancel,
        ) {
            Ok(protocols::api::OfficeContentApply::Word(applied)) => word_content_apply(applied),
            Ok(protocols::api::OfficeContentApply::Excel(applied)) => excel_content_apply(applied),
            Ok(protocols::api::OfficeContentApply::NotWorkspace) => ContentApply::NotWorkspace,
            Err(issue) => ContentApply::NotDone(issue),
        }
    }
}

/// One Word apply as the shared write-port outcome.
fn word_content_apply(applied: protocols::api::WordContentApply) -> ContentApply {
    match applied {
        protocols::api::WordContentApply::Applied(applied) => {
            let version = applied.hash.map(|hash| TargetVersion {
                workspace_id: WorkspaceId(protocols::api::WORD_WORKSPACE_ID.into()),
                document_id: DocumentId(applied.document_id.clone()),
                target_anchor: TargetAnchor(format!(
                    "{}:{}",
                    applied.target.as_str(),
                    applied.chunk_start
                )),
                target_hash: TargetHash(hash),
            });
            ContentApply::Applied(ContentApplied {
                reference: ContentRef(protocols::api::word_ref(
                    &applied.document_id,
                    applied.target,
                    applied.chunk_start,
                )),
                version,
                source: ContentSource::Com,
                rung: "word-range".into(),
                verified: applied.verified,
                undo_record_closed: applied.undo_record_closed,
                effects: ContentApplyEffects {
                    focus_changed: applied.effects.focus_changed,
                    selection_known: applied.effects.selection_known,
                    selection_start: applied.effects.selection_start,
                    selection_end: applied.effects.selection_end,
                },
            })
        }
        protocols::api::WordContentApply::NotDone(reason) => {
            let issue = Issue::new(
                IssueKind::Failed,
                format!("{}; the edit was not applied", reason.message()),
            );
            // The document, target or selection moved under the read. A distinct outcome keeps
            // these out of the other refusals in the evaluation.
            if matches!(
                reason,
                protocols::api::WordEditReason::TargetChanged
                    | protocols::api::WordEditReason::DocumentChanged
                    | protocols::api::WordEditReason::SelectionMoved
            ) {
                ContentApply::Conflict(issue)
            } else {
                ContentApply::NotDone(issue)
            }
        }
        protocols::api::WordContentApply::TargetChanged { current } => {
            ContentApply::Conflict(Issue::new(
                IssueKind::Failed,
                format!(
                    "the referenced text is no longer in the document; nothing was written. \
                     The target now reads:\n{current}"
                ),
            ))
        }
        protocols::api::WordContentApply::NotWord => ContentApply::NotDone(Issue::new(
            IssueKind::Unsupported,
            "the focused app is not Word; nothing was written",
        )),
        protocols::api::WordContentApply::NoDocument => ContentApply::NotDone(Issue::new(
            IssueKind::Unsupported,
            "Word has no open document; nothing was written",
        )),
    }
}

/// One Excel apply as the shared write-port outcome. An Excel selection is a cell range, not
/// the character offsets the shared effect fields carry, so it is reported as unobserved.
fn excel_content_apply(applied: protocols::api::ExcelContentApply) -> ContentApply {
    match applied {
        protocols::api::ExcelContentApply::Applied(applied) => {
            let version = applied.hash.map(|hash| TargetVersion {
                workspace_id: WorkspaceId(protocols::api::EXCEL_WORKSPACE_ID.into()),
                document_id: DocumentId(applied.document_id.clone()),
                target_anchor: TargetAnchor(applied.anchor.clone()),
                target_hash: TargetHash(hash),
            });
            ContentApply::Applied(ContentApplied {
                reference: ContentRef(applied.reference),
                version,
                // The value is typed into the cell: Excel keeps a COM assignment out of its
                // undo history.
                source: ContentSource::Input,
                rung: "excel-typing".into(),
                verified: applied.verified,
                undo_record_closed: applied.undo_record_closed,
                effects: ContentApplyEffects {
                    focus_changed: applied.effects.focus_changed,
                    selection_known: false,
                    selection_start: 0,
                    selection_end: 0,
                },
            })
        }
        protocols::api::ExcelContentApply::NotDone(reason) => {
            let issue = Issue::new(
                IssueKind::Failed,
                format!("{}; the edit was not applied", reason.message()),
            );
            if matches!(
                reason,
                protocols::api::ExcelEditReason::TargetChanged
                    | protocols::api::ExcelEditReason::TargetMoved
                    | protocols::api::ExcelEditReason::DocumentChanged
            ) {
                ContentApply::Conflict(issue)
            } else {
                ContentApply::NotDone(issue)
            }
        }
        protocols::api::ExcelContentApply::NotExcel => ContentApply::NotDone(Issue::new(
            IssueKind::Unsupported,
            "the focused app is not Excel; nothing was written",
        )),
        protocols::api::ExcelContentApply::NoDocument => ContentApply::NotDone(Issue::new(
            IssueKind::Unsupported,
            "Excel has no open workbook; nothing was written",
        )),
    }
}

/// One browser slice as a content node. The ref carries the page fingerprint, target and chunk;
/// the version hashes the raw slice, so a later read after a tab switch is refused.
fn live_text_content_node(slice: protocols::api::LiveTextSlice) -> ContentNode {
    ContentNode {
        reference: ContentRef(protocols::api::live_text_ref(
            slice.channel,
            &slice.fingerprint,
            slice.target,
            slice.chunk_start,
        )),
        kind: slice.target.kind(),
        text: Some(slice.text),
        value: None,
        actions: vec![ContentAction::Read],
        version: TargetVersion {
            workspace_id: WorkspaceId(slice.channel.workspace_id().into()),
            document_id: DocumentId(slice.document.id),
            target_anchor: TargetAnchor(format!("{}:{}", slice.target.as_str(), slice.chunk_start)),
            target_hash: TargetHash(slice.hash),
        },
        source: ContentSource::Uia,
        revision: None,
        children: Vec::new(),
    }
}

/// One WPS Writer slice as a read-only content node. The ref is the `wps:` one the channel
/// parses, and the version carries the WPS workspace id, so a Word edit ref cannot land here.
fn wps_content_node(slice: protocols::api::WordContentSlice) -> ContentNode {
    let reference = protocols::api::wps_ref(&slice.document.id, slice.target, slice.chunk_start);
    ContentNode {
        reference: ContentRef(reference),
        kind: slice.target.kind(),
        text: Some(slice.text),
        value: None,
        actions: vec![ContentAction::Read],
        version: TargetVersion {
            workspace_id: WorkspaceId(protocols::api::WPS_WORKSPACE_ID.into()),
            document_id: DocumentId(slice.document.id),
            target_anchor: TargetAnchor(format!("{}:{}", slice.target.as_str(), slice.chunk_start)),
            target_hash: TargetHash(slice.hash),
        },
        source: ContentSource::Com,
        revision: None,
        children: Vec::new(),
    }
}

/// One Word slice as a content node. The ref names the document, target and chunk; the version
/// hashes the raw slice, so a later edit compares against what Word holds, not the masked text.
fn word_content_node(slice: protocols::api::WordContentSlice) -> ContentNode {
    let mut actions = vec![ContentAction::Read];
    if slice.editable {
        actions.push(ContentAction::Replace);
        actions.push(ContentAction::Insert);
    }
    let reference = protocols::api::word_ref(&slice.document.id, slice.target, slice.chunk_start);
    ContentNode {
        reference: ContentRef(reference),
        kind: slice.target.kind(),
        text: Some(slice.text),
        value: None,
        actions,
        version: TargetVersion {
            workspace_id: WorkspaceId(protocols::api::WORD_WORKSPACE_ID.into()),
            document_id: DocumentId(slice.document.id),
            target_anchor: TargetAnchor(format!("{}:{}", slice.target.as_str(), slice.chunk_start)),
            target_hash: TargetHash(slice.hash),
        },
        source: ContentSource::Com,
        revision: None,
        children: Vec::new(),
    }
}

impl ToolPolicyPort for ToolCatalog {
    fn allow(&self, call: &ToolCall, _budget: Budget) -> Result<(), Issue> {
        match ToolName::parse(call.tool.name()) {
            Some(
                ToolName::WorkspaceCurrent
                | ToolName::ContentRead
                | ToolName::ContentEdit
                | ToolName::DesktopSnapshot
                | ToolName::DesktopRead
                | ToolName::DesktopWindows
                | ToolName::DesktopAct,
            ) => Ok(()),
            None => Err(Issue::new(
                IssueKind::Unsupported,
                format!("the tool `{}` is not one Tweakie offers", call.tool.name()),
            )),
        }
    }
}

/// Appends a mode resolution's degradation notes to `run`'s notes slot, but only while `run`
/// still owns the session and its notes. A newer ask or conversation can never receive — or
/// resurrect — an abandoned run's notes, and an empty list is a no-op.
fn push_run_notes(
    slot: &std::sync::Mutex<Option<(u64, Vec<String>)>>,
    session: &std::sync::Mutex<Session>,
    run: u64,
    issues: &[Issue],
) {
    if issues.is_empty() {
        return;
    }
    // A newer submit, a new conversation or a resume clears the notes and takes the session;
    // check ownership before touching the slot. Hold the guard across the write so the check
    // and the write are one critical section; the order (session, then notes) matches
    // `panel_snapshot` and the hunt's own notes write.
    let session = lock(session);
    if session.run_id() != run {
        return;
    }
    let mut slot = lock(slot);
    match slot.as_mut() {
        Some((owner, lines)) if *owner == run => {
            lines.extend(issues.iter().map(|issue| issue.message.clone()));
        }
        // Defensive: the slot may already belong to another run.
        Some(_) => {}
        None => {
            *slot = Some((
                run,
                issues.iter().map(|issue| issue.message.clone()).collect(),
            ));
        }
    }
}

/// Whether applying a run step ended the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StepOutcome {
    Continue,
    Finished,
}

/// Applies one step of run `run` to the session and the panel (#432). Text and status go
/// through the existing session writers; usage is charged once per `(run, round)`; a tool call
/// is only remembered, because the caller runs it after the stream that asked for it closes.
fn apply_run_step(
    handle: &AppHandle,
    state: &App,
    run: u64,
    step: RunStep,
    pending_tool: &mut Option<ToolCall>,
) -> StepOutcome {
    match step {
        RunStep::Text(chunk) => {
            // A false result means a newer ask or a cancel owns the session: stop the pump
            // rather than keep streaming into a run nobody can see.
            if !lock(&state.session).apply(run, AgentOutput::Text(chunk)) {
                return StepOutcome::Finished;
            }
        }
        RunStep::Status(status) => {
            if !lock(&state.session).apply(run, AgentOutput::Status(status)) {
                return StepOutcome::Finished;
            }
        }
        RunStep::Issue(issue) => {
            push_run_notes(
                &state.hunt_notes,
                &state.session,
                run,
                std::slice::from_ref(&issue),
            );
        }
        RunStep::Usage {
            round,
            input_tokens,
            output_tokens,
        } => {
            let mut session = lock(&state.session);
            session.charge_round(run, round, input_tokens, output_tokens);
            // A write or prune that failed after startup would otherwise degrade the ledger to
            // memory silently; log each such note once, as the app does for opening issues.
            for issue in session.ledger_mut().take_issues() {
                eprintln!("tweakie: usage ledger: {}", issue.message);
            }
        }
        RunStep::ToolCall(call) => {
            // Count the call the model asked for, even if policy refuses it: the cost line is
            // about what the run did, not only what it was allowed to do.
            if !lock(&state.session).note_tool_call(run) {
                return StepOutcome::Finished;
            }
            *pending_tool = Some(call);
        }
        // The closed tool set travels in the next round's notice. A round whose call was
        // refused at a limit still did tool work; count it before its usage arrives (#546 F4).
        RunStep::Finalize { refused_call, .. } => {
            if refused_call && !lock(&state.session).note_tool_call(run) {
                return StepOutcome::Finished;
            }
        }
        RunStep::Done => {
            finish_run(handle, state, run);
            return StepOutcome::Finished;
        }
        RunStep::Failed(issue) => {
            fail_run(handle, state, run, issue.message);
            return StepOutcome::Finished;
        }
        RunStep::Cancelled(_) => {
            cancel_run(handle, state, run);
            return StepOutcome::Finished;
        }
    }
    emit_panel(handle);
    StepOutcome::Continue
}

/// Ends run `run` as done: saves the conversation and notifies the companion, serialized with
/// Settings through the policy-change lock (the P1 behavior). Reached both from a `Done` step
/// and from a terminal state that arrived without one (#432 review F4); `finish` is a no-op
/// for a run that is no longer live, so a second call cannot end another ask.
fn finish_run(handle: &AppHandle, state: &App, run: u64) {
    let change = lock(&state.policy_change);
    let finished = lock(&state.session).finish(run);
    if let Some(mut conversation) = finished {
        conversation.allowed_apps = Some(current_allowlist(state));
        if let Err(e) = lock(&state.store).save(&conversation) {
            eprintln!("tweakie: could not save history: {e}");
        }
        emit_panel(handle);
        log_smoke(state);
        crate::notify_companion_turn_finished(handle, &conversation);
    }
    drop(change);
}

/// Ends run `run` with an error. No-op for a run that is no longer live (`fail` checks the id).
fn fail_run(handle: &AppHandle, state: &App, run: u64, message: String) {
    let ended = lock(&state.session).fail(run, message);
    if ended {
        emit_panel(handle);
    }
}

/// Ends run `run` as cancelled. `Session::cancel` clears whatever run is live, so it is only
/// called when this run still owns the session: a late `Cancelled` step from an abandoned task
/// must not wipe out the ask that replaced it (#432 review F1).
fn cancel_run(handle: &AppHandle, state: &App, run: u64) {
    {
        let mut session = lock(&state.session);
        if session.run_id() == run {
            session.cancel();
        }
    }
    emit_panel(handle);
}

/// Clears the cat's conversation animation when the submit task ends, whatever the outcome. A
/// failed provider call, a stopped hunt, a policy revocation or an aborted task never reach
/// `notify_companion_turn_finished`; without this the frozen chatbox keeps the cat in `typing`.
struct ChatActivityGuard {
    handle: AppHandle,
}

impl Drop for ChatActivityGuard {
    fn drop(&mut self) {
        let state = self.handle.state::<App>();
        // A newer submit sets `busy` before aborting this one, so only an idle session clears.
        // Hold the session lock across the check and the clear: `begin` cannot slip in between
        // them, and a newer run sets `typing` only after `begin`, so it can never be cleared here.
        let session = lock(&state.session);
        if !session.is_busy() {
            lock(&state.companion).set_chat_activity(None);
        }
    }
}

/// Debug builds under `TWEAKIE_SMOKE_QUESTION`: log the panel state once an answer ends.
fn log_smoke(state: &App) {
    if cfg!(debug_assertions) && std::env::var_os("TWEAKIE_SMOKE_QUESTION").is_some() {
        let shown = state.panel_snapshot();
        if !shown.busy {
            eprintln!(
                "tweakie smoke: {}",
                serde_json::to_string(&shown).unwrap_or_default()
            );
        }
    }
}

#[tauri::command]
pub fn panel_state(state: State<'_, App>) -> PanelState {
    state.panel_snapshot()
}

/// A structural description of an action's target for the card. It names the reference the model
/// read — snapshot and stable node id — never node text, a value or a window title.
pub(crate) fn target_summary(target: &Option<ActionTarget>) -> String {
    match target {
        Some(ActionTarget::Node(reference)) => {
            format!("{} · {}", reference.snapshot.0, reference.node.0)
        }
        Some(ActionTarget::Point { x, y }) => format!("{x:.3}, {y:.3}"),
        Some(ActionTarget::AxPath(path)) => path.clone(),
        Some(ActionTarget::Evidence(handle)) => handle.0.clone(),
        None => String::new(),
    }
}

fn action_mode(mode: ActMode) -> String {
    match mode {
        ActMode::Inline => "inline".into(),
        ActMode::Background => "background".into(),
    }
}

/// The engine writes its result audit line at dispatch, before the runtime verifies a scroll-to
/// against the renewed snapshot; record the final verdict as its own line. A failed append is
/// only a log gap: the action already ran and its result line exists.
fn record_verified_renewal(
    engines: &Engines,
    app: &str,
    mode: ActMode,
    request: &ActionRequest,
    report: &ActionReport,
) {
    let renewed = matches!(
        NodeVerb::parse(&request.verb),
        Some(NodeVerb::ScrollTo | NodeVerb::OpenMenu)
    );
    if renewed && report.receipt.verified {
        let _ = engines.record_verification(request, app, mode);
    }
}

/// Renews the store after a confirmed or authorized batch when its last step ran and renewed the
/// tree. Only a last scroll, scroll-to or open-menu can move it, and a stopped batch has no
/// report for that step.
fn renew_batch_last(
    pending: &PendingAction,
    batch: &mut ActionBatchReport,
    menu_before: &[driver::WindowId],
) {
    let Some(last_request) = pending.offer.steps.last() else {
        return;
    };
    let Some(last_report) = batch.reports.get_mut(pending.offer.steps.len() - 1) else {
        return;
    };
    pending
        .renewal
        .renew_report(last_request, last_report, menu_before, pending.offer.mode);
    record_verified_renewal(
        &pending.engines,
        &pending.offer.app,
        pending.offer.mode,
        last_request,
        last_report,
    );
    refresh_batch_verified(batch);
}

/// Re-derives the batch's verdict from its reports after a renewal. The run computed it before
/// the panel renewed the store, so a last-step receipt that verified only then would otherwise
/// show the card as unverified.
fn refresh_batch_verified(batch: &mut ActionBatchReport) {
    if let ActionOutcome::Done { verified, .. } = &mut batch.outcome {
        *verified = batch.reports.iter().all(|report| report.receipt.verified);
    }
}

/// The card for one action. The ticket is present only while the action waits for the user's yes.
pub(crate) fn action_view_of(offer: &ActionOffer) -> ActionView {
    ActionView {
        app: offer.app.clone(),
        verb: if offer.steps.is_empty() {
            offer.request.verb.clone()
        } else {
            "batch".into()
        },
        // A batch's preview is its steps; the first step's target would repeat one of them.
        target: if offer.steps.is_empty() {
            target_summary(&offer.request.target)
        } else {
            String::new()
        },
        steps: offer
            .steps
            .iter()
            .map(|step| ActionStepView {
                verb: step.verb.clone(),
                target: target_summary(&step.target),
            })
            .collect(),
        mode: action_mode(offer.mode),
        ticket: match &offer.report.outcome {
            ActionOutcome::NeedsConfirmation(ticket) => Some(ticket.0.clone()),
            _ => None,
        },
        needs_authorization: matches!(offer.report.outcome, ActionOutcome::NeedsAuthorization),
        irreversible: offer.irreversible,
        grant_budget: matches!(offer.report.outcome, ActionOutcome::NeedsAuthorization).then_some(
            GrantBudgetView {
                per_session: DEFAULT_AUTHORIZATION_BUDGET.per_session,
                per_hour: DEFAULT_AUTHORIZATION_BUDGET.per_hour,
            },
        ),
        always_refused: false,
        outcome: None,
    }
}

/// The card for the action waiting for the user: the offer's card plus the refusal the last
/// click on it produced, if any.
pub(crate) fn pending_view(pending: &PendingCard) -> ActionView {
    match pending {
        PendingCard::Action(action) => ActionView {
            always_refused: action.always_refused,
            ..action_view_of(&action.offer)
        },
        PendingCard::Content(content) => content_view(&content.offer),
    }
}

/// The card for a content write waiting for authorization. The target is structural — the ref
/// and its anchor — never document text or the proposed value.
fn content_view(offer: &ContentOffer) -> ActionView {
    let target = match &offer.request.expected_version {
        Some(version) => format!(
            "{} · {}",
            offer.request.reference.0, version.target_anchor.0
        ),
        None => offer.request.reference.0.clone(),
    };
    ActionView {
        app: offer.app.clone(),
        verb: "content.edit".into(),
        target,
        steps: Vec::new(),
        mode: "inline".into(),
        ticket: None,
        needs_authorization: true,
        irreversible: false,
        grant_budget: Some(GrantBudgetView {
            per_session: DEFAULT_AUTHORIZATION_BUDGET.per_session,
            per_hour: DEFAULT_AUTHORIZATION_BUDGET.per_hour,
        }),
        always_refused: false,
        outcome: None,
    }
}

/// Whether an authorization click may answer `offer`: only a card that asked for authorization,
/// and `Always` only when no confirmation is due. `irreversible_now` is read at click time, so a
/// policy edit after the card cannot turn an "always" click into an unconfirmed irreversible
/// run; an irreversible verb's card is the single merged confirmation and names no standing
/// choice.
fn may_authorize(offer: &ActionOffer, irreversible_now: bool, scope: AuthorizationScope) -> bool {
    matches!(offer.report.outcome, ActionOutcome::NeedsAuthorization)
        && !(scope == AuthorizationScope::Always && (offer.irreversible || irreversible_now))
}

fn issue_kind(issue: &Issue) -> String {
    kind_name(issue.kind)
}

fn kind_name(kind: IssueKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn action_outcome_view(report: &ActionReport) -> ActionOutcomeView {
    match &report.outcome {
        ActionOutcome::Done { rung, verified } => ActionOutcomeView::Done {
            rung: rung.clone(),
            dispatched: report.receipt.dispatched,
            verified: *verified,
        },
        ActionOutcome::NeedsConfirmation(_) => ActionOutcomeView::NeedsConfirmation,
        ActionOutcome::NeedsAuthorization => ActionOutcomeView::NeedsAuthorization,
        ActionOutcome::NotDone(issue) => ActionOutcomeView::NotDone {
            kind: issue_kind(issue),
            message: issue.message.clone(),
        },
    }
}

/// The card of a batch that ended. A stopped batch is a `not done` whose message names the step
/// that failed; the steps it left unrun are in the model's summary, not repeated on the card.
fn batch_outcome_view(batch: &ActionBatchReport) -> ActionOutcomeView {
    match &batch.outcome {
        ActionOutcome::Done { rung, verified } => ActionOutcomeView::Done {
            rung: rung.clone(),
            dispatched: batch.reports.iter().any(|report| report.receipt.dispatched),
            verified: *verified,
        },
        ActionOutcome::NeedsConfirmation(_) => ActionOutcomeView::NeedsConfirmation,
        ActionOutcome::NeedsAuthorization => ActionOutcomeView::NeedsAuthorization,
        ActionOutcome::NotDone(issue) => ActionOutcomeView::NotDone {
            kind: issue_kind(issue),
            message: issue.message.clone(),
        },
    }
}

/// The card of an action that already ended: granted, refused, or run after a confirmation.
fn settled_view(offer: &ActionOffer) -> ActionView {
    let mut view = action_view_of(offer);
    view.outcome = Some(action_outcome_view(&offer.report));
    view
}

/// The action card belongs to the ask that produced it. A new ask, a cancel, a new conversation
/// (including one the hotkey, tray or a bubble opens) or a resume drops a pending confirmation
/// with it, so an offer can never be confirmed against a snapshot from a replaced conversation.
pub(crate) fn clear_action(state: &App) {
    // One critical section: a worker that captured the epoch before this and writes afterwards
    // sees the new value while holding the same lock, so no write can slip between the bump and
    // the clear and resurrect the card.
    let mut action = lock(&state.action);
    action.epoch += 1;
    action.pending = None;
    action.last = None;
}

/// The panel's Confirm: runs the offered action through the same registry with the ticket Guard
/// issued. The ticket is single-use, so a second click cannot run it twice; the outcome replaces
/// the card and — like the confirmation itself — never enters the model's context.
#[tauri::command]
pub fn confirm_action(app: AppHandle, state: State<'_, App>, ticket: String) {
    let (pending, epoch) = {
        // Taking the card and capturing its generation in one critical section: a clear before
        // this leaves nothing to take, and a clear after it bumps the epoch the outcome is
        // compared against.
        let mut action = lock(&state.action);
        // Only an action card has a confirmation ticket; a content card is authorized, not
        // confirmed, and is left where it is.
        let pending = match action.pending.take() {
            Some(PendingCard::Action(pending)) => *pending,
            Some(other) => {
                action.pending = Some(other);
                return;
            }
            None => return,
        };
        // The buttons are spent the moment the user clicks; keep the row visible while the
        // action runs so the card does not jump, but without the ticket — the card must not
        // offer a second confirmation or carry the ticket in the panel state longer than the
        // click.
        action.last = Some(ActionView {
            ticket: None,
            ..action_view_of(&pending.offer)
        });
        (pending, action.epoch)
    };
    emit_panel(&app);
    tauri::async_runtime::spawn_blocking(move || {
        // The card may have waited on screen while the user was elsewhere: the app, process,
        // window and capture policy must still allow the action, or the click is answered
        // without spending the ticket.
        let started = std::time::Instant::now();
        let outcome = match pending.gate.check_authorized(pending.offer.mode) {
            Err(issue) => ActionOutcomeView::NotDone {
                kind: issue_kind(&issue),
                message: issue.message,
            },
            Ok(()) if !pending.offer.steps.is_empty() => {
                // The ticket covers the whole preview. Each step that runs spends its own
                // budget; the first failure stops the batch and leaves the rest unrun.
                let mut menu_before = None;
                let mut sample_last = |index: usize, request: &ActionRequest| {
                    if index + 1 == pending.offer.steps.len() {
                        menu_before =
                            Some(pending.renewal.menu_baseline(request, pending.offer.mode)?);
                    }
                    Ok(())
                };
                let mut batch = pending.engines.invoke_batch_confirmed_with(
                    &pending.offer.steps,
                    &pending.offer.app,
                    pending.offer.mode,
                    &ConfirmTicket(ticket),
                    &mut sample_last,
                );
                renew_batch_last(&pending, &mut batch, menu_before.as_deref().unwrap_or(&[]));
                batch_outcome_view(&batch)
            }
            Ok(()) => match pending
                .renewal
                .menu_baseline(&pending.offer.request, pending.offer.mode)
            {
                // Without the baseline an older popup could be read as the menu the press
                // opened, so the press is refused instead of risking that.
                Err(issue) => ActionOutcomeView::NotDone {
                    kind: issue_kind(&issue),
                    message: issue.message,
                },
                Ok(menu_before) => {
                    let mut report = pending.engines.invoke_confirmed(
                        &pending.offer.request,
                        &pending.offer.app,
                        pending.offer.mode,
                        &ConfirmTicket(ticket),
                    );
                    // A scroll confirmed here moves the tree under every reference; renew
                    // the store the model's references came from, as the inline path does.
                    pending.renewal.renew_report(
                        &pending.offer.request,
                        &mut report,
                        &menu_before,
                        pending.offer.mode,
                    );
                    record_verified_renewal(
                        &pending.engines,
                        &pending.offer.app,
                        pending.offer.mode,
                        &pending.offer.request,
                        &report,
                    );
                    action_outcome_view(&report)
                }
            },
        };
        let state = app.state::<App>();
        record_action_rerun(&state, started, action_view_tool_outcome(&outcome));
        {
            // Compare and write under the same lock the clear uses, so an outcome finishing as
            // the card is dropped cannot draw itself into the conversation after it.
            let mut action = lock(&state.action);
            if action.epoch != epoch {
                // The card was dropped while the action ran (a new ask, a cancel, a new
                // conversation or a resume); this outcome is not shown after that.
                return;
            }
            action.last = Some(ActionView {
                outcome: Some(outcome),
                ticket: None,
                ..action_view_of(&pending.offer)
            });
        }
        emit_panel(&app);
    });
}

/// The panel's authorization card: grant the app and verb for this conversation or always, then
/// run the action. The click is one card: the grant is written before the action runs, and an
/// irreversible verb's confirmation is consumed in the same click, so the user never sees an
/// authorization card followed by a second confirmation card. A failed grant or a gate that
/// closed while the card was visible reports why and runs nothing.
#[tauri::command]
pub fn authorize_action(app: AppHandle, state: State<'_, App>, scope: String) {
    let scope = match scope.as_str() {
        "session" => AuthorizationScope::Session,
        "always" => AuthorizationScope::Always,
        // The page only sends these two; an unknown value leaves the card in place.
        _ => return,
    };
    let (card, epoch) = {
        let mut action = lock(&state.action);
        let Some(card) = action.pending.take() else {
            return;
        };
        match card {
            PendingCard::Action(mut pending) => {
                // Only a card that asked for authorization can be answered here. A confirmation
                // card's Confirm consumes its single-use ticket through `confirm_action`; a
                // direct call must not turn that ticket into a standing grant and run the
                // irreversible action.
                let irreversible_now = if pending.offer.steps.is_empty() {
                    pending.engines.is_irreversible(&pending.offer.request.verb)
                } else {
                    pending
                        .offer
                        .steps
                        .iter()
                        .any(|step| pending.engines.is_irreversible(&step.verb))
                };
                if !may_authorize(&pending.offer, irreversible_now, scope) {
                    // A click-time irreversible verb cannot be granted for always. The restored
                    // card says so and disables that choice instead of redrawing it silently;
                    // answering or dismissing the card drops the flag with the card.
                    pending.always_refused = scope == AuthorizationScope::Always
                        && (pending.offer.irreversible || irreversible_now);
                    action.pending = Some(PendingCard::Action(pending));
                    drop(action);
                    // The page hides the card's buttons before calling; re-render the restored
                    // card so it does not stay un-actionable.
                    emit_panel(&app);
                    return;
                }
                // Keep the row visible while the grant and action run, without the buttons: the
                // card must not accept a second click or keep offering an authorization it
                // already took.
                action.last = Some(ActionView {
                    ticket: None,
                    needs_authorization: false,
                    ..action_view_of(&pending.offer)
                });
                record_card(&state, CardKind::Action, scope_card(scope));
                (PendingCard::Action(pending), action.epoch)
            }
            PendingCard::Content(pending) => {
                // A content edit has no ticket and no irreversible verb: both grant scopes run
                // the held request. The row stays visible while the grant and write run.
                action.last = Some(ActionView {
                    needs_authorization: false,
                    ..content_view(&pending.offer)
                });
                record_card(&state, CardKind::Content, scope_card(scope));
                (PendingCard::Content(pending), action.epoch)
            }
        }
    };
    emit_panel(&app);
    match card {
        PendingCard::Action(pending) => run_authorized_action(app, *pending, scope, epoch),
        PendingCard::Content(pending) => run_authorized_content(app, *pending, scope, epoch),
    }
}

/// Grants and runs an action card's request on a blocking worker.
fn run_authorized_action(
    app: AppHandle,
    pending: PendingAction,
    scope: AuthorizationScope,
    epoch: u64,
) {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<App>();
        let started = std::time::Instant::now();
        if let Err(issue) = pending.gate.check_authorized(pending.offer.mode) {
            record_action_rerun(&state, started, ToolOutcome::Failed);
            let mut action = lock(&state.action);
            if action.epoch != epoch {
                return;
            }
            action.pending = None;
            action.last = Some(ActionView {
                outcome: Some(ActionOutcomeView::NotDone {
                    kind: issue_kind(&issue),
                    message: issue.message,
                }),
                ticket: None,
                needs_authorization: false,
                ..action_view_of(&pending.offer)
            });
            drop(action);
            emit_panel(&app);
            return;
        }
        // One click grants every verb the card names and runs it. A batch stops at its first
        // failure; the card shows that step's issue.
        let outcome = if pending.offer.steps.is_empty() {
            // Sampled before the press, so an older popup cannot be read as the menu it opened.
            let menu_before = match pending
                .renewal
                .menu_baseline(&pending.offer.request, pending.offer.mode)
            {
                Ok(before) => before,
                Err(issue) => {
                    record_action_rerun(&state, started, ToolOutcome::Failed);
                    let mut action = lock(&state.action);
                    if action.epoch != epoch {
                        return;
                    }
                    action.pending = None;
                    action.last = Some(ActionView {
                        outcome: Some(ActionOutcomeView::NotDone {
                            kind: issue_kind(&issue),
                            message: issue.message,
                        }),
                        ticket: None,
                        needs_authorization: false,
                        ..action_view_of(&pending.offer)
                    });
                    drop(action);
                    emit_panel(&app);
                    return;
                }
            };
            let mut report = pending.engines.invoke_authorized_in(
                &pending.offer.request,
                &pending.offer.app,
                pending.offer.mode,
                scope,
                pending.generation,
            );
            // A scroll authorized here moves the tree under every reference; renew the store
            // the model's references came from, as the inline path does.
            pending.renewal.renew_report(
                &pending.offer.request,
                &mut report,
                &menu_before,
                pending.offer.mode,
            );
            record_verified_renewal(
                &pending.engines,
                &pending.offer.app,
                pending.offer.mode,
                &pending.offer.request,
                &report,
            );
            record_action_rerun(&state, started, action_tool_outcome(&report.outcome));
            action_outcome_view(&report)
        } else {
            // The last step's baseline is sampled after the earlier steps ran, so a popup they
            // opened cannot be read as the menu the last open-menu press opened.
            let mut menu_before = None;
            let mut sample_last = |index: usize, request: &ActionRequest| {
                if index + 1 == pending.offer.steps.len() {
                    menu_before = Some(pending.renewal.menu_baseline(request, pending.offer.mode)?);
                }
                Ok(())
            };
            let mut batch = pending.engines.invoke_batch_authorized_in_with(
                &pending.offer.steps,
                &pending.offer.app,
                pending.offer.mode,
                scope,
                pending.generation,
                &mut sample_last,
            );
            renew_batch_last(&pending, &mut batch, menu_before.as_deref().unwrap_or(&[]));
            record_action_rerun(&state, started, action_tool_outcome(&batch.outcome));
            batch_outcome_view(&batch)
        };
        // Compare and write under the same lock the clear uses, so an outcome finishing as the
        // card is dropped cannot draw itself into the conversation after it.
        let mut action = lock(&state.action);
        if action.epoch != epoch {
            return;
        }
        action.pending = None;
        action.last = Some(ActionView {
            outcome: Some(outcome),
            ticket: None,
            needs_authorization: false,
            ..action_view_of(&pending.offer)
        });
        drop(action);
        emit_panel(&app);
    });
}

/// Grants `content.edit` for this conversation or always, then reruns the held write through the
/// same port. The grant is generation-checked, so a click that arrives after a new or resumed
/// conversation is refused instead of granting into it; the port re-checks Guard, the foreground
/// app and the user's idle time before it reads or writes.
fn run_authorized_content(
    app: AppHandle,
    pending: PendingContent,
    scope: AuthorizationScope,
    epoch: u64,
) {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<App>();
        let started = std::time::Instant::now();
        let outcome = match state.guard.authorize_in(
            &pending.offer.app,
            "content.edit",
            ActMode::Inline,
            scope,
            pending.generation,
        ) {
            Err(issue) => {
                let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                lock(&state.tool_metrics).record_call(
                    SystemTime::now(),
                    ToolName::ContentEdit.as_str(),
                    Some("apply"),
                    ToolOutcome::Failed,
                    latency_ms,
                    None,
                );
                ActionOutcomeView::NotDone {
                    kind: issue_kind(&issue),
                    message: issue.message,
                }
            }
            Ok(_) => {
                // The card's rerun is the write that actually lands; the first attempt only
                // recorded that it was waiting. Record this one as the apply it turns out to be.
                let applied = pending
                    .write
                    .apply_authorized(&pending.offer.request, &Cancel::default());
                let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let undo = match &applied {
                    ContentApply::Applied(applied) => Some(applied.undo_record_closed),
                    _ => None,
                };
                lock(&state.tool_metrics).record_call(
                    SystemTime::now(),
                    ToolName::ContentEdit.as_str(),
                    Some("apply"),
                    applied.outcome(),
                    latency_ms,
                    undo,
                );
                match applied {
                    ContentApply::Applied(applied) => ActionOutcomeView::Done {
                        // The port names the rung it applied through; the adapter verified the
                        // replacement when it could read it back.
                        rung: applied.rung,
                        dispatched: true,
                        verified: applied.verified,
                    },
                    ContentApply::Conflict(issue) | ContentApply::NotDone(issue) => {
                        ActionOutcomeView::NotDone {
                            kind: issue_kind(&issue),
                            message: issue.message,
                        }
                    }
                    ContentApply::NeedsAuthorization { .. } => ActionOutcomeView::NotDone {
                        kind: kind_name(IssueKind::PermissionDenied),
                        message: "the authorization did not take effect; nothing was written"
                            .into(),
                    },
                    ContentApply::NotWorkspace => ActionOutcomeView::NotDone {
                        kind: kind_name(IssueKind::Unsupported),
                        message: "this ask was not captured over a document workspace".into(),
                    },
                }
            }
        };
        let mut action = lock(&state.action);
        if action.epoch != epoch {
            return;
        }
        action.pending = None;
        action.last = Some(ActionView {
            outcome: Some(outcome),
            ticket: None,
            needs_authorization: false,
            ..content_view(&pending.offer)
        });
        drop(action);
        emit_panel(&app);
    });
}

/// The tray's stop/resume title follows the gate, so the one item always names what a click
/// does next. The caller passes the gate it just read (the panel snapshot reads it for the card
/// anyway); the title is only rewritten when it changed.
pub(crate) fn refresh_action_item(state: &App, stopped: bool) {
    if let Some(item) = state.action_item.get() {
        let title = if stopped {
            tr("tray.actions-resume", "Resume actions")
        } else {
            tr("tray.actions-stop", "Stop actions")
        };
        if item.text().unwrap_or_default() != title {
            let _ = item.set_text(title);
        }
    }
}

/// The e-stop and its explicit resume, from the panel, the tray or the shortcut. Stopping sets
/// the runtime flag and the persisted policy, drops a pending confirmation and is audited by
/// Guard; resuming clears both and is audited. An action already inside the engine cannot be
/// recalled, but every later check refuses while the stop holds.
pub fn set_actions_stopped(app: &AppHandle, stopped: bool) -> Result<(), String> {
    let state = app.state::<App>();
    let outcome = if stopped {
        state.guard.stop()
    } else {
        state.guard.resume()
    };
    match &outcome.issue {
        // A change that fully landed clears the previous warning, so it never outlives its cause.
        None => *lock(&state.action_note) = None,
        // The tray and the shortcut have no place to show an error, so the failure becomes a
        // panel note. The outcome says whether the stop reached the file, so the note never
        // claims an audit failure for a write that did not happen. A resume that failed always
        // leaves actions stopped, audited or not.
        Some(issue) => {
            let note = if stopped && outcome.persisted {
                tr(
                    "panel.estop-stop-unaudited",
                    "The stop is saved, but it could not be audited: {note}.",
                )
            } else if stopped {
                tr(
                    "panel.estop-stop-unsaved",
                    "The stop was not saved: {note}. It holds until Tweakie restarts.",
                )
            } else {
                tr(
                    "panel.estop-resume-unsaved",
                    "The resume was not saved: {note}. Actions stay stopped.",
                )
            };
            *lock(&state.action_note) = Some(fill(&note, &[("note", issue.message.as_str())]));
        }
    }
    if stopped {
        // A stopping action's ticket must not stay on screen; Guard has also dropped it. Tools
        // still queued for the in-flight ask do not run either: the stop ends that ask's tools
        // while the answer may still stream to its close.
        state.cancel_tools();
        clear_action(&state);
    }
    // The live gate, not the requested switch: a failed resume leaves actions stopped, and the
    // title must still name the click that works.
    refresh_action_item(&state, state.guard.stopped());
    emit_panel(app);
    match outcome.issue {
        Some(issue) => Err(issue.message),
        None => Ok(()),
    }
}

/// The panel's e-stop button: the same switch as the tray item and the shortcut.
#[tauri::command]
pub fn set_action_estop(app: AppHandle, stopped: bool) -> Result<(), String> {
    set_actions_stopped(&app, stopped)
}

/// Revokes one standing grant from Settings. Serialized with the allowlist edits and the final
/// provider send, so an action cannot start on a grant this call is withdrawing. Returns the
/// fresh list so the page renders what the store now holds, not what it asked to remove.
#[tauri::command(async)]
pub fn revoke_action_grant(
    handle: AppHandle,
    state: State<'_, App>,
    app: String,
    verbs: Vec<String>,
    mode: ActMode,
) -> Result<GrantsRevokeView, String> {
    let _change = lock(&state.policy_change);
    let outcome = state
        .guard
        .revoke_grant(&app, &verbs, mode)
        .map_err(|issue| issue.message)?;
    // A card for the withdrawn grant can no longer run: an action card's ticket and a content
    // card's authorization both die with the grant. Drop it like an e-stop, instead of leaving a
    // button that would re-create the permission the user just revoked.
    let withdrawn = {
        let action = lock(&state.action);
        action
            .pending
            .as_ref()
            .is_some_and(|pending| card_withdrawn(pending, &app, &verbs, mode))
    };
    if withdrawn {
        // Guard already cancelled the action's ticket (a content card holds none), so only the
        // card goes; the run's other tools stay dispatchable.
        clear_action(&state);
    }
    emit_panel(&handle);
    // The store write already happened; a failed audit line is a warning on the fresh list,
    // never a failed revoke that leaves the row looking still in force.
    Ok(GrantsRevokeView {
        grants: grant_views(&state.guard.policy()),
        changed: outcome.changed,
        warning: outcome.issue.map(|issue| issue.message),
    })
}

/// Where an export was written, so Settings can show the full path and reveal its folder.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportSaved {
    path: String,
}

/// Exports the retained proactive look timeline as one JSON object per line, for the offline
/// replay. Metadata only, and reading it changes nothing in the loop.
#[tauri::command]
pub fn export_look_timeline(app: AppHandle, state: State<'_, App>) -> Result<ExportSaved, String> {
    let observations: Vec<LookObservation> = state
        .look_host
        .get()
        .map(|host| {
            lock(host)
                .diagnostics()
                .observations()
                .iter()
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let text = encode_timeline(&observations)?;
    save_export(&app, &state, "tweakie-look-timeline", &text)
}

/// Exports the retained tool-call timeline as one JSON object per line, for the offline
/// evaluation. Counts, tool names, latencies and outcomes; no document text.
#[tauri::command]
pub fn export_tool_calls(app: AppHandle, state: State<'_, App>) -> Result<ExportSaved, String> {
    let events: Vec<_> = lock(&state.tool_metrics).events().iter().cloned().collect();
    let text = encode_tool_calls(&events)?;
    save_export(&app, &state, "tweakie-tool-calls", &text)
}

fn save_export(
    app: &AppHandle,
    state: &App,
    stem: &str,
    text: &str,
) -> Result<ExportSaved, String> {
    let settings = lock(&state.settings).clone();
    let dir = crate::export::resolve(app, &settings)?;
    let path = crate::export::write(&dir, stem, text)?;
    let saved = path.to_string_lossy().into_owned();
    *lock(&state.last_export) = Some(path);
    Ok(ExportSaved { path: saved })
}

/// Opens the native folder picker and saves the choice. A cancelled dialog changes nothing,
/// and a save failure keeps the previous folder in memory and on disk.
#[tauri::command]
pub fn choose_export_dir(app: AppHandle, state: State<'_, App>) -> Result<ExportDirView, String> {
    match crate::export::pick_directory()? {
        Some(dir) => store_export_dir(&app, &state, Some(path_text(&dir))),
        None => Ok(current_export_dir(&app, &state)),
    }
}

/// Restores the built-in folder (`None`) or saves the folder the picker returned.
#[tauri::command]
pub fn set_export_dir(
    app: AppHandle,
    state: State<'_, App>,
    dir: Option<String>,
) -> Result<ExportDirView, String> {
    store_export_dir(&app, &state, dir)
}

/// Opens the folder holding the last export. The path is the one this process wrote, so the
/// page cannot point it at an arbitrary file.
#[tauri::command]
pub fn open_export_folder(state: State<'_, App>) -> Result<(), String> {
    let path = lock(&state.last_export).clone().ok_or_else(|| {
        tr(
            "error.export-none",
            "No evaluation export has been written yet.",
        )
    })?;
    crate::export::reveal(&path)
}

fn store_export_dir(
    app: &AppHandle,
    state: &App,
    dir: Option<String>,
) -> Result<ExportDirView, String> {
    let dir = dir
        .map(|dir| dir.trim().to_owned())
        .filter(|dir| !dir.is_empty());
    if let Some(dir) = &dir {
        let path = std::path::absolute(std::path::Path::new(dir)).map_err(|error| {
            fill(
                &tr(
                    "error.export-path",
                    "Could not resolve the export folder {path}: {error}.",
                ),
                &[("path", dir), ("error", &error.to_string())],
            )
        })?;
        if !path.is_dir() {
            return Err(fill(
                &tr(
                    "error.export-dir-not-folder",
                    "That path is not a folder: {path}. The export location was not changed.",
                ),
                &[("path", &path_text(&path))],
            ));
        }
    }
    let previous = std::mem::replace(&mut lock(&state.settings).export_dir, dir);
    if let Err(error) = state.save_settings() {
        lock(&state.settings).export_dir = previous;
        return Err(error);
    }
    Ok(current_export_dir(app, state))
}

fn current_export_dir(app: &AppHandle, state: &App) -> ExportDirView {
    let settings = lock(&state.settings).clone();
    crate::export::view(app, &settings)
}

fn path_text(path: &std::path::Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The panel's Dismiss: the offered action never runs. The card records that the user said no
/// until the next ask.
#[tauri::command]
pub fn dismiss_action(app: AppHandle, state: State<'_, App>) {
    let mut action = lock(&state.action);
    let Some(pending) = action.pending.take() else {
        return;
    };
    let card = match &pending {
        PendingCard::Action(action) => action_view_of(&action.offer),
        PendingCard::Content(content) => content_view(&content.offer),
    };
    // A confirmation card's Dismiss is the irreversible verb's own answer, not authorization
    // friction, so only an authorization card is counted as declined.
    let declined = match &pending {
        PendingCard::Action(action) => matches!(
            &action.offer.report.outcome,
            ActionOutcome::NeedsAuthorization
        )
        .then_some(CardKind::Action),
        PendingCard::Content(_) => Some(CardKind::Content),
    };
    action.last = Some(ActionView {
        outcome: Some(ActionOutcomeView::Dismissed),
        ticket: None,
        needs_authorization: false,
        ..card
    });
    drop(action);
    if let Some(kind) = declined {
        record_card(&state, kind, CardOutcome::Declined);
    }
    emit_panel(&app);
}

/// The screenshot taken at submit, only when the ask sends an image (#605). No pixels are read
/// when capture is paused or the app-access policy changed since the look was captured; the note
/// says why the image is missing.
fn submit_screenshot(
    driver: &dyn driver::OsDriver,
    packet: &contracts::ContextPacket,
    policy_revision: u64,
) -> (Option<driver::Screenshot>, Vec<String>) {
    if let Some(issue) = protocols::api::capture_pause_issue(driver) {
        return (None, vec![issue.message]);
    }
    if driver.capture_policy_revision() != policy_revision {
        return (
            None,
            vec!["app access changed before the screenshot; it was not taken".into()],
        );
    }
    let request = driver::ScreenshotRequest {
        display: packet.screenshot_display.map(driver::DisplayId),
        include_cursor: packet.cursor_in_screenshot.is_some(),
        ..Default::default()
    };
    match driver.screenshot(&request) {
        Ok(screenshot) => (Some(screenshot), Vec::new()),
        Err(error) => (None, vec![error.to_string()]),
    }
}

#[tauri::command]
pub fn submit(app: AppHandle, state: State<'_, App>, question: String) {
    let policy_revision = state.driver.capture_policy_revision();
    // The cache session this ask belongs to, captured before anything else can switch the
    // conversation: a later clear makes it stale and the hunt's inserts are refused (#4).
    let cache_session = state.evidence_cache.session();
    // The previous finished turn's base for this ask's text diff (#4, slice F), read under the
    // same lock as `begin`: a turn finishing between the two would otherwise leave this ask with
    // the turn before it as its base. Once `begin` takes the run, a later `finish` of the old
    // run is refused, so the cloned base is the one the model sees last in history.
    let Some((run, previous)) = ({
        let mut session = lock(&state.session);
        let previous = session.baseline();
        session.begin(&question).map(|run| (run, previous))
    }) else {
        return;
    };
    // An in-flight look refresh belongs to the look before this question and must not land.
    state.look_refresh.discard();
    // The action card describes the previous ask; this one starts with none.
    clear_action(&state);
    // The execution shape is this conversation's static choice, read once per submit: a switch
    // during the answer affects only the next question (ADR-0011, P3 §4.2). `None` replays as
    // single-turn; the router validates the pair and `AgentRun` degrades a provider that cannot
    // run Tweakie's tools with a visible note.
    let mode = lock(&state.session).mode();
    // A stale return tail from an abandoned submit must not keep recording. Do this only after
    // `begin` accepted the question: a second submit while one is running must not cancel the
    // first one's tail.
    state.cancel_return_tail();
    state.refresh_proxy();
    // The hunt's notes and trace belong to this ask.
    lock(&state.hunt_notes).take();
    lock(&state.hunt_trace).take();
    let Some(provider) = lock(&state.provider).clone() else {
        lock(&state.session).fail(run, AgentError::NotConfigured.to_string());
        return emit_panel(&app);
    };
    // The tail captured after the previous turn belongs to this one.
    if let Some(tail) = state.take_post_tail() {
        lock(&state.session).attach_tail(run, tail);
    }
    emit_panel(&app);
    crate::notify_companion_thinking(&app);

    let recording = state.recorder.is_recording();
    let supports_images = provider.supports_images();
    let tails = state.tails.clone();
    let tail_cancel = Cancel::default();
    *lock(&state.return_tail_cancel) = Some((run, tail_cancel.clone()));
    let hunt_cancel = Cancel::default();
    *lock(&state.hunt_cancel) = Some((run, hunt_cancel.clone()));
    // The token this run's tool calls observe: a cancel, close, reset or newer ask cancels it,
    // so the one dispatch that can write cannot start after the ask has ended.
    let tool_cancel = Cancel::default();
    *lock(&state.tool_cancel) = Some((run, tool_cancel.clone()));
    // The look's reader read (spec §3.0). Taking the slot stops its completion update from
    // racing this ask's payload; the hunt joins it on its own worker instead of reading again,
    // which the frontmost panel would refuse. A follow-up has no look job and serves the read
    // retained from the look instead of leaving the text tier out of the bundle.
    // Read the epoch before taking the job: a policy save landing between the take and an
    // epoch read would find the slot empty and leave this submit under the new epoch.
    let read_epoch = lock(&state.session).read_epoch();
    let reader_job = lock(&state.reader_job).take();
    let retained_read = if reader_job.is_none() {
        lock(&state.session).retained_read().cloned()
    } else {
        None
    };
    let asked = question.trim().to_owned();
    let asked_for_error = asked.clone();
    let handle = app.clone();
    let task = tauri::async_runtime::spawn(async move {
        let state = handle.state::<App>();
        let _chat_activity = ChatActivityGuard {
            handle: handle.clone(),
        };
        // The hunt reads the packet captured before any Tweakie UI appeared, never the screen
        // again (invariant 6), so it runs on a blocking worker beside the grace (#4). The copies
        // happen here, off the command thread: the packet and clip carry screen frames.
        let (packet, clip) = {
            let session = lock(&state.session);
            (session.context().clone(), session.clip())
        };
        // Shared with the hunt: if it panics or is aborted, the ask still sends what the capture
        // had rather than an empty bundle (#4).
        let packet = Arc::new(packet);
        let hunting = Arc::clone(&packet);
        // The ask's full items go here, so its handles can be expanded later in this session
        // (#4, slice E).
        let cache = Arc::clone(&state.evidence_cache);
        // The loaded rules decide the text floor and the image consent for this ask.
        let rules = lock(&state.rules).clone();
        let text_floor = rules.proactive.text_floor_tokens;
        let image_consent = rules.proactive.image_consent;
        let dialogue_body = rules.proactive.dialogue_body_tokens;
        let registry = Arc::clone(&state.readers);
        // No built-in Visual class remains after #417; the screen follows the text floor.
        let visual_app = false;
        let payload_rules = rules;
        // The screenshot is taken at submit, only when the ask sends an image (#605).
        let driver = state.driver.clone();
        let media = ambient_rt::api::media_port(Arc::clone(&state.media));
        let app_allowed = packet
            .app_id
            .as_deref()
            .is_some_and(|id| state.capture_allows(id));
        // The hunt's capture lives here too, so a panicking hunt still sends and records the
        // submit-time screenshot (#605 review F5).
        type SavedCapture = (Option<ImagePart>, Vec<String>, Arc<ContextPacket>);
        let saved_capture: Arc<std::sync::Mutex<Option<SavedCapture>>> =
            Arc::new(std::sync::Mutex::new(None));
        let capture_slot = Arc::clone(&saved_capture);
        let hunt = tauri::async_runtime::spawn_blocking(move || {
            // Join the read started before the panel appeared (spec §3.0); an empty pre-read
            // leaves the ladder bound to the pre-UI context. A follow-up serves the look's
            // retained read, so the reader item and its text tier stay in the catalog.
            let rung = match reader_job {
                Some(job) => crate::reader_job::reader_port(job),
                None => retained_read
                    .map(|read| crate::reader_job::retained_rung(registry, dialogue_body, read)),
            };
            let readers = rung.as_ref().map(crate::reader_job::ReaderRung::port);
            // Decide the image from the pre-read body before the assembler prices one: a
            // sufficient fallback body would only have the image stripped afterwards, after the
            // assembler had already evicted text to make room. `never`, and a text-only model,
            // stay text-only. An unknown body (follow-up or timeout) keeps the image until the
            // final request filter proves it unnecessary.
            let hunt_images = supports_images
                && probe::api::ask_sends_image(
                    image_consent,
                    rung.as_ref()
                        .and_then(crate::reader_job::ReaderRung::body_tokens),
                    text_floor,
                    visual_app,
                );
            // The opening ask serves a pre-read and keeps the screen; a follow-up has no
            // pre-read and takes the ladder's usual replacement rule.
            let keep_screen = readers.is_some();
            // #605: the hotkey capture kept no pixels; take the screenshot now, only when the
            // ask sends an image, and hunt the packet that carries it.
            let mut captured_packet = None;
            let mut captured_image = None;
            let mut shot_issues = Vec::new();
            if hunt_images && hunting.screenshot_jpeg.is_none() {
                let (screenshot, issues) = submit_screenshot(&*driver, &hunting, policy_revision);
                shot_issues.extend(issues);
                if let Some(screenshot) = screenshot {
                    let mut updated = (*hunting).clone();
                    updated.screenshot_width = screenshot.width;
                    updated.screenshot_height = screenshot.height;
                    updated.screenshot_display = Some(screenshot.display.0);
                    updated.screenshot_jpeg = Some(screenshot.jpeg);
                    let capture = probe::api::CapturePolicy {
                        paused: false,
                        app_excluded: !app_allowed,
                        frontmost_app: updated.app_id.as_deref(),
                    };
                    let reason = probe::api::dialogue_image_reason(
                        rung.as_ref()
                            .and_then(crate::reader_job::ReaderRung::body_tokens),
                        text_floor,
                        visual_app,
                    );
                    let (image, issues) = probe::api::image_part(
                        &updated,
                        &*media,
                        &capture,
                        reason,
                        image_consent,
                        probe::api::SCREENSHOT_TTL,
                    );
                    shot_issues.extend(issues.into_iter().map(|issue| issue.message));
                    captured_image = image;
                    captured_packet = Some(updated);
                }
            }
            let hunt_packet: Arc<ContextPacket> = match captured_packet {
                Some(packet) => Arc::new(packet),
                None => Arc::clone(&hunting),
            };
            *crate::lock(&capture_slot) = Some((
                captured_image.clone(),
                shot_issues.clone(),
                Arc::clone(&hunt_packet),
            ));
            let outcome = hunt(
                HuntInput {
                    packet: &hunt_packet,
                    clip,
                    question: &asked,
                    lane: Lane::Quick,
                    supports_images: hunt_images,
                    recording,
                    cache_session,
                    previous,
                    text_floor,
                    readers,
                    keep_screen,
                    visual_app,
                },
                cache,
                hunt_cancel,
            );
            // The rung comes back so the payload takes only its notes, and only if it ran.
            (outcome, rung, captured_image, shot_issues)
        });
        // The grace and the tail block; keep them off the async workers.
        let tail = if recording {
            let cancel = tail_cancel.clone();
            tauri::async_runtime::spawn_blocking(move || tails.settle_return(cancel))
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        // The user stayed in Tweakie: the first departure after this turn goes to the next.
        let stay = recording && tail.is_none();
        if !state.settle_return_tail(run, stay) {
            // A cancel, close, new conversation or resume already ended the run, so `fail` is a
            // no-op there. Turning recording off only cancels the tail, so end the run here
            // instead of leaving the panel busy with no answer.
            let ended = lock(&state.session).fail(
                run,
                "Recent activity was turned off while waiting for the after-asking tail.".into(),
            );
            if ended {
                emit_panel(&handle);
            }
            return;
        }
        if let Some(tail) = tail {
            if !lock(&state.session).attach_tail(run, tail) {
                return;
            }
            emit_panel(&handle);
        }

        // The question waits for both: the hunt's bundle and the settled tails. The session puts
        // the return tail on the bundle, as its own block (#4, slice D).
        let hunted = hunt.await;
        // A newer submit owns the slot by now if this run was abandoned: its notes and its hunt
        // are not ours to touch.
        {
            let mut slot = lock(&state.hunt_cancel);
            match slot.as_ref() {
                Some((owner, _)) if *owner == run => *slot = None,
                _ => {
                    // The hunt was stopped after the grace settled — recording turned off, a
                    // close, a new conversation. If the run is still live, end it here: nothing
                    // else would, and the panel would stay busy with no answer.
                    let ended = lock(&state.session).fail(
                        run,
                        "The hunt was stopped before this question could be sent.".into(),
                    );
                    if ended {
                        emit_panel(&handle);
                    }
                    return;
                }
            }
        }
        // Build the fallback only for a run that still owns its slot: an abandoned run's bundle
        // is never sent, so it must not spend the cache's room or copy its images (#4).
        let (mut outcome, rung, captured_image, shot_issues) = match hunted {
            Ok(four) => four,
            // A panicked or cancelled hunt must not cost the ask its context: send the capture
            // unfiltered and say why (#4).
            Err(e) => {
                let saved = crate::lock(&saved_capture).take();
                let (image, issues, saved_packet) = match saved {
                    Some((image, issues, packet)) => (image, issues, Some(packet)),
                    None => (None, Vec::new(), None),
                };
                (
                    fallback(
                        saved_packet.as_deref().unwrap_or(&packet),
                        Issue::new(IssueKind::Failed, format!("the hunt did not finish: {e}")),
                        state.evidence_cache.as_ref(),
                        cache_session,
                    ),
                    None,
                    image,
                    issues,
                )
            }
        };
        // The payload's reader part follows the hunt's bundle even when no rung ran, so the
        // panel never advertises a reader the request lacks. The rung's own notes are the only
        // capture notes merged (F8), and a run that still owns the session under the same ask
        // policy also keeps the served evidence for later follow-ups.
        let mut policy_current = true;
        let mut applied_issues = Vec::new();
        {
            let mut session = lock(&state.session);
            if session.run_id() == run {
                policy_current = session.read_epoch() == read_epoch;
                if policy_current
                    && let Some(read) = rung
                        .as_ref()
                        .and_then(crate::reader_job::ReaderRung::retained)
                {
                    session.retain_read_if(read_epoch, read);
                }
                if policy_current {
                    // The submit-time screenshot becomes the look's image before the bundle's
                    // reader decision can keep or clear it (#605).
                    session.set_look_image(captured_image);
                }
                if let Some(payload) = session.payload_mut() {
                    for issue in &shot_issues {
                        if !payload.sensors.capture_issues.contains(issue) {
                            payload.sensors.capture_issues.push(issue.clone());
                        }
                    }
                    if policy_current {
                        applied_issues = rung
                            .as_ref()
                            .and_then(crate::reader_job::ReaderRung::reported)
                            .unwrap_or_default();
                        crate::reader_job::apply_bundle(
                            payload,
                            &outcome.bundle.evidence,
                            &applied_issues,
                            &payload_rules,
                            supports_images,
                        );
                    } else {
                        payload.reader = None;
                    }
                }
                if policy_current && !applied_issues.is_empty() {
                    session.note_reader_issues(&applied_issues);
                }
            }
        }
        if !policy_current {
            // A policy change during the hunt invalidated the rung; drop its reader evidence from
            // the bundle so the sent request matches the cleared payload mirror.
            outcome
                .bundle
                .evidence
                .retain(|item| probe::api::reader_part(item).is_none());
        }
        let notes: Vec<String> = outcome
            .issues
            .iter()
            .map(|issue| issue.message.clone())
            .collect();
        // The trace is the hunt's only upward channel (#170 rule 12): keep what the plan and the
        // executor decided beside the issues.
        let trace: Vec<String> = outcome
            .trace
            .iter()
            .map(|event| {
                let box_name = event
                    .source
                    .strip_prefix("hunter.")
                    .unwrap_or(&event.source);
                format!("{box_name}: {}", event.message)
            })
            .collect();
        // Keyed to this run, and written only while it is still the panel's: a task preempted by
        // a new conversation, a resume or a newer submit must not put its notes back over that
        // one's. The session lock comes first, as in `App::panel_snapshot` (#4).
        {
            let session = lock(&state.session);
            if session.run_id() == run {
                *lock(&state.hunt_notes) = Some((run, notes));
                *lock(&state.hunt_trace) = Some((run, trace));
            }
        }
        let Some(mut request) = lock(&state.session).request(run, outcome.bundle) else {
            // The run ended between the slot check and here: its hunt's notes describe an ask
            // that will never be sent. Clear only what this run wrote: a newer ask may already
            // own the slots.
            for slot in [&state.hunt_notes, &state.hunt_trace] {
                let mut slot = lock(slot);
                if slot.as_ref().is_some_and(|(owner, _)| *owner == run) {
                    *slot = None;
                }
            }
            return;
        };
        // The request is built from the hunt bundle, so the image policy belongs here, after the
        // reader's final body is known. `Never` and a text-only model send none; `Fallback` keeps
        // the one screen only when the body is missing, empty or short, or the app is Visual.
        let reader_body =
            probe::api::first_body(&request.bundle.evidence).map(|part| text_tokens(&part.body));
        let final_rules = lock(&state.rules).clone();
        let send_images = supports_images
            && probe::api::ask_sends_image(
                final_rules.proactive.image_consent,
                reader_body,
                final_rules.proactive.text_floor_tokens,
                visual_app,
            );
        probe::api::limit_ask_images(&mut request.bundle, send_images);
        // Mirror what the filtered request actually keeps, not what it intended to keep: the
        // assembler can trim the body below the floor, and a pre-read body can leave the hunt
        // text-only, so `send_images` alone can disagree with the bundle. When the request keeps
        // no image the mirror is cleared; when it keeps one, the look's `MediaRef` is restored.
        let kept_image = request
            .bundle
            .evidence
            .iter()
            .any(|item| matches!(item.content, EvidenceContent::Image(_)));
        {
            // A newer ask may own the session by now: change only this run's mirror, or the
            // superseded task would hide the next ask's image while its request still sends it.
            let mut session = lock(&state.session);
            if session.run_id() == run {
                session.set_image_kept(kept_image);
                let restored = kept_image
                    .then(|| session.look_image().cloned())
                    .flatten()
                    .map(|mut image| {
                        image.reason = probe::api::dialogue_image_reason(
                            reader_body,
                            final_rules.proactive.text_floor_tokens,
                            visual_app,
                        );
                        image.consent = final_rules.proactive.image_consent;
                        image
                    });
                if let Some(payload) = session.payload_mut() {
                    payload.image = restored;
                }
            }
        }
        // The usage record names the provider and counts what was sent, never the text itself.
        // The run may have been abandoned between `request` and here; the checked setter refuses
        // to overwrite the next run's record.
        let (images, body_chars) = usage_facts(&request.bundle, supports_images);
        if !lock(&state.session).set_usage_context(run, provider.display_name(), images, body_chars)
        {
            return;
        }
        // ADR-0011: the execution shape is the caller's static choice, read once before this
        // task started. The router validates it and reports a degradation where the answer's
        // notes go; a provider that cannot run Tweakie's tools is degraded by `AgentRun` with a
        // visible note. The request is moved, so the image filter above reaches the provider
        // exactly as planned. Planning stays outside `policy_change`: it reads only rules and
        // the request.
        let router = ModelRouter::new(
            lock(&state.rules).clone(),
            ContextEngine::new(TargetModel {
                supports_images,
                ..TargetModel::default()
            }),
        );
        let mut plan = router.plan_request(request, mode, None, 0);
        // The run owns the request: every round re-sends the question, bundle and history, as
        // the provider APIs are stateless (#431). The plan itself stays for each opening.
        let Some(initial) = plan.request.take() else {
            let ended =
                lock(&state.session).fail(run, "the agent lane plan carries no request".into());
            if ended {
                emit_panel(&handle);
            }
            return;
        };
        let target = TargetModel {
            supports_images,
            ..TargetModel::default()
        };
        let (mut agent, mut steps) = AgentRun::start(
            initial,
            mode,
            provider.tool_support(),
            target,
            RunLimits::from_budget(plan.budget),
            tool_specs(),
        );
        // The content tools read the bound workspace; the desktop tools read the accessibility
        // tree of the window this conversation captured. None of them captures again, clicks,
        // focuses or moves the pointer.
        // The capture binding lets a browser read keep reading after the panel takes focus.
        let desktop_binding = lock(&state.session).desktop_binding().cloned();
        let live = desktop_binding
            .as_ref()
            .map(|binding| protocols::api::LiveHandle {
                app_id: binding.app_id.clone(),
                pid: binding.pid,
                window: binding.window,
                process_started_at: binding.started_at,
            });
        let workspace = Arc::new(LiveWorkspace::for_packet(
            &packet,
            live,
            state.driver.clone(),
            Arc::clone(&state.guard),
        ));
        let tools = ToolHost::new(
            state.driver.clone(),
            state.driver.capture_policy(),
            desktop_binding,
            workspace.clone(),
            workspace.clone(),
            workspace,
            Arc::clone(&state.guard),
        )
        .with_metrics(Arc::clone(&state.tool_metrics));
        let policy = ToolCatalog;
        let started = std::time::Instant::now();
        let port = ProviderAgentPort {
            provider: provider.clone(),
        };
        let mut first_round = true;
        // A tool call seen in a stream survives the round's end: it is dispatched at the top
        // of the next iteration, after that stream has closed.
        let mut pending_tool = None;
        loop {
            // Apply what the run has produced so far.
            for step in steps.drain(..) {
                if apply_run_step(&handle, &state, run, step, &mut pending_tool)
                    == StepOutcome::Finished
                {
                    return;
                }
            }
            if let Some(call) = pending_tool.take() {
                // The ask that requested this call may have been replaced while the stream
                // closed; never run a tool for a session this run no longer owns (#432 review
                // F2).
                if lock(&state.session).run_id() != run {
                    return;
                }
                // A revocation that landed after the `tool_use` stream but before this
                // dispatch stops the call, serialized with Settings like a round opening.
                let send = lock(&state.policy_change);
                if state.driver.capture_policy_revision() != policy_revision {
                    drop(send);
                    agent.cancel(CancelReason::PolicyChanged);
                    state.cancel_tools();
                    lock(&state.session).reject_for_policy_change(&asked_for_error);
                    // The conversation was replaced; a card from the old one goes with it.
                    clear_action(&state);
                    emit_panel(&handle);
                    return;
                }
                // Permission before execution: a refused call becomes a result the model can
                // read, and the dispatcher is not called (P2 §7.1). The read tools are bounded,
                // so the default token suffices; P6's Guard brings the cancellation channel with
                // the side-effecting tools (#432 review F2).
                let action_epoch = lock(&state.action).epoch;
                // The run's own token: cancelled by a stop, a close, a reset or a newer ask, so a
                // tool that had not started refuses instead of acting after the ask ended.
                let tool_cancel = state.tool_cancel_for(run);
                let result = match policy.allow(&call, plan.budget) {
                    Ok(()) => {
                        let result = tools.call(&call, &tool_cancel);
                        // The full report, with the ticket, goes to the panel only. A waiting
                        // action becomes the card's Confirm/Dismiss; anything else is shown as
                        // its outcome. The model's result holds a ticket-free summary.
                        if let Some(offer) = tools.take_action_offer() {
                            // A conversation that replaced this run, or a cancel that dropped
                            // the card, while the call ran leaves no card here. The generation
                            // is compared and the card written under the same lock a clear
                            // takes, so a clear landing after the run check still wins.
                            let owns = lock(&state.session).owns_run(run);
                            if owns {
                                let mut action = lock(&state.action);
                                if action.epoch == action_epoch {
                                    // Only an authorization card is authorization friction; a
                                    // confirmation card is the irreversible verb's own step.
                                    let authorization = matches!(
                                        &offer.report.outcome,
                                        ActionOutcome::NeedsAuthorization
                                    );
                                    match &offer.report.outcome {
                                        ActionOutcome::NeedsConfirmation(_)
                                        | ActionOutcome::NeedsAuthorization => {
                                            let engines = tools.engines();
                                            let gate = tools.action_gate();
                                            action.pending = Some(PendingCard::Action(Box::new(
                                                PendingAction {
                                                    offer,
                                                    engines,
                                                    gate,
                                                    renewal: tools.action_renewal(),
                                                    generation: state.guard.session_generation(),
                                                    always_refused: false,
                                                },
                                            )));
                                            action.last = None;
                                            if authorization {
                                                record_card(
                                                    &state,
                                                    CardKind::Action,
                                                    CardOutcome::Offered,
                                                );
                                            }
                                        }
                                        _ => {
                                            action.pending = None;
                                            action.last = Some(settled_view(&offer));
                                        }
                                    }
                                }
                            }
                        }
                        // A content write waiting for authorization becomes the same card. The
                        // port and the conversation generation travel with it, so the click
                        // reruns exactly this request and cannot grant into a newer conversation.
                        if let Some(offer) = tools.take_content_offer() {
                            let owns = lock(&state.session).owns_run(run);
                            if owns {
                                let mut action = lock(&state.action);
                                if action.epoch == action_epoch {
                                    action.pending =
                                        Some(PendingCard::Content(Box::new(PendingContent {
                                            offer,
                                            write: tools.content_write(),
                                            generation: state.guard.session_generation(),
                                        })));
                                    action.last = None;
                                    record_card(&state, CardKind::Content, CardOutcome::Offered);
                                }
                            }
                        }
                        result
                    }
                    Err(issue) => ToolResult::failed(call.id.clone(), issue),
                };
                drop(send);
                steps = agent.complete_tool(result, started.elapsed());
                continue;
            }
            let Some(round) = agent.take_round() else {
                // Drive the session from the run's actual state: a terminal transition that
                // produced no step (a limit tripped inside `take_round`) must still end the
                // panel's busy state. Each helper is a no-op once the step already ended it,
                // so this cannot double-end (#432 review F4).
                match agent.state() {
                    RunState::Done => finish_run(&handle, &state, run),
                    RunState::Failed => {
                        fail_run(&handle, &state, run, "the agent run failed".into());
                    }
                    RunState::Cancelled => cancel_run(&handle, &state, run),
                    _ => {
                        fail_run(
                            &handle,
                            &state,
                            run,
                            "the agent run ended without an answer".into(),
                        );
                    }
                }
                return;
            };
            let round_index = round.round;
            // Publishing a policy change and starting the provider are serialized with Settings:
            // check before every round, so a revocation that landed during a round stops the
            // next one before it is sent (#432).
            let send = lock(&state.policy_change);
            if state.driver.capture_policy_revision() != policy_revision {
                drop(send);
                agent.cancel(CancelReason::PolicyChanged);
                lock(&state.session).reject_for_policy_change(&asked_for_error);
                emit_panel(&handle);
                return;
            }
            // A cancel, a new conversation or a resume can land while the previous step
            // decodes. Do not open a stream for a run that no longer owns the session (#441
            // review F1).
            if !lock(&state.session).owns_run(run) {
                return;
            }
            // The router owns the execution seam: it validates the plan and opens the round.
            let open = match router.open_agent(&plan, round, &port) {
                Ok(open) => open,
                Err(issue) => {
                    drop(send);
                    let ended = lock(&state.session).fail(run, issue.message);
                    if ended {
                        emit_panel(&handle);
                    }
                    return;
                }
            };
            // The plan's notes describe the ask, not a round: show them with the first opening.
            if first_round {
                push_run_notes(&state.hunt_notes, &state.session, run, &open.issues);
                first_round = false;
            }
            let Some(mut stream) = open.stream else {
                // No stream: a zero budget or a port failure. The notes are already pushed, so
                // the failure message is the last one that explains why.
                let message = open
                    .issues
                    .last()
                    .map(|issue| issue.message.clone())
                    .unwrap_or_else(|| "the model call opened no stream".into());
                drop(send);
                let ended = lock(&state.session).fail(run, message);
                if ended {
                    emit_panel(&handle);
                }
                return;
            };
            // Count the round now that its stream is open, so one that fails or reports no
            // usage still appears in the panel's cost line, while a zero budget or a port
            // failure never reports a round that was not sent (#441 review F2).
            lock(&state.session).note_round(run, round_index);
            drop(send);
            emit_panel(&handle);
            while let Some(item) = stream.next().await {
                match item {
                    Ok(output) => {
                        for step in agent.observe(output, started.elapsed()) {
                            if apply_run_step(&handle, &state, run, step, &mut pending_tool)
                                == StepOutcome::Finished
                            {
                                return;
                            }
                        }
                        // A cancel between items leaves no live run to answer.
                        if lock(&state.session).run_id() != run {
                            return;
                        }
                    }
                    Err(e) => {
                        // The request reached the provider, so the failure is a call the ledger
                        // counts; non-provider failures (no provider, stopped hunt) never get here.
                        let mut session = lock(&state.session);
                        session.charge_provider_error(run, round_index);
                        let ended = session.fail(run, e.to_string());
                        // A write or prune that failed after startup would otherwise degrade the
                        // ledger to memory silently; log each such note once.
                        for issue in session.ledger_mut().take_issues() {
                            eprintln!("tweakie: usage ledger: {}", issue.message);
                        }
                        drop(session);
                        if ended {
                            emit_panel(&handle);
                        }
                        return;
                    }
                }
                log_smoke(&state);
            }
            drop(stream);
            // A stream that ended on `tool_use` is a completed tool phase, not final text:
            // `complete_tool` opens the next round (P2 §7.1). Only a stream with no tool call
            // is closed here.
            steps = if pending_tool.is_some() {
                Vec::new()
            } else {
                agent.end_stream(started.elapsed())
            };
        }
    });
    abort_task(&state);
    *lock(&state.task) = Some(task);
}

#[tauri::command]
pub fn cancel(app: AppHandle, state: State<'_, App>) {
    state.look_refresh.discard();
    state.cancel_tails();
    state.cancel_tools();
    abort_task(&state);
    // The session ends the ask before the card is cleared: a dispatch pump that already passed
    // its first run check then fails the check after the tool, so the clear cannot be overwritten
    // by a card written for the cancelled run.
    lock(&state.session).cancel();
    // A confirmation the cancelled ask was waiting for is no longer offered.
    clear_action(&state);
    // The aborted task's guard may observe `busy` before `cancel` clears it, so stop the typing
    // animation here as well.
    lock(&state.companion).set_chat_activity(None);
    emit_panel(&app);
}

#[tauri::command]
pub fn close_panel(app: AppHandle) {
    crate::hide_panel(&app);
}

/// Copies one draft body after the user presses the card's copy button. The page sends only the
/// body it shows; nothing here reads the clipboard, and no model or automatic path reaches it.
#[tauri::command]
pub async fn copy_draft(text: String) -> Result<(), String> {
    // The Windows path may wait on a busy clipboard; keep that wait off the UI thread.
    tauri::async_runtime::spawn_blocking(move || crate::clipboard::write(&text))
        .await
        .map_err(|error| format!("the copy task failed: {error}"))?
}

#[tauri::command]
pub fn new_conversation(app: AppHandle, state: State<'_, App>) {
    start_new_conversation(&app, &state);
}

fn start_new_conversation(app: &AppHandle, state: &App) {
    state.cancel_tails();
    state.look_refresh.discard();
    state.cancel_tools();
    abort_task(state);
    // The previous hunt's notes and trace describe a context this conversation no longer has.
    lock(&state.hunt_notes).take();
    lock(&state.hunt_trace).take();
    // So do its handles: the new conversation's items start a new cache session (#4, slice E).
    state.evidence_cache.clear();
    // The text ring describes the pages before one look; a new conversation starts with none.
    state.recorder.clear_spans();
    lock(&state.session).new_conversation();
    // "This conversation" authorizations belong to the conversation that granted them, exactly
    // as its budget share and pending confirmations do.
    state.guard.reset_session();
    // Cleared after the session moved on (as in `submit`), so a dispatch pump still holding the
    // old run fails its post-tool run check and cannot draw a card after this.
    clear_action(state);
    // The cat stops showing the previous answer's activity with the conversation that produced it.
    lock(&state.companion).set_chat_activity(None);
    emit_panel(app);
}

/// Why a mode choice is refused, if it is. The loop needs a provider that can run Tweakie's
/// tools — a capability, never a permission — and a read-only past conversation never changes.
fn mode_refusal(mode: ModelMode, agent_loop_available: bool, read_only: bool) -> Option<String> {
    if mode == ModelMode::AgentLoop && !agent_loop_available {
        return Some(tr(
            "panel.mode.refused-unavailable",
            "This agent cannot run Tweakie's tools; step-by-step stays off.",
        ));
    }
    if read_only {
        return Some(tr(
            "panel.mode.refused-read-only",
            "This conversation is read-only.",
        ));
    }
    None
}

/// The chatbox's answer-mode control. Switching to the loop is refused unless the connected
/// provider can run Tweakie's tools: the mode is a capability choice, never a permission, and
/// the tools a round may use are still decided by the tool list and policy. A read-only
/// conversation never changes. The choice is saved at once when the conversation has turns; an
/// empty conversation keeps it in memory only (the store does not keep turn-less rows).
#[tauri::command]
pub fn set_mode(app: AppHandle, state: State<'_, App>, mode: ModelMode) -> Result<(), String> {
    let (agent_loop_available, _) = state.agent_loop_status();
    if let Some(refusal) = mode_refusal(
        mode,
        agent_loop_available,
        lock(&state.session).is_read_only(),
    ) {
        return Err(refusal);
    }
    // Serialized with Settings and a finishing turn, so the save below carries the same policy
    // binding and turns a finished answer would.
    let change = lock(&state.policy_change);
    let (mut conversation, read_only) = {
        let session = lock(&state.session);
        (session.conversation().clone(), session.is_read_only())
    };
    // A view that turned read-only after the check above must not be written either: the user
    // can no longer send to it.
    if let Some(refusal) = mode_refusal(mode, agent_loop_available, read_only) {
        return Err(refusal);
    }
    conversation.mode = Some(mode);
    if !conversation.turns.is_empty() {
        conversation.allowed_apps = Some(current_allowlist(&state));
        lock(&state.store).save(&conversation).map_err(|error| {
            fill(
                &tr(
                    "panel.mode.save-failed",
                    "Could not save the answer mode: {error}",
                ),
                &[("error", &error.to_string())],
            )
        })?;
    }
    // The store holds the choice now (or there are no turns to keep); the live session takes it
    // so the next submit reads it. Only the conversation it was cloned from may take it: a
    // policy reset can replace the session without `policy_change` (#442 review F2).
    let mut session = lock(&state.session);
    if session.conversation().id == conversation.id {
        session.set_mode(mode);
    }
    drop(session);
    drop(change);
    emit_panel(&app);
    Ok(())
}

/// The answer mode a new conversation starts with. Only conversations started from now on read
/// it; a resumed one keeps its stored mode (ADR-0011). Like `set_mode`, the loop is refused while
/// the connected agent cannot run Tweakie's tools: an unusable default would only degrade every
/// new answer.
#[tauri::command]
pub fn set_default_mode(state: State<'_, App>, mode: ModelMode) -> Result<(), String> {
    let (agent_loop_available, _) = state.agent_loop_status();
    if let Some(refusal) = mode_refusal(mode, agent_loop_available, false) {
        return Err(refusal);
    }
    let previous = lock(&state.settings).default_mode;
    lock(&state.settings).default_mode = mode;
    if let Err(error) = state.save_settings() {
        lock(&state.settings).default_mode = previous;
        return Err(error);
    }
    state.apply_effective_default_mode();
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryItem {
    id: String,
    title: String,
    turns: usize,
    /// Milliseconds since the Unix epoch.
    updated_at: Option<u64>,
}

#[tauri::command]
pub fn history(state: State<'_, App>) -> Vec<HistoryItem> {
    lock(&state.store)
        .conversations()
        .iter()
        .map(|c| HistoryItem {
            id: c.id.to_string(),
            title: c.title().to_owned(),
            // A bubble-opened conversation starts with an assistant turn that has no question;
            // counting it would say "2 turns" for one exchange (F4), like the title already
            // skips it.
            turns: c
                .turns
                .iter()
                .filter(|t| !t.question.trim().is_empty())
                .count(),
            updated_at: c
                .updated_at()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64),
        })
        .collect()
}

fn current_allowlist(state: &App) -> Vec<String> {
    normalized_ids(
        &lock(&state.settings)
            .allowed_apps
            .iter()
            .map(|app| app.id.clone())
            .collect::<Vec<_>>(),
    )
}

fn normalized_ids(ids: &[String]) -> Vec<String> {
    let mut ids: Vec<String> = ids.iter().map(|id| id.trim().to_lowercase()).collect();
    ids.sort();
    ids
}

/// Legacy history has no policy binding and cannot be replayed safely (#177).
fn same_allowlist(saved: Option<&[String]>, current: &[AllowedApp]) -> bool {
    let Some(saved) = saved else {
        return false;
    };
    let current: Vec<String> = current.iter().map(|app| app.id.clone()).collect();
    normalized_ids(saved) == normalized_ids(&current)
}

#[tauri::command]
pub fn resume(app: AppHandle, state: State<'_, App>, id: String) -> Result<(), String> {
    let _change = lock(&state.policy_change);
    let past = lock(&state.store)
        .conversations()
        .iter()
        .find(|c| c.id.to_string().eq_ignore_ascii_case(&id))
        .cloned()
        .ok_or("That conversation is no longer in history.")?;
    let can_resume = same_allowlist(
        past.allowed_apps.as_deref(),
        &lock(&state.settings).allowed_apps,
    );
    state.cancel_tails();
    state.look_refresh.discard();
    state.cancel_tools();
    abort_task(&state);
    // A resumed conversation brings its own context; the previous hunt's notes do not apply.
    lock(&state.hunt_notes).take();
    lock(&state.hunt_trace).take();
    // And its handles are gone with the session that minted them (#4, slice E).
    state.evidence_cache.clear();
    // Bodies do not carry across conversations, including into a resumed one.
    state.recorder.clear_spans();
    if can_resume {
        lock(&state.session).resume(past);
    } else {
        lock(&state.session).resume_read_only(past);
    }
    // The resumed conversation never granted the previous one's session authorizations.
    state.guard.reset_session();
    // Cleared after the session moved on (as in `submit`), so a dispatch pump still holding the
    // old run fails its post-tool run check and cannot draw a card after this.
    clear_action(&state);
    lock(&state.companion).set_chat_activity(None);
    emit_panel(&app);
    Ok(())
}

#[tauri::command]
pub fn clear_history(state: State<'_, App>) -> Result<(), String> {
    lock(&state.store).clear().map_err(|e| e.to_string())
}

/// Erases one conversation. Returns whether it was the open one, so the panel knows to leave the
/// history view for the fresh conversation that replaced it.
#[tauri::command]
pub fn delete_conversation(
    app: AppHandle,
    state: State<'_, App>,
    id: String,
) -> Result<bool, String> {
    // Serialize with `finish_run`, which saves the live conversation under this lock: a run
    // finishing after the erase must not write the deleted row back.
    let change = lock(&state.policy_change);
    let target = lock(&state.store)
        .conversations()
        .iter()
        .find(|c| c.id.to_string().eq_ignore_ascii_case(&id))
        .map(|c| c.id)
        .ok_or("That conversation is no longer in history.")?;
    let was_open = lock(&state.session).conversation().id == target;
    let (report, _) = lock(&state.store).erase(&HistoryErase::Conversation { id: target });
    if report.conversations == 0 {
        return Err("That conversation is no longer in history.".to_owned());
    }
    // The open conversation cannot stay on screen once its row is gone; a fresh one replaces it.
    // This happens while the lock is still held so the reset wins against a finishing run's save.
    if was_open {
        start_new_conversation(&app, &state);
    }
    drop(change);
    Ok(was_open)
}

/// The panel sizes itself to its content.
#[tauri::command]
pub fn resize_panel(app: AppHandle, state: State<'_, App>, height: f64) {
    let height = height.clamp(60.0, 640.0);
    let previous = lock(&state.chatbox_size).1;
    *lock(&state.chatbox_size) = (PANEL_WIDTH, height);
    if let Some(panel) = app.get_webview_window(PANEL) {
        let _ = panel.set_size(LogicalSize::new(PANEL_WIDTH, height));
    }
    // The card belongs to the cat: a taller transcript or an open details section re-places it
    // beside the cat's currently drawn position. The panel re-measures on every streamed render;
    // only an actual height change needs the reposition.
    if (previous - height).abs() >= 0.5 {
        crate::place_chatbox(&app);
    }
}

/// A panel input, click or scroll. UI-mechanical attendance only: no content is read, and it
/// never enters the attention working set, the context packet or the model conversation.
#[tauri::command]
pub fn chatbox_activity(state: State<'_, App>) {
    lock(&state.companion).note_chatbox_input(crate::now_ms());
}

#[tauri::command]
pub fn open_settings_window(app: AppHandle) {
    crate::open_settings(&app);
}

/// What a request sends, for the usage ledger: image count and visible-text characters. The
/// text itself is never passed on (ADR-0009).
fn usage_facts(bundle: &ContextBundle, supports_images: bool) -> (u64, u64) {
    let mut images = 0;
    let mut body_chars = 0;
    for item in &bundle.evidence {
        match &item.content {
            // The fallback bundle can still hold an image for a text-only run; the bridge never
            // sends it, so the usage count must not claim it.
            EvidenceContent::Image(_) if supports_images => images += 1,
            EvidenceContent::Image(_) => {}
            EvidenceContent::Text(text) => body_chars += text.chars().count() as u64,
        }
    }
    // The return tail's last frame is the one the bridge sends, when it has any and the
    // provider accepts images; a text-only model is never sent that frame.
    if supports_images
        && bundle
            .return_tail
            .as_ref()
            .is_some_and(|tail| !tail.frames.is_empty())
    {
        images += 1;
    }
    (images, body_chars)
}

// ---- settings ------------------------------------------------------------------------------

#[derive(Serialize)]
pub struct Choice {
    id: serde_json::Value,
    title: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionRow {
    id: &'static str,
    label: String,
    granted: Option<bool>,
}

/// Whether a look could run at all, and why not when it cannot. Recording is the first
/// precondition (#420): proactive looks read the recent-activity memory, so with recording off
/// there is nothing to read and the page must not say the loop is ready. Only then does the
/// connected provider matter — the loop is composed (#403) and exposes a one-shot agent. A Claude
/// Code subscription runs through the CLI and has no structured endpoint, so Settings says why
/// rather than only "saved, not running". The switch, consent and the frontmost app gate each
/// look and the page reports them separately; this answer is about whether a look is *possible*.
fn looks_status(state: &App) -> (bool, Option<String>) {
    if let Err(reason) = looks_ready(state.recording_wanted(), state.can_record()) {
        return (false, Some(reason));
    }
    let judge = lock(&state.judge);
    (judge.is_ready(), judge.reason().map(str::to_owned))
}

/// The recording precondition for a look: `Ok` when the recorder is on, else the reason shown in
/// place of the judge's answer (#420).
fn looks_ready(recording: bool, can_record: bool) -> Result<(), String> {
    if recording {
        return Ok(());
    }
    Err(if can_record {
        tr(
            "settings.proactive.reason-recording-off",
            "Recent Activity is off, so a look would have nothing to read.",
        )
    } else {
        tr(
            "settings.proactive.reason-recording-unavailable",
            "This platform cannot record recent activity, so a look would have nothing to read.",
        )
    })
}

/// Why the proactive switch cannot be turned on, or `None` when it may (#420). Recording is the
/// precondition for every look, so the switch and the first-run yes both go through this.
fn proactive_refusal(state: &App) -> Option<RuleSaveError> {
    proactive_switch_refusal(state.recording_wanted(), state.can_record()).map(RuleSaveError::plain)
}

/// The same refusal without an `App`, so the two outcomes can be tested directly.
fn proactive_switch_refusal(recording: bool, can_record: bool) -> Option<String> {
    if recording {
        return None;
    }
    Some(if can_record {
        tr(
            "error.proactive-needs-recording",
            "Turn on Recent Activity first: proactive looks have nothing to read without it.",
        )
    } else {
        tr(
            "error.proactive-recording-unavailable",
            "Proactive looks need Recent Activity, which this platform cannot record yet.",
        )
    })
}

/// A revoke's fresh list plus the audit failure, if any. The revocation stands when the warning
/// is present, so the page must not present it as a failure.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantsRevokeView {
    grants: Vec<GrantView>,
    /// A stored grant changed; `false` means the request matched no standing grant.
    changed: bool,
    warning: Option<String>,
}

/// One standing grant as Settings shows it. Display only: the gate re-reads the policy on every
/// action, so the list never becomes a second source of truth.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantView {
    app: String,
    verbs: Vec<String>,
    mode: ActMode,
    /// The allowance the gate applies: the grant's own, or the policy's for a hand-written
    /// grant that carries none.
    budget: GrantBudget,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantBudget {
    per_session: u32,
    per_hour: u32,
}

/// Whether revoking `app` + `verbs` + `mode` withdraws the grant behind an offered action. An
/// empty verb list covers no action verb, so it withdraws no offered action.
fn revoke_covers(
    app: &str,
    mode: ActMode,
    verb: &str,
    revoked_app: &str,
    revoked_verbs: &[String],
    revoked_mode: ActMode,
) -> bool {
    app == revoked_app
        && mode == revoked_mode
        && revoked_verbs.iter().any(|revoked| revoked == verb)
}

/// The verbs an action card stands for: every step's verb for a batch, the one request's verb
/// otherwise. `offer.request` is the first step for a batch, so it may repeat.
fn card_verbs(offer: &ActionOffer) -> impl Iterator<Item = &String> {
    offer
        .steps
        .iter()
        .map(|step| &step.verb)
        .chain(std::iter::once(&offer.request.verb))
}

/// Whether the panel's pending card is the offer that revoking `app` + `verbs` + `mode`
/// withdraws. A content card stands for the inline `content.edit` grant its click would make, so
/// revoking that grant leaves the card no authorization to offer.
fn card_withdrawn(pending: &PendingCard, app: &str, verbs: &[String], mode: ActMode) -> bool {
    match pending {
        PendingCard::Action(pending) => {
            // Guard cancels the batch ticket when any covered verb is revoked, so the card must
            // withdraw for any step's verb, not only the first.
            card_verbs(&pending.offer).any(|verb| {
                revoke_covers(
                    &pending.offer.app,
                    pending.offer.mode,
                    verb,
                    app,
                    verbs,
                    mode,
                )
            })
        }
        PendingCard::Content(pending) => revoke_covers(
            &pending.offer.app,
            ActMode::Inline,
            "content.edit",
            app,
            verbs,
            mode,
        ),
    }
}

fn grant_views(policy: &ActionPolicy) -> Vec<GrantView> {
    policy
        .grants
        .iter()
        // A grant with no app can never cover an action (`check` denies a blank app before any
        // lookup), so it is not a standing permission the user can act on.
        .filter(|grant| !grant.app.trim().is_empty())
        .map(|grant| {
            let budget = grant.budget.unwrap_or(policy.budget);
            GrantView {
                app: grant.app.clone(),
                // A blank verb grants nothing, and sending it would make the whole revoke
                // request invalid; the remaining verbs (or the whole grant when none remain)
                // are what the row offers to withdraw.
                verbs: grant
                    .verbs
                    .iter()
                    .filter(|verb| !verb.trim().is_empty())
                    .cloned()
                    .collect(),
                mode: grant.mode.unwrap_or_default(),
                budget: GrantBudget {
                    per_session: budget.per_session,
                    per_hour: budget.per_hour,
                },
            }
        })
        .collect()
}

/// Records one authorization card line for the evaluation. Offer and answer are recorded where
/// the card is drawn and answered, so the timeline follows what the user actually saw.
fn record_card(state: &App, kind: CardKind, outcome: CardOutcome) {
    lock(&state.tool_metrics).record_card(SystemTime::now(), kind, outcome);
}

/// What an action's outcome counts as in the evaluation timeline. Same classification the inline
/// dispatch gives a `desktop.act` result: only `Unsupported` is kept apart, every other refusal
/// is a failure, so a card rerun and the model's own call land in the same row the same way.
fn action_tool_outcome(outcome: &ActionOutcome) -> ToolOutcome {
    match outcome {
        ActionOutcome::Done { .. } => ToolOutcome::Ok,
        ActionOutcome::NeedsConfirmation(_) => ToolOutcome::NeedsConfirmation,
        ActionOutcome::NeedsAuthorization => ToolOutcome::NeedsAuthorization,
        ActionOutcome::NotDone(issue) if issue.kind == IssueKind::Unsupported => {
            ToolOutcome::Unsupported
        }
        ActionOutcome::NotDone(_) => ToolOutcome::Failed,
    }
}

/// The same classification from the card's view, for a rerun whose view is what the panel has.
fn action_view_tool_outcome(view: &ActionOutcomeView) -> ToolOutcome {
    match view {
        ActionOutcomeView::Done { .. } => ToolOutcome::Ok,
        ActionOutcomeView::NeedsConfirmation => ToolOutcome::NeedsConfirmation,
        ActionOutcomeView::NeedsAuthorization => ToolOutcome::NeedsAuthorization,
        ActionOutcomeView::NotDone { kind, .. } if kind == &kind_name(IssueKind::Unsupported) => {
            ToolOutcome::Unsupported
        }
        ActionOutcomeView::NotDone { .. } | ActionOutcomeView::Dismissed => ToolOutcome::Failed,
    }
}

/// Records a panel-run action (a confirmed or authorized card's rerun) as the `desktop.act` call
/// it is, so the action that actually ran is counted with its real outcome.
fn record_action_rerun(state: &App, started: std::time::Instant, outcome: ToolOutcome) {
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    lock(&state.tool_metrics).record_call(
        SystemTime::now(),
        ToolName::DesktopAct.as_str(),
        None,
        outcome,
        latency_ms,
        None,
    );
}

fn scope_card(scope: AuthorizationScope) -> CardOutcome {
    match scope {
        AuthorizationScope::Session => CardOutcome::Session,
        AuthorizationScope::Always => CardOutcome::Always,
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsState {
    /// The saved choice (`system`, `en`, `zh-Hans`); the General page compares it with what is
    /// running to offer Relaunch.
    language: LanguageSetting,
    /// The language the running process resolved, so the page can say what a relaunch shows.
    active_language: &'static str,
    /// What `system` currently means, so the page can tell whether a saved `system` choice is
    /// already what is running.
    system_language: &'static str,
    agent: AgentChoice,
    agents: Vec<Choice>,
    /// Name of the connected provider, if the current choice is usable.
    provider: Option<String>,
    /// Base URL, model id and image support shared by the API choices. Flat so the page reads
    /// `s.baseUrl`, `s.model` and `s.supportsImages` directly.
    base_url: Option<String>,
    model: Option<String>,
    supports_images: bool,
    api_key_saved: bool,
    /// True when the key would come from the environment instead of secret storage.
    key_from_env: bool,
    /// Why secret storage cannot be used, e.g. while the driver is a stub.
    secret_note: Option<String>,
    hotkey: HotKeyPreset,
    hotkeys: Vec<Choice>,
    hotkey_note: Option<String>,
    /// The answer mode a new conversation starts with (ADR-0011).
    default_mode: ModelMode,
    /// Whether the connected agent can run Tweakie's tool loop, and why not; the Model page
    /// disables the step-by-step option with the reason.
    agent_loop_available: bool,
    agent_loop_reason: Option<String>,
    record_activity: bool,
    /// Whether page text joins the recent-activity memory (`settings.json`, default on).
    remember_text: bool,
    /// The Activity page's read-only line: how long screens and events are kept, derived in Rust
    /// from `look-every-secs` so the page does not copy the formula.
    event_retention_secs: u64,
    /// False where the driver cannot pause recording; Settings then hides the switch.
    record_supported: bool,
    /// Apps allowed into model-bound capture, matched only by stable id. Empty denies every app.
    allowed_apps: Vec<AllowedApp>,
    /// Allowed path ids that no longer exist, so they cannot match an app.
    stale_apps: Vec<String>,
    permissions: Vec<PermissionRow>,
    platform: &'static str,
    proactive: ProactiveView,
    /// `unasked`, `granted` or `declined`: the first-run prompt's answer, as the gate holds it.
    proactive_consent: &'static str,
    /// False while the loop is not composed or the agent has no one-shot endpoint; the Proactive
    /// page says "saved, not running". The other look prerequisites have their own UI.
    looks_active: bool,
    /// Why a look cannot be answered, when it cannot: the endpoint or configuration that is
    /// missing. Settings shows it instead of a generic "not running" note.
    looks_reason: Option<String>,
    usage_rules: UsageRuleView,
    /// Set when `rules.toml` exists but was ignored, so tighter values are not in effect;
    /// Settings shows this instead of letting the fallback stay silent.
    rules_note: Option<String>,
    /// The one-time #417 migration's note: apps the old never-captured list turned off. The
    /// Access page shows it beside the switches; it is not a rejected rules file.
    app_access_note: Option<String>,
    /// True when `rules.toml` on disk differs from the version this app loaded or wrote, so the
    /// page can offer Reload after a hand edit instead of silently using the stale table.
    rules_changed_on_disk: bool,
    /// The standing action grants, read from the live policy.
    grants: Vec<GrantView>,
    /// Why the policy now in force is the fail-closed default, so the list can say the file it
    /// reads is unreadable instead of showing an empty grant set as if it were the whole story.
    grants_note: Option<String>,
    /// The folder evaluations export to, its default, and whether it is there now (#534).
    export_dir: ExportDirView,
}

const PERMISSIONS: [(&str, Permission); 3] = [
    ("screenCapture", Permission::ScreenCapture),
    ("accessibility", Permission::Accessibility),
    ("automation", Permission::Automation),
];

fn permission_label(permission: Permission) -> String {
    match permission {
        Permission::ScreenCapture => tr("permission.screen-capture", permission.label()),
        Permission::Accessibility => tr("permission.accessibility", permission.label()),
        Permission::Automation => tr("permission.automation", permission.label()),
    }
}

/// The card titles, keyed by id so Settings and the tray's wording stay one catalog apart.
fn agent_title(agent: AgentChoice) -> String {
    match agent {
        AgentChoice::ClaudeCode => tr("agent.claude-code", agent.title()),
        AgentChoice::ClaudeCodeApiKey => tr("agent.claude-code-key", agent.title()),
        AgentChoice::AnthropicApi => tr("agent.anthropic-api", agent.title()),
        AgentChoice::OpenAiCompatible => tr("agent.openai-compatible", agent.title()),
    }
}

#[tauri::command]
pub fn settings_state(app: AppHandle, state: State<'_, App>) -> SettingsState {
    let settings = lock(&state.settings).clone();
    let rule_set = lock(&state.rules).clone();
    // Read the gate once: two `lock` temporaries in one struct literal would both live to the
    // end of the statement and deadlock on the second.
    let (proactive_consent, proactive_enabled) = {
        let gate = lock(&state.gate);
        (consent_name(gate.consent()), gate.rules().enabled)
    };
    let event_retention_secs = rule_set.proactive.event_window_secs();
    let (looks_active, looks_reason) = looks_status(&state);
    let agent = settings.agent.unwrap_or_else(AgentChoice::detect);
    let stored = match agent.secret_account() {
        Some(account) => state.stored_secret(account),
        None => Ok(None),
    };
    let key_from_env = match agent {
        AgentChoice::AnthropicApi => env_present(&["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]),
        AgentChoice::OpenAiCompatible => env_present(&["OPENAI_API_KEY"]),
        // The CLI's own login and the key saved in Settings are its only credentials.
        AgentChoice::ClaudeCode | AgentChoice::ClaudeCodeApiKey => false,
    };
    let statuses = state.driver.permissions();
    let (agent_loop_available, agent_loop_reason) = state.agent_loop_status();
    // Resolved before `settings.allowed_apps` moves out of the clone below.
    let export_dir = crate::export::view(&app, &settings);
    SettingsState {
        language: settings.language,
        active_language: crate::i18n::current().tag(),
        system_language: LanguageSetting::System.language().tag(),
        agent,
        agents: AgentChoice::ALL
            .iter()
            .map(|c| Choice {
                id: serde_json::to_value(c).unwrap_or_default(),
                title: agent_title(*c),
            })
            .collect(),
        provider: lock(&state.provider).as_ref().map(|p| p.display_name()),
        base_url: settings.model.base_url,
        model: settings.model.model,
        supports_images: settings.model.supports_images,
        api_key_saved: matches!(stored, Ok(Some(_))),
        key_from_env,
        secret_note: stored.err(),
        hotkey: settings.hotkey,
        hotkeys: HotKeyPreset::ALL
            .iter()
            .map(|h| Choice {
                id: serde_json::to_value(h).unwrap_or_default(),
                title: h.title(),
            })
            .collect(),
        hotkey_note: lock(&state.hotkey_note).clone(),
        default_mode: settings.default_mode,
        agent_loop_available,
        agent_loop_reason,
        record_activity: settings.record_activity && state.can_record(),
        remember_text: settings.remember_text,
        event_retention_secs,
        record_supported: state.can_record(),
        stale_apps: stale_apps(&settings.allowed_apps),
        allowed_apps: settings.allowed_apps,
        permissions: PERMISSIONS
            .iter()
            .filter_map(|(id, p)| {
                let status = statuses.iter().find(|s| s.permission == *p)?;
                Some(PermissionRow {
                    id,
                    label: permission_label(*p),
                    granted: match status.state {
                        PermissionState::Granted => Some(true),
                        PermissionState::Denied => Some(false),
                        PermissionState::Unknown => None,
                    },
                })
            })
            .collect(),
        platform: state.driver.platform().name(),
        rules_note: lock(&state.rules_note).clone(),
        app_access_note: lock(&state.app_access_note).clone(),
        rules_changed_on_disk: rules_changed_on_disk(&state),
        grants: grant_views(&state.guard.policy()),
        grants_note: state.guard.policy_note(),
        export_dir,
        proactive_consent,
        looks_active,
        looks_reason,
        proactive: {
            let mut view = ProactiveView::of(&rule_set.proactive);
            view.enabled = proactive_enabled;
            view
        },
        usage_rules: UsageRuleView::of(&rule_set.usage),
    }
}

// ---- usage ---------------------------------------------------------------------------------

/// One mode's counts for a period. The Settings usage page shows dialogue and proactive
/// separately because they answer different questions (what did I spend asking vs. what is the
/// cat spending on its own).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSides {
    dialogue: UsageTotals,
    proactive: UsageTotals,
}

/// One call for the recent list. Counts and timing only; never content (spec §7.1).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageCallView {
    /// Unix seconds; the page renders it in the local time zone.
    at: u64,
    mode: UsageMode,
    trigger: UsageTrigger,
    outcome: UsageOutcome,
    input_tokens: u64,
    output_tokens: u64,
    images: u64,
    body_chars: u64,
    latency_ms: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageView {
    today: UsageSides,
    week: UsageSides,
    recent: Vec<UsageCallView>,
    /// Calls and tokens in the current UTC hour, all modes.
    hour_calls: u64,
    hour_tokens: u64,
    /// True when the hourly buckets are on disk, so the hourly budget survives a restart.
    persisted: bool,
    /// The `[usage] persist` setting. Off is a choice, not a failure: the page says the budget
    /// restarts with Tweakie without calling storage broken (F7).
    persist_setting: bool,
    /// Storage notes: why the counts may have restarted, or why a write failed.
    issues: Vec<String>,
}

/// The Settings usage page's data. `today_start` and `week_start` are unix seconds supplied by
/// the page, because only it knows the local time zone; the ledger stores UTC hour starts.
#[tauri::command]
pub fn usage_state(state: State<'_, App>, today_start: u64, week_start: u64) -> UsageView {
    let now = SystemTime::now();
    let now_secs = now
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    // A missing or future boundary falls back to a trailing window instead of the whole history.
    let today_start = if today_start == 0 || today_start > now_secs {
        now_secs.saturating_sub(86_400)
    } else {
        today_start
    };
    let week_start = if week_start == 0 || week_start > now_secs {
        now_secs.saturating_sub(7 * 86_400)
    } else {
        week_start
    };
    let to = hour_start(now).saturating_add(3_600);
    let from = |start: u64| hour_start(UNIX_EPOCH + Duration::from_secs(start));
    // Read the rule table before the session lock: the page needs to tell a chosen memory-only
    // ledger apart from a storage failure.
    let persist_setting = lock(&state.rules).usage.persist;
    let session = lock(&state.session);
    let ledger = session.ledger();
    let hour = ledger.hour_totals(now);
    let sides = |start: u64| UsageSides {
        dialogue: ledger.totals(from(start), to, UsageMode::Dialogue),
        proactive: ledger.totals(from(start), to, UsageMode::Proactive),
    };
    UsageView {
        today: sides(today_start),
        week: sides(week_start),
        recent: ledger
            .recent()
            .iter()
            .rev()
            .map(|record| UsageCallView {
                at: record
                    .at
                    .duration_since(UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_secs())
                    .unwrap_or(0),
                mode: record.mode,
                trigger: record.trigger,
                outcome: record.outcome,
                input_tokens: record.input_tokens,
                output_tokens: record.output_tokens,
                images: record.images,
                body_chars: record.body_chars,
                latency_ms: record.latency_ms,
            })
            .collect(),
        hour_calls: hour.calls,
        hour_tokens: hour.tokens,
        persisted: ledger.path().is_some(),
        persist_setting,
        issues: ledger
            .issues()
            .iter()
            .map(|issue| issue.message.clone())
            .collect(),
    }
}

/// What a clear removed, so the page can say it instead of only showing zeroes.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageClearView {
    cleared_hours: usize,
    cleared_calls: usize,
    /// What the store reported, so a failed clear is visible instead of looking successful.
    issues: Vec<String>,
}

/// Empties the hourly buckets in memory and on disk, and the in-memory detail ring. Returns what
/// it removed and what the store reported.
#[tauri::command]
pub fn clear_usage(state: State<'_, App>) -> UsageClearView {
    let mut session = lock(&state.session);
    let (cleared_hours, cleared_calls, issues) = session.ledger_mut().clear_counted();
    UsageClearView {
        cleared_hours,
        cleared_calls,
        issues: issues.into_iter().map(|issue| issue.message).collect(),
    }
}

// ---- rule tables ---------------------------------------------------------------------------

/// The `[proactive]` table for Settings, with the §4.2 estimates the page shows beside the
/// fields. Identical to `rules::ProactiveRules` in meaning, camelCase for the page.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProactiveView {
    enabled: bool,
    look_every_secs: u64,
    body_tokens: usize,
    dialogue_body_tokens: usize,
    text_span_tokens: usize,
    text_span_keep: usize,
    text_span_send: usize,
    text_span_settle_secs: u64,
    digest_span_tokens: usize,
    digest_spans_per_call: usize,
    history_looks: usize,
    max_calls_per_hour: usize,
    max_bubbles_per_day: usize,
    dedup_topic_mins: u64,
    max_tokens_per_hour: usize,
    text_floor_tokens: usize,
    recent_activity_tokens: usize,
    image_consent: ImageConsent,
    look_refresh_ms: u64,
    tokens_per_call: usize,
    looks_per_hour: usize,
    estimated_tokens_per_hour: usize,
    capped_tokens_per_hour: usize,
}

impl ProactiveView {
    fn of(rules: &rules::ProactiveRules) -> Self {
        Self {
            enabled: rules.enabled,
            look_every_secs: rules.look_every_secs,
            body_tokens: rules.body_tokens.tokens(),
            dialogue_body_tokens: rules.dialogue_body_tokens.tokens(),
            text_span_tokens: rules.text_span_tokens.tokens(),
            text_span_keep: rules.text_span_keep,
            text_span_send: rules.text_span_send,
            text_span_settle_secs: rules.text_span_settle_secs,
            digest_span_tokens: rules.digest_span_tokens.tokens(),
            digest_spans_per_call: rules.digest_spans_per_call,
            history_looks: rules.history_looks,
            max_calls_per_hour: rules.max_calls_per_hour,
            max_bubbles_per_day: rules.max_bubbles_per_day,
            dedup_topic_mins: rules.dedup_topic_mins,
            max_tokens_per_hour: rules.max_tokens_per_hour,
            text_floor_tokens: rules.text_floor_tokens.tokens(),
            recent_activity_tokens: rules.recent_activity_tokens.tokens(),
            image_consent: rules.image_consent,
            look_refresh_ms: rules.look_refresh_ms,
            tokens_per_call: rules.estimated_tokens_per_call(),
            looks_per_hour: rules.looks_per_hour(),
            estimated_tokens_per_hour: rules.estimated_tokens_per_hour(),
            capped_tokens_per_hour: rules.capped_tokens_per_hour(),
        }
    }
}

/// What a question sends. Owned by the Model card once the value moves there; a save of
/// another group must leave it alone.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AskContentInput {
    dialogue_body_tokens: Option<usize>,
    text_floor_tokens: Option<usize>,
    image_consent: Option<ImageConsent>,
    look_refresh_ms: Option<u64>,
}

/// The Recorder's text ring. The card that owns the ring does not show the settle interval, and
/// an omitted value must survive the save rather than become 0.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecorderMemoryInput {
    text_span_tokens: Option<usize>,
    text_span_keep: Option<usize>,
    text_span_send: Option<usize>,
    text_span_settle_secs: Option<u64>,
    recent_activity_tokens: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RhythmInput {
    look_every_secs: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PayloadInput {
    body_tokens: Option<usize>,
    digest_span_tokens: Option<usize>,
    digest_spans_per_call: Option<usize>,
    history_looks: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LimitsInput {
    max_calls_per_hour: Option<usize>,
    max_bubbles_per_day: Option<usize>,
    dedup_topic_mins: Option<u64>,
    max_tokens_per_hour: Option<usize>,
}

/// A partial `[proactive]` edit: the page sends only the groups its card owns, and inside a
/// group only the fields that page shows. Every omitted value keeps its saved one, so a field a
/// card does not display can never be overwritten by that card. The gate switch is not part of
/// any patch; `checked_rules` restores it from the gate.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProactivePatch {
    ask: Option<AskContentInput>,
    memory: Option<RecorderMemoryInput>,
    rhythm: Option<RhythmInput>,
    payload: Option<PayloadInput>,
    limits: Option<LimitsInput>,
}

impl ProactivePatch {
    fn apply(self, proactive: &mut rules::ProactiveRules) {
        if let Some(ask) = self.ask {
            if let Some(value) = ask.dialogue_body_tokens {
                proactive.dialogue_body_tokens = TextBudget::from_tokens(value);
            }
            if let Some(value) = ask.text_floor_tokens {
                proactive.text_floor_tokens = TextBudget::from_tokens(value);
            }
            if let Some(value) = ask.image_consent {
                proactive.image_consent = value;
            }
            if let Some(value) = ask.look_refresh_ms {
                proactive.look_refresh_ms = value;
            }
        }
        if let Some(memory) = self.memory {
            if let Some(value) = memory.text_span_tokens {
                proactive.text_span_tokens = TextBudget::from_tokens(value);
            }
            if let Some(value) = memory.text_span_keep {
                proactive.text_span_keep = value;
            }
            if let Some(value) = memory.text_span_send {
                proactive.text_span_send = value;
            }
            if let Some(value) = memory.text_span_settle_secs {
                proactive.text_span_settle_secs = value;
            }
            if let Some(value) = memory.recent_activity_tokens {
                proactive.recent_activity_tokens = TextBudget::from_tokens(value);
            }
        }
        if let Some(value) = self.rhythm.and_then(|rhythm| rhythm.look_every_secs) {
            proactive.look_every_secs = value;
        }
        if let Some(payload) = self.payload {
            if let Some(value) = payload.body_tokens {
                proactive.body_tokens = TextBudget::from_tokens(value);
            }
            if let Some(value) = payload.digest_span_tokens {
                proactive.digest_span_tokens = TextBudget::from_tokens(value);
            }
            if let Some(value) = payload.digest_spans_per_call {
                proactive.digest_spans_per_call = value;
            }
            if let Some(value) = payload.history_looks {
                proactive.history_looks = value;
            }
        }
        if let Some(limits) = self.limits {
            if let Some(value) = limits.max_calls_per_hour {
                proactive.max_calls_per_hour = value;
            }
            if let Some(value) = limits.max_bubbles_per_day {
                proactive.max_bubbles_per_day = value;
            }
            if let Some(value) = limits.dedup_topic_mins {
                proactive.dedup_topic_mins = value;
            }
            if let Some(value) = limits.max_tokens_per_hour {
                proactive.max_tokens_per_hour = value;
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRuleView {
    persist: bool,
    retain_days: u64,
    detail_keep: usize,
    show_cost: bool,
    price_per_m_input: Option<f64>,
    price_per_m_output: Option<f64>,
}

impl UsageRuleView {
    fn of(rules: &rules::UsageRules) -> Self {
        Self {
            persist: rules.persist,
            retain_days: rules.retain_days,
            detail_keep: rules.detail_keep,
            show_cost: rules.show_cost,
            price_per_m_input: rules.price_per_m_input,
            price_per_m_output: rules.price_per_m_output,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UsageInput {
    persist: bool,
    retain_days: u64,
    detail_keep: usize,
    show_cost: bool,
    price_per_m_input: Option<f64>,
    price_per_m_output: Option<f64>,
}

impl UsageInput {
    fn into_rules(self) -> rules::UsageRules {
        rules::UsageRules {
            persist: self.persist,
            retain_days: self.retain_days,
            detail_keep: self.detail_keep,
            show_cost: self.show_cost,
            price_per_m_input: self.price_per_m_input,
            price_per_m_output: self.price_per_m_output,
        }
    }
}

/// A rule save that was refused. `violations` names each field so the page can highlight it;
/// `summary` is the one-line text for the page's error area (an I/O failure has no field).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuleSaveError {
    summary: String,
    violations: Vec<rules::RuleViolation>,
}

impl RuleSaveError {
    fn violations(violations: Vec<rules::RuleViolation>) -> Self {
        let summary = violations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        Self {
            summary,
            violations,
        }
    }

    fn plain(summary: impl Into<String>) -> Self {
        Self {
            summary: summary.into(),
            violations: Vec::new(),
        }
    }
}

impl std::fmt::Display for RuleSaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.summary)
    }
}

/// Hands the `[proactive]` numbers the Recorder itself holds to the live recorder: the text-ring
/// caps and the event window derived from `look-every-secs` (spec §2.6, §5.1). The Recorder keeps
/// no second copy of these defaults (revised #338), so every save and reload must reapply them.
fn apply_recorder_rules(state: &App, proactive: &rules::ProactiveRules) {
    state
        .recorder
        .set_text_ring(proactive.text_span_keep, proactive.text_span_tokens);
    // The Probe's sampler reads the settle interval before every wait, so a save applies
    // without restarting it (spec §2.2, #384).
    state
        .recorder
        .set_text_span_settle(proactive.text_span_settle_secs);
    state
        .recorder
        .set_event_window(Duration::from_secs(proactive.event_window_secs()));
}

/// Records the file's modification time after this app wrote or loaded it, so a later hand edit
/// is the only way `rules_changed_on_disk` can turn true.
fn mark_rules_mtime(state: &App) {
    let mtime = std::fs::metadata(&state.rules_path)
        .and_then(|meta| meta.modified())
        .ok();
    *lock(&state.rules_mtime) = mtime;
}

/// Why a save is refused after a hand edit: the page hides nothing and the one Reload button is
/// in the rules banner at the top of Settings.
fn reload_first() -> String {
    tr(
        "error.reload-first",
        "rules.toml changed on disk. Use Reload in the banner at the top of Settings before saving, so the save does not overwrite the hand edit.",
    )
}

/// Whether `rules.toml` changed on disk since this app loaded or wrote it.
fn rules_changed_on_disk(state: &App) -> bool {
    let current = std::fs::metadata(&state.rules_path)
        .and_then(|meta| meta.modified())
        .ok();
    current != *lock(&state.rules_mtime)
}

/// Whether a rules edit changed the ask-time reader, image or body policy. The look's retained
/// read was cut and gated under the old policy, so it must not carry into a follow-up.
fn ask_rules_changed(before: &rules::ProactiveRules, after: &rules::ProactiveRules) -> bool {
    before.image_consent != after.image_consent
        || before.text_floor_tokens != after.text_floor_tokens
        || before.dialogue_body_tokens != after.dialogue_body_tokens
}

/// Applies an edit to the rule tables, validates the whole set, writes `rules.toml`, and swaps
/// the in-memory set so the change takes effect at once. Any violation aborts the save: a
/// rejected value must never reach the file or the running app.
fn checked_rules(
    app: &AppHandle,
    state: &App,
    edit: impl FnOnce(&mut rules::RuleSet),
) -> Result<rules::RuleSet, RuleSaveError> {
    // One read-edit-write at a time: every save writes the same temp path (F5).
    let _save = lock(&state.rules_save);
    // A hand edit since this app loaded or wrote the file is a preference too; saving the
    // in-memory table over it would lose the edit and its comments without asking (F7). The
    // check is under `rules_save`, so no save can slip between it and the write.
    if rules_changed_on_disk(state) {
        return Err(RuleSaveError::plain(reload_first()));
    }
    let mut set = lock(&state.rules).clone();
    let before_ask = set.proactive.clone();
    edit(&mut set);
    // The gate is the switch authority: never persist a stale `enabled` carried through an edit
    // or left by an earlier reload (F3).
    set.proactive.enabled = lock(&state.gate).rules().enabled;
    let violations = set.violations();
    if !violations.is_empty() {
        return Err(RuleSaveError::violations(violations));
    }
    crate::settings::save_rules(&state.rules_path, &set).map_err(RuleSaveError::plain)?;
    mark_rules_mtime(state);
    let ask_changed = ask_rules_changed(&before_ask, &set.proactive);
    let look_refresh_changed = before_ask.look_refresh_ms != set.proactive.look_refresh_ms;
    *lock(&state.rules) = set.clone();
    if ask_changed || look_refresh_changed {
        state.look_refresh.discard();
    }
    if ask_changed {
        // The look's pending or finished read was windowed under the old body budget; drop the
        // job too so neither completion nor submit can re-apply or re-retain it.
        state.cancel_reader_job();
        lock(&state.session).clear_retained_read();
        emit_panel(app);
    }
    *lock(&state.rules_note) = None;
    // This save wrote the gate's `enabled`, so the file now carries the auto-off (or the user's
    // enable) and the remembered note is spent (#420 F7).
    clear_proactive_auto_off(state);
    lock(&state.gate).set_rules(set.proactive.clone());
    apply_recorder_rules(state, &set.proactive);
    // The "never captured" list lives in this file too: an edit that changes it must reach the
    // driver and Recorder at once, like the allowlist's own save does.
    state.apply_allowed_apps();
    let _ = app.emit("rules-changed", ());
    Ok(set)
}

/// The §4.2 products for the page's cost line, computed by Rust so the formula has one home.
/// `violations` are the field errors a save of the same input would be refused with.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RulePreview {
    tokens_per_call: usize,
    looks_per_hour: usize,
    estimated_tokens_per_hour: usize,
    capped_tokens_per_hour: usize,
    violations: Vec<rules::RuleViolation>,
}

impl RulePreview {
    fn of(set: &rules::RuleSet) -> Self {
        Self {
            tokens_per_call: set.proactive.estimated_tokens_per_call(),
            looks_per_hour: set.proactive.looks_per_hour(),
            estimated_tokens_per_hour: set.proactive.estimated_tokens_per_hour(),
            capped_tokens_per_hour: set.proactive.capped_tokens_per_hour(),
            // The whole set is what a save would validate, not only the patched fields.
            violations: set.violations(),
        }
    }
}

/// Estimates the cost of the saved rules with the patch's groups applied. Groups the patch omits
/// keep the saved values, so a card's cost line never depends on fields it does not show.
#[tauri::command]
pub fn preview_proactive_patch(state: State<'_, App>, patch: ProactivePatch) -> RulePreview {
    let mut set = lock(&state.rules).clone();
    patch.apply(&mut set.proactive);
    RulePreview::of(&set)
}

/// The proactive page's state: the switch follows the gate, not the file alone.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProactiveState {
    view: ProactiveView,
    /// `unasked`, `granted` or `declined`; the page picks its first-run prompt from this.
    consent: &'static str,
    /// False while the look loop is not composed or the connected agent has no one-shot
    /// endpoint; the page says "saved, not running".
    looks_active: bool,
    /// Why a look cannot be answered, when it cannot.
    looks_reason: Option<String>,
}

fn consent_name(consent: Consent) -> &'static str {
    match consent {
        Consent::Unasked => "unasked",
        Consent::Granted => "granted",
        Consent::Declined => "declined",
    }
}

fn proactive_state(state: &App) -> ProactiveState {
    let (consent, enabled) = {
        let gate = lock(&state.gate);
        (consent_name(gate.consent()), gate.rules().enabled)
    };
    let mut view = ProactiveView::of(&lock(&state.rules).proactive);
    view.enabled = enabled;
    let (looks_active, looks_reason) = looks_status(state);
    ProactiveState {
        view,
        consent,
        looks_active,
        looks_reason,
    }
}

/// Writes the switch itself so a restart keeps it. The caller holds `rules_save` (shared with
/// `checked_rules`, which writes the same temp path — F5), so the write and the gate change that
/// follows it cannot be split by another save (F9, F17).
fn persist_switch(app: &AppHandle, state: &App, enabled: bool) -> Result<(), RuleSaveError> {
    // Same refusal as any other save: the caller holds `rules_save`, so this check and the
    // write cannot be split by a concurrent save (F7).
    if rules_changed_on_disk(state) {
        return Err(RuleSaveError::plain(reload_first()));
    }
    let mut set = lock(&state.rules).clone();
    set.proactive.enabled = enabled;
    let violations = set.violations();
    if !violations.is_empty() {
        return Err(RuleSaveError::violations(violations));
    }
    crate::settings::save_rules(&state.rules_path, &set).map_err(RuleSaveError::plain)?;
    mark_rules_mtime(state);
    *lock(&state.rules) = set;
    *lock(&state.rules_note) = None;
    // The file now records the switch the user chose; a remembered auto-off is spent and must
    // not force a later explicit enable back off (#420 F7).
    clear_proactive_auto_off(state);
    let _ = app.emit("rules-changed", ());
    Ok(())
}

#[tauri::command]
pub fn save_proactive_patch(
    app: AppHandle,
    state: State<'_, App>,
    patch: ProactivePatch,
) -> Result<ProactiveState, RuleSaveError> {
    checked_rules(&app, &state, |set| patch.apply(&mut set.proactive))?;
    Ok(proactive_state(&state))
}

/// The proactive switch. Enabling before the first-run prompt is answered is refused: the
/// page shows the prompt first and calls `grant_proactive_consent` with the user's answer.
/// Enabling without recording is refused too (#420): a look would have nothing to read.
#[tauri::command]
pub fn set_proactive_enabled(
    app: AppHandle,
    state: State<'_, App>,
    enabled: bool,
) -> Result<ProactiveState, RuleSaveError> {
    set_proactive_switch(&app, &state, enabled)?;
    Ok(proactive_state(&state))
}

/// The one path that changes the switch, shared by Settings and the tray (#420). The file is
/// written first and the gate changes only after it succeeds: a failed write must not leave the
/// running gate switched while the page reports the toggle failed (F9).
pub(crate) fn set_proactive_switch(
    app: &AppHandle,
    state: &App,
    enabled: bool,
) -> Result<(), RuleSaveError> {
    let _save = lock(&state.rules_save);
    if enabled && let Some(refusal) = proactive_refusal(state) {
        return Err(refusal);
    }
    match lock(&state.gate).consent() {
        Consent::Granted => {}
        _ if !enabled => {}
        Consent::Unasked => {
            return Err(RuleSaveError::plain(tr(
                "error.consent-unasked",
                "The first-run prompt has not been answered yet.",
            )));
        }
        Consent::Declined => {
            return Err(RuleSaveError::plain(tr(
                "error.consent-declined",
                "Proactive mode was declined; use “Ask me again” first.",
            )));
        }
    }
    persist_switch(app, state, enabled)?;
    lock(&state.gate).set_enabled(enabled);
    drop(_save);
    // Keep the tray check in step; `persist_switch` already told the Settings page.
    state.sync_tray(app, state.recording_wanted());
    Ok(())
}

/// Turns the proactive switch off because recording is going off (#420). Runtime state changes
/// first, so a look cannot start while the recorder unwinds. This automatic path never writes
/// `rules.toml`: a hand-written file keeps its comments, a pending hand edit is not overwritten,
/// and a rejected file keeps its banner. Instead a settings note remembers that the switch was
/// turned off, so the next launch or reload forces it off even if recording was turned back on
/// meanwhile (F5); any explicit switch save clears the note (F7/F8).
pub(crate) fn turn_off_proactive(app: &AppHandle, state: &App) {
    let _save = lock(&state.rules_save);
    let mut set = lock(&state.rules).clone();
    let active = lock(&state.gate).rules().enabled;
    if !active && !set.proactive.enabled {
        return;
    }
    set.proactive.enabled = false;
    *lock(&state.rules) = set;
    lock(&state.gate).set_enabled(false);
    if !lock(&state.settings).proactive_auto_off {
        lock(&state.settings).proactive_auto_off = true;
        if let Err(error) = state.save_settings() {
            eprintln!("tweakie: could not remember the proactive auto-off: {error}");
        }
    }
    let _ = app.emit("rules-changed", ());
}

/// Drops a remembered auto-off once the saved file can be trusted to say off (or the user
/// explicitly changed the switch). A stale note would otherwise force the switch off at the
/// next launch and undo an explicit enable (#420 F7).
fn clear_proactive_auto_off(state: &App) {
    if !lock(&state.settings).proactive_auto_off {
        return;
    }
    lock(&state.settings).proactive_auto_off = false;
    if let Err(error) = state.save_settings() {
        eprintln!("tweakie: could not clear the proactive auto-off note: {error}");
    }
}

#[tauri::command]
pub fn grant_proactive_consent(
    app: AppHandle,
    state: State<'_, App>,
) -> Result<ProactiveState, RuleSaveError> {
    // Persist before answering: if the file cannot be written the gate keeps its previous
    // state and the command reports the failure instead of the two disagreeing (F9).
    let _save = lock(&state.rules_save);
    // Checked under the save lock, like `set_proactive_switch`: `set_recording(false)` saves the
    // settings and then turns the switch off under this lock, so a refusal read before the lock
    // could race that save and leave `enabled = true` with recording already off (#420 F1).
    if let Some(refusal) = proactive_refusal(&state) {
        return Err(refusal);
    }
    persist_switch(&app, &state, true)?;
    lock(&state.gate).grant_consent();
    drop(_save);
    state.sync_tray(&app, state.recording_wanted());
    Ok(proactive_state(&state))
}

#[tauri::command]
pub fn decline_proactive_consent(
    app: AppHandle,
    state: State<'_, App>,
) -> Result<ProactiveState, RuleSaveError> {
    let _save = lock(&state.rules_save);
    persist_switch(&app, &state, false)?;
    lock(&state.gate).decline_consent();
    drop(_save);
    state.sync_tray(&app, state.recording_wanted());
    Ok(proactive_state(&state))
}

#[tauri::command]
pub fn ask_proactive_consent_again(
    app: AppHandle,
    state: State<'_, App>,
) -> Result<ProactiveState, RuleSaveError> {
    let _save = lock(&state.rules_save);
    persist_switch(&app, &state, false)?;
    lock(&state.gate).ask_again();
    drop(_save);
    state.sync_tray(&app, state.recording_wanted());
    Ok(proactive_state(&state))
}

/// Re-reads `rules.toml` after a hand edit: a hand edit is a preference too, but it goes
/// through the same validation and the same gate as a save from Settings.
#[tauri::command]
pub fn reload_rules(app: AppHandle, state: State<'_, App>) -> SettingsState {
    // A reload is another read-edit-write: a save landing between its read and swap would be
    // overwritten in memory while the file holds the newer set (F5).
    let _save = lock(&state.rules_save);
    let before_ask = lock(&state.rules).proactive.clone();
    let (mut loaded, note) = match state.rules_path.parent() {
        Some(dir) => crate::settings::load_rules(dir),
        None => (
            rules::RuleSet::default(),
            Some(tr(
                "error.rules-no-folder",
                "rules.toml has no folder to load from.",
            )),
        ),
    };
    // The reloaded file may still carry the pre-#417 never-captured list: the migration
    // strips it from the file, so turn the matching allow switches off before the reloaded
    // policy takes effect, save them, and say so on Access rather than in the rules banner.
    if let Some(dir) = state.rules_path.parent() {
        let turned_off = {
            let mut settings = lock(&state.settings);
            let turned_off = crate::settings::migrate_legacy_denied_apps(dir, &mut settings);
            if !turned_off.is_empty()
                && let Err(error) = settings.save(&Settings::path(dir.to_path_buf()))
            {
                eprintln!("tweakie: could not save the migrated allowlist: {error}");
            }
            turned_off
        };
        if !turned_off.is_empty() {
            *lock(&state.app_access_note) = Some(fill(
                &tr(
                    "settings.access.app-access.migrated-denied-apps",
                    "Apps that were both allowed and never captured are now off: {apps}. Turn one back on here if you want it captured.",
                ),
                &[("apps", &turned_off.join(", "))],
            ));
        }
    }
    // #420: recording is the precondition for every look, so a hand-edited `enabled = true`
    // cannot outrun it. A recording-off switch-off that could not be written earlier is
    // remembered in settings and wins here too (#420 F5). Normalize and write the switch back,
    // so re-enabling recording later does not resurrect a look the user did not explicitly
    // re-enable.
    let auto_off = lock(&state.settings).proactive_auto_off;
    if crate::normalize_proactive_rules(&mut loaded, state.recording_wanted(), auto_off) {
        match crate::settings::save_rules(&state.rules_path, &loaded) {
            // The file now says off, so the remembered intent has been served.
            Ok(()) => clear_proactive_auto_off(&state),
            Err(error) => {
                eprintln!("tweakie: could not save the normalized proactive switch: {error}");
            }
        }
    } else if auto_off {
        // The reloaded file already says off; the note is spent rather than left to override a
        // later explicit enable.
        clear_proactive_auto_off(&state);
    }
    let ask_changed = ask_rules_changed(&before_ask, &loaded.proactive);
    let look_refresh_changed = before_ask.look_refresh_ms != loaded.proactive.look_refresh_ms;
    *lock(&state.rules) = loaded.clone();
    if ask_changed || look_refresh_changed {
        state.look_refresh.discard();
    }
    if ask_changed {
        state.cancel_reader_job();
        lock(&state.session).clear_retained_read();
        emit_panel(&app);
    }
    *lock(&state.rules_note) = note;
    // A reload adopts the file as it is now; only a later hand edit is a change again.
    mark_rules_mtime(&state);
    {
        let mut gate = lock(&state.gate);
        gate.set_rules(loaded.proactive.clone());
        // A reload follows the file: an `enabled = false` there turns the switch off; `true`
        // only turns it on when the prompt was already answered yes.
        if !loaded.proactive.enabled {
            gate.set_enabled(false);
        } else if gate.consent() == Consent::Granted {
            gate.set_enabled(true);
        }
    }
    apply_recorder_rules(&state, &loaded.proactive);
    // The reloaded "never captured" list applies at once, like a save from Advanced does.
    state.apply_allowed_apps();
    // A reloaded retention/detail window applies to the running ledger too, like a save does;
    // otherwise the page shows the new numbers while the old windows keep pruning (F15).
    // `persist` still applies at the next launch by design.
    {
        let mut session = lock(&state.session);
        session
            .ledger_mut()
            .set_detail_keep(loaded.usage.detail_keep);
        session
            .ledger_mut()
            .set_retain_days(loaded.usage.retain_days);
    }
    let _ = app.emit("rules-changed", ());
    // A hand edit can change the switch too (#420); keep the tray check in step.
    state.sync_tray(&app, state.recording_wanted());
    // Release the save lock before `settings_state` consumes the `State` wrapper.
    drop(_save);
    settings_state(app, state)
}

#[tauri::command]
pub fn save_usage_rules(
    app: AppHandle,
    state: State<'_, App>,
    input: UsageInput,
) -> Result<UsageRuleView, RuleSaveError> {
    let set = checked_rules(&app, &state, |set| set.usage = input.into_rules())?;
    {
        let mut session = lock(&state.session);
        session.ledger_mut().set_detail_keep(set.usage.detail_keep);
        session.ledger_mut().set_retain_days(set.usage.retain_days);
    }
    Ok(UsageRuleView::of(&set.usage))
}

// ---- advanced ------------------------------------------------------------------------------

/// One numeric control on the Advanced page. Value, default and range all come from Rust, so the
/// muted default text, the row's Reset and the enforced range cannot drift from the tables.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdvancedField {
    /// The camelCase key the page sends back in an `AdvancedPatch` group.
    key: &'static str,
    /// The `rules.toml` key a violation names.
    rules_key: &'static str,
    label: String,
    value: u64,
    default: u64,
    min: u64,
    max: u64,
    unit: String,
    /// When the value starts to apply (the page shows it as the row's note).
    applies: String,
}

struct FieldSpec {
    key: &'static str,
    rules_key: &'static str,
    label_key: &'static str,
    label: &'static str,
    default: u64,
    min: u64,
    max: u64,
    unit: &'static str,
    applies: &'static str,
}

const BUDGET_SPECS: [FieldSpec; 5] = [
    FieldSpec {
        key: "oneshotModelMaxTokens",
        rules_key: "budgets.oneshot-model-max-tokens",
        label_key: "advanced.oneshot-tokens.label",
        label: "Tokens per one-shot call",
        default: 2048,
        min: 64,
        max: 65_536,
        unit: "tokens",
        applies: "the next look",
    },
    FieldSpec {
        key: "oneshotModelTimeSecs",
        rules_key: "budgets.oneshot-model-time-secs",
        label_key: "advanced.oneshot-time.label",
        label: "Time per one-shot call",
        default: 20,
        min: 1,
        max: 120,
        unit: "s",
        applies: "the next look",
    },
    FieldSpec {
        key: "agentSessionTimeSecs",
        rules_key: "budgets.agent-session-time-secs",
        label_key: "advanced.agent-session-time.label",
        label: "Time per agent session",
        default: 300,
        min: 10,
        max: 1_800,
        unit: "s",
        applies: "the next session",
    },
    FieldSpec {
        key: "sessionTokenBudget",
        rules_key: "budgets.session-token-budget",
        label_key: "advanced.session-token-budget.label",
        label: "Tokens per theme session",
        default: 100_000,
        min: 1_000,
        max: 1_000_000,
        unit: "tokens",
        applies: "the next session",
    },
    FieldSpec {
        key: "sessionQuietAfterSecs",
        rules_key: "budgets.session-quiet-after-secs",
        label_key: "advanced.session-quiet.label",
        label: "Quiet before a session ends",
        default: 1_800,
        min: 60,
        max: 7_200,
        unit: "s",
        applies: "the next session",
    },
];

const DEBOUNCE_SPECS: [FieldSpec; 7] = [
    FieldSpec {
        key: "selectionStableMs",
        rules_key: "debounce.selection-stable-ms",
        label_key: "advanced.selection-stable.label",
        label: "Selection stays still",
        default: 1_500,
        min: 100,
        max: 10_000,
        unit: "ms",
        applies: "the next look",
    },
    FieldSpec {
        key: "typingStartQuietMs",
        rules_key: "debounce.typing-start-quiet-ms",
        label_key: "advanced.typing-start-quiet.label",
        label: "Quiet after typing starts",
        default: 2_000,
        min: 100,
        max: 10_000,
        unit: "ms",
        applies: "the next look",
    },
    FieldSpec {
        key: "videoEventQuietMs",
        rules_key: "debounce.video-event-quiet-ms",
        label_key: "advanced.video-quiet.label",
        label: "Between video pause/seek",
        default: 500,
        min: 100,
        max: 5_000,
        unit: "ms",
        applies: "the next look",
    },
    FieldSpec {
        key: "errorDialogQuietMs",
        rules_key: "debounce.error-dialog-quiet-ms",
        label_key: "advanced.error-dialog-quiet.label",
        label: "Between error dialogs",
        default: 3_000,
        min: 500,
        max: 30_000,
        unit: "ms",
        applies: "the next look",
    },
    FieldSpec {
        key: "mouseMoveQuietMs",
        rules_key: "debounce.mouse-move-quiet-ms",
        label_key: "advanced.mouse-move-quiet.label",
        label: "Between mouse-move updates",
        default: 250,
        min: 50,
        max: 2_000,
        unit: "ms",
        applies: "the next look",
    },
    FieldSpec {
        key: "windowMoveQuietMs",
        rules_key: "debounce.window-move-quiet-ms",
        label_key: "advanced.window-move-quiet.label",
        label: "Between window-move updates",
        default: 250,
        min: 50,
        max: 2_000,
        unit: "ms",
        applies: "the next look",
    },
    FieldSpec {
        key: "strongTriggerCooldownMs",
        rules_key: "debounce.strong-trigger-cooldown-ms",
        label_key: "advanced.strong-trigger-cooldown.label",
        label: "Same strong trigger again after",
        default: 30_000,
        min: 1_000,
        max: 600_000,
        unit: "ms",
        applies: "the next look",
    },
];

const PERSONA_SPECS: [FieldSpec; 1] = [FieldSpec {
    key: "bubbleCommentsPerSession",
    rules_key: "persona.bubble-comments-per-session",
    label_key: "advanced.bubble-comments.label",
    label: "Bubble comments per session",
    default: 1,
    min: 0,
    max: 10,
    unit: "comments",
    applies: "the next session",
}];

/// The unit and timing notes repeat across rows; one catalog entry serves every row that uses
/// the same phrase.
fn unit_key(unit: &str) -> &'static str {
    match unit {
        "tokens" => "advanced.unit.tokens",
        "s" => "advanced.unit.seconds",
        "ms" => "advanced.unit.ms",
        "comments" => "advanced.unit.comments",
        _ => "",
    }
}

fn applies_key(applies: &str) -> &'static str {
    match applies {
        "the next look" => "advanced.applies.next-look",
        "the next session" => "advanced.applies.next-session",
        _ => "",
    }
}

fn advanced_field(spec: &FieldSpec, value: u64) -> AdvancedField {
    AdvancedField {
        key: spec.key,
        rules_key: spec.rules_key,
        label: tr(spec.label_key, spec.label),
        value,
        default: spec.default,
        min: spec.min,
        max: spec.max,
        unit: tr(unit_key(spec.unit), spec.unit),
        applies: tr(applies_key(spec.applies), spec.applies),
    }
}

fn budget_values(b: &rules::BudgetRules) -> [u64; 5] {
    [
        b.oneshot_model_max_tokens,
        b.oneshot_model_time_secs,
        b.agent_session_time_secs,
        b.session_token_budget,
        b.session_quiet_after_secs,
    ]
}

fn debounce_values(d: &rules::DebounceRules) -> [u64; 7] {
    [
        d.selection_stable_ms,
        d.typing_start_quiet_ms,
        d.video_event_quiet_ms,
        d.error_dialog_quiet_ms,
        d.mouse_move_quiet_ms,
        d.window_move_quiet_ms,
        d.strong_trigger_cooldown_ms,
    ]
}

/// The page's ranges, applied on save. A hand edit the file loads with is left as written; this
/// only refuses what the form itself would not have offered.
fn range_violations(
    specs: &[FieldSpec],
    values: &[Option<u64>],
    violations: &mut Vec<rules::RuleViolation>,
) {
    for (spec, value) in specs.iter().zip(values) {
        // An omitted field is not being saved, so it has nothing to refuse.
        let Some(value) = *value else { continue };
        if value < spec.min || value > spec.max {
            violations.push(rules::RuleViolation {
                key: spec.rules_key.to_string(),
                message: fill(
                    &tr("error.range", "must be in {min}..={max} (got {value})"),
                    &[
                        ("min", &spec.min.to_string()),
                        ("max", &spec.max.to_string()),
                        ("value", &value.to_string()),
                    ],
                ),
            });
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BudgetInput {
    oneshot_model_max_tokens: Option<u64>,
    oneshot_model_time_secs: Option<u64>,
    agent_session_time_secs: Option<u64>,
    session_token_budget: Option<u64>,
    session_quiet_after_secs: Option<u64>,
}

impl BudgetInput {
    fn values(&self) -> [Option<u64>; 5] {
        [
            self.oneshot_model_max_tokens,
            self.oneshot_model_time_secs,
            self.agent_session_time_secs,
            self.session_token_budget,
            self.session_quiet_after_secs,
        ]
    }

    fn apply(self, rules: &mut rules::BudgetRules) {
        if let Some(value) = self.oneshot_model_max_tokens {
            rules.oneshot_model_max_tokens = value;
        }
        if let Some(value) = self.oneshot_model_time_secs {
            rules.oneshot_model_time_secs = value;
        }
        if let Some(value) = self.agent_session_time_secs {
            rules.agent_session_time_secs = value;
        }
        if let Some(value) = self.session_token_budget {
            rules.session_token_budget = value;
        }
        if let Some(value) = self.session_quiet_after_secs {
            rules.session_quiet_after_secs = value;
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DebounceInput {
    selection_stable_ms: Option<u64>,
    typing_start_quiet_ms: Option<u64>,
    video_event_quiet_ms: Option<u64>,
    error_dialog_quiet_ms: Option<u64>,
    mouse_move_quiet_ms: Option<u64>,
    window_move_quiet_ms: Option<u64>,
    strong_trigger_cooldown_ms: Option<u64>,
}

impl DebounceInput {
    fn values(&self) -> [Option<u64>; 7] {
        [
            self.selection_stable_ms,
            self.typing_start_quiet_ms,
            self.video_event_quiet_ms,
            self.error_dialog_quiet_ms,
            self.mouse_move_quiet_ms,
            self.window_move_quiet_ms,
            self.strong_trigger_cooldown_ms,
        ]
    }

    fn apply(self, rules: &mut rules::DebounceRules) {
        if let Some(value) = self.selection_stable_ms {
            rules.selection_stable_ms = value;
        }
        if let Some(value) = self.typing_start_quiet_ms {
            rules.typing_start_quiet_ms = value;
        }
        if let Some(value) = self.video_event_quiet_ms {
            rules.video_event_quiet_ms = value;
        }
        if let Some(value) = self.error_dialog_quiet_ms {
            rules.error_dialog_quiet_ms = value;
        }
        if let Some(value) = self.mouse_move_quiet_ms {
            rules.mouse_move_quiet_ms = value;
        }
        if let Some(value) = self.window_move_quiet_ms {
            rules.window_move_quiet_ms = value;
        }
        if let Some(value) = self.strong_trigger_cooldown_ms {
            rules.strong_trigger_cooldown_ms = value;
        }
    }
}

/// One activation row: the trigger and its response are read-only here; only the enable switch
/// is editable, so the page cannot invent a mapping the ambient path does not know.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActivationRow {
    id: String,
    when: contracts::ProbeTrigger,
    response: rules::ActivationResponse,
    enabled: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdvancedState {
    budgets: Vec<AdvancedField>,
    debounce: Vec<AdvancedField>,
    persona: Vec<AdvancedField>,
    activation: Vec<ActivationRow>,
    rules_path: String,
    rules_changed_on_disk: bool,
}

fn advanced_state_of(
    rule_set: &rules::RuleSet,
    rules_path: &std::path::Path,
    changed: bool,
) -> AdvancedState {
    AdvancedState {
        budgets: BUDGET_SPECS
            .iter()
            .zip(budget_values(&rule_set.budgets))
            .map(|(spec, value)| advanced_field(spec, value))
            .collect(),
        debounce: DEBOUNCE_SPECS
            .iter()
            .zip(debounce_values(&rule_set.debounce))
            .map(|(spec, value)| advanced_field(spec, value))
            .collect(),
        persona: PERSONA_SPECS
            .iter()
            .map(|spec| advanced_field(spec, rule_set.persona.bubble_comments_per_session as u64))
            .collect(),
        activation: rule_set
            .activation
            .rules
            .iter()
            .map(|rule| ActivationRow {
                id: rule.id.clone(),
                when: rule.when,
                response: rule.response,
                enabled: rule.enabled,
            })
            .collect(),
        rules_path: rules_path.display().to_string(),
        rules_changed_on_disk: changed,
    }
}

fn advanced_state_now(state: &App) -> AdvancedState {
    let rule_set = lock(&state.rules).clone();
    advanced_state_of(&rule_set, &state.rules_path, rules_changed_on_disk(state))
}

#[tauri::command]
pub fn advanced_state(state: State<'_, App>) -> AdvancedState {
    advanced_state_now(&state)
}

/// A partial Advanced edit. Each group is one card; omitted groups keep their saved values.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdvancedPatch {
    budgets: Option<BudgetInput>,
    debounce: Option<DebounceInput>,
    persona_comments: Option<u32>,
    /// The ids whose enable switch is on; every other row is off.
    activation: Option<Vec<String>>,
}

impl AdvancedPatch {
    fn apply(self, set: &mut rules::RuleSet) {
        if let Some(budgets) = self.budgets {
            budgets.apply(&mut set.budgets);
        }
        if let Some(debounce) = self.debounce {
            debounce.apply(&mut set.debounce);
        }
        if let Some(persona_comments) = self.persona_comments {
            set.persona.bubble_comments_per_session = persona_comments;
        }
        if let Some(enabled) = self.activation {
            for rule in &mut set.activation.rules {
                rule.enabled = enabled.contains(&rule.id);
            }
        }
    }

    /// Range checks for the groups this patch carries; the whole-set validation in
    /// `checked_rules` still runs afterwards.
    fn violations(&self) -> Vec<rules::RuleViolation> {
        let mut violations = Vec::new();
        if let Some(budgets) = &self.budgets {
            range_violations(&BUDGET_SPECS, &budgets.values(), &mut violations);
        }
        if let Some(debounce) = &self.debounce {
            range_violations(&DEBOUNCE_SPECS, &debounce.values(), &mut violations);
        }
        if let Some(persona_comments) = self.persona_comments {
            range_violations(
                &PERSONA_SPECS,
                &[Some(persona_comments as u64)],
                &mut violations,
            );
        }
        violations
    }
}

#[tauri::command]
pub fn save_advanced_patch(
    app: AppHandle,
    state: State<'_, App>,
    patch: AdvancedPatch,
) -> Result<AdvancedState, RuleSaveError> {
    let violations = patch.violations();
    if !violations.is_empty() {
        return Err(RuleSaveError::violations(violations));
    }
    checked_rules(&app, &state, |set| patch.apply(set))?;
    Ok(advanced_state_now(&state))
}

/// Opens `rules.toml` in the OS's default editor. A missing file is written from the current
/// table first, so "Open file" always opens something.
#[tauri::command]
pub fn open_rules_file(state: State<'_, App>) -> Result<(), String> {
    if !state.rules_path.exists() {
        // Same lock as every other writer: the save writes one shared temp path and renames it,
        // so overlapping writes could install a mixed file (F5 on `rules_save`).
        let _save = lock(&state.rules_save);
        // Re-check under the lock: another writer may have created the file in the meantime.
        if !state.rules_path.exists() {
            let rule_set = lock(&state.rules).clone();
            crate::settings::save_rules(&state.rules_path, &rule_set)?;
            mark_rules_mtime(&state);
        }
    }
    open_path(&state.rules_path)
}

#[cfg(target_os = "windows")]
fn open_path(path: &std::path::Path) -> Result<(), String> {
    // `status` reaps the short-lived launcher instead of dropping it as a zombie (F9), and the
    // exit code is checked: a `start` that could not open the file must not report success (F10).
    let status = std::process::Command::new("cmd")
        .args(["/C", "start", ""])
        .arg(path)
        .status()
        .map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(fill(
            &tr(
                "error.open-rules",
                "The system could not open the rule file ({status}).",
            ),
            &[("status", &status.to_string())],
        ))
    }
}

#[cfg(target_os = "macos")]
fn open_path(path: &std::path::Path) -> Result<(), String> {
    // `status` reaps the short-lived launcher instead of leaving a zombie (F9), and its exit
    // code is the only signal that `open` could not hand the file to an editor (F10).
    let status = std::process::Command::new("open")
        .arg(path)
        .status()
        .map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(fill(
            &tr(
                "error.open-rules",
                "The system could not open the rule file ({status}).",
            ),
            &[("status", &status.to_string())],
        ))
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn open_path(_path: &std::path::Path) -> Result<(), String> {
    Err(tr(
        "error.open-rules-unsupported",
        "Opening the rules file is not supported on this platform.",
    ))
}

#[tauri::command]
pub fn set_agent(app: AppHandle, state: State<'_, App>, agent: AgentChoice) -> Result<(), String> {
    lock(&state.settings).agent = Some(agent);
    state.reload_provider();
    // The in-memory provider already changed, so the card must reflect it even if the settings
    // file could not be written; the error still reaches Settings.
    let saved = state.save_settings();
    emit_panel(&app);
    saved
}

fn clean(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

fn env_present(names: &[&str]) -> bool {
    names.iter().any(|name| {
        std::env::var(name)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    })
}

fn validate_model(agent: AgentChoice, config: &ModelConfig) -> Result<(), String> {
    if let Some(url) = config.base_url()
        && !(url.starts_with("https://") || url.starts_with("http://"))
    {
        return Err(tr(
            "error.base-url",
            "The base URL must start with https:// or http://.",
        ));
    }
    if agent == AgentChoice::OpenAiCompatible && config.model().is_none() {
        return Err(tr(
            "error.model-id",
            "Enter the model id for this OpenAI-compatible endpoint.",
        ));
    }
    Ok(())
}

#[tauri::command]
pub fn save_model(
    app: AppHandle,
    state: State<'_, App>,
    base_url: Option<String>,
    model: Option<String>,
    supports_images: bool,
) -> Result<(), String> {
    let agent = lock(&state.settings)
        .agent
        .unwrap_or_else(AgentChoice::detect);
    let config = ModelConfig {
        base_url: clean(base_url),
        model: clean(model),
        supports_images,
    };
    validate_model(agent, &config)?;
    lock(&state.settings).model = config;
    state.save_settings()?;
    state.reload_provider();
    // `supports_images` is part of the card's display state, not only the next request.
    emit_panel(&app);
    Ok(())
}

/// Check the API endpoint with the values currently in Settings, without saving them. An
/// entered key is used for the check only; otherwise the saved key (or development environment
/// fallback) is used.
#[tauri::command]
pub async fn test_connection(
    state: State<'_, App>,
    base_url: Option<String>,
    model: Option<String>,
    supports_images: bool,
    api_key: Option<String>,
) -> Result<String, String> {
    let agent = lock(&state.settings)
        .agent
        .unwrap_or_else(AgentChoice::detect);
    let config = ModelConfig {
        base_url: clean(base_url),
        model: clean(model),
        supports_images,
    };
    validate_model(agent, &config)?;
    let key = match clean(api_key) {
        Some(key) => Some(key),
        None => agent
            .secret_account()
            .and_then(|account| state.stored_secret(account).ok().flatten()),
    };
    model_call::api::test_connection(agent, &config, key).await
}

#[tauri::command]
pub fn save_api_key(app: AppHandle, state: State<'_, App>, key: String) -> Result<(), String> {
    let agent = lock(&state.settings)
        .agent
        .unwrap_or_else(AgentChoice::detect);
    let account = agent.secret_account().ok_or_else(|| {
        tr(
            "error.claude-own-login",
            "Claude Code uses its own login and does not need an API key.",
        )
    })?;
    let key = key.trim();
    if key.is_empty() {
        return Err(tr("error.api-key-first", "Enter an API key first."));
    }
    state.driver.secret_set(account, key).map_err(|e| {
        fill(
            &tr("error.save-key", "Could not save the key: {error}"),
            &[("error", &e.to_string())],
        )
    })?;
    state.reload_provider();
    // A newly usable provider can change what the open card may claim to attach.
    emit_panel(&app);
    Ok(())
}

#[tauri::command]
pub async fn claude_code_status() -> String {
    let Some(exe) = ClaudeCodeProvider::locate() else {
        return tr(
            "claude.not-found",
            "Claude Code CLI not found. Install it from claude.com/claude-code.",
        );
    };
    if ClaudeCodeProvider::new(&exe).is_logged_in().await {
        fill(
            &tr("claude.logged-in", "✓ Logged in ({path})"),
            &[("path", &exe.display().to_string())],
        )
    } else {
        tr(
            "claude.not-logged-in",
            "Not logged in. Run `claude auth login` in a terminal, then re-check.",
        )
    }
}

#[tauri::command]
pub fn set_hotkey(
    app: AppHandle,
    state: State<'_, App>,
    hotkey: HotKeyPreset,
) -> Result<Option<String>, String> {
    lock(&state.settings).hotkey = hotkey;
    state.save_settings()?;
    Ok(state.register_hotkey(&app))
}

/// Saves the interface language. Windows, tray items and catalogs are resolved once at startup,
/// so the page offers Relaunch; nothing here pretends the running UI switched.
#[tauri::command]
pub fn set_language(state: State<'_, App>, language: LanguageSetting) -> Result<(), String> {
    let previous = lock(&state.settings).language;
    lock(&state.settings).language = language;
    if let Err(error) = state.save_settings() {
        // Put the saved value back so a reload of the page does not show a choice the file
        // does not hold.
        lock(&state.settings).language = previous;
        return Err(error);
    }
    Ok(())
}

/// Restarts the app so a new language takes effect. Tauri reuses the same binary and the tray
/// app comes back the same way; only the resolved strings differ.
#[tauri::command]
pub fn relaunch(app: AppHandle) {
    app.restart();
}

#[tauri::command]
pub fn set_record_activity(
    app: AppHandle,
    state: State<'_, App>,
    enabled: bool,
) -> Result<(), String> {
    state.set_recording(&app, enabled)
}

/// The Activity page's page-text switch. It lives in `settings.json`, not `rules.toml`: it is a
/// privacy choice about what the memory holds, not a tuning value. Off applies at once and
/// empties the ring (`remember_text`, default on).
#[tauri::command]
pub fn set_remember_text(state: State<'_, App>, enabled: bool) -> Result<(), String> {
    // Save first, then apply: a failed write must not leave the switch showing the new value
    // while the running recorder still holds the old one (F14).
    let previous = lock(&state.settings).remember_text;
    lock(&state.settings).remember_text = enabled;
    if let Err(error) = state.save_settings() {
        lock(&state.settings).remember_text = previous;
        return Err(error);
    }
    state.recorder.set_text_ring_enabled(enabled);
    Ok(())
}

/// Compatibility entry for `text-span-settle-secs`: the Activity “Page text” card saves the value
/// with the rest of the memory group through `save_proactive_patch`, so the UI no longer calls
/// this. It stays registered for older frontends and goes through the same validation, atomic
/// write and gate swap.
#[tauri::command]
pub fn set_text_span_settle(
    app: AppHandle,
    state: State<'_, App>,
    seconds: u64,
) -> Result<ProactiveState, RuleSaveError> {
    checked_rules(&app, &state, |set| {
        set.proactive.text_span_settle_secs = seconds;
    })?;
    Ok(proactive_state(&state))
}

#[tauri::command]
pub fn avatar_state(state: State<'_, App>) -> AvatarView {
    lock(&state.companion).avatar_view()
}

#[tauri::command]
pub fn bubble_state(state: State<'_, App>) -> BubbleView {
    lock(&state.companion).bubble_view(crate::now_ms())
}

#[tauri::command]
pub fn highlight_state(state: State<'_, App>) -> HighlightView {
    lock(&state.companion).highlight_view()
}

#[tauri::command]
pub fn companion_avatar_click(app: AppHandle) {
    crate::ask_with_prefill(app, None);
}

/// A bubble's Expand opens a conversation only while the proactive path is on. The gate is the
/// switch authority (`App.rules` can hold a file value that `set_rules` deliberately keeps off);
/// turning the switch off is the documented rollback for S8: the bubble is dismissed and nothing
/// is captured or sent.
fn bubble_may_open_conversation(gate: &ambient_rt::api::BubbleGate) -> bool {
    gate.consent() == Consent::Granted && gate.rules().enabled
}

#[tauri::command]
pub fn companion_bubble_action(app: AppHandle, state: State<'_, App>, action: BubbleAction) {
    let now = crate::now_ms();
    // Read the origin and act under one lock: the loop can expire the bubble in between, and
    // reading the origin separately could attribute the outcome to a different bubble or count
    // one the action never took.
    let (origin, expanded) = {
        let mut companion = lock(&state.companion);
        let origin = companion.bubble_origin();
        let expanded = companion.handle_bubble_action(now, action);
        (origin, expanded)
    };
    // The gate counts how its own remarks ended: expanding one engaged the user (only when the
    // expansion actually opens a conversation), dismissing, snoozing or letting it expire did
    // not. An answer bubble belongs to the conversation and is not counted.
    if origin == Some(BubbleOrigin::Proactive) {
        let outcome = match action {
            BubbleAction::Expand => {
                bubble_may_open_conversation(&lock(&state.gate)).then_some(BubbleOutcome::Engaged)
            }
            BubbleAction::Dismiss | BubbleAction::Snooze => Some(BubbleOutcome::Ignored),
        };
        if let Some(outcome) = outcome {
            lock(&state.gate).record(outcome);
        }
    }
    crate::sync_companion_overlays(&app);
    let Some((text, origin)) = expanded else {
        return;
    };
    match origin {
        // The proactive path's remark becomes a new conversation's opening turn, and the switch
        // is its rollback.
        BubbleOrigin::Proactive => {
            if bubble_may_open_conversation(&lock(&state.gate)) {
                crate::ask_from_bubble(app, text);
            }
        }
        // An answer bubble summarizes a conversation the panel already holds; Expand reopens it
        // rather than seeding a new conversation with the answer text (F3). The proactive switch
        // has nothing to do with this bubble.
        BubbleOrigin::Answer => crate::show_panel_with_prefill(&app, None),
    }
}

#[tauri::command]
pub fn companion_submit_analysis(
    app: AppHandle,
    state: State<'_, App>,
    input: CompanionAnalysisInput,
) {
    let default_scene = lock(&state.companion).active_scene();
    let (result, escalation) = input.into_analysis(&default_scene);
    crate::submit_companion_analysis(&app, result, escalation, BubbleOrigin::Proactive);
}

/// One row of the Settings app picker (#164).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RunningAppRow {
    id: String,
    label: String,
    /// Visible windows, where the platform counts them.
    windows: Option<usize>,
}

/// The apps running now, for the Settings picker (#164). `async` keeps the window walk and the
/// per-app name lookups off the main thread, so the page does not freeze while they run.
#[tauri::command(async)]
pub fn running_apps(state: State<'_, App>) -> Result<Vec<RunningAppRow>, String> {
    state
        .driver
        .running_apps()
        .map_err(|e| e.to_string())
        .map(|apps| {
            apps.into_iter()
                .map(|app| RunningAppRow {
                    id: app.id,
                    label: app.label,
                    windows: app.windows,
                })
                .collect()
        })
}

/// Path ids that no longer exist. Such an entry can never match an app, so Settings says so.
fn stale_apps(apps: &[AllowedApp]) -> Vec<String> {
    apps.iter()
        .map(|app| app.id.as_str())
        .filter(|id| looks_like_path(id) && !std::path::Path::new(id).exists())
        .map(str::to_owned)
        .collect()
}

/// The allowlist as saved, plus path ids that no longer exist.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AllowedAppsState {
    apps: Vec<AllowedApp>,
    stale_apps: Vec<String>,
}

/// Replaces the apps allowed into model-bound context. Every grant needs a stable id; labels are
/// display-only. Saved and applied at once, even while recording.
#[tauri::command(async)]
pub fn set_allowed_apps(
    app: AppHandle,
    state: State<'_, App>,
    apps: Vec<AllowedApp>,
) -> Result<AllowedAppsState, String> {
    let _change = lock(&state.policy_change);
    let apps = normalize_allowed_apps(apps)?;
    let before = {
        let mut settings = lock(&state.settings);
        let before = settings.allowed_apps.clone();
        settings.allowed_apps = apps;
        before
    };
    if let Err(e) = state.save_settings() {
        lock(&state.settings).allowed_apps = before;
        return Err(e);
    }
    state.apply_allowed_apps_locked();
    emit_panel(&app);
    let apps = lock(&state.settings).allowed_apps.clone();
    Ok(AllowedAppsState {
        stale_apps: stale_apps(&apps),
        apps,
    })
}

/// Trims entries, requires stable ids, removes case-insensitive duplicates and enforces the caps.
/// Invalid grants are errors rather than being silently broadened or retained.
fn normalize_allowed_apps(apps: Vec<AllowedApp>) -> Result<Vec<AllowedApp>, String> {
    let mut out: Vec<AllowedApp> = Vec::new();
    for app in apps {
        let app = normalize_path_id(app, cfg!(target_os = "windows")).ok_or_else(|| {
            tr(
                "error.app-path",
                "An executable path cannot allow a macOS app; pick its bundle id instead.",
            )
        })?;
        let id = app.id.trim();
        if id.is_empty() {
            return Err(tr(
                "error.allowed-app-id",
                "Every allowed app needs a stable id.",
            ));
        }
        if id.chars().count() > MAX_ALLOWED_APP_CHARS {
            return Err(fill(
                &tr(
                    "error.app-id-long",
                    "An app id is longer than {max} characters.",
                ),
                &[("max", &MAX_ALLOWED_APP_CHARS.to_string())],
            ));
        }
        if out
            .iter()
            .any(|seen| seen.key().to_lowercase() == id.to_lowercase())
        {
            continue;
        }
        if out.len() == MAX_ALLOWED_APPS {
            return Err(fill(
                &tr("error.too-many-apps", "At most {max} apps can be allowed."),
                &[("max", &MAX_ALLOWED_APPS.to_string())],
            ));
        }
        let label = if app.label.trim().is_empty() {
            id.to_owned()
        } else {
            app.label.trim().to_owned()
        };
        out.push(AllowedApp {
            id: id.to_owned(),
            label,
        });
    }
    Ok(out)
}

#[tauri::command]
pub fn request_permission(state: State<'_, App>, id: String) -> Result<(), String> {
    let (_, permission) = PERMISSIONS
        .iter()
        .find(|(name, _)| *name == id)
        .ok_or_else(|| tr("error.unknown-permission", "Unknown permission"))?;
    state
        .driver
        .request_permission(*permission)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use ambient_rt::api::CONTENT_READ;
    use contracts::{AttentionTail, Frame, FrameTier, TailKind, TweakieTool};

    use super::*;

    #[test]
    fn a_wps_slice_becomes_a_read_only_com_node() {
        let slice = protocols::api::WordContentSlice {
            document: protocols::api::WordDocument {
                id: "wps:report.doc".into(),
                display_name: Some("report.doc".into()),
                saved: Some(true),
            },
            target: protocols::api::WordTarget::Page,
            start: 0,
            end: 9,
            chunk_start: 0,
            chunk_end: 9,
            text: "page body".into(),
            redacted: false,
            hash: "sha1:abc".into(),
            editable: false,
            protected: false,
            read_only: true,
            next: Some(9),
            anchor: None,
        };
        let node = wps_content_node(slice);
        assert_eq!(node.actions, vec![ContentAction::Read]);
        assert_eq!(node.source, ContentSource::Com);
        assert_eq!(node.version.workspace_id.0, "wps");
        assert!(node.reference.0.starts_with("wps:"));
        assert!(!node.actions.contains(&ContentAction::Replace));
        assert!(!node.actions.contains(&ContentAction::Insert));
    }

    #[test]
    fn the_loop_is_refused_without_a_tool_capable_agent_or_in_a_read_only_view() {
        // The direct answer is always available; a read-only past conversation is not changeable.
        assert!(mode_refusal(ModelMode::SingleTurn, false, false).is_none());
        assert!(mode_refusal(ModelMode::SingleTurn, true, false).is_none());
        assert!(mode_refusal(ModelMode::SingleTurn, true, true).is_some());
        // The loop needs an agent that runs Tweakie's tools; a read-only view refuses either.
        assert!(mode_refusal(ModelMode::AgentLoop, true, false).is_none());
        assert!(mode_refusal(ModelMode::AgentLoop, false, false).is_some());
        assert!(mode_refusal(ModelMode::AgentLoop, true, true).is_some());
        assert!(mode_refusal(ModelMode::AgentLoop, false, true).is_some());
    }

    fn offer(outcome: ActionOutcome, irreversible: bool) -> ActionOffer {
        ActionOffer {
            request: contracts::ActionRequest {
                verb: "delete".into(),
                target: None,
                args: serde_json::json!({}),
            },
            app: "com.apple.TextEdit".into(),
            mode: ActMode::Inline,
            report: ActionReport {
                outcome,
                receipt: contracts::ActionReceipt {
                    rung: String::new(),
                    mode: ActMode::Inline,
                    target: None,
                    dispatched: false,
                    verified: false,
                    observation: contracts::ActionObservation::default(),
                    effects: contracts::ActionEffects::default(),
                    issues: Vec::new(),
                },
            },
            irreversible,
            steps: Vec::new(),
        }
    }

    #[test]
    fn a_batch_card_previews_its_steps_and_shows_a_stopped_outcome() {
        let node = |id: &str| {
            contracts::ActionTarget::Node(contracts::NodeRef {
                snapshot: contracts::SnapshotId("s-1".into()),
                node: contracts::NodeId(id.into()),
            })
        };
        let mut card = offer(ActionOutcome::NeedsAuthorization, false);
        card.steps = vec![
            contracts::ActionRequest {
                verb: "toggle".into(),
                target: Some(node("n-1")),
                args: serde_json::json!({}),
            },
            contracts::ActionRequest {
                verb: "select".into(),
                target: Some(node("n-2")),
                args: serde_json::json!({}),
            },
        ];
        card.request = card.steps[0].clone();
        let view = action_view_of(&card);
        assert_eq!(view.verb, "batch");
        // The preview is the steps, not the first step's target repeated.
        assert_eq!(view.target, "");
        assert_eq!(view.steps.len(), 2);
        assert_eq!(view.steps[0].verb, "toggle");
        assert!(view.needs_authorization);
        let stopped = ActionBatchReport {
            outcome: ActionOutcome::NotDone(contracts::Issue::new(
                contracts::IssueKind::OverBudget,
                "step 2 of 2: the session's action budget is spent",
            )),
            reports: Vec::new(),
            remaining: 1,
        };
        assert!(matches!(
            batch_outcome_view(&stopped),
            ActionOutcomeView::NotDone { .. }
        ));
    }

    #[test]
    fn a_batch_verdict_recomputes_after_the_last_step_renews() {
        let report = |verified: bool| contracts::ActionReport {
            outcome: ActionOutcome::Done {
                rung: "r".into(),
                verified,
            },
            receipt: contracts::ActionReceipt {
                rung: "r".into(),
                mode: ActMode::Inline,
                target: None,
                dispatched: true,
                verified,
                observation: contracts::ActionObservation::default(),
                effects: contracts::ActionEffects::default(),
                issues: Vec::new(),
            },
        };
        // The run computed "unverified" before the panel renewed the last scroll step; the
        // renewal's verified receipt must flip the card.
        let mut batch = ActionBatchReport {
            outcome: ActionOutcome::Done {
                rung: "batch".into(),
                verified: false,
            },
            reports: vec![report(true), report(true)],
            remaining: 0,
        };
        refresh_batch_verified(&mut batch);
        assert!(matches!(
            batch.outcome,
            ActionOutcome::Done { verified: true, .. }
        ));
        let mut mixed = ActionBatchReport {
            outcome: ActionOutcome::Done {
                rung: "batch".into(),
                verified: true,
            },
            reports: vec![report(true), report(false)],
            remaining: 0,
        };
        refresh_batch_verified(&mut mixed);
        assert!(matches!(
            mixed.outcome,
            ActionOutcome::Done {
                verified: false,
                ..
            }
        ));
    }

    #[test]
    fn a_batch_card_covers_every_step_verb_for_a_revoke() {
        let mut card = offer(ActionOutcome::NeedsAuthorization, false);
        card.steps = vec![
            contracts::ActionRequest {
                verb: "toggle".into(),
                target: None,
                args: serde_json::json!({}),
            },
            contracts::ActionRequest {
                verb: "select".into(),
                target: None,
                args: serde_json::json!({}),
            },
        ];
        card.request = card.steps[0].clone();
        // A revoke of a later step's verb cancels the batch ticket, so the card must consult
        // every step's verb, not only the first.
        let verbs: Vec<&String> = card_verbs(&card).collect();
        assert!(verbs.iter().any(|verb| *verb == "select"));
        assert!(verbs.iter().any(|verb| *verb == "toggle"));
        let single = offer(ActionOutcome::NeedsAuthorization, false);
        let single_verbs: Vec<String> = card_verbs(&single).cloned().collect();
        assert_eq!(single_verbs, ["delete"]);
    }

    #[test]
    fn a_write_waits_for_the_users_app_and_a_pause() {
        let word = driver::FocusedApp {
            id: Some("Word".into()),
            ..driver::FocusedApp::default()
        };
        let other = driver::FocusedApp {
            id: Some("Other".into()),
            ..driver::FocusedApp::default()
        };
        assert!(
            write_ready(
                Ok(word.clone()),
                Ok(Some(Duration::from_secs(5))),
                Some("Word"),
                false
            )
            .is_ok()
        );
        // An unreadable idle time is no signal, not a refusal.
        assert!(write_ready(Ok(word.clone()), Ok(None), Some("Word"), false).is_ok());
        // The click that authorized the write is itself a recent input in Tweakie's own panel:
        // a user-initiated rerun is exempt, and the editor's span and IME gates still apply.
        assert!(
            write_ready(
                Ok(other.clone()),
                Ok(Some(Duration::from_millis(0))),
                Some("Word"),
                true
            )
            .is_ok()
        );

        let issue = write_ready(
            Ok(word.clone()),
            Ok(Some(Duration::from_millis(100))),
            Some("Word"),
            false,
        )
        .unwrap_err();
        assert!(issue.message.contains("typing"));

        let issue = write_ready(
            Ok(other),
            Ok(Some(Duration::from_secs(5))),
            Some("Word"),
            false,
        )
        .unwrap_err();
        assert!(issue.message.contains("foreground"));

        let issue = write_ready(
            Err(driver::DriverError::unsupported(
                "focused_app",
                driver::Platform::Windows,
            )),
            Ok(None),
            Some("Word"),
            false,
        )
        .unwrap_err();
        assert!(issue.message.contains("could not confirm"));
    }

    #[test]
    fn a_content_card_names_the_ref_and_anchor_but_never_the_value() {
        let offer = ContentOffer {
            request: ContentApplyRequest {
                reference: ContentRef("word:ref:selection:120".into()),
                op: contracts::EditOp::Replace,
                value: "secret replacement".into(),
                position: contracts::InsertPosition::Before,
                expected_version: Some(TargetVersion {
                    workspace_id: WorkspaceId("word".into()),
                    document_id: DocumentId("C:/docs/report.docx".into()),
                    target_anchor: TargetAnchor("selection:120".into()),
                    target_hash: TargetHash("sha1:raw".into()),
                }),
            },
            app: "Word".into(),
        };
        let view = content_view(&offer);
        assert_eq!(view.app, "Word");
        assert_eq!(view.verb, "content.edit");
        assert_eq!(view.target, "word:ref:selection:120 · selection:120");
        assert!(view.needs_authorization);
        assert!(!view.irreversible);
        assert!(view.ticket.is_none());
        let budget = view.grant_budget.expect("the card names its budget");
        assert_eq!(budget.per_session, DEFAULT_AUTHORIZATION_BUDGET.per_session);
        assert_eq!(budget.per_hour, DEFAULT_AUTHORIZATION_BUDGET.per_hour);
        assert!(!format!("{view:?}").contains("secret replacement"));
    }

    #[test]
    fn only_an_authorization_card_can_be_answered_by_an_authorization() {
        let confirm = offer(
            ActionOutcome::NeedsConfirmation(ConfirmTicket("t".into())),
            true,
        );
        assert!(!may_authorize(&confirm, true, AuthorizationScope::Session));
        assert!(!may_authorize(&confirm, true, AuthorizationScope::Always));
        let auth = offer(ActionOutcome::NeedsAuthorization, false);
        assert!(may_authorize(&auth, false, AuthorizationScope::Session));
        assert!(may_authorize(&auth, false, AuthorizationScope::Always));
        // An irreversible authorization card is the one merged confirmation: it names no
        // standing choice, so a direct "always" call is refused.
        let merged = offer(ActionOutcome::NeedsAuthorization, true);
        assert!(may_authorize(&merged, true, AuthorizationScope::Session));
        assert!(!may_authorize(&merged, true, AuthorizationScope::Always));
        // The verb becoming irreversible after the card is enough to refuse "always", even if
        // the card was offered as an ordinary authorization.
        assert!(!may_authorize(&auth, true, AuthorizationScope::Always));
        assert!(may_authorize(&auth, true, AuthorizationScope::Session));
    }

    fn named(id: &str, label: &str) -> AllowedApp {
        AllowedApp {
            id: id.into(),
            label: label.into(),
        }
    }

    #[test]
    fn the_pump_lets_the_read_tool_through_and_refuses_an_unoffered_one() {
        let read = ToolCall {
            id: contracts::ToolCallId("call-1".into()),
            tool: TweakieTool::ContentRead {
                target: None,
                workspace: None,
                reference: None,
                cursor: None,
            },
        };
        assert!(ToolCatalog.allow(&read, Budget::default()).is_ok());

        // `desktop.act` is dispatched; its permission is Guard's decision inside the registry,
        // not this catalog check.
        let act = ToolCall {
            id: contracts::ToolCallId("call-act".into()),
            tool: TweakieTool::DesktopAct {
                request: contracts::ActionRequest {
                    verb: "invoke".into(),
                    target: None,
                    args: serde_json::json!({}),
                },
                mode: contracts::ActMode::Inline,
            },
        };
        assert!(ToolCatalog.allow(&act, Budget::default()).is_ok());

        // A declared tool with bad arguments still reaches the dispatcher, which explains the
        // real problem; an unoffered name is refused before dispatch (P2 §7.1).
        let bad_arguments = ToolCall {
            id: contracts::ToolCallId("call-2".into()),
            tool: TweakieTool::Unknown {
                name: CONTENT_READ.into(),
                input: r#"{"h":1}"#.into(),
                problem: "missing required argument `ref`".into(),
            },
        };
        assert!(ToolCatalog.allow(&bad_arguments, Budget::default()).is_ok());

        let unoffered = ToolCall {
            id: contracts::ToolCallId("call-3".into()),
            tool: TweakieTool::Unknown {
                name: "web.search".into(),
                input: "{}".into(),
                problem: "`web.search` is not a tool this run offers".into(),
            },
        };
        let issue = ToolCatalog
            .allow(&unoffered, Budget::default())
            .expect_err("an unoffered tool is refused");
        assert_eq!(issue.kind, IssueKind::Unsupported);
        assert!(issue.message.contains("web.search"));
    }

    #[test]
    fn run_notes_append_only_to_the_owning_run() {
        let session = std::sync::Mutex::new(Session::default());
        let run = lock(&session).begin("q").expect("a run starts");
        let slot = std::sync::Mutex::new(Some((run, vec!["first".to_owned()])));
        let degraded = Issue::new(IssueKind::Unsupported, "degraded");
        push_run_notes(&slot, &session, run, std::slice::from_ref(&degraded));
        assert_eq!(
            lock(&slot).as_ref().expect("owned").1,
            ["first".to_owned(), "degraded".to_owned()]
        );

        // Once a newer conversation takes the session, the old run can neither append nor
        // create notes: an abandoned run's degradation must not resurface under the new one.
        lock(&session).new_conversation();
        let stale = Issue::new(IssueKind::Unsupported, "stale");
        push_run_notes(&slot, &session, run, std::slice::from_ref(&stale));
        assert_eq!(
            lock(&slot).as_ref().expect("owned").1,
            ["first".to_owned(), "degraded".to_owned()]
        );
        let empty = std::sync::Mutex::new(None);
        push_run_notes(&empty, &session, run, std::slice::from_ref(&stale));
        assert!(
            lock(&empty).is_none(),
            "an abandoned run cannot create notes"
        );

        // An owned run still fills an empty slot; empty issues never create one.
        let next = lock(&session).begin("next").expect("a new run starts");
        push_run_notes(&empty, &session, next, &[]);
        assert!(lock(&empty).is_none());
        push_run_notes(&empty, &session, next, std::slice::from_ref(&stale));
        assert_eq!(
            lock(&empty).as_ref().expect("owned"),
            &(next, vec!["stale".to_owned()])
        );
    }

    #[test]
    fn the_proactive_switch_is_the_bubble_conversation_rollback() {
        let rules = rules::RuleSet::default();
        let mut gate = ambient_rt::api::BubbleGate::new(rules.proactive.clone());
        assert!(
            !bubble_may_open_conversation(&gate),
            "the prompt is unanswered, so no bubble raises a conversation"
        );
        gate.grant_consent();
        assert!(bubble_may_open_conversation(&gate));
        gate.set_enabled(false);
        assert!(
            !bubble_may_open_conversation(&gate),
            "turning the switch off is the S8 rollback"
        );
    }

    #[test]
    fn a_text_only_provider_is_not_charged_for_the_tail_frame() {
        let bundle = ContextBundle {
            return_tail: Some(AttentionTail {
                kind: TailKind::Return,
                left_at: std::time::SystemTime::UNIX_EPOCH,
                returned_to: None,
                frames: vec![Frame {
                    at: std::time::SystemTime::UNIX_EPOCH,
                    display: 0,
                    tier: FrameTier::Tail,
                    jpeg: Vec::new(),
                    width: 1512,
                    height: 982,
                    cursor_crop: None,
                }],
                events: Vec::new(),
                issues: Vec::new(),
            }),
            ..ContextBundle::default()
        };
        assert_eq!(
            usage_facts(&bundle, false).0,
            0,
            "a text-only provider never receives the tail frame"
        );
        assert_eq!(usage_facts(&bundle, true).0, 1);
    }

    #[test]
    fn a_look_is_not_ready_until_recording_is_on() {
        assert!(looks_ready(true, true).is_ok());
        let off = looks_ready(false, true).unwrap_err();
        assert!(off.contains("Recent Activity"), "{off}");
        let unavailable = looks_ready(false, false).unwrap_err();
        assert!(unavailable.contains("platform"), "{unavailable}");
    }

    #[test]
    fn the_proactive_switch_refuses_without_recording() {
        assert!(proactive_switch_refusal(true, true).is_none());
        let off = proactive_switch_refusal(false, true).unwrap();
        assert!(off.contains("Recent Activity"), "{off}");
        let unavailable = proactive_switch_refusal(false, false).unwrap();
        assert!(unavailable.contains("platform"), "{unavailable}");
    }

    #[test]
    fn history_replay_requires_the_same_allowlist() {
        let current = vec![
            named("com.apple.mail", "Mail"),
            named("com.bank.app", "Bank"),
        ];
        assert!(same_allowlist(
            Some(&[" COM.BANK.APP ".into(), "com.apple.mail".into()]),
            &current,
        ));
        assert!(!same_allowlist(None, &current));
        assert!(!same_allowlist(Some(&["com.apple.mail".into()]), &current,));
    }

    #[test]
    fn settings_state_exposes_flat_model_fields() {
        let state = SettingsState {
            language: LanguageSetting::System,
            active_language: "en",
            system_language: "en",
            agent: AgentChoice::OpenAiCompatible,
            agents: Vec::new(),
            provider: Some("OpenAI-compatible (mock)".into()),
            base_url: Some("https://api.example.com/v1".into()),
            model: Some("mock".into()),
            supports_images: false,
            api_key_saved: true,
            key_from_env: false,
            secret_note: None,
            hotkey: HotKeyPreset::CtrlOptT,
            hotkeys: Vec::new(),
            hotkey_note: None,
            default_mode: ModelMode::AgentLoop,
            agent_loop_available: false,
            agent_loop_reason: Some("No tool protocol.".into()),
            record_activity: false,
            remember_text: true,
            event_retention_secs: 1_800,
            record_supported: false,
            allowed_apps: vec![named("com.apple.mail", "Mail")],
            stale_apps: Vec::new(),
            permissions: Vec::new(),
            platform: "Windows",
            rules_note: None,
            app_access_note: None,
            proactive_consent: "unasked",
            looks_active: false,
            looks_reason: Some("No agent is connected.".into()),
            proactive: ProactiveView::of(&rules::ProactiveRules::default()),
            usage_rules: UsageRuleView::of(&rules::UsageRules::default()),
            rules_changed_on_disk: false,
            grants: Vec::new(),
            grants_note: None,
            export_dir: ExportDirView {
                dir: None,
                is_default: true,
                exists: false,
            },
        };
        let json = serde_json::to_value(state).unwrap();
        assert_eq!(json["language"], "system");
        assert_eq!(json["activeLanguage"], "en");
        assert_eq!(json["baseUrl"], "https://api.example.com/v1");
        assert_eq!(json["exportDir"]["isDefault"], true);
        assert!(json["exportDir"]["dir"].is_null());
        assert_eq!(json["model"], "mock");
        assert_eq!(json["supportsImages"], false);
        assert_eq!(json["apiKeySaved"], true);
        assert_eq!(json["keyFromEnv"], false);
        assert_eq!(json["defaultMode"], "agent-loop");
        assert_eq!(json["agentLoopAvailable"], false);
        assert_eq!(json["agentLoopReason"], "No tool protocol.");
        assert_eq!(json["proactive"]["enabled"], false);
        assert!(json["proactive"]["estimatedTokensPerHour"].is_number());
        assert_eq!(json["proactiveConsent"], "unasked");
        assert_eq!(
            json["looksActive"], false,
            "the Proactive page must not claim the uncomposed loop is running"
        );
        assert_eq!(
            json["looksReason"], "No agent is connected.",
            "the page shows why the look cannot run"
        );
        assert_eq!(json["rememberText"], true);
        assert_eq!(
            json["eventRetentionSecs"], 1_800,
            "the Activity page shows the derived window, not its own formula"
        );
        assert_eq!(json["usageRules"]["retainDays"], 30);
        assert_eq!(
            json["allowedApps"],
            serde_json::json!([{ "id": "com.apple.mail", "label": "Mail" }])
        );
        assert!(json.get("deniedApps").is_none());
    }

    fn patch_json(raw: &str) -> ProactivePatch {
        serde_json::from_str(raw).unwrap()
    }

    #[test]
    fn a_proactive_patch_leaves_omitted_groups_and_the_switch_alone() {
        let mut set = rules::RuleSet::default();
        set.proactive.enabled = true;
        set.proactive.text_span_tokens = TextBudget::from_tokens(777);
        set.proactive.body_tokens = TextBudget::from_tokens(999);
        patch_json(
            r#"{"ask":{"dialogueBodyTokens":1200,"textFloorTokens":40,"imageConsent":"always","lookRefreshMs":0}}"#,
        )
        .apply(&mut set.proactive);
        assert_eq!(set.proactive.dialogue_body_tokens.tokens(), 1200);
        assert_eq!(set.proactive.text_floor_tokens.tokens(), 40);
        assert_eq!(set.proactive.image_consent, ImageConsent::Always);
        assert_eq!(set.proactive.look_refresh_ms, 0);
        assert_eq!(
            set.proactive.text_span_tokens.tokens(),
            777,
            "a card that does not show this value must not overwrite it"
        );
        assert_eq!(set.proactive.body_tokens.tokens(), 999);
        assert!(
            set.proactive.enabled,
            "the gate owns the switch; no patch carries it"
        );
    }

    #[test]
    fn a_memory_patch_may_omit_the_settle_seconds() {
        let mut set = rules::RuleSet::default();
        set.proactive.text_span_settle_secs = 7;
        set.proactive.text_span_keep = 4;
        patch_json(
            r#"{"memory":{"textSpanTokens":1200,"recentActivityTokens":500,"textSpanSend":3}}"#,
        )
        .apply(&mut set.proactive);
        assert_eq!(set.proactive.text_span_tokens.tokens(), 1200);
        assert_eq!(set.proactive.recent_activity_tokens.tokens(), 500);
        assert_eq!(set.proactive.text_span_send, 3);
        assert_eq!(
            set.proactive.text_span_keep, 4,
            "a field the page does not carry is preserved, not re-sent as a default"
        );
        assert_eq!(
            set.proactive.text_span_settle_secs, 7,
            "an unshown value is preserved, not zeroed"
        );
    }

    #[test]
    fn a_partial_group_applies_only_the_fields_it_carries() {
        let mut set = rules::RuleSet::default();
        set.proactive.dialogue_body_tokens = TextBudget::from_tokens(2000);
        patch_json(r#"{"ask":{"textFloorTokens":40}}"#).apply(&mut set.proactive);
        assert_eq!(set.proactive.text_floor_tokens.tokens(), 40);
        assert_eq!(
            set.proactive.dialogue_body_tokens.tokens(),
            2000,
            "an absent field keeps its saved value"
        );
        assert_eq!(
            set.proactive.image_consent,
            rules::ProactiveRules::default().image_consent
        );
    }

    #[test]
    fn an_advanced_group_save_preserves_the_other_groups() {
        let mut set = rules::RuleSet::default();
        set.budgets.session_token_budget = 12_345;
        let activation = set
            .activation
            .rules
            .iter()
            .map(|rule| (rule.id.clone(), rule.enabled))
            .collect::<Vec<_>>();
        serde_json::from_str::<AdvancedPatch>(r#"{"personaComments":3}"#)
            .unwrap()
            .apply(&mut set);
        assert_eq!(set.persona.bubble_comments_per_session, 3);
        assert_eq!(set.budgets.session_token_budget, 12_345);
        assert_eq!(
            set.activation
                .rules
                .iter()
                .map(|rule| (rule.id.clone(), rule.enabled))
                .collect::<Vec<_>>(),
            activation
        );
    }

    #[test]
    fn a_partial_advanced_group_applies_only_its_own_fields() {
        let mut set = rules::RuleSet::default();
        let saved = set.budgets.clone();
        let debounce = set.debounce.clone();
        serde_json::from_str::<AdvancedPatch>(r#"{"budgets":{"oneshotModelMaxTokens":4096}}"#)
            .unwrap()
            .apply(&mut set);
        assert_eq!(set.budgets.oneshot_model_max_tokens, 4096);
        assert_eq!(set.budgets.session_token_budget, saved.session_token_budget);
        assert_eq!(
            set.debounce.selection_stable_ms,
            debounce.selection_stable_ms
        );
    }

    #[test]
    fn a_preview_estimates_the_saved_rules_with_the_patch_applied() {
        let mut set = rules::RuleSet::default();
        let saved_body = set.proactive.body_tokens;
        patch_json(
            r#"{"limits":{"maxCallsPerHour":2,"maxBubblesPerDay":3,"dedupTopicMins":10,"maxTokensPerHour":500}}"#,
        )
        .apply(&mut set.proactive);
        let preview = RulePreview::of(&set);
        assert_eq!(
            preview.capped_tokens_per_hour,
            2 * set.proactive.estimated_tokens_per_call(),
            "the patch's call cap reaches the cost line"
        );
        assert_eq!(
            set.proactive.max_tokens_per_hour, 500,
            "the omitted groups' values are the saved ones, the patched group is the draft's"
        );
        assert_eq!(
            set.proactive.body_tokens, saved_body,
            "a group the patch omits keeps the saved value"
        );
    }

    #[test]
    fn only_a_missing_path_id_is_flagged() {
        let missing = std::env::temp_dir()
            .join(format!("tweakie-missing-app-{}", std::process::id()))
            .join("gone.exe");
        let apps = [
            named(&missing.to_string_lossy(), "Gone"),
            named("com.bank.app", "Bank"),
        ];
        assert_eq!(stale_apps(&apps), [missing.to_string_lossy().into_owned()]);
    }

    #[test]
    fn allowed_apps_are_trimmed_and_deduplicated_by_stable_id() {
        assert_eq!(
            normalize_allowed_apps(vec![
                named(" com.bank.app ", " Bank "),
                named("COM.BANK.APP", "Same app, another name"),
            ])
            .unwrap(),
            vec![named("com.bank.app", "Bank")]
        );
    }

    #[test]
    fn a_name_only_grant_is_rejected() {
        let error = normalize_allowed_apps(vec![named(" ", "Mail")]).unwrap_err();
        assert!(error.contains("stable id"));
    }

    #[test]
    fn an_entry_without_a_label_shows_its_id() {
        assert_eq!(
            normalize_allowed_apps(vec![named("com.bank.app", " ")]).unwrap(),
            [named("com.bank.app", "com.bank.app")]
        );
    }

    #[test]
    fn duplicates_cannot_use_up_the_allowlist_cap() {
        let mut apps = vec![named("com.bank.app", "Bank"); MAX_ALLOWED_APPS];
        apps.push(named("com.apple.mail", "Mail"));
        assert_eq!(
            normalize_allowed_apps(apps).unwrap(),
            vec![
                named("com.bank.app", "Bank"),
                named("com.apple.mail", "Mail")
            ]
        );
    }

    #[test]
    fn excessive_grants_are_errors() {
        let long = "x".repeat(MAX_ALLOWED_APP_CHARS + 1);
        let error = normalize_allowed_apps(vec![named(&long, "Too long")]).unwrap_err();
        assert!(!error.contains(&long), "the value is not echoed back");

        let too_many: Vec<AllowedApp> = (0..=MAX_ALLOWED_APPS)
            .map(|i| named(&format!("com.example.app-{i}"), "App"))
            .collect();
        assert!(normalize_allowed_apps(too_many).is_err());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_paths_are_normalized_before_deduplication() {
        let apps = normalize_allowed_apps(vec![
            named("C:/Apps/bank.exe", "Bank"),
            named("C:\\Apps\\bank.exe", "Duplicate"),
        ])
        .unwrap();
        assert_eq!(apps, [named("C:\\Apps\\bank.exe", "Bank")]);
    }

    #[test]
    fn advanced_ranges_name_the_rule_key() {
        let mut violations = Vec::new();
        range_violations(
            &BUDGET_SPECS,
            &[Some(10), Some(20), Some(300), Some(100_000), Some(1_800)],
            &mut violations,
        );
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].key, "budgets.oneshot-model-max-tokens");
        assert!(
            violations[0].message.contains("64..=65536"),
            "{}",
            violations[0].message
        );

        let mut violations = Vec::new();
        range_violations(&PERSONA_SPECS, &[Some(11)], &mut violations);
        assert_eq!(violations[0].key, "persona.bubble-comments-per-session");
    }

    #[test]
    fn advanced_state_copies_the_tables_and_the_mtime_flag() {
        let set = rules::RuleSet::default();
        let state = advanced_state_of(&set, std::path::Path::new("rules.toml"), true);
        assert_eq!(state.budgets.len(), BUDGET_SPECS.len());
        assert_eq!(state.debounce.len(), DEBOUNCE_SPECS.len());
        assert_eq!(state.budgets[0].value, 2048);
        assert_eq!(state.budgets[0].default, 2048);
        assert_eq!(state.persona[0].value, 1);
        assert_eq!(state.activation.len(), set.activation.rules.len());
        assert!(state.activation.iter().all(|row| row.enabled));
        assert_eq!(state.rules_path, "rules.toml");
        assert!(state.rules_changed_on_disk);
    }

    /// The P5 path end to end on a real desktop: capture binding, snapshot, then one node read.
    /// Prints counts and identities only, never window content, like the driver's live probe.
    #[test]
    #[cfg(target_os = "windows")]
    #[ignore = "needs an interactive desktop with a foreground window"]
    fn a_real_window_snapshot_and_read_are_read_only() {
        use ambient_rt::api::{DESKTOP_READ, DESKTOP_SNAPSHOT, DesktopBinding};
        use contracts::{
            EvidenceContent, NodeId, NodeRef, SnapshotId, SnapshotScope, ToolCall, ToolCallId,
        };
        use driver::OsDriver;

        let driver = Arc::new(driver_windows::WindowsDriver::new());
        let app = driver.focused_app().expect("focused app");
        let (Some(app_id), Some(pid)) = (app.id.clone(), app.pid) else {
            eprintln!("the foreground app has no stable id or pid; nothing to probe");
            return;
        };
        let started_at = driver
            .process_identity(pid)
            .ok()
            .flatten()
            .and_then(|identity| identity.started_at);
        driver.set_allowed_apps(vec![app_id.clone()]);
        // Default-deny: this probe only reads, and `desktop.act` is never called.
        struct Deny;
        impl guard::api::ActionPolicyPort for Deny {
            fn policy(&self) -> contracts::ActionPolicy {
                contracts::ActionPolicy::default()
            }
            fn set_stopped(&self, _: bool) -> Result<(), Issue> {
                Ok(())
            }
        }
        struct NoAudit;
        impl guard::api::AuditPort for NoAudit {
            fn append(&self, _: contracts::TraceEvent) -> Result<(), Issue> {
                Ok(())
            }
        }
        struct NoWorkspace;
        impl WorkspaceReadPort for NoWorkspace {
            fn current(&self, _: &Cancel) -> WorkspaceRead {
                WorkspaceRead::NotWorkspace
            }
        }
        struct NoContent;
        impl ContentReadPort for NoContent {
            fn read(&self, _: &ContentReadRequest, _: &Cancel) -> ContentRead {
                ContentRead::NotWorkspace
            }
        }
        struct NoWrite;
        impl ContentWritePort for NoWrite {
            fn apply(&self, _: &ContentApplyRequest, _: &Cancel) -> ContentApply {
                ContentApply::NotWorkspace
            }
        }
        let tools = ToolHost::new(
            driver.clone(),
            driver.capture_policy(),
            Some(DesktopBinding {
                app_id: Some(app_id),
                pid,
                window: app.window,
                started_at,
            }),
            Arc::new(NoWorkspace),
            Arc::new(NoContent),
            Arc::new(NoWrite),
            Arc::new(guard::api::Guard::new(
                Arc::new(Deny),
                Arc::new(NoAudit) as Arc<dyn guard::api::AuditPort>,
            )),
        );
        let snapshot = tools.call(
            &ToolCall {
                id: ToolCallId("live-snapshot".into()),
                tool: TweakieTool::DesktopSnapshot {
                    scope: SnapshotScope::Foreground,
                    background: false,
                },
            },
            &Cancel::default(),
        );
        // A large real window may be cut by the walk's caps; that is a downgrade note, not a
        // refusal, and the nodes that were read stay addressable.
        assert!(
            snapshot
                .issues
                .iter()
                .all(|issue| issue.kind == IssueKind::Downgraded),
            "{:?}",
            snapshot.issues
        );
        let EvidenceContent::Text(text) = &snapshot.bundle.evidence[0].content else {
            panic!("snapshot evidence is text");
        };
        let snapshot_id = text
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("snapshot "))
            .expect("snapshot header")
            .to_string();
        let node = text
            .lines()
            .filter_map(|line| line.trim().strip_prefix('['))
            .filter_map(|rest| rest.split_once("] ").map(|(id, _)| id.to_string()))
            .find(|id| id != "-")
            .expect("at least one stable node");
        let read = tools.call(
            &ToolCall {
                id: ToolCallId("live-read".into()),
                tool: TweakieTool::DesktopRead {
                    reference: NodeRef {
                        snapshot: SnapshotId(snapshot_id),
                        node: NodeId(node),
                    },
                    background: false,
                },
            },
            &Cancel::default(),
        );
        assert!(read.issues.is_empty(), "{:?}", read.issues);
        assert_eq!(read.bundle.evidence[0].provenance.tool, DESKTOP_READ);
        println!(
            "{DESKTOP_SNAPSHOT}: {} lines, {:.1} KiB tree; {DESKTOP_READ}: 1 stable node, \
             {} evidence",
            text.lines().count(),
            text.len() as f64 / 1024.0,
            read.bundle.evidence.len()
        );
    }

    struct NoWrite;
    impl ContentWritePort for NoWrite {
        fn apply(&self, _: &ContentApplyRequest, _: &Cancel) -> ContentApply {
            ContentApply::NotWorkspace
        }
    }

    fn content_card(app: &str) -> PendingCard {
        PendingCard::Content(Box::new(PendingContent {
            offer: ContentOffer {
                app: app.into(),
                request: ContentApplyRequest {
                    reference: ContentRef("ref:1".into()),
                    op: contracts::EditOp::Replace,
                    value: "replacement".into(),
                    position: contracts::InsertPosition::Before,
                    expected_version: Some(TargetVersion {
                        workspace_id: WorkspaceId("word".into()),
                        document_id: DocumentId("doc".into()),
                        target_anchor: TargetAnchor("anchor".into()),
                        target_hash: TargetHash("hash".into()),
                    }),
                },
            },
            write: Arc::new(NoWrite),
            generation: 1,
        }))
    }

    #[test]
    fn revoking_a_content_grants_verb_drops_the_content_card() {
        let card = content_card("winword");
        assert!(card_withdrawn(
            &card,
            "winword",
            &["content.edit".into()],
            ActMode::Inline
        ));
        // Another app, mode or verb is not the grant this card's click would make.
        assert!(!card_withdrawn(
            &card,
            "excel",
            &["content.edit".into()],
            ActMode::Inline
        ));
        assert!(!card_withdrawn(
            &card,
            "winword",
            &["content.edit".into()],
            ActMode::Background
        ));
        assert!(!card_withdrawn(
            &card,
            "winword",
            &["click".into()],
            ActMode::Inline
        ));
    }

    #[test]
    fn standing_grants_serialize_for_the_settings_list() {
        let policy = ActionPolicy {
            grants: vec![
                contracts::ActionGrant {
                    app: "com.example.editor".into(),
                    verbs: vec!["invoke".into(), String::new(), "set-value".into()],
                    mode: None,
                    budget: Some(contracts::ActionBudget {
                        per_session: 3,
                        per_hour: 15,
                    }),
                },
                contracts::ActionGrant {
                    app: "com.example.background".into(),
                    verbs: vec!["click".into()],
                    mode: Some(ActMode::Background),
                    budget: None,
                },
                contracts::ActionGrant {
                    app: "  ".into(),
                    verbs: vec!["click".into()],
                    mode: None,
                    budget: None,
                },
            ],
            ..ActionPolicy::default()
        };
        let json = serde_json::to_value(grant_views(&policy)).unwrap();
        // A blank app grants nothing and is not a row; a blank verb is not offered.
        assert_eq!(json.as_array().unwrap().len(), 2);
        assert_eq!(json[0]["app"], "com.example.editor");
        assert_eq!(json[0]["verbs"].as_array().unwrap().len(), 2);
        assert_eq!(json[0]["verbs"][1], "set-value");
        // A hand-written grant without a mode is the inline grant it means.
        assert_eq!(json[0]["mode"], "inline");
        assert_eq!(json[0]["budget"]["perSession"], 3);
        assert_eq!(json[0]["budget"]["perHour"], 15);
        assert_eq!(json[1]["mode"], "background");
        // A hand-written grant without its own budget shows the policy-wide allowance.
        assert_eq!(json[1]["budget"]["perSession"], 0);
        assert_eq!(json[1]["budget"]["perHour"], 0);
    }

    #[test]
    fn ask_rule_edits_that_invalidate_a_retained_read_are_detected() {
        let base = rules::ProactiveRules::default();
        assert!(!ask_rules_changed(&base, &base));

        let mut unrelated = base.clone();
        unrelated.enabled = true;
        unrelated.look_every_secs += 60;
        unrelated.body_tokens = TextBudget::from_tokens(500);
        unrelated.max_bubbles_per_day += 1;
        assert!(
            !ask_rules_changed(&base, &unrelated),
            "a change outside the ask's reader, image and body policy keeps the read"
        );

        let mut consent = base.clone();
        consent.image_consent = ImageConsent::Always;
        assert!(ask_rules_changed(&base, &consent));

        let mut floor = base.clone();
        floor.text_floor_tokens = TextBudget::from_tokens(100);
        assert!(ask_rules_changed(&base, &floor));

        let mut dialogue = base.clone();
        dialogue.dialogue_body_tokens = TextBudget::from_tokens(1_000);
        assert!(ask_rules_changed(&base, &dialogue));
    }
}
