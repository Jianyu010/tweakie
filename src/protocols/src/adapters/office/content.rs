//! The bounded `content.read` channel for Excel workbooks (part of #535).
//!
//! One read returns at most [`MAX_EXCEL_CELL_NODES`] non-empty cells from one target — the
//! active sheet's selection, or its used region — and a cursor when the target continues. Cells
//! are rendered exactly as the sheet displays them, never as formula source, and the read never
//! starts Excel, activates a workbook or sheet, moves the selection or writes. A cell from a
//! workbook that confirmed it accepts changes declares `replace` beside `read`, so a proposal
//! can be made against it; a read-only or protected workbook offers `read` only. A page scans at
//! most [`SCAN_CELLS_PER_READ`] cells, so a sparse used region is paged without one COM call per
//! empty cell in the whole sheet, and stays under [`MAX_EXCEL_PAGE_TOKENS`] so the model-facing
//! token cap never drops a node and strands the cursor.
//!
//! A cell's text is masked with the shared [`common::redact`] rule and the masked text is then
//! cut at the cap, so masking cannot grow a node past it. The version hash covers the raw text,
//! the truncation flag and the target bounds, so a later read of a changed cell or a changed
//! target never matches. The ref names the workbook, target, sheet and cell; the cursor names
//! the next cell. Both must be ones this reader handed out, and a follow-up must land in the
//! same target bounds: a value from another workbook is refused before any COM call, while a
//! moved target is learned from the bounds the read returns, so that follow-up can cost one
//! bounded page before it is refused.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use common::Cancel;
use common::redact;
use common::tokens::text_tokens;
use contracts::{
    ContentAction, ContentKind, ContentNode, ContentRef, ContentSource, DocumentId, EditOp, Issue,
    IssueKind, TargetAnchor, TargetHash, TargetVersion, WorkspaceId,
};
use sha1::{Digest, Sha1};

use super::super::live::{fresh_guards, run_bounded};
use super::com::ComBackend;
use super::excel_edit::{
    ExcelEdit, ExcelEditEffects, ExcelEditOutcome, ExcelEditReason, ExcelEditor, ExcelUndoOutcome,
};
use super::{EXCEL_WORKSPACE_ID, OFFICE_COM_TIMEOUT, OfficeApp, office_app, workbook_identity};
use crate::readers::ReaderContext;

/// The most cell nodes one `content.read` result carries.
pub const MAX_EXCEL_CELL_NODES: usize = 20;

/// The most characters one cell node carries. A longer cell is cut and marked as truncated.
pub const MAX_EXCEL_CELL_CHARS: usize = 1_500;

/// The token budget one page stays under. The model-facing `content.read` result is capped at
/// 2,000 tokens; a page that overflowed would lose its cursor in the harness and strand the rest
/// of the target, so the adapter stops before that with room for the schema line and cursor tail.
pub const MAX_EXCEL_PAGE_TOKENS: u64 = 1_900;

/// How many cells one read scans while looking for non-empty ones. Empty cells carry no content
/// and are skipped, but a sparse used range must not cost a COM call per empty cell.
#[cfg(any(windows, test))]
pub(super) const SCAN_CELLS_PER_READ: usize = 200;

/// Appended to a cell cut at the character cap, so the model never mistakes it for the whole
/// value. Kept inside the cap.
const TRUNCATION_MARKER: &str = "\n[truncated at 1500 characters]";

/// The refusal a follow-up read gets when the ref's target bounds changed. An apply reports it
/// as a target move rather than a read failure, so a caller sees one refusal channel.
pub(super) const REF_TARGET_MOVED: &str =
    "the ref's target moved since that read; read again without a ref";

/// The refusal a ref read from another workbook gets. An apply reports it as a document change.
pub(super) const REF_OTHER_WORKBOOK: &str =
    "the ref was read from another workbook; read this workbook again";

pub(super) fn is_ref_target_moved(issue: &Issue) -> bool {
    issue.kind == IssueKind::Failed && issue.message == REF_TARGET_MOVED
}

pub(super) fn is_ref_other_workbook(issue: &Issue) -> bool {
    issue.kind == IssueKind::Failed && issue.message == REF_OTHER_WORKBOOK
}

/// What a read targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExcelTarget {
    /// The active sheet's single-area cell selection.
    Selection,
    /// The active sheet's used region.
    Region,
}

impl ExcelTarget {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Selection => "selection",
            Self::Region => "region",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "selection" => Some(Self::Selection),
            "region" => Some(Self::Region),
            _ => None,
        }
    }
}

/// One non-empty cell as the platform reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcelCellSnapshot {
    /// Absolute 1-based row and column.
    pub row: u32,
    pub col: u32,
    /// The sheet's displayed text for the cell; never formula source.
    pub text: String,
}

/// The raw read from the platform: the workbook identity, the target bounds and one page of
/// cells. No other object leaves the worker thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcelContentSnapshot {
    pub full_name: String,
    pub name: String,
    pub saved: Option<bool>,
    /// Whether the workbook confirmed it accepts changes: not read-only and not protected. An
    /// unreadable state is `false`, so no capability is offered the workbook did not confirm.
    pub writable: bool,
    pub sheet: String,
    pub target: ExcelTarget,
    /// The target's absolute 1-based bounds: top row, left column, bottom row, right column.
    pub bounds: (u32, u32, u32, u32),
    pub cells: Vec<ExcelCellSnapshot>,
    /// The next cell to read, when the target continues past the scanned page.
    pub next: Option<(u32, u32)>,
}

/// The platform read behind [`ExcelContentReader`]. `Ok(None)` is Excel with no open workbook.
pub(crate) trait ExcelContentBackend: Send + Sync {
    fn read(
        &self,
        target: ExcelTarget,
        from: Option<(u32, u32)>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<ExcelContentSnapshot>, Issue>;
}

/// What one bounded read returned.
#[derive(Debug, Clone, PartialEq)]
pub struct ExcelContentResult {
    pub nodes: Vec<ContentNode>,
    pub cursor: Option<String>,
    /// The workbook id the page was read from, so a caller can target the same workbook even
    /// when the page holds no node.
    pub document_id: String,
    /// The active sheet the page was read from.
    pub sheet: String,
    /// The target's absolute 1-based bounds: top row, left column, bottom row, right column.
    /// An edit re-checks them so a moved selection or used region is refused, not clamped.
    pub bounds: (u32, u32, u32, u32),
    /// Whether the shared rule masked anything in a node.
    pub redacted: bool,
    /// `None` when the workbook could not report it.
    pub dirty: Option<bool>,
}

/// What one workbook content read found.
#[derive(Debug, Clone, PartialEq)]
pub enum ExcelContentRead {
    Cells(ExcelContentResult),
    /// The target holds no non-empty cell.
    Empty,
    NoDocument,
    NotExcel,
}

/// One bounded cell edit: the cell a read named and the op. Excel replaces a cell; it has no
/// insert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcelContentEdit {
    pub reference: String,
    pub op: EditOp,
    pub value: String,
    /// Whether the user's own action authorized this write. It only decides whether Excel may be
    /// brought to the foreground for the typed entry; the gates apply either way.
    pub user_initiated: bool,
}

/// One applied cell edit. `hash` is the read-back hash of what the cell holds now, and
/// `reference` and `anchor` name the cell so the caller can read it again; `verified` says the
/// read-back was the replacement itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcelContentApplied {
    pub document_id: String,
    pub reference: String,
    pub target: ExcelTarget,
    pub sheet: String,
    pub row: u32,
    pub col: u32,
    pub bounds: (u32, u32, u32, u32),
    /// `sheet!A1` for the cell, the same anchor a read reports.
    pub anchor: String,
    pub hash: Option<String>,
    pub verified: bool,
    pub undo_record_closed: bool,
    pub effects: ExcelEditEffects,
}

/// What one bounded edit attempt found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExcelContentApply {
    Applied(ExcelContentApplied),
    /// The gate refused before writing; the reason says which fact changed.
    NotDone(ExcelEditReason),
    NotExcel,
    NoDocument,
}

/// One content apply followed immediately by one undo, for the live gate.
#[derive(Debug, Clone, PartialEq)]
pub struct ExcelContentRoundTrip {
    pub edit: ExcelContentApply,
    pub undo: Option<ExcelUndoOutcome>,
    pub undo_issue: Option<Issue>,
    pub edit_time: Duration,
    pub undo_time: Duration,
}

/// One cell position this reader handed out, with the hash of the cell it showed.
struct IssuedCell {
    digest: String,
    target: ExcelTarget,
    sheet: String,
    row: u32,
    col: u32,
    bounds: (u32, u32, u32, u32),
    /// `None` for a cursor position no page has shown yet.
    hash: Option<String>,
}

/// How many issued positions a reader remembers; enough for a long session, bounded so a model
/// cannot grow it without limit.
const MAX_ISSUED_CELLS: usize = 256;

pub struct ExcelContentReader {
    backend: Arc<dyn ExcelContentBackend>,
    busy: Arc<AtomicBool>,
    issued: Mutex<Vec<IssuedCell>>,
}

impl ExcelContentReader {
    pub fn new() -> Self {
        Self {
            backend: Arc::new(ComBackend),
            busy: fresh_guards::<1>().into_iter().next().expect("one guard"),
            issued: Mutex::new(Vec::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_backend(backend: Arc<dyn ExcelContentBackend>) -> Self {
        Self {
            backend,
            busy: Arc::new(AtomicBool::new(false)),
            issued: Mutex::new(Vec::new()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn remember(
        &self,
        digest: &str,
        target: ExcelTarget,
        sheet: &str,
        row: u32,
        col: u32,
        bounds: (u32, u32, u32, u32),
        hash: Option<&str>,
    ) {
        let mut issued = self
            .issued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = issued.iter_mut().find(|issued| {
            issued.digest == digest
                && issued.target == target
                && issued.sheet == sheet
                && issued.row == row
                && issued.col == col
        }) {
            existing.bounds = bounds;
            if hash.is_some() {
                existing.hash = hash.map(str::to_owned);
            }
            return;
        }
        if issued.len() == MAX_ISSUED_CELLS {
            issued.remove(0);
        }
        issued.push(IssuedCell {
            digest: digest.to_owned(),
            target,
            sheet: sheet.to_owned(),
            row,
            col,
            bounds,
            hash: hash.map(str::to_owned),
        });
    }

    /// The hash of the cell as the read that issued `reference` showed it.
    fn issued_hash(
        &self,
        digest: &str,
        target: ExcelTarget,
        sheet: &str,
        row: u32,
        col: u32,
    ) -> Option<String> {
        let issued = self
            .issued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        issued
            .iter()
            .find(|issued| {
                issued.digest == digest
                    && issued.target == target
                    && issued.sheet == sheet
                    && issued.row == row
                    && issued.col == col
            })
            .and_then(|issued| issued.hash.clone())
    }

    /// Sets the issued hash for a cell after it changed under this reader (a write, or a
    /// pre-flight read that saw different content and must not refresh the stale ref).
    #[allow(clippy::too_many_arguments)]
    fn set_issued_hash(
        &self,
        digest: &str,
        target: ExcelTarget,
        sheet: &str,
        row: u32,
        col: u32,
        hash: &str,
    ) {
        let mut issued = self
            .issued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = issued.iter_mut().find(|issued| {
            issued.digest == digest
                && issued.target == target
                && issued.sheet == sheet
                && issued.row == row
                && issued.col == col
        }) {
            existing.hash = Some(hash.to_owned());
        }
    }

    fn was_issued(
        &self,
        digest: &str,
        target: ExcelTarget,
        sheet: &str,
        row: u32,
        col: u32,
    ) -> bool {
        let issued = self
            .issued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        issued.iter().any(|issued| {
            issued.digest == digest
                && issued.target == target
                && issued.sheet == sheet
                && issued.row == row
                && issued.col == col
        })
    }

    /// Whether the position was issued for this workbook's current target bounds. A moved
    /// selection or a changed used region refuses a stale follow-up rather than clamping it into
    /// a different range.
    fn was_issued_in(
        &self,
        digest: &str,
        target: ExcelTarget,
        sheet: &str,
        row: u32,
        col: u32,
        bounds: (u32, u32, u32, u32),
    ) -> bool {
        let issued = self
            .issued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        issued.iter().any(|issued| {
            issued.digest == digest
                && issued.target == target
                && issued.sheet == sheet
                && issued.row == row
                && issued.col == col
                && issued.bounds == bounds
        })
    }

    fn was_issued_for_any_workbook(
        &self,
        target: ExcelTarget,
        sheet: &str,
        row: u32,
        col: u32,
    ) -> bool {
        let issued = self
            .issued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        issued.iter().any(|issued| {
            issued.target == target
                && issued.sheet == sheet
                && issued.row == row
                && issued.col == col
        })
    }

    /// Reads one bounded page. `target` chooses the part when neither a ref nor a cursor names
    /// one (the selection by default); `reference` and `cursor` are the opaque values an earlier
    /// read returned. A malformed value, or a target that contradicts the ref or cursor, is
    /// refused instead of guessed at.
    pub fn read(
        &self,
        context: &ReaderContext,
        target: Option<ExcelTarget>,
        reference: Option<&str>,
        cursor: Option<&str>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<ExcelContentRead, Issue> {
        self.read_inner(context, target, reference, cursor, deadline, cancel, true)
    }

    /// [`Self::read`] for an internal validation read (building a proposal diff): it must not
    /// refresh the issued hash of a sibling cell the model never saw.
    #[allow(clippy::too_many_arguments)]
    pub fn read_validation(
        &self,
        context: &ReaderContext,
        target: Option<ExcelTarget>,
        reference: Option<&str>,
        cursor: Option<&str>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<ExcelContentRead, Issue> {
        self.read_inner(context, target, reference, cursor, deadline, cancel, false)
    }

    /// One page read. `remember` is false for a validation read, which must not refresh the
    /// issued hashes of sibling cells the model did not see.
    #[allow(clippy::too_many_arguments)]
    fn read_inner(
        &self,
        context: &ReaderContext,
        target: Option<ExcelTarget>,
        reference: Option<&str>,
        cursor: Option<&str>,
        deadline: Option<Instant>,
        cancel: &Cancel,
        remember: bool,
    ) -> Result<ExcelContentRead, Issue> {
        if office_app(context) != Some(OfficeApp::Excel) {
            return Ok(ExcelContentRead::NotExcel);
        }
        let mut selected = target;
        let mut from = None;
        let mut reference_digest = None;
        let mut reference_position = None;
        let mut cursor_position = None;
        if let Some(reference) = reference {
            let (digest, parsed, sheet, row, col) = parse_ref(reference).ok_or_else(|| {
                Issue::new(
                    IssueKind::Failed,
                    "the ref was not one content.read returned; read again without a ref",
                )
            })?;
            if target.is_some_and(|target| target != parsed) {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the ref names a different target than the one asked for",
                ));
            }
            if !self.was_issued_for_any_workbook(parsed, &sheet, row, col) {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the ref was not one content.read returned; read again without a ref",
                ));
            }
            reference_digest = Some(digest);
            reference_position = Some((parsed, sheet, row, col));
            selected = Some(parsed);
            from = Some((row, col));
        }
        if let Some(cursor) = cursor {
            let (parsed, sheet, row, col) = parse_cursor(cursor).ok_or_else(|| {
                Issue::new(
                    IssueKind::Failed,
                    "the cursor was not one content.read returned; read again without it",
                )
            })?;
            if target.is_some_and(|target| target != parsed) {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the cursor continues a different target than the one asked for",
                ));
            }
            if let Some((reference_target, ..)) = &reference_position
                && *reference_target != parsed
            {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the cursor continues a different target than the ref names",
                ));
            }
            if !self.was_issued_for_any_workbook(parsed, &sheet, row, col) {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the cursor was not one content.read returned; read again without it",
                ));
            }
            cursor_position = Some((parsed, sheet, row, col));
            selected = Some(parsed);
            from = Some((row, col));
        }
        let target = selected.unwrap_or(ExcelTarget::Selection);
        let backend = Arc::clone(&self.backend);
        let snapshot = run_bounded(
            Arc::clone(&self.busy),
            "Excel",
            OFFICE_COM_TIMEOUT,
            deadline,
            cancel,
            "tweakie-excel-content",
            move |limit, worker_cancel| backend.read(target, from, limit, &worker_cancel),
        )?;
        let Some(snapshot) = snapshot else {
            return Ok(ExcelContentRead::NoDocument);
        };
        let (document_id, _) = workbook_identity(&snapshot.full_name, &snapshot.name);
        let current_digest = digest_of(&document_id);
        if let Some(digest) = reference_digest.as_deref()
            && digest != current_digest
        {
            return Err(Issue::new(IssueKind::Failed, REF_OTHER_WORKBOOK));
        }
        let bounds = snapshot.bounds;
        if let Some((parsed, sheet, row, col)) = &reference_position {
            if sheet != &snapshot.sheet
                || !self.was_issued(&current_digest, *parsed, sheet, *row, *col)
            {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the ref was not one content.read returned for this workbook; read again \
                     without a ref",
                ));
            }
            if !self.was_issued_in(&current_digest, *parsed, sheet, *row, *col, bounds) {
                return Err(Issue::new(IssueKind::Failed, REF_TARGET_MOVED));
            }
        }
        if let Some((parsed, sheet, row, col)) = &cursor_position {
            if sheet != &snapshot.sheet
                || !self.was_issued(&current_digest, *parsed, sheet, *row, *col)
            {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the cursor was not one content.read returned for this workbook; read again \
                     without it",
                ));
            }
            if !self.was_issued_in(&current_digest, *parsed, sheet, *row, *col, bounds) {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the cursor's target moved since that read; read again without it",
                ));
            }
        }
        let mut nodes = Vec::with_capacity(snapshot.cells.len());
        let mut hashes = Vec::with_capacity(snapshot.cells.len());
        let mut redacted = false;
        let mut spent = 0u64;
        for cell in &snapshot.cells {
            let address = cell_address(cell.row, cell.col);
            // Mask first: the rule can grow the text, so cutting the raw value would let the
            // masked node exceed the cap.
            let (masked, cell_redacted) = redact::redact_secrets(&cell.text);
            redacted |= cell_redacted;
            let (text, truncated) = cut_cell(&masked);
            let reference = excel_ref(&document_id, target, &snapshot.sheet, cell.row, cell.col);
            let anchor = format!("{}!{address}", snapshot.sheet);
            let hash = cell_hash(
                &document_id,
                &snapshot.sheet,
                &address,
                &cell.text,
                truncated,
                bounds,
            );
            let cost =
                node_header_tokens(&document_id, &reference, &anchor, &hash) + text_tokens(&text);
            // The harness drops a node that does not fit and then withholds the cursor, so the
            // page stops before the cap and continues at the first cell it did not show.
            if !nodes.is_empty() && spent + cost > MAX_EXCEL_PAGE_TOKENS {
                break;
            }
            spent += cost;
            hashes.push(hash.clone());
            // A cell can be proposed against only when the workbook confirmed it accepts
            // changes; a read-only or protected workbook offers no write capability at all.
            let mut actions = vec![ContentAction::Read];
            if snapshot.writable {
                actions.push(ContentAction::Replace);
            }
            nodes.push(ContentNode {
                reference: ContentRef(reference),
                kind: ContentKind::Cell,
                text: Some(text),
                value: None,
                actions,
                version: TargetVersion {
                    workspace_id: WorkspaceId(EXCEL_WORKSPACE_ID.into()),
                    document_id: DocumentId(document_id.clone()),
                    target_anchor: TargetAnchor(anchor),
                    target_hash: TargetHash(hash),
                },
                source: ContentSource::Com,
                revision: None,
                children: Vec::new(),
            });
        }
        let cursor_position = if nodes.len() < snapshot.cells.len() {
            let cell = &snapshot.cells[nodes.len()];
            Some((cell.row, cell.col))
        } else {
            snapshot.next
        };
        let cursor =
            cursor_position.map(|(row, col)| excel_cursor(target, &snapshot.sheet, row, col));
        if remember {
            for (cell, hash) in snapshot.cells[..nodes.len()].iter().zip(&hashes) {
                self.remember(
                    &current_digest,
                    target,
                    &snapshot.sheet,
                    cell.row,
                    cell.col,
                    bounds,
                    Some(hash),
                );
            }
            if let Some((row, col)) = cursor_position {
                self.remember(
                    &current_digest,
                    target,
                    &snapshot.sheet,
                    row,
                    col,
                    bounds,
                    None,
                );
            }
        }
        if nodes.is_empty() && cursor.is_none() {
            return Ok(ExcelContentRead::Empty);
        }
        Ok(ExcelContentRead::Cells(ExcelContentResult {
            nodes,
            cursor,
            document_id,
            sheet: snapshot.sheet.clone(),
            bounds,
            redacted,
            dirty: snapshot.saved.map(|saved| !saved),
        }))
    }

    /// Applies an edit to the cell `edit.reference` names. The cell is re-read first, and its
    /// hash is compared with the hash the read that issued the ref showed; a mismatch is a
    /// refusal, not a retry. The write goes through [`ExcelEditor`], which re-checks everything
    /// inside its worker and types the value into the selected cell as one native edit.
    pub fn apply(
        &self,
        context: &ReaderContext,
        editor: &ExcelEditor,
        edit: &ExcelContentEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<ExcelContentApply, Issue> {
        match self.prepare(context, edit, deadline, cancel)? {
            PreparedExcel::Refused(outcome) => Ok(outcome),
            PreparedExcel::Ready { edit, target } => {
                let outcome = editor.apply(context, &edit, deadline, cancel)?;
                let outcome = content_applied(target, outcome);
                // The read-back hash is what the cell holds now, so a follow-up apply with the
                // same ref validates against it instead of the pre-write hash.
                if let ExcelContentApply::Applied(applied) = &outcome
                    && let Some(hash) = &applied.hash
                {
                    self.set_issued_hash(
                        &digest_of(&applied.document_id),
                        applied.target,
                        &applied.sheet,
                        applied.row,
                        applied.col,
                        hash,
                    );
                }
                Ok(outcome)
            }
        }
    }

    /// Read-only pre-flight for an apply: `Ok(None)` when the edit would write,
    /// `Ok(Some(outcome))` with the refusal otherwise. A doomed edit returns before Guard
    /// offers a card or spends an authorization.
    pub fn check(
        &self,
        context: &ReaderContext,
        edit: &ExcelContentEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<ExcelContentApply>, Issue> {
        match self.prepare(context, edit, deadline, cancel)? {
            PreparedExcel::Refused(outcome) => Ok(Some(outcome)),
            PreparedExcel::Ready { .. } => Ok(None),
        }
    }

    /// Applies the edit and immediately undoes it, proving the cell came back. Only the live
    /// gate uses this; the tool's apply leaves the write for the user's own undo.
    pub fn apply_and_undo(
        &self,
        context: &ReaderContext,
        editor: &ExcelEditor,
        edit: &ExcelContentEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<ExcelContentRoundTrip, Issue> {
        match self.prepare(context, edit, deadline, cancel)? {
            PreparedExcel::Refused(outcome) => Ok(ExcelContentRoundTrip {
                edit: outcome,
                undo: None,
                undo_issue: None,
                edit_time: Duration::ZERO,
                undo_time: Duration::ZERO,
            }),
            PreparedExcel::Ready { edit, target } => {
                let trip = editor.apply_and_undo(context, &edit, deadline, cancel)?;
                Ok(ExcelContentRoundTrip {
                    edit: content_applied(target, trip.edit),
                    undo: trip.undo,
                    undo_issue: trip.undo_issue,
                    edit_time: trip.edit_time,
                    undo_time: trip.undo_time,
                })
            }
        }
    }

    /// The checks before any COM write: the app, the op, the value, and a fresh read of the ref
    /// whose cell hash must still match the hash the read that issued the ref showed. A refusal
    /// keeps the proposal unspent and the stale ref stale.
    fn prepare(
        &self,
        context: &ReaderContext,
        edit: &ExcelContentEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<PreparedExcel, Issue> {
        if office_app(context) != Some(OfficeApp::Excel) {
            return Ok(PreparedExcel::Refused(ExcelContentApply::NotExcel));
        }
        if edit.op != EditOp::Replace {
            return Err(Issue::new(
                IssueKind::Unsupported,
                "Excel replaces one cell; it does not insert text",
            ));
        }
        let Some((ref_digest, ref_target, ref_sheet, ref_row, ref_col)) =
            parse_ref(&edit.reference)
        else {
            return Ok(PreparedExcel::Refused(ExcelContentApply::NotDone(
                ExcelEditReason::TargetChanged,
            )));
        };
        let Some(issued_hash) =
            self.issued_hash(&ref_digest, ref_target, &ref_sheet, ref_row, ref_col)
        else {
            return Err(Issue::new(
                IssueKind::Failed,
                "the ref was not one content.read returned; read again without a ref",
            ));
        };
        // A target whose bounds moved is a refusal, not a read failure: the apply's contract is
        // one `NotDone` channel for every kind of move. The validation read does not refresh the
        // issued hashes of cells the model did not see.
        let read = match self.read_inner(
            context,
            None,
            Some(&edit.reference),
            None,
            deadline,
            cancel,
            false,
        ) {
            Ok(read) => read,
            Err(issue) if is_ref_target_moved(&issue) => {
                return Ok(PreparedExcel::Refused(ExcelContentApply::NotDone(
                    ExcelEditReason::TargetMoved,
                )));
            }
            Err(issue) if is_ref_other_workbook(&issue) => {
                return Ok(PreparedExcel::Refused(ExcelContentApply::NotDone(
                    ExcelEditReason::DocumentChanged,
                )));
            }
            Err(issue) => return Err(issue),
        };
        let (cell, bounds) = match read {
            ExcelContentRead::Cells(result) => {
                let Some(cell) = result
                    .nodes
                    .iter()
                    .find(|node| node.reference.0 == edit.reference)
                else {
                    // The ref named an empty cell a moment ago and does not now: the cell changed
                    // under the read.
                    return Ok(PreparedExcel::Refused(ExcelContentApply::NotDone(
                        ExcelEditReason::TargetChanged,
                    )));
                };
                (cell.clone(), result.bounds)
            }
            ExcelContentRead::Empty => {
                return Ok(PreparedExcel::Refused(ExcelContentApply::NotDone(
                    ExcelEditReason::TargetChanged,
                )));
            }
            ExcelContentRead::NoDocument => {
                return Ok(PreparedExcel::Refused(ExcelContentApply::NoDocument));
            }
            ExcelContentRead::NotExcel => {
                return Ok(PreparedExcel::Refused(ExcelContentApply::NotExcel));
            }
        };
        // Only a writable workbook declares `replace`; a read-only or protected one never does.
        if !cell.actions.contains(&ContentAction::Replace) {
            return Ok(PreparedExcel::Refused(ExcelContentApply::NotDone(
                ExcelEditReason::ReadOnly,
            )));
        }
        if cell.version.target_hash.0 != issued_hash {
            return Ok(PreparedExcel::Refused(ExcelContentApply::NotDone(
                ExcelEditReason::TargetChanged,
            )));
        }
        Ok(PreparedExcel::Ready {
            edit: ExcelEdit {
                document_id: cell.version.document_id.0.clone(),
                target: ref_target,
                sheet: ref_sheet,
                row: ref_row,
                col: ref_col,
                bounds,
                expected_hash: cell.version.target_hash.0.clone(),
                replacement: edit.value.clone(),
                user_initiated: edit.user_initiated,
            },
            target: ref_target,
        })
    }
}

/// The apply's outcome before the write, or the edit the worker will re-check.
enum PreparedExcel {
    Ready {
        edit: ExcelEdit,
        target: ExcelTarget,
    },
    Refused(ExcelContentApply),
}

/// Map the editor's receipt into the content channel's applied shape.
fn content_applied(target: ExcelTarget, outcome: ExcelEditOutcome) -> ExcelContentApply {
    let receipt = match outcome {
        ExcelEditOutcome::Refused(refusal) => {
            return ExcelContentApply::NotDone(refusal.reason);
        }
        ExcelEditOutcome::Applied(receipt) => receipt,
    };
    let anchor = format!(
        "{}!{}",
        receipt.sheet,
        cell_address(receipt.row, receipt.col)
    );
    let reference = excel_ref(
        &receipt.document_id,
        target,
        &receipt.sheet,
        receipt.row,
        receipt.col,
    );
    ExcelContentApply::Applied(ExcelContentApplied {
        document_id: receipt.document_id,
        reference,
        target,
        sheet: receipt.sheet,
        row: receipt.row,
        col: receipt.col,
        bounds: receipt.bounds,
        anchor,
        hash: receipt.hash,
        verified: receipt.verified,
        undo_record_closed: receipt.undo_record_closed,
        effects: receipt.effects,
    })
}

impl Default for ExcelContentReader {
    fn default() -> Self {
        Self::new()
    }
}

/// The ref that names one cell: workbook digest, target, sheet and absolute cell position. Sheet
/// names cannot contain a colon, so the parts are unambiguous.
pub fn excel_ref(
    document_id: &str,
    target: ExcelTarget,
    sheet: &str,
    row: u32,
    col: u32,
) -> String {
    format!(
        "excel:{}:{}:{sheet}:{row}:{col}",
        digest_of(document_id),
        target.as_str()
    )
}

/// The cursor that continues a target after a truncated page.
pub fn excel_cursor(target: ExcelTarget, sheet: &str, row: u32, col: u32) -> String {
    format!("excel:{}:{sheet}:{row}:{col}", target.as_str())
}

pub(super) fn parse_ref(reference: &str) -> Option<(String, ExcelTarget, String, u32, u32)> {
    let mut parts = reference.splitn(6, ':');
    if parts.next()? != "excel" {
        return None;
    }
    let digest = parts.next()?.to_owned();
    if digest.len() != 40 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let target = ExcelTarget::parse(parts.next()?)?;
    let sheet = parts.next()?.to_owned();
    if sheet.is_empty() {
        return None;
    }
    let row = parts.next()?.parse().ok()?;
    let col = parts.next()?.parse().ok()?;
    Some((digest, target, sheet, row, col))
}

fn parse_cursor(cursor: &str) -> Option<(ExcelTarget, String, u32, u32)> {
    let mut parts = cursor.splitn(5, ':');
    if parts.next()? != "excel" {
        return None;
    }
    let target = ExcelTarget::parse(parts.next()?)?;
    let sheet = parts.next()?.to_owned();
    if sheet.is_empty() {
        return None;
    }
    let row = parts.next()?.parse().ok()?;
    let col = parts.next()?.parse().ok()?;
    Some((target, sheet, row, col))
}

/// A digest of the workbook's document id for a ref, so the id itself never travels in it.
fn digest_of(document_id: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(document_id.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Cut one cell at [`MAX_EXCEL_CELL_CHARS`], reporting whether anything was cut. The marker is
/// part of the cap, so a node never exceeds it.
fn cut_cell(text: &str) -> (String, bool) {
    if text.chars().count() <= MAX_EXCEL_CELL_CHARS {
        return (text.to_owned(), false);
    }
    let keep = MAX_EXCEL_CELL_CHARS - TRUNCATION_MARKER.chars().count();
    let mut cut: String = text.chars().take(keep).collect();
    cut.push_str(TRUNCATION_MARKER);
    (cut, true)
}

/// A safe over-estimate of the harness's per-node header cost, so a page's framing never pushes a
/// node past the model-facing cap. The constant covers the labels, line breaks and the widest
/// dirty wording; every value is measured with the shared estimator.
fn node_header_tokens(document_id: &str, reference: &str, anchor: &str, hash: &str) -> u64 {
    const FRAME_TOKENS: u64 = 60;
    let fields = [
        EXCEL_WORKSPACE_ID,
        "cell",
        document_id,
        reference,
        anchor,
        hash,
        "read",
        "com",
        "unknown",
        "live",
        "text:",
    ];
    FRAME_TOKENS + fields.iter().map(|field| text_tokens(field)).sum::<u64>()
}

/// The version hash of one cell's raw text. The masked text is cut exactly as a read cuts the
/// node, because the truncation flag is part of the hash; both a read and a write's read-back
/// use this one rule, so their hashes cannot drift. Used by the Windows edit binding only.
#[cfg(windows)]
pub(super) fn cell_version_hash(
    document_id: &str,
    sheet: &str,
    row: u32,
    col: u32,
    raw: &str,
    bounds: (u32, u32, u32, u32),
) -> String {
    let (masked, _) = redact::redact_secrets(raw);
    let (_, truncated) = cut_cell(&masked);
    cell_hash(
        document_id,
        sheet,
        &cell_address(row, col),
        raw,
        truncated,
        bounds,
    )
}

/// `sha1:` of the workbook, sheet, address, raw text, target bounds and truncation flag. A cell
/// that changes never keeps its version, and neither does a target whose bounds changed.
fn cell_hash(
    document_id: &str,
    sheet: &str,
    address: &str,
    text: &str,
    truncated: bool,
    bounds: (u32, u32, u32, u32),
) -> String {
    let mut hasher = Sha1::new();
    for part in [document_id, sheet, address, text] {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    for bound in [bounds.0, bounds.1, bounds.2, bounds.3] {
        hasher.update(bound.to_le_bytes());
    }
    hasher.update([u8::from(truncated)]);
    format!("sha1:{:x}", hasher.finalize())
}

/// One page of cells and the next page's first position, if any. The scan also runs in tests, so
/// the alias is not dead code on a platform without the COM binding.
#[cfg(any(windows, test))]
pub(super) type ExcelPage = (Vec<ExcelCellSnapshot>, Option<(u32, u32)>);

/// Walk one target row-major from `from` (its top-left when absent), collecting non-empty cells
/// up to the node and scan caps, and report where the next page starts. An empty cell is skipped
/// but still counts against the scan cap, so a sparse region never costs a COM call per empty
/// cell in the whole sheet.
#[cfg(any(windows, test))]
pub(super) fn scan_page(
    bounds: (u32, u32, u32, u32),
    from: Option<(u32, u32)>,
    mut read_cell: impl FnMut(u32, u32) -> Result<Option<String>, Issue>,
) -> Result<ExcelPage, Issue> {
    let (top, left, bottom, right) = bounds;
    let (mut row, mut col) = from.unwrap_or((top, left));
    if row < top || row > bottom || col < left || col > right {
        return Err(Issue::new(
            IssueKind::Failed,
            "the ref or cursor points outside the target; read again without it",
        ));
    }
    let mut cells = Vec::new();
    let mut scanned = 0usize;
    while row <= bottom
        && col <= right
        && cells.len() < MAX_EXCEL_CELL_NODES
        && scanned < SCAN_CELLS_PER_READ
    {
        if let Some(text) = read_cell(row, col)?
            && !text.is_empty()
        {
            cells.push(ExcelCellSnapshot { row, col, text });
        }
        scanned += 1;
        if col == right {
            col = left;
            row += 1;
        } else {
            col += 1;
        }
    }
    let next = (row <= bottom).then_some((row, col));
    Ok((cells, next))
}

/// A cell's absolute A1 address.
pub(super) fn cell_address(row: u32, col: u32) -> String {
    let mut letters = String::new();
    let mut column = col;
    while column > 0 {
        let remainder = (column - 1) % 26;
        letters.insert(0, char::from(b'A' + remainder as u8));
        column = (column - 1) / 26;
    }
    format!("{letters}{row}")
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::super::excel_edit::{
        ExcelEditBackend, ExcelEditReceipt, ExcelEditRefusal, ExcelFillOutcome, ExcelFillReceipt,
        ExcelFillRoundTrip, ExcelRegionFill, ExcelRoundTrip, ExcelUndoReceipt,
    };
    use super::*;
    use crate::adapters::live::WritePermit;
    use crate::readers::ReaderApp;

    /// The target and start each backend read was asked for.
    type ReadLog = Vec<(ExcelTarget, Option<(u32, u32)>)>;

    struct FakeExcel {
        snapshots: Mutex<VecDeque<Option<ExcelContentSnapshot>>>,
        reads: Mutex<ReadLog>,
    }

    impl FakeExcel {
        fn new(snapshots: Vec<Option<ExcelContentSnapshot>>) -> Arc<Self> {
            Arc::new(Self {
                snapshots: Mutex::new(snapshots.into()),
                reads: Mutex::new(Vec::new()),
            })
        }

        fn reads(&self) -> ReadLog {
            self.reads.lock().unwrap().clone()
        }
    }

    impl ExcelContentBackend for FakeExcel {
        fn read(
            &self,
            target: ExcelTarget,
            from: Option<(u32, u32)>,
            _: Option<Instant>,
            _: &Cancel,
        ) -> Result<Option<ExcelContentSnapshot>, Issue> {
            self.reads.lock().unwrap().push((target, from));
            Ok(self.snapshots.lock().unwrap().pop_front().flatten())
        }
    }

    fn context() -> ReaderContext {
        ReaderContext {
            app: Some(ReaderApp {
                id: Some("excel.exe".into()),
                ..ReaderApp::default()
            }),
            ..ReaderContext::default()
        }
    }

    fn snapshot(
        cells: &[(u32, u32, &str)],
        next: Option<(u32, u32)>,
        bounds: (u32, u32, u32, u32),
    ) -> ExcelContentSnapshot {
        snapshot_of(r"C:\docs\book.xlsx", cells, next, bounds)
    }

    fn snapshot_of(
        full_name: &str,
        cells: &[(u32, u32, &str)],
        next: Option<(u32, u32)>,
        bounds: (u32, u32, u32, u32),
    ) -> ExcelContentSnapshot {
        ExcelContentSnapshot {
            full_name: full_name.into(),
            name: "book.xlsx".into(),
            saved: Some(false),
            writable: true,
            sheet: "Data".into(),
            target: ExcelTarget::Selection,
            bounds,
            cells: cells
                .iter()
                .map(|(row, col, text)| ExcelCellSnapshot {
                    row: *row,
                    col: *col,
                    text: (*text).into(),
                })
                .collect(),
            next,
        }
    }

    fn read(
        reader: &ExcelContentReader,
        target: Option<ExcelTarget>,
        reference: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<ExcelContentRead, Issue> {
        reader.read(
            &context(),
            target,
            reference,
            cursor,
            None,
            &Cancel::default(),
        )
    }

    fn cells(result: ExcelContentRead) -> ExcelContentResult {
        let ExcelContentRead::Cells(result) = result else {
            panic!("a page of cells was expected, got {result:?}");
        };
        result
    }

    #[test]
    fn a_page_yields_bounded_cell_nodes_with_versions() {
        let backend = FakeExcel::new(vec![Some(snapshot(
            &[(1, 1, "alpha"), (2, 1, "beta")],
            Some((3, 1)),
            (1, 1, 4, 1),
        ))]);
        let reader = ExcelContentReader::with_backend(backend.clone());
        let result = cells(read(&reader, None, None, None).unwrap());
        assert_eq!(result.nodes.len(), 2);
        assert_eq!(result.dirty, Some(true));
        assert!(!result.redacted);
        assert_eq!(result.cursor.as_deref(), Some("excel:selection:Data:3:1"));
        let node = &result.nodes[0];
        assert_eq!(node.kind, ContentKind::Cell);
        assert_eq!(node.text.as_deref(), Some("alpha"));
        assert_eq!(
            node.actions,
            vec![ContentAction::Read, ContentAction::Replace]
        );
        assert_eq!(node.source, ContentSource::Com);
        assert_eq!(node.version.workspace_id, WorkspaceId("excel".into()));
        assert_eq!(node.version.document_id.0, r"C:\docs\book.xlsx");
        assert_eq!(node.version.target_anchor.0, "Data!A1");
        assert!(node.version.target_hash.0.starts_with("sha1:"));
        assert_eq!(
            node.reference.0,
            excel_ref(r"C:\docs\book.xlsx", ExcelTarget::Selection, "Data", 1, 1)
        );
        assert_eq!(
            backend.reads(),
            vec![(ExcelTarget::Selection, None)],
            "the default target is the selection"
        );
    }

    #[test]
    fn a_read_only_workbook_offers_no_write_capability() {
        let mut snapshot = snapshot(&[(1, 1, "alpha")], None, (1, 1, 1, 1));
        snapshot.writable = false;
        let reader = ExcelContentReader::with_backend(FakeExcel::new(vec![Some(snapshot)]));
        let result = cells(read(&reader, None, None, None).unwrap());
        assert_eq!(result.nodes[0].actions, vec![ContentAction::Read]);
    }

    #[test]
    fn a_cursor_continues_from_the_cell_it_named() {
        let backend = FakeExcel::new(vec![
            Some(snapshot(
                &[(1, 1, "a"), (2, 1, "b")],
                Some((3, 1)),
                (1, 1, 4, 1),
            )),
            Some(snapshot(&[(3, 1, "c")], None, (1, 1, 4, 1))),
        ]);
        let reader = ExcelContentReader::with_backend(backend.clone());
        let first = cells(read(&reader, None, None, None).unwrap());
        let cursor = first.cursor.unwrap();
        let second = cells(read(&reader, None, None, Some(&cursor)).unwrap());
        assert_eq!(second.nodes.len(), 1);
        assert_eq!(second.nodes[0].version.target_anchor.0, "Data!A3");
        assert_eq!(second.cursor, None);
        assert_eq!(
            backend.reads(),
            vec![
                (ExcelTarget::Selection, None),
                (ExcelTarget::Selection, Some((3, 1)))
            ]
        );
    }

    #[test]
    fn a_ref_rereads_the_cell_it_names() {
        let backend = FakeExcel::new(vec![
            Some(snapshot(&[(1, 1, "a")], None, (1, 1, 1, 1))),
            Some(snapshot(&[(1, 1, "a")], None, (1, 1, 1, 1))),
        ]);
        let reader = ExcelContentReader::with_backend(backend.clone());
        let first = cells(read(&reader, None, None, None).unwrap());
        let reference = first.nodes[0].reference.0.clone();
        let second = cells(read(&reader, None, Some(&reference), None).unwrap());
        assert_eq!(second.nodes[0].reference.0, reference);
        assert_eq!(
            backend.reads(),
            vec![
                (ExcelTarget::Selection, None),
                (ExcelTarget::Selection, Some((1, 1)))
            ]
        );
    }

    #[test]
    fn an_unissued_cursor_or_ref_never_reads() {
        let backend = FakeExcel::new(Vec::new());
        let reader = ExcelContentReader::with_backend(backend.clone());
        let issue = read(&reader, None, None, Some("excel:selection:Data:9:9")).unwrap_err();
        assert!(issue.message.contains("not one content.read returned"));
        let issue = read(
            &reader,
            None,
            Some(&excel_ref("x", ExcelTarget::Selection, "Data", 1, 1)),
            None,
        )
        .unwrap_err();
        assert!(issue.message.contains("not one content.read returned"));
        let issue = read(&reader, Some(ExcelTarget::Region), None, Some("garbage")).unwrap_err();
        assert!(issue.message.contains("cursor"));
        assert!(backend.reads().is_empty());
    }

    #[test]
    fn a_ref_from_another_workbook_is_refused() {
        let backend = FakeExcel::new(vec![
            Some(snapshot(&[(1, 1, "a")], None, (1, 1, 1, 1))),
            Some(snapshot_of(
                r"C:\docs\other.xlsx",
                &[(1, 1, "a")],
                None,
                (1, 1, 1, 1),
            )),
        ]);
        let reader = ExcelContentReader::with_backend(backend);
        let first = cells(read(&reader, None, None, None).unwrap());
        let reference = first.nodes[0].reference.0.clone();
        let issue = read(&reader, None, Some(&reference), None).unwrap_err();
        assert!(issue.message.contains("another workbook"));
    }

    #[test]
    fn a_target_that_moved_before_the_follow_up_is_refused() {
        let backend = FakeExcel::new(vec![
            Some(snapshot(&[(1, 1, "a")], Some((2, 1)), (1, 1, 3, 1))),
            Some(snapshot(&[(2, 1, "b")], None, (1, 1, 4, 1))),
        ]);
        let reader = ExcelContentReader::with_backend(backend);
        let first = cells(read(&reader, None, None, None).unwrap());
        let cursor = first.cursor.unwrap();
        let issue = read(&reader, None, None, Some(&cursor)).unwrap_err();
        assert!(issue.message.contains("moved"));
    }

    #[test]
    fn a_ref_and_a_cursor_must_name_one_target() {
        let backend = FakeExcel::new(vec![Some(snapshot_of(
            r"C:\docs\book.xlsx",
            &[(1, 1, "a")],
            Some((2, 1)),
            (1, 1, 2, 1),
        ))]);
        let reader = ExcelContentReader::with_backend(backend.clone());
        let reference = excel_ref(r"C:\docs\book.xlsx", ExcelTarget::Region, "Data", 1, 1);
        let issue = read(
            &reader,
            Some(ExcelTarget::Selection),
            Some(&reference),
            None,
        )
        .unwrap_err();
        assert!(issue.message.contains("different target"));
        assert!(backend.reads().is_empty());
    }

    #[test]
    fn an_empty_target_and_a_missing_workbook_are_ordinary_answers() {
        let reader = ExcelContentReader::with_backend(FakeExcel::new(vec![Some(snapshot(
            &[],
            None,
            (1, 1, 1, 1),
        ))]));
        assert_eq!(
            read(&reader, None, None, None).unwrap(),
            ExcelContentRead::Empty
        );

        let reader = ExcelContentReader::with_backend(FakeExcel::new(vec![None]));
        assert_eq!(
            read(&reader, None, None, None).unwrap(),
            ExcelContentRead::NoDocument
        );
    }

    #[test]
    fn an_app_that_is_not_excel_costs_no_read() {
        let backend = FakeExcel::new(Vec::new());
        let reader = ExcelContentReader::with_backend(backend.clone());
        let context = ReaderContext {
            app: Some(ReaderApp {
                id: Some("winword.exe".into()),
                ..ReaderApp::default()
            }),
            ..ReaderContext::default()
        };
        let result = reader
            .read(&context, None, None, None, None, &Cancel::default())
            .unwrap();
        assert_eq!(result, ExcelContentRead::NotExcel);
        assert!(backend.reads().is_empty());
    }

    #[test]
    fn a_long_cell_is_cut_with_a_marker_inside_the_cap() {
        let long = "a".repeat(MAX_EXCEL_CELL_CHARS + 100);
        let reader = ExcelContentReader::with_backend(FakeExcel::new(vec![Some(snapshot(
            &[(1, 1, &long)],
            None,
            (1, 1, 1, 1),
        ))]));
        let result = cells(read(&reader, None, None, None).unwrap());
        let text = result.nodes[0].text.as_deref().unwrap();
        assert_eq!(text.chars().count(), MAX_EXCEL_CELL_CHARS);
        assert!(text.ends_with(TRUNCATION_MARKER));
    }

    #[test]
    fn a_secret_in_a_cell_is_masked_with_the_shared_rule() {
        let reader = ExcelContentReader::with_backend(FakeExcel::new(vec![Some(snapshot(
            &[(1, 1, "API key: password=hunter2")],
            None,
            (1, 1, 1, 1),
        ))]));
        let result = cells(read(&reader, None, None, None).unwrap());
        assert!(result.redacted);
        assert_eq!(
            result.nodes[0].text.as_deref(),
            Some("API key: password=[redacted]")
        );
    }

    #[test]
    fn masking_cannot_grow_a_cell_past_the_cap() {
        // Just under the cap before masking; every secret expands past it afterwards.
        let secret = "password=hunter2 ";
        let raw = secret.repeat(MAX_EXCEL_CELL_CHARS / secret.len());
        assert!(raw.chars().count() < MAX_EXCEL_CELL_CHARS);
        let reader = ExcelContentReader::with_backend(FakeExcel::new(vec![Some(snapshot(
            &[(1, 1, &raw)],
            None,
            (1, 1, 1, 1),
        ))]));
        let result = cells(read(&reader, None, None, None).unwrap());
        let text = result.nodes[0].text.as_deref().unwrap();
        assert!(result.redacted);
        assert_eq!(text.chars().count(), MAX_EXCEL_CELL_CHARS);
        assert!(text.ends_with(TRUNCATION_MARKER));
    }

    #[test]
    fn the_cell_version_changes_with_the_target_bounds() {
        let one = cell_hash("book", "Data", "A1", "x", false, (1, 1, 2, 2));
        let two = cell_hash("book", "Data", "A1", "x", false, (1, 1, 3, 2));
        assert_ne!(one, two);
    }

    #[test]
    fn a_text_heavy_page_continues_at_the_first_cell_it_did_not_show() {
        let long = "x".repeat(MAX_EXCEL_CELL_CHARS);
        let rows: Vec<(u32, u32, &str)> = (1..=5).map(|row| (row, 1, long.as_str())).collect();
        let reader = ExcelContentReader::with_backend(FakeExcel::new(vec![Some(snapshot(
            &rows,
            None,
            (1, 1, 5, 1),
        ))]));
        let result = cells(read(&reader, None, None, None).unwrap());
        assert!(!result.nodes.is_empty() && result.nodes.len() < rows.len());
        let next = result.nodes.len() + 1;
        assert_eq!(
            result.cursor.as_deref(),
            Some(format!("excel:selection:Data:{next}:1").as_str())
        );
        let spent: u64 = result
            .nodes
            .iter()
            .map(|node| text_tokens(node.text.as_deref().unwrap()))
            .sum();
        assert!(spent <= MAX_EXCEL_PAGE_TOKENS);
    }

    #[test]
    fn a_page_stops_at_the_node_cap_and_names_the_next_cell() {
        let (cells, next) = scan_page((1, 1, 1, 30), None, |row, col| {
            Ok(Some(format!("{row}:{col}")))
        })
        .unwrap();
        assert_eq!(cells.len(), MAX_EXCEL_CELL_NODES);
        assert_eq!(next, Some((1, 21)));
    }

    #[test]
    fn a_sparse_region_stops_at_the_scan_cap_before_a_far_cell() {
        let bounds = (1, 1, 1, 300);
        let at = |row: u32, col: u32| Ok((row == 1 && col == 250).then(|| "far".into()));
        let (cells, next) = scan_page(bounds, None, at).unwrap();
        assert!(cells.is_empty());
        assert_eq!(next, Some((1, 201)));
        let (cells, next) = scan_page(bounds, next, at).unwrap();
        assert_eq!(cells.len(), 1);
        assert_eq!((cells[0].row, cells[0].col), (1, 250));
        assert_eq!(next, None);
    }

    #[test]
    fn empty_cells_are_skipped_within_a_page() {
        let at = |row: u32, col: u32| {
            Ok(match (row, col) {
                (1, 2) => Some("b".into()),
                (2, 1) => Some("c".into()),
                _ => None,
            })
        };
        let (cells, next) = scan_page((1, 1, 2, 2), None, at).unwrap();
        assert_eq!(
            cells
                .iter()
                .map(|cell| (cell.row, cell.col, cell.text.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, 2, "b"), (2, 1, "c")]
        );
        assert_eq!(next, None);
    }

    #[test]
    fn a_position_outside_the_target_is_refused() {
        let issue = scan_page((2, 2, 3, 3), Some((1, 1)), |_, _| Ok(None)).unwrap_err();
        assert!(issue.message.contains("outside the target"));
        let issue = scan_page((2, 2, 3, 3), Some((2, 4)), |_, _| Ok(None)).unwrap_err();
        assert!(issue.message.contains("outside the target"));
    }

    #[test]
    fn a1_addresses_cover_multi_letter_columns() {
        assert_eq!(cell_address(1, 1), "A1");
        assert_eq!(cell_address(2, 26), "Z2");
        assert_eq!(cell_address(3, 27), "AA3");
        assert_eq!(cell_address(4, 52), "AZ4");
        assert_eq!(cell_address(5, 53), "BA5");
    }

    #[test]
    fn a_ref_and_a_cursor_round_trip_their_parts() {
        let reference = excel_ref("book", ExcelTarget::Region, "Sales 2026", 12, 30);
        let (digest, target, sheet, row, col) = parse_ref(&reference).unwrap();
        assert_eq!(digest, digest_of("book"));
        assert_eq!(target, ExcelTarget::Region);
        assert_eq!(sheet, "Sales 2026");
        assert_eq!((row, col), (12, 30));

        let cursor = excel_cursor(ExcelTarget::Selection, "Data", 3, 4);
        assert_eq!(
            parse_cursor(&cursor),
            Some((ExcelTarget::Selection, "Data".into(), 3, 4))
        );
        assert_eq!(parse_cursor("excel:selection::1:1"), None);
        assert_eq!(parse_ref("excel:nothex:selection:Data:1:1"), None);
    }

    /// The edit backend records what the content channel handed it and answers with a prepared
    /// outcome, so the mapping and the pre-write checks are tested without COM.
    struct FakeEdit {
        outcome: ExcelEditOutcome,
        trip: Option<ExcelRoundTrip>,
        fill: Option<ExcelFillRoundTrip>,
        edits: Mutex<Vec<ExcelEdit>>,
    }

    impl FakeEdit {
        fn new(outcome: ExcelEditOutcome) -> Arc<Self> {
            Arc::new(Self {
                outcome,
                trip: None,
                fill: None,
                edits: Mutex::new(Vec::new()),
            })
        }

        fn with_trip(outcome: ExcelEditOutcome, trip: ExcelRoundTrip) -> Arc<Self> {
            Arc::new(Self {
                outcome,
                trip: Some(trip),
                fill: None,
                edits: Mutex::new(Vec::new()),
            })
        }

        fn with_fill(fill: ExcelFillRoundTrip) -> Arc<Self> {
            Arc::new(Self {
                outcome: ExcelEditOutcome::Refused(ExcelEditRefusal::new(
                    ExcelEditReason::NotExcel,
                )),
                trip: None,
                fill: Some(fill),
                edits: Mutex::new(Vec::new()),
            })
        }

        fn edits(&self) -> Vec<ExcelEdit> {
            self.edits.lock().unwrap().clone()
        }
    }

    impl ExcelEditBackend for FakeEdit {
        fn apply(
            &self,
            edit: ExcelEdit,
            _: Option<Instant>,
            _: &Cancel,
            _: WritePermit,
        ) -> Result<ExcelEditOutcome, Issue> {
            self.edits.lock().unwrap().push(edit);
            Ok(self.outcome.clone())
        }

        fn apply_and_undo(
            &self,
            edit: ExcelEdit,
            _: Option<Instant>,
            _: &Cancel,
            _: WritePermit,
        ) -> Result<ExcelRoundTrip, Issue> {
            self.edits.lock().unwrap().push(edit);
            Ok(self.trip.clone().expect("a prepared round trip"))
        }

        fn fill_and_undo(
            &self,
            _: ExcelRegionFill,
            _: Option<Instant>,
            _: &Cancel,
            _: WritePermit,
        ) -> Result<ExcelFillRoundTrip, Issue> {
            Ok(self.fill.clone().expect("a prepared fill round trip"))
        }
    }

    fn edit_receipt(hash: Option<&str>) -> ExcelEditReceipt {
        ExcelEditReceipt {
            document_id: r"C:\docs\book.xlsx".into(),
            target: ExcelTarget::Selection,
            sheet: "Data".into(),
            row: 1,
            col: 1,
            bounds: (1, 1, 1, 1),
            hash: hash.map(Into::into),
            verified: hash.is_some(),
            undo_record_closed: hash.is_some(),
            effects: ExcelEditEffects {
                focus_changed: false,
            },
        }
    }

    fn edit_for(node: &ContentNode, value: &str) -> ExcelContentEdit {
        ExcelContentEdit {
            reference: node.reference.0.clone(),
            op: EditOp::Replace,
            value: value.into(),
            user_initiated: false,
        }
    }

    fn apply(
        reader: &ExcelContentReader,
        editor: &ExcelEditor,
        edit: &ExcelContentEdit,
    ) -> ExcelContentApply {
        reader
            .apply(&context(), editor, edit, None, &Cancel::default())
            .unwrap()
    }

    /// The reader primed with a read that hands out one cell, and that cell.
    fn primed(
        snapshots: Vec<Option<ExcelContentSnapshot>>,
    ) -> (ExcelContentReader, Arc<FakeExcel>, ContentNode) {
        let backend = FakeExcel::new(snapshots);
        let reader = ExcelContentReader::with_backend(backend.clone());
        let node = cells(read(&reader, None, None, None).unwrap()).nodes[0].clone();
        (reader, backend, node)
    }

    #[test]
    fn an_applied_edit_maps_the_receipt_onto_the_cell_ref() {
        let snap = snapshot(&[(1, 1, "alpha")], None, (1, 1, 1, 1));
        let (reader, _, node) = primed(vec![Some(snap.clone()), Some(snap)]);
        let edit_backend = FakeEdit::new(ExcelEditOutcome::Applied(edit_receipt(Some(
            "sha1:written",
        ))));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        let ExcelContentApply::Applied(applied) = apply(&reader, &editor, &edit_for(&node, "beta"))
        else {
            panic!("a prepared outcome must map to an applied answer");
        };
        assert_eq!(applied.reference, node.reference.0);
        assert_eq!(applied.anchor, "Data!A1");
        assert_eq!(applied.hash.as_deref(), Some("sha1:written"));
        assert!(applied.verified);
        assert!(applied.undo_record_closed);
        let sent = edit_backend.edits();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].replacement, "beta");
        assert_eq!(sent[0].expected_hash, node.version.target_hash.0);
        assert_eq!(sent[0].document_id, r"C:\docs\book.xlsx");
    }

    #[test]
    fn a_stale_issued_hash_is_refused_before_the_write_and_stays_stale() {
        let snap = snapshot(&[(1, 1, "alpha")], None, (1, 1, 1, 1));
        let (reader, _, node) = primed(vec![Some(snap.clone()), Some(snap.clone()), Some(snap)]);
        // The ref was issued when the cell held other content.
        reader.issued.lock().unwrap()[0].hash = Some("sha1:stale".into());
        let edit_backend = FakeEdit::new(ExcelEditOutcome::Applied(edit_receipt(Some(
            "sha1:written",
        ))));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        let edit = edit_for(&node, "beta");
        assert_eq!(
            reader
                .check(&context(), &edit, None, &Cancel::default())
                .unwrap(),
            Some(ExcelContentApply::NotDone(ExcelEditReason::TargetChanged))
        );
        assert_eq!(
            apply(&reader, &editor, &edit),
            ExcelContentApply::NotDone(ExcelEditReason::TargetChanged)
        );
        assert!(edit_backend.edits().is_empty());
        assert_eq!(
            reader.issued.lock().unwrap()[0].hash.as_deref(),
            Some("sha1:stale"),
            "the pre-flight read does not refresh a stale ref"
        );
    }

    #[test]
    fn the_read_back_hash_is_what_a_follow_up_apply_validates_against() {
        let snap = snapshot(&[(1, 1, "alpha")], None, (1, 1, 1, 1));
        let after = snapshot(&[(1, 1, "beta")], None, (1, 1, 1, 1));
        let (reader, _, node) = primed(vec![Some(snap.clone()), Some(snap), Some(after)]);
        let written_hash = cell_hash(
            &node.version.document_id.0,
            "Data",
            "A1",
            "beta",
            false,
            (1, 1, 1, 1),
        );
        let edit_backend =
            FakeEdit::new(ExcelEditOutcome::Applied(edit_receipt(Some(&written_hash))));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        let edit = edit_for(&node, "beta");
        assert!(matches!(
            apply(&reader, &editor, &edit),
            ExcelContentApply::Applied(_)
        ));
        assert!(matches!(
            apply(&reader, &editor, &edit),
            ExcelContentApply::Applied(_)
        ));
        assert_eq!(edit_backend.edits().len(), 2);
    }

    #[test]
    fn a_validation_read_does_not_refresh_a_sibling_cells_issued_hash() {
        let before = snapshot(&[(1, 1, "alpha"), (2, 1, "beta")], None, (1, 1, 2, 1));
        let changed = snapshot(&[(1, 1, "alpha"), (2, 1, "changed")], None, (1, 1, 2, 1));
        let backend = FakeExcel::new(vec![Some(before), Some(changed.clone()), Some(changed)]);
        let reader = ExcelContentReader::with_backend(backend);
        let page = cells(read(&reader, None, None, None).unwrap());
        let a1 = page.nodes[0].clone();
        let a2 = page.nodes[1].clone();
        let edit_backend = FakeEdit::new(ExcelEditOutcome::Applied(edit_receipt(Some(
            "sha1:written",
        ))));
        let editor = ExcelEditor::with_backend(edit_backend);
        assert!(matches!(
            apply(&reader, &editor, &edit_for(&a1, "new")),
            ExcelContentApply::Applied(_)
        ));
        assert_eq!(
            apply(&reader, &editor, &edit_for(&a2, "new")),
            ExcelContentApply::NotDone(ExcelEditReason::TargetChanged),
            "the sibling's stale ref stays refused after an internal read of the page"
        );
    }

    #[test]
    fn a_proposal_validation_read_keeps_a_sibling_cells_issued_hash() {
        let before = snapshot(&[(1, 1, "alpha"), (2, 1, "beta")], None, (1, 1, 2, 1));
        let changed = snapshot(&[(1, 1, "alpha"), (2, 1, "changed")], None, (1, 1, 2, 1));
        let backend = FakeExcel::new(vec![
            Some(before),
            Some(changed.clone()),
            Some(changed.clone()),
        ]);
        let reader = ExcelContentReader::with_backend(backend);
        let page = cells(read(&reader, None, None, None).unwrap());
        let a1 = page.nodes[0].clone();
        let a2 = page.nodes[1].clone();
        // The proposal's re-read of the page from A1 sees A2's new text but must not refresh A2.
        let validation = reader
            .read_validation(
                &context(),
                None,
                Some(&a1.reference.0),
                None,
                None,
                &Cancel::default(),
            )
            .unwrap();
        assert_eq!(cells(validation).nodes.len(), 2);
        let edit_backend = FakeEdit::new(ExcelEditOutcome::Applied(edit_receipt(Some(
            "sha1:written",
        ))));
        let editor = ExcelEditor::with_backend(edit_backend);
        assert_eq!(
            apply(&reader, &editor, &edit_for(&a2, "new")),
            ExcelContentApply::NotDone(ExcelEditReason::TargetChanged),
            "a validation read leaves a sibling's stale ref refused"
        );
    }

    #[test]
    fn check_passes_a_writable_edit_without_writing() {
        let snap = snapshot(&[(1, 1, "alpha")], None, (1, 1, 1, 1));
        let (reader, _, node) = primed(vec![Some(snap.clone()), Some(snap)]);
        let edit = edit_for(&node, "beta");
        assert_eq!(
            reader
                .check(&context(), &edit, None, &Cancel::default())
                .unwrap(),
            None
        );
    }

    #[test]
    fn a_changed_cell_is_refused_before_the_write() {
        let before = snapshot(&[(1, 1, "alpha")], None, (1, 1, 1, 1));
        let after = snapshot(&[(1, 1, "changed")], None, (1, 1, 1, 1));
        let (reader, _, node) = primed(vec![Some(before), Some(after)]);
        let edit_backend = FakeEdit::new(ExcelEditOutcome::Applied(edit_receipt(Some(
            "sha1:written",
        ))));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        assert_eq!(
            apply(&reader, &editor, &edit_for(&node, "beta")),
            ExcelContentApply::NotDone(ExcelEditReason::TargetChanged)
        );
        assert!(edit_backend.edits().is_empty());
    }

    #[test]
    fn a_moved_target_is_refused_before_the_write() {
        let before = snapshot(&[(1, 1, "alpha")], None, (1, 1, 1, 1));
        let moved = snapshot(&[(1, 1, "alpha")], None, (1, 1, 2, 2));
        let (reader, _, node) = primed(vec![Some(before), Some(moved)]);
        let edit_backend = FakeEdit::new(ExcelEditOutcome::Applied(edit_receipt(Some(
            "sha1:written",
        ))));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        assert_eq!(
            apply(&reader, &editor, &edit_for(&node, "beta")),
            ExcelContentApply::NotDone(ExcelEditReason::TargetMoved)
        );
        assert!(edit_backend.edits().is_empty());
    }

    #[test]
    fn a_read_only_cell_is_refused_before_the_write() {
        let mut snap = snapshot(&[(1, 1, "alpha")], None, (1, 1, 1, 1));
        snap.writable = false;
        let (reader, _, node) = primed(vec![Some(snap.clone()), Some(snap)]);
        let edit_backend = FakeEdit::new(ExcelEditOutcome::Applied(edit_receipt(Some(
            "sha1:written",
        ))));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        assert_eq!(
            apply(&reader, &editor, &edit_for(&node, "beta")),
            ExcelContentApply::NotDone(ExcelEditReason::ReadOnly)
        );
        assert!(edit_backend.edits().is_empty());
    }

    #[test]
    fn a_formula_like_value_reaches_the_editor_as_a_literal_entry() {
        let snap = snapshot(&[(1, 1, "alpha")], None, (1, 1, 1, 1));
        let (reader, _, node) = primed(vec![Some(snap.clone()), Some(snap)]);
        let edit_backend = FakeEdit::new(ExcelEditOutcome::Applied(edit_receipt(Some(
            "sha1:written",
        ))));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        let ExcelContentApply::Applied(_) =
            apply(&reader, &editor, &edit_for(&node, "=SUM(A1:A2)"))
        else {
            panic!("a formula-like value is stored as text, not refused");
        };
        assert_eq!(edit_backend.edits().len(), 1);
    }

    #[test]
    fn a_round_trip_keeps_the_write_and_undo_outcomes_apart() {
        let snap = snapshot(&[(1, 1, "alpha")], None, (1, 1, 1, 1));
        let (reader, _, node) = primed(vec![Some(snap.clone()), Some(snap)]);
        let trip = ExcelRoundTrip {
            edit: ExcelEditOutcome::Applied(edit_receipt(Some("sha1:written"))),
            undo: Some(ExcelUndoOutcome::Undone(ExcelUndoReceipt {
                restored: true,
                pre_state_verified: true,
                hash: Some("sha1:alpha".into()),
                effects: ExcelEditEffects {
                    focus_changed: false,
                },
            })),
            undo_issue: None,
            edit_time: std::time::Duration::from_millis(4),
            undo_time: std::time::Duration::from_millis(2),
        };
        let editor = ExcelEditor::with_backend(FakeEdit::with_trip(
            ExcelEditOutcome::Refused(ExcelEditRefusal::new(ExcelEditReason::NotExcel)),
            trip,
        ));
        let trip = reader
            .apply_and_undo(
                &context(),
                &editor,
                &edit_for(&node, "beta"),
                None,
                &Cancel::default(),
            )
            .unwrap();
        let ExcelContentApply::Applied(receipt) = trip.edit else {
            panic!("the prepared edit must map to an applied answer");
        };
        assert!(receipt.verified);
        let Some(ExcelUndoOutcome::Undone(undo)) = trip.undo else {
            panic!("the prepared undo must map to an undone answer");
        };
        assert!(undo.restored);
        assert!(undo.pre_state_verified);
        assert_eq!(undo.hash.as_deref(), Some("sha1:alpha"));
    }

    #[test]
    fn a_fill_round_trip_reports_every_restored_cell() {
        let editor = ExcelEditor::with_backend(FakeEdit::with_fill(ExcelFillRoundTrip {
            fill: ExcelFillOutcome::Filled(ExcelFillReceipt {
                document_id: r"C:\docs\book.xlsx".into(),
                sheet: "Data".into(),
                bounds: (1, 1, 2, 2),
                cells: 4,
                verified: true,
                changed: true,
                undone: true,
                restored: true,
                pre_state_verified: true,
                effects: ExcelEditEffects {
                    focus_changed: false,
                },
            }),
            undo_issue: None,
            fill_time: std::time::Duration::from_millis(5),
            undo_time: std::time::Duration::from_millis(3),
        }));
        let trip = editor
            .fill_and_undo(
                &context(),
                &ExcelRegionFill {
                    document_id: r"C:\docs\book.xlsx".into(),
                    sheet: "Data".into(),
                    bounds: (1, 1, 2, 2),
                    value: "gate".into(),
                    user_initiated: false,
                },
                None,
                &Cancel::default(),
            )
            .unwrap();
        let ExcelFillOutcome::Filled(receipt) = trip.fill else {
            panic!("a prepared fill must map to a filled answer");
        };
        assert_eq!(receipt.cells, 4);
        assert!(receipt.verified && receipt.changed && receipt.undone);
        assert!(receipt.restored && receipt.pre_state_verified);
    }
}
