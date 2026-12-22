//! The bounded `content.read` channel for Excel workbooks (part of #535).
//!
//! One read returns at most [`MAX_EXCEL_CELL_NODES`] non-empty cells from one target — the
//! active sheet's selection, its used region, or an explicit rectangle in A1 notation (#631) —
//! and a cursor when the target continues. Cells are rendered exactly as the sheet displays
//! them, never as formula source, and the read never starts Excel, activates a workbook or
//! sheet, moves the selection or writes. A cell from a workbook that confirmed it accepts
//! changes declares `replace` beside `read`, so a proposal can be made against it; a read-only
//! or protected workbook offers `read` only. A page scans at most [`SCAN_CELLS_PER_READ`] cells,
//! so a sparse used region is paged without one COM call per empty cell in the whole sheet, and
//! stays under [`MAX_EXCEL_PAGE_TOKENS`] so the model-facing token cap never drops a node and
//! strands the cursor.
//!
//! A target rectangle of at most [`MAX_EXCEL_RANGE_CELLS`] cells that was scanned whole also
//! returns one range descriptor node after its cells, even when every cell is empty: the
//! descriptor's ref names the whole rectangle and declares `replace` only when the workbook is
//! writable and every cell is empty, so an empty rectangle can be filled in one edit without
//! enumerating its cells.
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
    ExcelEdit, ExcelEditEffects, ExcelEditOutcome, ExcelEditReason, ExcelEditor, ExcelRangeFill,
    ExcelRangeFillOutcome, ExcelUndoOutcome, check_value, formula_circular,
};
use super::{EXCEL_WORKSPACE_ID, OFFICE_COM_TIMEOUT, OfficeApp, office_app, workbook_identity};
use crate::readers::ReaderContext;

/// The most cell nodes one `content.read` result carries.
pub const MAX_EXCEL_CELL_NODES: usize = 20;

/// The most characters one cell node carries. A longer cell is cut and marked as truncated.
pub const MAX_EXCEL_CELL_CHARS: usize = 1_500;

/// The most cells one read rectangle, and one range fill, may cover.
pub const MAX_EXCEL_RANGE_CELLS: usize = 100;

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
    /// A rectangle the request names in A1 notation.
    Range,
}

impl ExcelTarget {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Selection => "selection",
            Self::Region => "region",
            Self::Range => "range",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "selection" => Some(Self::Selection),
            "region" => Some(Self::Region),
            "range" => Some(Self::Range),
            _ => None,
        }
    }
}

/// One cell as the platform reported it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcelCellSnapshot {
    /// Absolute 1-based row and column.
    pub row: u32,
    pub col: u32,
    /// The sheet's displayed text for the cell; never formula source.
    pub text: String,
    /// Whether the cell holds content, including a formula that returns an empty string or a
    /// value its number format hides, so an empty displayed text is not mistaken for an empty
    /// cell a fill may overwrite.
    pub occupied: bool,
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
/// `range` carries the requested rectangle when `target` is [`ExcelTarget::Range`].
pub(crate) trait ExcelContentBackend: Send + Sync {
    fn read(
        &self,
        target: ExcelTarget,
        range: Option<(u32, u32, u32, u32)>,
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

/// One range rectangle this reader handed out as a descriptor, with the hash of the rectangle's
/// non-empty cells at that moment.
struct IssuedRange {
    digest: String,
    target: ExcelTarget,
    sheet: String,
    bounds: (u32, u32, u32, u32),
    hash: String,
}

pub struct ExcelContentReader {
    backend: Arc<dyn ExcelContentBackend>,
    busy: Arc<AtomicBool>,
    issued: Mutex<Vec<IssuedCell>>,
    issued_ranges: Mutex<Vec<IssuedRange>>,
}

impl ExcelContentReader {
    pub fn new() -> Self {
        Self {
            backend: Arc::new(ComBackend),
            busy: fresh_guards::<1>().into_iter().next().expect("one guard"),
            issued: Mutex::new(Vec::new()),
            issued_ranges: Mutex::new(Vec::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_backend(backend: Arc<dyn ExcelContentBackend>) -> Self {
        Self {
            backend,
            busy: Arc::new(AtomicBool::new(false)),
            issued: Mutex::new(Vec::new()),
            issued_ranges: Mutex::new(Vec::new()),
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

    fn remember_range(
        &self,
        digest: &str,
        target: ExcelTarget,
        sheet: &str,
        bounds: (u32, u32, u32, u32),
        hash: &str,
    ) {
        let mut ranges = self
            .issued_ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = ranges.iter_mut().find(|issued| {
            issued.digest == digest
                && issued.target == target
                && issued.sheet == sheet
                && issued.bounds == bounds
        }) {
            existing.hash = hash.to_owned();
            return;
        }
        if ranges.len() == MAX_ISSUED_CELLS {
            ranges.remove(0);
        }
        ranges.push(IssuedRange {
            digest: digest.to_owned(),
            target,
            sheet: sheet.to_owned(),
            bounds,
            hash: hash.to_owned(),
        });
    }

    /// The hash of the rectangle as the read that issued the descriptor showed it.
    fn issued_range_hash(
        &self,
        digest: &str,
        target: ExcelTarget,
        sheet: &str,
        bounds: (u32, u32, u32, u32),
    ) -> Option<String> {
        let ranges = self
            .issued_ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ranges
            .iter()
            .find(|issued| {
                issued.digest == digest
                    && issued.target == target
                    && issued.sheet == sheet
                    && issued.bounds == bounds
            })
            .map(|issued| issued.hash.clone())
    }

    /// Sets the issued hash for a rectangle after it changed under this reader.
    fn set_issued_range_hash(
        &self,
        digest: &str,
        target: ExcelTarget,
        sheet: &str,
        bounds: (u32, u32, u32, u32),
        hash: &str,
    ) {
        let mut ranges = self
            .issued_ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = ranges.iter_mut().find(|issued| {
            issued.digest == digest
                && issued.target == target
                && issued.sheet == sheet
                && issued.bounds == bounds
        }) {
            existing.hash = hash.to_owned();
        }
    }

    fn was_issued_range(
        &self,
        digest: &str,
        target: ExcelTarget,
        sheet: &str,
        bounds: (u32, u32, u32, u32),
    ) -> bool {
        let ranges = self
            .issued_ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ranges.iter().any(|issued| {
            issued.digest == digest
                && issued.target == target
                && issued.sheet == sheet
                && issued.bounds == bounds
        })
    }

    fn was_issued_range_for_any_workbook(
        &self,
        target: ExcelTarget,
        sheet: &str,
        bounds: (u32, u32, u32, u32),
    ) -> bool {
        let ranges = self
            .issued_ranges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        ranges.iter().any(|issued| {
            issued.target == target && issued.sheet == sheet && issued.bounds == bounds
        })
    }

    /// Reads one bounded page. `target` chooses the part when neither a ref nor a cursor names
    /// one (the selection by default); `range` names a rectangle with the range target;
    /// `reference` and `cursor` are the opaque values an earlier read returned. A malformed
    /// value, or a target that contradicts the ref or cursor, is refused instead of guessed at.
    #[allow(clippy::too_many_arguments)]
    pub fn read(
        &self,
        context: &ReaderContext,
        target: Option<ExcelTarget>,
        range: Option<&str>,
        reference: Option<&str>,
        cursor: Option<&str>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<ExcelContentRead, Issue> {
        self.read_inner(
            context, target, range, reference, cursor, deadline, cancel, true,
        )
    }

    /// [`Self::read`] for an internal validation read (building a proposal diff): it must not
    /// refresh the issued hash of a sibling cell the model never saw.
    #[allow(clippy::too_many_arguments)]
    pub fn read_validation(
        &self,
        context: &ReaderContext,
        target: Option<ExcelTarget>,
        range: Option<&str>,
        reference: Option<&str>,
        cursor: Option<&str>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<ExcelContentRead, Issue> {
        self.read_inner(
            context, target, range, reference, cursor, deadline, cancel, false,
        )
    }

    /// One page read. `remember` is false for a validation read, which must not refresh the
    /// issued hashes of sibling cells the model did not see.
    #[allow(clippy::too_many_arguments)]
    fn read_inner(
        &self,
        context: &ReaderContext,
        target: Option<ExcelTarget>,
        range: Option<&str>,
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
        let mut requested_range: Option<(u32, u32, u32, u32)> = None;
        if let Some(text) = range {
            let bounds = parse_a1_range(text).ok_or_else(|| {
                Issue::new(
                    IssueKind::Failed,
                    "the range must be one rectangle in A1 notation such as C1:D5",
                )
            })?;
            let cells = range_cells(bounds);
            if cells > MAX_EXCEL_RANGE_CELLS as u64 {
                return Err(Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "the range holds {cells} cells; read a rectangle of at most \
                         {MAX_EXCEL_RANGE_CELLS} cells"
                    ),
                ));
            }
            if target.is_some_and(|target| target != ExcelTarget::Range) {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the range is read with the range target, not the target asked for",
                ));
            }
            requested_range = Some(bounds);
            selected = Some(ExcelTarget::Range);
        }
        let mut from = None;
        let mut reference_digest = None;
        let mut reference_position: Option<RefPosition> = None;
        let mut cursor_position: Option<CursorPosition> = None;
        if let Some(reference) = reference {
            let parsed = parse_ref(reference).ok_or_else(|| {
                Issue::new(
                    IssueKind::Failed,
                    "the ref was not one content.read returned; read again without a ref",
                )
            })?;
            match parsed {
                ParsedRef::Cell {
                    digest,
                    target: ref_target,
                    sheet,
                    row,
                    col,
                } => {
                    check_ref_target(target, requested_range, ref_target, None)?;
                    if !self.was_issued_for_any_workbook(ref_target, &sheet, row, col) {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the ref was not one content.read returned; read again without a ref",
                        ));
                    }
                    reference_digest = Some(digest);
                    reference_position = Some(RefPosition::Cell {
                        target: ref_target,
                        sheet,
                        row,
                        col,
                    });
                    selected = Some(ref_target);
                    from = Some((row, col));
                }
                ParsedRef::Range {
                    digest,
                    target: ref_target,
                    sheet,
                    bounds,
                } => {
                    check_ref_target(target, requested_range, ref_target, Some(bounds))?;
                    if !self.was_issued_range_for_any_workbook(ref_target, &sheet, bounds) {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the ref was not one content.read returned; read again without a ref",
                        ));
                    }
                    reference_digest = Some(digest);
                    reference_position = Some(RefPosition::Range {
                        target: ref_target,
                        sheet,
                        bounds,
                    });
                    selected = Some(ref_target);
                    if ref_target == ExcelTarget::Range {
                        requested_range = Some(bounds);
                    }
                }
                ParsedRef::RangeCell {
                    digest,
                    target: ref_target,
                    sheet,
                    bounds,
                    row,
                    col,
                } => {
                    check_ref_target(target, requested_range, ref_target, Some(bounds))?;
                    if !self.was_issued_for_any_workbook(ref_target, &sheet, row, col) {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the ref was not one content.read returned; read again without a ref",
                        ));
                    }
                    reference_digest = Some(digest);
                    reference_position = Some(RefPosition::RangeCell {
                        target: ref_target,
                        sheet,
                        bounds,
                        row,
                        col,
                    });
                    selected = Some(ref_target);
                    if ref_target == ExcelTarget::Range {
                        requested_range = Some(bounds);
                    }
                    from = Some((row, col));
                }
            }
        }
        if let Some(cursor) = cursor {
            let parsed = parse_cursor(cursor).ok_or_else(|| {
                Issue::new(
                    IssueKind::Failed,
                    "the cursor was not one content.read returned; read again without it",
                )
            })?;
            match parsed {
                ParsedCursor::Cell {
                    target: cursor_target,
                    sheet,
                    row,
                    col,
                } => {
                    if target.is_some_and(|target| target != cursor_target)
                        || requested_range.is_some()
                    {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the cursor continues a different target than the one asked for",
                        ));
                    }
                    if let Some(reference_position) = &reference_position
                        && reference_position.target() != cursor_target
                    {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the cursor continues a different target than the ref names",
                        ));
                    }
                    if !self.was_issued_for_any_workbook(cursor_target, &sheet, row, col) {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the cursor was not one content.read returned; read again without it",
                        ));
                    }
                    cursor_position = Some(CursorPosition::Cell {
                        target: cursor_target,
                        sheet,
                        row,
                        col,
                    });
                    selected = Some(cursor_target);
                    from = Some((row, col));
                }
                ParsedCursor::Range {
                    target: cursor_target,
                    sheet,
                    bounds,
                    row,
                    col,
                } => {
                    if target.is_some_and(|target| target != cursor_target)
                        || requested_range.is_some_and(|asked| asked != bounds)
                    {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the cursor continues a different target than the one asked for",
                        ));
                    }
                    let reference_matches = match &reference_position {
                        None => true,
                        Some(reference) => match reference.bounds() {
                            Some(ref_bounds) => {
                                reference.target() == cursor_target && ref_bounds == bounds
                            }
                            None => false,
                        },
                    };
                    if !reference_matches {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the cursor continues a different target than the ref names",
                        ));
                    }
                    if !self.was_issued_for_any_workbook(cursor_target, &sheet, row, col) {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the cursor was not one content.read returned; read again without it",
                        ));
                    }
                    cursor_position = Some(CursorPosition::Range {
                        target: cursor_target,
                        sheet,
                        bounds,
                        row,
                        col,
                    });
                    selected = Some(cursor_target);
                    if cursor_target == ExcelTarget::Range {
                        requested_range = Some(bounds);
                    }
                    from = Some((row, col));
                }
            }
        }
        let target = selected.unwrap_or(ExcelTarget::Selection);
        if target == ExcelTarget::Range && requested_range.is_none() {
            return Err(Issue::new(
                IssueKind::Failed,
                "the range target needs a range such as C1:D5",
            ));
        }
        let backend = Arc::clone(&self.backend);
        let snapshot = run_bounded(
            Arc::clone(&self.busy),
            "Excel",
            OFFICE_COM_TIMEOUT,
            deadline,
            cancel,
            "tweakie-excel-content",
            move |limit, worker_cancel| {
                backend.read(target, requested_range, from, limit, &worker_cancel)
            },
        )?;
        let Some(mut snapshot) = snapshot else {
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
        if target == ExcelTarget::Range && requested_range != Some(bounds) {
            return Err(Issue::new(IssueKind::Failed, REF_TARGET_MOVED));
        }
        if let Some(reference) = &reference_position {
            match reference {
                RefPosition::Cell {
                    target: ref_target,
                    sheet,
                    row,
                    col,
                } => {
                    if sheet != &snapshot.sheet
                        || !self.was_issued(&current_digest, *ref_target, sheet, *row, *col)
                    {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the ref was not one content.read returned for this workbook; read \
                             again without a ref",
                        ));
                    }
                    if !self.was_issued_in(&current_digest, *ref_target, sheet, *row, *col, bounds)
                    {
                        return Err(Issue::new(IssueKind::Failed, REF_TARGET_MOVED));
                    }
                }
                RefPosition::Range {
                    target: ref_target,
                    sheet,
                    bounds: ref_bounds,
                } => {
                    if sheet != &snapshot.sheet {
                        return Err(Issue::new(IssueKind::Failed, REF_TARGET_MOVED));
                    }
                    if !self.was_issued_range(&current_digest, *ref_target, sheet, *ref_bounds) {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the ref was not one content.read returned for this workbook; read \
                             again without a ref",
                        ));
                    }
                    if *ref_bounds != bounds {
                        return Err(Issue::new(IssueKind::Failed, REF_TARGET_MOVED));
                    }
                }
                RefPosition::RangeCell {
                    target: ref_target,
                    sheet,
                    bounds: ref_bounds,
                    row,
                    col,
                } => {
                    if sheet != &snapshot.sheet {
                        return Err(Issue::new(IssueKind::Failed, REF_TARGET_MOVED));
                    }
                    if !self.was_issued(&current_digest, *ref_target, sheet, *row, *col) {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the ref was not one content.read returned for this workbook; read \
                             again without a ref",
                        ));
                    }
                    if *ref_bounds != bounds
                        || !self.was_issued_in(
                            &current_digest,
                            *ref_target,
                            sheet,
                            *row,
                            *col,
                            bounds,
                        )
                    {
                        return Err(Issue::new(IssueKind::Failed, REF_TARGET_MOVED));
                    }
                }
            }
        }
        if let Some(cursor) = &cursor_position {
            match cursor {
                CursorPosition::Cell {
                    target: cursor_target,
                    sheet,
                    row,
                    col,
                } => {
                    if sheet != &snapshot.sheet
                        || !self.was_issued(&current_digest, *cursor_target, sheet, *row, *col)
                    {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the cursor was not one content.read returned for this workbook; read \
                             again without it",
                        ));
                    }
                    if !self.was_issued_in(
                        &current_digest,
                        *cursor_target,
                        sheet,
                        *row,
                        *col,
                        bounds,
                    ) {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the cursor's target moved since that read; read again without it",
                        ));
                    }
                }
                CursorPosition::Range {
                    target: cursor_target,
                    sheet,
                    bounds: cursor_bounds,
                    row,
                    col,
                } => {
                    if sheet != &snapshot.sheet
                        || !self.was_issued(&current_digest, *cursor_target, sheet, *row, *col)
                    {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the cursor was not one content.read returned for this workbook; read \
                             again without it",
                        ));
                    }
                    if *cursor_bounds != bounds
                        || !self.was_issued_in(
                            &current_digest,
                            *cursor_target,
                            sheet,
                            *row,
                            *col,
                            bounds,
                        )
                    {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the cursor's target moved since that read; read again without it",
                        ));
                    }
                }
            }
        }
        // A cell or range-cell ref names exactly one cell: return only that cell, or Empty when
        // it is no longer occupied, rather than the next occupied cells the scan reaches.
        if let Some(RefPosition::Cell { row, col, .. } | RefPosition::RangeCell { row, col, .. }) =
            &reference_position
        {
            snapshot
                .cells
                .retain(|cell| cell.row == *row && cell.col == *col);
            snapshot.next = None;
        }
        let mut nodes = Vec::with_capacity(snapshot.cells.len() + 1);
        let mut hashes = Vec::with_capacity(snapshot.cells.len());
        let mut redacted = false;
        let mut spent = 0u64;
        // A descriptor is a node beside the cells, so its tokens are reserved before deciding
        // how many cells a page can show; a page that drops a cell withholds the descriptor and
        // continues at the first cell it did not show.
        let descriptor_candidate = from.is_none()
            && snapshot.next.is_none()
            && range_cells(bounds) <= MAX_EXCEL_RANGE_CELLS as u64;
        let descriptor = descriptor_candidate.then(|| {
            let reference = excel_range_ref(&document_id, target, &snapshot.sheet, bounds);
            let anchor = format!("{}!{}", snapshot.sheet, range_address(bounds));
            let hash = range_hash(&document_id, &snapshot.sheet, bounds, &snapshot.cells);
            let non_empty = snapshot.cells.iter().filter(|cell| cell.occupied).count();
            let mut actions = vec![ContentAction::Read];
            if snapshot.writable && non_empty == 0 {
                actions.push(ContentAction::Replace);
            }
            let text =
                (non_empty > 0).then(|| format!("{non_empty} non-empty cell(s) in this range"));
            let mut cost = node_header_tokens(&document_id, &reference, &anchor, &hash);
            for action in &actions {
                cost += text_tokens(action.as_str());
            }
            cost += text
                .as_deref()
                .map_or_else(|| text_tokens("(empty range)"), text_tokens);
            (reference, anchor, hash, actions, text, cost)
        });
        let descriptor_cost = descriptor.as_ref().map_or(0, |descriptor| descriptor.5);
        for cell in &snapshot.cells {
            let address = cell_address(cell.row, cell.col);
            // Mask first: the rule can grow the text, so cutting the raw value would let the
            // masked node exceed the cap.
            let (masked, cell_redacted) = redact::redact_secrets(&cell.text);
            redacted |= cell_redacted;
            let (text, truncated) = cut_cell(&masked);
            let reference = cell_ref(
                &document_id,
                target,
                &snapshot.sheet,
                bounds,
                cell.row,
                cell.col,
            );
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
            if !nodes.is_empty() && spent + cost + descriptor_cost > MAX_EXCEL_PAGE_TOKENS {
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
        let shown = nodes.len();
        let next_position = if shown < snapshot.cells.len() {
            let cell = &snapshot.cells[shown];
            Some((cell.row, cell.col))
        } else {
            snapshot.next
        };
        let cursor =
            next_position.map(|(row, col)| cursor_ref(target, &snapshot.sheet, bounds, row, col));
        if let Some((reference, anchor, hash, actions, text, _)) = descriptor
            && next_position.is_none()
        {
            if remember {
                self.remember_range(&current_digest, target, &snapshot.sheet, bounds, &hash);
            }
            nodes.push(ContentNode {
                reference: ContentRef(reference),
                kind: ContentKind::Range,
                text,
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
        if remember {
            for (cell, hash) in snapshot.cells[..shown].iter().zip(&hashes) {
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
            if let Some((row, col)) = next_position {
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

    /// Applies an edit to the cell or empty range `edit.reference` names. The target is re-read
    /// first, and its hash is compared with the hash the read that issued the ref showed; a
    /// mismatch is a refusal, not a retry. The write goes through [`ExcelEditor`], which
    /// re-checks everything inside its worker and types the value into the selected cell or
    /// rectangle as one native edit.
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
            PreparedExcel::Ready {
                action: PreparedAction::Cell(edit),
                target,
            } => {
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
            PreparedExcel::Ready {
                action: PreparedAction::Range(fill),
                target,
            } => {
                let outcome = editor.fill_range(context, &fill, deadline, cancel)?;
                let outcome = range_content_applied(target, outcome);
                if let ExcelContentApply::Applied(applied) = &outcome
                    && let Some(hash) = &applied.hash
                {
                    self.set_issued_range_hash(
                        &digest_of(&applied.document_id),
                        applied.target,
                        &applied.sheet,
                        applied.bounds,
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

    /// Applies a cell edit and immediately undoes it, proving the cell came back. Only the live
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
            PreparedExcel::Ready {
                action: PreparedAction::Cell(edit),
                target,
            } => {
                let trip = editor.apply_and_undo(context, &edit, deadline, cancel)?;
                Ok(ExcelContentRoundTrip {
                    edit: content_applied(target, trip.edit),
                    undo: trip.undo,
                    undo_issue: trip.undo_issue,
                    edit_time: trip.edit_time,
                    undo_time: trip.undo_time,
                })
            }
            PreparedExcel::Ready {
                action: PreparedAction::Range(_),
                ..
            } => Err(Issue::new(
                IssueKind::Unsupported,
                "the round-trip undo applies to a cell edit, not a range fill",
            )),
        }
    }

    /// The checks before any COM write: the app, the op, the value, and a fresh read of the ref
    /// whose hash must still match the hash the read that issued the ref showed. A refusal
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
                "Excel replaces a cell or fills an empty range; it does not insert text",
            ));
        }
        let parsed = parse_ref(&edit.reference);
        if let Some(ParsedRef::Range {
            digest: ref_digest,
            target: ref_target,
            sheet: ref_sheet,
            bounds,
        }) = parsed
        {
            return self.prepare_range(
                context, edit, ref_digest, ref_target, ref_sheet, bounds, deadline, cancel,
            );
        }
        let Some((ref_digest, ref_target, ref_sheet, ref_row, ref_col)) =
            parsed.map(|parsed| match parsed {
                ParsedRef::Cell {
                    digest,
                    target,
                    sheet,
                    row,
                    col,
                }
                | ParsedRef::RangeCell {
                    digest,
                    target,
                    sheet,
                    row,
                    col,
                    ..
                } => (digest, target, sheet, row, col),
                ParsedRef::Range { .. } => unreachable!("range refs return above"),
            })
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
        if let Some(reason) = preflight_value(&edit.value, (ref_row, ref_col, ref_row, ref_col))? {
            return Ok(PreparedExcel::Refused(ExcelContentApply::NotDone(reason)));
        }
        // A target whose bounds moved is a refusal, not a read failure: the apply's contract is
        // one `NotDone` channel for every kind of move. The validation read does not refresh the
        // issued hashes of cells the model did not see.
        let read = match self.read_inner(
            context,
            None,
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
            action: PreparedAction::Cell(ExcelEdit {
                document_id: cell.version.document_id.0.clone(),
                target: ref_target,
                sheet: ref_sheet,
                row: ref_row,
                col: ref_col,
                bounds,
                expected_hash: cell.version.target_hash.0.clone(),
                replacement: edit.value.clone(),
                user_initiated: edit.user_initiated,
            }),
            target: ref_target,
        })
    }

    /// The checks for an edit of a range descriptor: an unissued or changed rectangle is
    /// refused, a rectangle that holds content is refused with the reason to edit its cells by
    /// their own refs, and an empty writable rectangle becomes a one-value fill.
    #[allow(clippy::too_many_arguments)]
    fn prepare_range(
        &self,
        context: &ReaderContext,
        edit: &ExcelContentEdit,
        ref_digest: String,
        ref_target: ExcelTarget,
        ref_sheet: String,
        bounds: (u32, u32, u32, u32),
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<PreparedExcel, Issue> {
        let Some(issued_hash) = self.issued_range_hash(&ref_digest, ref_target, &ref_sheet, bounds)
        else {
            return Err(Issue::new(
                IssueKind::Failed,
                "the ref was not one content.read returned; read again without a ref",
            ));
        };
        if let Some(reason) = preflight_value(&edit.value, bounds)? {
            return Ok(PreparedExcel::Refused(ExcelContentApply::NotDone(reason)));
        }
        let read = match self.read_inner(
            context,
            None,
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
        let result = match read {
            ExcelContentRead::Cells(result) => result,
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
        let Some(node) = result
            .nodes
            .iter()
            .find(|node| node.reference.0 == edit.reference)
        else {
            // A range with many non-empty cells pages before its descriptor is shown.
            let reason = if result
                .nodes
                .iter()
                .any(|node| node.kind == ContentKind::Cell)
            {
                ExcelEditReason::RangeNotEmpty
            } else {
                ExcelEditReason::TargetChanged
            };
            return Ok(PreparedExcel::Refused(ExcelContentApply::NotDone(reason)));
        };
        if !node.actions.contains(&ContentAction::Replace) {
            let reason = if node.text.is_some() {
                ExcelEditReason::RangeNotEmpty
            } else {
                ExcelEditReason::ReadOnly
            };
            return Ok(PreparedExcel::Refused(ExcelContentApply::NotDone(reason)));
        }
        if node.version.target_hash.0 != issued_hash {
            return Ok(PreparedExcel::Refused(ExcelContentApply::NotDone(
                ExcelEditReason::TargetChanged,
            )));
        }
        Ok(PreparedExcel::Ready {
            action: PreparedAction::Range(ExcelRangeFill {
                document_id: node.version.document_id.0.clone(),
                sheet: ref_sheet,
                bounds,
                expected_hash: node.version.target_hash.0.clone(),
                replacement: edit.value.clone(),
                user_initiated: edit.user_initiated,
            }),
            target: ref_target,
        })
    }
}

/// Refuse a value the adapter already knows cannot land before Guard offers a card: a line
/// break or tab, an `=` formula outside the grammar, an over-length value, or a formula that
/// cycles within the target cells.
fn preflight_value(
    value: &str,
    bounds: (u32, u32, u32, u32),
) -> Result<Option<ExcelEditReason>, Issue> {
    if let Some(refusal) = check_value(value)? {
        return Ok(Some(refusal.reason));
    }
    if formula_circular(value, bounds) {
        return Ok(Some(ExcelEditReason::CircularReference));
    }
    Ok(None)
}

/// The apply's outcome before the write, or the action the worker will re-check.
enum PreparedExcel {
    Ready {
        action: PreparedAction,
        target: ExcelTarget,
    },
    Refused(ExcelContentApply),
}

enum PreparedAction {
    Cell(ExcelEdit),
    Range(ExcelRangeFill),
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
    let reference = cell_ref(
        &receipt.document_id,
        target,
        &receipt.sheet,
        receipt.bounds,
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

/// Map a range fill's receipt into the content channel's applied shape; the receipt names the
/// rectangle's ref and its top-left cell.
fn range_content_applied(target: ExcelTarget, outcome: ExcelRangeFillOutcome) -> ExcelContentApply {
    let receipt = match outcome {
        ExcelRangeFillOutcome::Refused(refusal) => {
            return ExcelContentApply::NotDone(refusal.reason);
        }
        ExcelRangeFillOutcome::Filled(receipt) => receipt,
    };
    let anchor = format!("{}!{}", receipt.sheet, range_address(receipt.bounds));
    let reference = excel_range_ref(&receipt.document_id, target, &receipt.sheet, receipt.bounds);
    ExcelContentApply::Applied(ExcelContentApplied {
        document_id: receipt.document_id,
        reference,
        target,
        sheet: receipt.sheet,
        row: receipt.bounds.0,
        col: receipt.bounds.1,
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

/// The largest row and column an A1 reference may name.
const MAX_EXCEL_ROW: u32 = 1_048_576;
const MAX_EXCEL_COLUMN: u32 = 16_384;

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

/// The ref that names a range descriptor: workbook digest, a `range` marker, the target, the
/// sheet and the rectangle's absolute bounds.
pub fn excel_range_ref(
    document_id: &str,
    target: ExcelTarget,
    sheet: &str,
    bounds: (u32, u32, u32, u32),
) -> String {
    format!(
        "excel:{}:range:{}:{sheet}:{}:{}:{}:{}",
        digest_of(document_id),
        target.as_str(),
        bounds.0,
        bounds.1,
        bounds.2,
        bounds.3
    )
}

/// The ref that names one cell inside a range read: the range's parts plus the cell's position.
pub fn excel_range_cell_ref(
    document_id: &str,
    target: ExcelTarget,
    sheet: &str,
    bounds: (u32, u32, u32, u32),
    row: u32,
    col: u32,
) -> String {
    format!(
        "{}:{row}:{col}",
        excel_range_ref(document_id, target, sheet, bounds)
    )
}

/// The cursor that continues a target after a truncated page.
pub fn excel_cursor(target: ExcelTarget, sheet: &str, row: u32, col: u32) -> String {
    format!("excel:{}:{sheet}:{row}:{col}", target.as_str())
}

/// The cursor that continues a range target after a truncated page.
pub fn excel_range_cursor(
    target: ExcelTarget,
    sheet: &str,
    bounds: (u32, u32, u32, u32),
    row: u32,
    col: u32,
) -> String {
    format!(
        "excel:range:{}:{sheet}:{}:{}:{}:{}:{row}:{col}",
        target.as_str(),
        bounds.0,
        bounds.1,
        bounds.2,
        bounds.3
    )
}

/// The ref that names one cell of a read, in the range form when the read was a range.
fn cell_ref(
    document_id: &str,
    target: ExcelTarget,
    sheet: &str,
    bounds: (u32, u32, u32, u32),
    row: u32,
    col: u32,
) -> String {
    if target == ExcelTarget::Range {
        excel_range_cell_ref(document_id, target, sheet, bounds, row, col)
    } else {
        excel_ref(document_id, target, sheet, row, col)
    }
}

/// The cursor for one position of a read, in the range form when the read was a range.
fn cursor_ref(
    target: ExcelTarget,
    sheet: &str,
    bounds: (u32, u32, u32, u32),
    row: u32,
    col: u32,
) -> String {
    if target == ExcelTarget::Range {
        excel_range_cursor(target, sheet, bounds, row, col)
    } else {
        excel_cursor(target, sheet, row, col)
    }
}

/// A parsed ref: a cell ref, a range descriptor ref, or a cell ref inside a range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ParsedRef {
    Cell {
        digest: String,
        target: ExcelTarget,
        sheet: String,
        row: u32,
        col: u32,
    },
    Range {
        digest: String,
        target: ExcelTarget,
        sheet: String,
        bounds: (u32, u32, u32, u32),
    },
    RangeCell {
        digest: String,
        target: ExcelTarget,
        sheet: String,
        bounds: (u32, u32, u32, u32),
        row: u32,
        col: u32,
    },
}

/// A parsed cursor: a cell cursor, or a cell position inside a range cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ParsedCursor {
    Cell {
        target: ExcelTarget,
        sheet: String,
        row: u32,
        col: u32,
    },
    Range {
        target: ExcelTarget,
        sheet: String,
        bounds: (u32, u32, u32, u32),
        row: u32,
        col: u32,
    },
}

/// Where the ref or cursor a follow-up names points: the target it belongs to and its bounds.
enum RefPosition {
    Cell {
        target: ExcelTarget,
        sheet: String,
        row: u32,
        col: u32,
    },
    Range {
        target: ExcelTarget,
        sheet: String,
        bounds: (u32, u32, u32, u32),
    },
    RangeCell {
        target: ExcelTarget,
        sheet: String,
        bounds: (u32, u32, u32, u32),
        row: u32,
        col: u32,
    },
}

impl RefPosition {
    fn target(&self) -> ExcelTarget {
        match self {
            Self::Cell { target, .. }
            | Self::Range { target, .. }
            | Self::RangeCell { target, .. } => *target,
        }
    }

    fn bounds(&self) -> Option<(u32, u32, u32, u32)> {
        match self {
            Self::Cell { .. } => None,
            Self::Range { bounds, .. } | Self::RangeCell { bounds, .. } => Some(*bounds),
        }
    }
}

enum CursorPosition {
    Cell {
        target: ExcelTarget,
        sheet: String,
        row: u32,
        col: u32,
    },
    Range {
        target: ExcelTarget,
        sheet: String,
        bounds: (u32, u32, u32, u32),
        row: u32,
        col: u32,
    },
}

/// A ref or cursor must name the target and range the request asked for.
fn check_ref_target(
    target: Option<ExcelTarget>,
    requested_range: Option<(u32, u32, u32, u32)>,
    ref_target: ExcelTarget,
    bounds: Option<(u32, u32, u32, u32)>,
) -> Result<(), Issue> {
    if target.is_some_and(|target| target != ref_target)
        || (requested_range.is_some() && ref_target != ExcelTarget::Range)
    {
        return Err(Issue::new(
            IssueKind::Failed,
            "the ref names a different target than the one asked for",
        ));
    }
    if let Some(asked) = requested_range
        && bounds != Some(asked)
    {
        return Err(Issue::new(
            IssueKind::Failed,
            "the ref names a different range than the one asked for",
        ));
    }
    Ok(())
}

/// One A1 cell address (`A1`, `$B$2`, `aa10`) as absolute 1-based row and column.
pub(super) fn parse_a1_cell(text: &str) -> Option<(u32, u32)> {
    let bytes = text.trim().as_bytes();
    let mut pos = 0;
    if bytes.first() == Some(&b'$') {
        pos += 1;
    }
    let letters_start = pos;
    let mut col: u32 = 0;
    while pos < bytes.len() && bytes[pos].is_ascii_alphabetic() {
        col = col
            .checked_mul(26)?
            .checked_add(u32::from(bytes[pos].to_ascii_uppercase() - b'A') + 1)?;
        if col > MAX_EXCEL_COLUMN {
            return None;
        }
        pos += 1;
    }
    if pos == letters_start {
        return None;
    }
    if bytes.get(pos) == Some(&b'$') {
        pos += 1;
    }
    let digits_start = pos;
    let mut row: u32 = 0;
    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
        row = row
            .checked_mul(10)?
            .checked_add(u32::from(bytes[pos] - b'0'))?;
        if row > MAX_EXCEL_ROW {
            return None;
        }
        pos += 1;
    }
    if pos == digits_start || pos != bytes.len() || row == 0 {
        return None;
    }
    Some((row, col))
}

/// One A1 rectangle (`C5`, `A1:B2`, `$B$2:$A$1`) as normalized absolute bounds: top row, left
/// column, bottom row, right column.
fn parse_a1_range(text: &str) -> Option<(u32, u32, u32, u32)> {
    let text = text.trim();
    let ((r1, c1), (r2, c2)) = match text.split_once(':') {
        Some((start, end)) => (parse_a1_cell(start)?, parse_a1_cell(end)?),
        None => {
            let cell = parse_a1_cell(text)?;
            (cell, cell)
        }
    };
    Some((r1.min(r2), c1.min(c2), r1.max(r2), c1.max(c2)))
}

/// How many cells a rectangle covers.
pub(super) fn range_cells(bounds: (u32, u32, u32, u32)) -> u64 {
    let rows = u64::from(bounds.2 - bounds.0) + 1;
    let cols = u64::from(bounds.3 - bounds.1) + 1;
    rows * cols
}

/// A rectangle's A1 address: one cell when it is 1×1, otherwise `A1:B2`.
pub(super) fn range_address(bounds: (u32, u32, u32, u32)) -> String {
    let start = cell_address(bounds.0, bounds.1);
    if bounds.0 == bounds.2 && bounds.1 == bounds.3 {
        start
    } else {
        format!("{start}:{}", cell_address(bounds.2, bounds.3))
    }
}

fn valid_ref_digest(part: &str) -> Option<String> {
    (part.len() == 40 && part.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| part.to_owned())
}

fn valid_ref_sheet(part: &str) -> Option<String> {
    (!part.is_empty()).then(|| part.to_owned())
}

fn valid_bounds(parts: &[&str]) -> Option<(u32, u32, u32, u32)> {
    let [top, left, bottom, right] = parts else {
        return None;
    };
    let bounds = (
        top.parse().ok()?,
        left.parse().ok()?,
        bottom.parse().ok()?,
        right.parse().ok()?,
    );
    (bounds.0 >= 1
        && bounds.1 >= 1
        && bounds.0 <= bounds.2
        && bounds.1 <= bounds.3
        && bounds.2 <= MAX_EXCEL_ROW
        && bounds.3 <= MAX_EXCEL_COLUMN
        && range_cells(bounds) <= MAX_EXCEL_RANGE_CELLS as u64)
        .then_some(bounds)
}

/// Parse a ref this reader issued: a cell ref, a range descriptor ref, or a range cell ref. The
/// range marker must be present for range forms, and a plain cell ref may not name the range
/// target, so a plain cell cannot claim a rectangle it was not issued inside.
pub(super) fn parse_ref(reference: &str) -> Option<ParsedRef> {
    let parts: Vec<&str> = reference.split(':').collect();
    if parts.first() != Some(&"excel") {
        return None;
    }
    if parts.get(2) == Some(&"range") {
        let digest = valid_ref_digest(parts.get(1)?)?;
        let target = ExcelTarget::parse(parts.get(3)?)?;
        let sheet = valid_ref_sheet(parts.get(4)?)?;
        match parts.len() {
            9 => {
                let bounds = valid_bounds(&parts[5..9])?;
                Some(ParsedRef::Range {
                    digest,
                    target,
                    sheet,
                    bounds,
                })
            }
            11 => {
                let bounds = valid_bounds(&parts[5..9])?;
                let row: u32 = parts[9].parse().ok()?;
                let col: u32 = parts[10].parse().ok()?;
                if row < bounds.0 || row > bounds.2 || col < bounds.1 || col > bounds.3 {
                    return None;
                }
                Some(ParsedRef::RangeCell {
                    digest,
                    target,
                    sheet,
                    bounds,
                    row,
                    col,
                })
            }
            _ => None,
        }
    } else {
        if parts.len() != 6 {
            return None;
        }
        let digest = valid_ref_digest(parts[1])?;
        let target = ExcelTarget::parse(parts[2])?;
        if target == ExcelTarget::Range {
            return None;
        }
        let sheet = valid_ref_sheet(parts[3])?;
        let row: u32 = parts[4].parse().ok()?;
        let col: u32 = parts[5].parse().ok()?;
        if row == 0 || col == 0 || row > MAX_EXCEL_ROW || col > MAX_EXCEL_COLUMN {
            return None;
        }
        Some(ParsedRef::Cell {
            digest,
            target,
            sheet,
            row,
            col,
        })
    }
}

fn parse_cursor(cursor: &str) -> Option<ParsedCursor> {
    let parts: Vec<&str> = cursor.split(':').collect();
    if parts.first() != Some(&"excel") {
        return None;
    }
    if parts.get(1) == Some(&"range") {
        if parts.len() != 10 {
            return None;
        }
        let target = ExcelTarget::parse(parts[2])?;
        let sheet = valid_ref_sheet(parts[3])?;
        let bounds = valid_bounds(&parts[4..8])?;
        let row: u32 = parts[8].parse().ok()?;
        let col: u32 = parts[9].parse().ok()?;
        if row < bounds.0 || row > bounds.2 || col < bounds.1 || col > bounds.3 {
            return None;
        }
        Some(ParsedCursor::Range {
            target,
            sheet,
            bounds,
            row,
            col,
        })
    } else {
        if parts.len() != 5 {
            return None;
        }
        let target = ExcelTarget::parse(parts[1])?;
        if target == ExcelTarget::Range {
            return None;
        }
        let sheet = valid_ref_sheet(parts[2])?;
        let row: u32 = parts[3].parse().ok()?;
        let col: u32 = parts[4].parse().ok()?;
        if row == 0 || col == 0 || row > MAX_EXCEL_ROW || col > MAX_EXCEL_COLUMN {
            return None;
        }
        Some(ParsedCursor::Cell {
            target,
            sheet,
            row,
            col,
        })
    }
}

/// `sha1:` of the workbook, sheet, bounds and the rectangle's non-empty cells, so a range fill
/// refuses a rectangle whose content changed or whose bounds moved.
pub(super) fn range_hash(
    document_id: &str,
    sheet: &str,
    bounds: (u32, u32, u32, u32),
    cells: &[ExcelCellSnapshot],
) -> String {
    let mut hasher = Sha1::new();
    for part in [document_id, sheet] {
        hasher.update(part.as_bytes());
        hasher.update([0]);
    }
    for bound in [bounds.0, bounds.1, bounds.2, bounds.3] {
        hasher.update(bound.to_le_bytes());
    }
    let mut non_empty: Vec<&ExcelCellSnapshot> =
        cells.iter().filter(|cell| cell.occupied).collect();
    non_empty.sort_by_key(|cell| (cell.row, cell.col));
    for cell in non_empty {
        hasher.update(cell.row.to_le_bytes());
        hasher.update(cell.col.to_le_bytes());
        hasher.update(cell.text.as_bytes());
        hasher.update([0]);
    }
    format!("sha1:{:x}", hasher.finalize())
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

/// Walk one target row-major from `from` (its top-left when absent), collecting occupied cells
/// up to the node and scan caps, and report where the next page starts. `read_cell` returns
/// `None` for an empty cell and `Some(text)` for an occupied one, even when the displayed text
/// is empty (a formula returning `""` or a value hidden by a number format). An empty cell is
/// skipped but still counts against the scan cap, so a sparse region never costs a COM call per
/// empty cell in the whole sheet.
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
        if let Some(text) = read_cell(row, col)? {
            cells.push(ExcelCellSnapshot {
                row,
                col,
                text,
                occupied: true,
            });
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
        ExcelFillRoundTrip, ExcelRangeFillReceipt, ExcelRegionFill, ExcelRoundTrip,
        ExcelUndoReceipt,
    };
    use super::*;
    use crate::adapters::live::WritePermit;
    use crate::readers::ReaderApp;

    /// The target, range and start each backend read was asked for.
    type ReadLog = Vec<(
        ExcelTarget,
        Option<(u32, u32, u32, u32)>,
        Option<(u32, u32)>,
    )>;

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
            range: Option<(u32, u32, u32, u32)>,
            from: Option<(u32, u32)>,
            _: Option<Instant>,
            _: &Cancel,
        ) -> Result<Option<ExcelContentSnapshot>, Issue> {
            self.reads.lock().unwrap().push((target, range, from));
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
                    occupied: true,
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
            None,
            reference,
            cursor,
            None,
            &Cancel::default(),
        )
    }

    fn read_range(
        reader: &ExcelContentReader,
        range: &str,
        reference: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<ExcelContentRead, Issue> {
        reader.read(
            &context(),
            None,
            Some(range),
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
        assert_eq!(
            result.nodes.len(),
            2,
            "cells plus no descriptor: the target paged before it was scanned whole"
        );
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
            vec![(ExcelTarget::Selection, None, None)],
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
                (ExcelTarget::Selection, None, None),
                (ExcelTarget::Selection, None, Some((3, 1)))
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
                (ExcelTarget::Selection, None, None),
                (ExcelTarget::Selection, None, Some((1, 1)))
            ]
        );
    }

    #[test]
    fn a_cell_ref_reread_returns_only_its_cell_and_empty_once_cleared() {
        let bounds = (1, 1, 2, 1);
        let backend = FakeExcel::new(vec![
            Some(snapshot(&[(1, 1, "a"), (2, 1, "b")], None, bounds)),
            Some(snapshot(&[(1, 1, "a"), (2, 1, "b")], None, bounds)),
            Some(snapshot(&[(2, 1, "b")], None, bounds)),
        ]);
        let reader = ExcelContentReader::with_backend(backend);
        let first = cells(read(&reader, None, None, None).unwrap());
        let a1 = first
            .nodes
            .iter()
            .find(|node| node.version.target_anchor.0 == "Data!A1")
            .expect("A1 node");
        let reread = cells(read(&reader, None, Some(&a1.reference.0), None).unwrap());
        assert_eq!(reread.nodes.len(), 1);
        assert_eq!(reread.nodes[0].reference.0, a1.reference.0);
        let cleared = read(&reader, None, Some(&a1.reference.0), None).unwrap();
        assert!(
            matches!(cleared, ExcelContentRead::Empty),
            "a cleared cell ref reads Empty, not the next occupied cell: {cleared:?}"
        );
    }

    #[test]
    fn a_range_cell_ref_reread_returns_empty_once_its_cell_is_cleared() {
        let bounds = (1, 1, 1, 3);
        let backend = FakeExcel::new(vec![
            Some(range_snapshot(
                &[(1, 1, "a"), (1, 2, "b")],
                None,
                bounds,
                true,
            )),
            Some(range_snapshot(&[(1, 2, "b")], None, bounds, true)),
        ]);
        let reader = ExcelContentReader::with_backend(backend);
        let first = cells(read_range(&reader, "A1:C1", None, None).unwrap());
        let reference = excel_range_cell_ref(
            r"C:\docs\book.xlsx",
            ExcelTarget::Range,
            "Data",
            bounds,
            1,
            1,
        );
        let a1 = first
            .nodes
            .iter()
            .find(|node| node.reference.0 == reference)
            .expect("A1 node");
        let cleared = read_range(&reader, "A1:C1", Some(&a1.reference.0), None).unwrap();
        assert!(
            matches!(cleared, ExcelContentRead::Empty),
            "a cleared range cell ref reads Empty, not the next occupied cell: {cleared:?}"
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
            (1, 1, 11, 10),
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
    fn an_empty_small_target_returns_an_empty_range_descriptor() {
        let reader = ExcelContentReader::with_backend(FakeExcel::new(vec![Some(snapshot(
            &[],
            None,
            (2, 3, 3, 4),
        ))]));
        let result = cells(read(&reader, None, None, None).unwrap());
        assert_eq!(result.nodes.len(), 1);
        let node = &result.nodes[0];
        assert_eq!(node.kind, ContentKind::Range);
        assert_eq!(node.text, None);
        assert_eq!(
            node.actions,
            vec![ContentAction::Read, ContentAction::Replace],
            "an empty writable rectangle can be filled"
        );
        assert_eq!(node.version.target_anchor.0, "Data!C2:D3");
        assert_eq!(
            node.reference.0,
            excel_range_ref(
                r"C:\docs\book.xlsx",
                ExcelTarget::Selection,
                "Data",
                (2, 3, 3, 4)
            )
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
            .read(&context, None, None, None, None, None, &Cancel::default())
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
        let Some(ParsedRef::Cell {
            digest,
            target,
            sheet,
            row,
            col,
        }) = parse_ref(&reference)
        else {
            panic!("a cell ref must parse as a cell");
        };
        assert_eq!(digest, digest_of("book"));
        assert_eq!(target, ExcelTarget::Region);
        assert_eq!(sheet, "Sales 2026");
        assert_eq!((row, col), (12, 30));

        let range = excel_range_ref("book", ExcelTarget::Range, "Data", (2, 3, 4, 5));
        let Some(ParsedRef::Range {
            digest,
            target,
            sheet,
            bounds,
        }) = parse_ref(&range)
        else {
            panic!("a range ref must parse as a range");
        };
        assert_eq!(digest, digest_of("book"));
        assert_eq!(target, ExcelTarget::Range);
        assert_eq!(sheet, "Data");
        assert_eq!(bounds, (2, 3, 4, 5));

        let cell = excel_range_cell_ref("book", ExcelTarget::Range, "Data", (2, 3, 4, 5), 3, 4);
        let Some(ParsedRef::RangeCell {
            target,
            bounds,
            row,
            col,
            ..
        }) = parse_ref(&cell)
        else {
            panic!("a range cell ref must parse as a range cell");
        };
        assert_eq!(target, ExcelTarget::Range);
        assert_eq!(bounds, (2, 3, 4, 5));
        assert_eq!((row, col), (3, 4));

        let cursor = excel_cursor(ExcelTarget::Selection, "Data", 3, 4);
        let Some(ParsedCursor::Cell {
            target,
            sheet,
            row,
            col,
        }) = parse_cursor(&cursor)
        else {
            panic!("a cell cursor must parse as a cell");
        };
        assert_eq!(
            (target, sheet.as_str(), row, col),
            (ExcelTarget::Selection, "Data", 3, 4)
        );

        let range_cursor = excel_range_cursor(ExcelTarget::Range, "Data", (2, 3, 4, 5), 3, 4);
        let Some(ParsedCursor::Range {
            target,
            bounds,
            row,
            col,
            ..
        }) = parse_cursor(&range_cursor)
        else {
            panic!("a range cursor must parse as a range");
        };
        assert_eq!(target, ExcelTarget::Range);
        assert_eq!(bounds, (2, 3, 4, 5));
        assert_eq!((row, col), (3, 4));

        assert_eq!(parse_cursor("excel:selection::1:1"), None);
        assert_eq!(parse_ref("excel:nothex:selection:Data:1:1"), None);
        // A plain cell ref may not name the range target or embed a rectangle.
        assert_eq!(
            parse_ref(&format!("excel:{}:range:Data:1:1", digest_of("book"))),
            None
        );
        // A range cell outside its rectangle is malformed.
        assert_eq!(
            parse_ref(&format!(
                "excel:{}:range:range:Data:2:3:4:5:9:9",
                digest_of("book")
            )),
            None
        );
        // A range ref or cursor may not carry more cells than the range cap.
        assert_eq!(
            parse_ref(&format!(
                "excel:{}:range:range:Data:1:1:1:200",
                digest_of("book")
            )),
            None
        );
        assert_eq!(parse_cursor("excel:range:range:Data:1:1:1:200:1:1"), None);
    }

    /// The edit backend records what the content channel handed it and answers with a prepared
    /// outcome, so the mapping and the pre-write checks are tested without COM.
    struct FakeEdit {
        outcome: ExcelEditOutcome,
        trip: Option<ExcelRoundTrip>,
        fill: Option<ExcelFillRoundTrip>,
        range_outcome: ExcelRangeFillOutcome,
        edits: Mutex<Vec<ExcelEdit>>,
    }

    impl FakeEdit {
        fn new(outcome: ExcelEditOutcome) -> Arc<Self> {
            Arc::new(Self {
                outcome,
                trip: None,
                fill: None,
                range_outcome: ExcelRangeFillOutcome::Refused(ExcelEditRefusal::new(
                    ExcelEditReason::NotExcel,
                )),
                edits: Mutex::new(Vec::new()),
            })
        }

        fn with_trip(outcome: ExcelEditOutcome, trip: ExcelRoundTrip) -> Arc<Self> {
            Arc::new(Self {
                outcome,
                trip: Some(trip),
                fill: None,
                range_outcome: ExcelRangeFillOutcome::Refused(ExcelEditRefusal::new(
                    ExcelEditReason::NotExcel,
                )),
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
                range_outcome: ExcelRangeFillOutcome::Refused(ExcelEditRefusal::new(
                    ExcelEditReason::NotExcel,
                )),
                edits: Mutex::new(Vec::new()),
            })
        }

        fn with_range(outcome: ExcelRangeFillOutcome) -> Arc<Self> {
            Arc::new(Self {
                outcome: ExcelEditOutcome::Refused(ExcelEditRefusal::new(
                    ExcelEditReason::NotExcel,
                )),
                trip: None,
                fill: None,
                range_outcome: outcome,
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

        fn fill_range(
            &self,
            fill: ExcelRangeFill,
            _: Option<Instant>,
            _: &Cancel,
            _: WritePermit,
        ) -> Result<ExcelRangeFillOutcome, Issue> {
            self.edits.lock().unwrap().push(ExcelEdit {
                document_id: fill.document_id,
                target: ExcelTarget::Range,
                sheet: fill.sheet,
                row: fill.bounds.0,
                col: fill.bounds.1,
                bounds: fill.bounds,
                expected_hash: fill.expected_hash,
                replacement: fill.replacement,
                user_initiated: fill.user_initiated,
            });
            Ok(self.range_outcome.clone())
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
                None,
                Some(&a1.reference.0),
                None,
                None,
                &Cancel::default(),
            )
            .unwrap();
        assert_eq!(
            cells(validation).nodes.len(),
            1,
            "the referenced cell is the only node a ref read returns"
        );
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
    fn a_safe_formula_reaches_the_editor_as_an_entry() {
        let snap = snapshot(&[(1, 1, "alpha")], None, (1, 1, 1, 1));
        let (reader, _, node) = primed(vec![Some(snap.clone()), Some(snap)]);
        let edit_backend = FakeEdit::new(ExcelEditOutcome::Applied(edit_receipt(Some(
            "sha1:written",
        ))));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        let ExcelContentApply::Applied(_) =
            apply(&reader, &editor, &edit_for(&node, "=SUM(B1:B2)"))
        else {
            panic!("an arithmetic formula is accepted, not refused");
        };
        assert_eq!(edit_backend.edits().len(), 1);
    }

    #[test]
    fn a_formula_referring_to_the_edited_cell_is_refused_before_the_backend() {
        let snap = snapshot(&[(1, 1, "alpha")], None, (1, 1, 1, 1));
        let (reader, _, node) = primed(vec![Some(snap.clone()), Some(snap)]);
        let edit_backend = FakeEdit::new(ExcelEditOutcome::Applied(edit_receipt(Some(
            "sha1:written",
        ))));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        assert_eq!(
            apply(&reader, &editor, &edit_for(&node, "=SUM(A1:A2)")),
            ExcelContentApply::NotDone(ExcelEditReason::CircularReference)
        );
        assert!(edit_backend.edits().is_empty());
    }

    #[test]
    fn check_refuses_a_doomed_cell_value_before_any_read() {
        let snap = snapshot(&[(1, 1, "alpha")], None, (1, 1, 1, 1));
        let backend = FakeExcel::new(vec![Some(snap)]);
        let reader = ExcelContentReader::with_backend(backend.clone());
        let page = cells(read(&reader, None, None, None).unwrap());
        let node = page.nodes[0].clone();
        let reads = backend.reads().len();
        assert_eq!(
            reader
                .check(
                    &context(),
                    &edit_for(&node, "=TODAY()"),
                    None,
                    &Cancel::default()
                )
                .unwrap(),
            Some(ExcelContentApply::NotDone(
                ExcelEditReason::UnsupportedFormula
            ))
        );
        assert_eq!(
            reader
                .check(
                    &context(),
                    &edit_for(&node, "=SUM(A1:A2)"),
                    None,
                    &Cancel::default()
                )
                .unwrap(),
            Some(ExcelContentApply::NotDone(
                ExcelEditReason::CircularReference
            ))
        );
        assert_eq!(
            backend.reads().len(),
            reads,
            "pre-flight refuses before the validation read"
        );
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

    fn range_snapshot(
        cells: &[(u32, u32, &str)],
        next: Option<(u32, u32)>,
        bounds: (u32, u32, u32, u32),
        writable: bool,
    ) -> ExcelContentSnapshot {
        let mut snap = snapshot(cells, next, bounds);
        snap.target = ExcelTarget::Range;
        snap.writable = writable;
        snap
    }

    fn range_fill_receipt(
        bounds: (u32, u32, u32, u32),
        hash: Option<&str>,
    ) -> ExcelRangeFillReceipt {
        ExcelRangeFillReceipt {
            document_id: r"C:\docs\book.xlsx".into(),
            sheet: "Data".into(),
            bounds,
            cells: 4,
            hash: hash.map(Into::into),
            verified: hash.is_some(),
            changed: hash.is_some(),
            undo_record_closed: hash.is_some(),
            effects: ExcelEditEffects {
                focus_changed: false,
            },
        }
    }

    #[test]
    fn a1_parsing_accepts_absolute_multi_letter_and_normalizes_rectangles() {
        assert_eq!(parse_a1_cell("A1"), Some((1, 1)));
        assert_eq!(parse_a1_cell("$aa$10"), Some((10, 27)));
        assert_eq!(parse_a1_cell("XFD1048576"), Some((1_048_576, 16_384)));
        for bad in ["", "A", "0", "A0", "1A", "A1048577", "XFE1", "A1:B2", "A1B"] {
            assert_eq!(parse_a1_cell(bad), None, "{bad:?}");
        }
        assert_eq!(parse_a1_range("C5"), Some((5, 3, 5, 3)));
        assert_eq!(parse_a1_range(" B2 : A1 "), Some((1, 1, 2, 2)));
        assert_eq!(parse_a1_range("A1:B2:C3"), None);
        assert_eq!(parse_a1_range(""), None);
        assert_eq!(range_address((1, 1, 1, 1)), "A1");
        assert_eq!(range_address((1, 1, 2, 2)), "A1:B2");
        assert_eq!(range_cells((1, 1, 5, 20)), 100);
    }

    #[test]
    fn a_range_read_returns_its_cells_and_a_descriptor() {
        let backend = FakeExcel::new(vec![Some(range_snapshot(
            &[(2, 3, "a"), (3, 4, "b")],
            None,
            (2, 3, 3, 4),
            true,
        ))]);
        let reader = ExcelContentReader::with_backend(backend.clone());
        let result = cells(read_range(&reader, "C2:D3", None, None).unwrap());
        assert_eq!(
            backend.reads(),
            vec![(ExcelTarget::Range, Some((2, 3, 3, 4)), None)]
        );
        assert_eq!(result.nodes.len(), 3);
        let first = &result.nodes[0];
        assert_eq!(first.kind, ContentKind::Cell);
        assert_eq!(
            first.reference.0,
            excel_range_cell_ref(
                r"C:\docs\book.xlsx",
                ExcelTarget::Range,
                "Data",
                (2, 3, 3, 4),
                2,
                3
            )
        );
        let descriptor = result.nodes.last().unwrap();
        assert_eq!(descriptor.kind, ContentKind::Range);
        assert_eq!(
            descriptor.text.as_deref(),
            Some("2 non-empty cell(s) in this range")
        );
        assert_eq!(
            descriptor.actions,
            vec![ContentAction::Read],
            "a rectangle with content is not replaced as a whole"
        );
        assert_eq!(descriptor.version.target_anchor.0, "Data!C2:D3");
        assert_eq!(
            descriptor.reference.0,
            excel_range_ref(
                r"C:\docs\book.xlsx",
                ExcelTarget::Range,
                "Data",
                (2, 3, 3, 4)
            )
        );
        assert_eq!(
            descriptor.version.target_hash.0,
            range_hash(
                r"C:\docs\book.xlsx",
                "Data",
                (2, 3, 3, 4),
                &[
                    ExcelCellSnapshot {
                        row: 2,
                        col: 3,
                        text: "a".into(),
                        occupied: true,
                    },
                    ExcelCellSnapshot {
                        row: 3,
                        col: 4,
                        text: "b".into(),
                        occupied: true,
                    },
                ]
            )
        );
    }

    #[test]
    fn a_range_read_pages_with_a_range_cursor_and_a_range_cell_ref_rereads() {
        let bounds = (1, 1, 1, 3);
        let backend = FakeExcel::new(vec![
            Some(range_snapshot(&[(1, 1, "a")], Some((1, 2)), bounds, true)),
            Some(range_snapshot(&[(1, 2, "b")], None, bounds, true)),
            Some(range_snapshot(&[(1, 1, "a")], None, bounds, true)),
        ]);
        let reader = ExcelContentReader::with_backend(backend.clone());
        let first = cells(read_range(&reader, "A1:C1", None, None).unwrap());
        assert_eq!(first.nodes.len(), 1, "no descriptor: the page paged");
        let cursor = first.cursor.unwrap();
        assert_eq!(
            cursor,
            excel_range_cursor(ExcelTarget::Range, "Data", bounds, 1, 2)
        );
        let second = cells(read_range(&reader, "A1:C1", None, Some(&cursor)).unwrap());
        assert_eq!(
            second.nodes.len(),
            1,
            "a continuation starts mid-range and adds no whole-range descriptor"
        );
        assert_eq!(second.nodes[0].kind, ContentKind::Cell);
        let reference = first.nodes[0].reference.0.clone();
        let third = cells(read_range(&reader, "A1:C1", Some(&reference), None).unwrap());
        assert_eq!(third.nodes[0].reference.0, reference);
        assert_eq!(
            backend.reads(),
            vec![
                (ExcelTarget::Range, Some(bounds), None),
                (ExcelTarget::Range, Some(bounds), Some((1, 2))),
                (ExcelTarget::Range, Some(bounds), Some((1, 1))),
            ]
        );
    }

    #[test]
    fn a_bad_or_oversized_range_is_refused_before_the_read() {
        let backend = FakeExcel::new(Vec::new());
        let reader = ExcelContentReader::with_backend(backend.clone());
        let issue = read_range(&reader, "notarange", None, None).unwrap_err();
        assert!(issue.message.contains("A1 notation"));
        let issue = read_range(&reader, "A1:Z9", None, None).unwrap_err();
        assert_eq!(issue.kind, IssueKind::OverBudget);
        assert!(issue.message.contains("at most 100 cells"));
        let issue = reader
            .read(
                &context(),
                Some(ExcelTarget::Selection),
                Some("A1:A2"),
                None,
                None,
                None,
                &Cancel::default(),
            )
            .unwrap_err();
        assert!(issue.message.contains("range target"));
        let issue = reader
            .read(
                &context(),
                Some(ExcelTarget::Range),
                None,
                None,
                None,
                None,
                &Cancel::default(),
            )
            .unwrap_err();
        assert!(issue.message.contains("needs a range"));
        assert!(backend.reads().is_empty());
    }

    #[test]
    fn a_selection_larger_than_the_range_cap_has_no_descriptor() {
        let reader = ExcelContentReader::with_backend(FakeExcel::new(vec![Some(snapshot(
            &[(1, 1, "a")],
            None,
            (1, 1, 1, 101),
        ))]));
        let result = cells(read(&reader, None, None, None).unwrap());
        assert_eq!(result.nodes.len(), 1);
        assert_eq!(result.nodes[0].kind, ContentKind::Cell);
    }

    #[test]
    fn an_empty_writable_range_fills_through_the_editor_and_maps_its_receipt() {
        let bounds = (1, 1, 2, 2);
        let snap = range_snapshot(&[], None, bounds, true);
        let backend = FakeExcel::new(vec![Some(snap.clone()), Some(snap)]);
        let reader = ExcelContentReader::with_backend(backend);
        let read = cells(read_range(&reader, "A1:B2", None, None).unwrap());
        assert_eq!(read.nodes.len(), 1);
        let descriptor = read.nodes[0].clone();
        assert_eq!(descriptor.kind, ContentKind::Range);
        assert_eq!(descriptor.text, None);
        assert_eq!(
            descriptor.actions,
            vec![ContentAction::Read, ContentAction::Replace]
        );
        let edit_backend = FakeEdit::with_range(ExcelRangeFillOutcome::Filled(range_fill_receipt(
            bounds,
            Some("sha1:filled"),
        )));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        let ExcelContentApply::Applied(applied) =
            apply(&reader, &editor, &edit_for(&descriptor, "=SUM(C1:C2)"))
        else {
            panic!("a prepared range fill must map to an applied answer");
        };
        assert_eq!(
            applied.reference,
            excel_range_ref(r"C:\docs\book.xlsx", ExcelTarget::Range, "Data", bounds)
        );
        assert_eq!(applied.anchor, "Data!A1:B2");
        assert_eq!((applied.row, applied.col), (1, 1));
        assert_eq!(applied.bounds, bounds);
        assert_eq!(applied.hash.as_deref(), Some("sha1:filled"));
        assert!(applied.verified && applied.undo_record_closed);
        let sent = edit_backend.edits();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].target, ExcelTarget::Range);
        assert_eq!(sent[0].replacement, "=SUM(C1:C2)");
        assert_eq!(sent[0].expected_hash, descriptor.version.target_hash.0);
    }

    #[test]
    fn a_circular_formula_range_fill_is_refused_before_the_backend() {
        let bounds = (1, 1, 2, 2);
        let snap = range_snapshot(&[], None, bounds, true);
        let backend = FakeExcel::new(vec![Some(snap.clone()), Some(snap)]);
        let reader = ExcelContentReader::with_backend(backend);
        let read = cells(read_range(&reader, "A1:B2", None, None).unwrap());
        let descriptor = read.nodes[0].clone();
        let edit_backend = FakeEdit::with_range(ExcelRangeFillOutcome::Filled(range_fill_receipt(
            bounds,
            Some("sha1:filled"),
        )));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        assert_eq!(
            apply(&reader, &editor, &edit_for(&descriptor, "=SUM(A1:A2)")),
            ExcelContentApply::NotDone(ExcelEditReason::CircularReference)
        );
        assert!(edit_backend.edits().is_empty());
    }

    #[test]
    fn check_refuses_a_doomed_range_fill_before_any_read() {
        let bounds = (1, 1, 2, 2);
        let snap = range_snapshot(&[], None, bounds, true);
        let backend = FakeExcel::new(vec![Some(snap)]);
        let reader = ExcelContentReader::with_backend(backend.clone());
        let read = cells(read_range(&reader, "A1:B2", None, None).unwrap());
        let descriptor = read.nodes[0].clone();
        let reads = backend.reads().len();
        assert_eq!(
            reader
                .check(
                    &context(),
                    &edit_for(&descriptor, "=SUM(A1:A2)"),
                    None,
                    &Cancel::default()
                )
                .unwrap(),
            Some(ExcelContentApply::NotDone(
                ExcelEditReason::CircularReference
            ))
        );
        assert_eq!(
            reader
                .check(
                    &context(),
                    &edit_for(&descriptor, "=TODAY()"),
                    None,
                    &Cancel::default()
                )
                .unwrap(),
            Some(ExcelContentApply::NotDone(
                ExcelEditReason::UnsupportedFormula
            ))
        );
        assert_eq!(
            backend.reads().len(),
            reads,
            "pre-flight refuses before the validation read"
        );
    }

    #[test]
    fn a_non_empty_range_descriptor_is_refused_with_its_own_refs() {
        let bounds = (1, 1, 2, 2);
        let snap = range_snapshot(&[(1, 1, "a")], None, bounds, true);
        let backend = FakeExcel::new(vec![Some(snap.clone()), Some(snap)]);
        let reader = ExcelContentReader::with_backend(backend);
        let read = cells(read_range(&reader, "A1:B2", None, None).unwrap());
        let descriptor = read.nodes.last().unwrap().clone();
        assert_eq!(descriptor.kind, ContentKind::Range);
        let edit_backend = FakeEdit::with_range(ExcelRangeFillOutcome::Filled(range_fill_receipt(
            bounds,
            Some("sha1:filled"),
        )));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        assert_eq!(
            apply(&reader, &editor, &edit_for(&descriptor, "x")),
            ExcelContentApply::NotDone(ExcelEditReason::RangeNotEmpty)
        );
        assert!(edit_backend.edits().is_empty());
    }

    #[test]
    fn a_stale_range_hash_is_refused_before_the_write() {
        let bounds = (1, 1, 2, 2);
        let snap = range_snapshot(&[], None, bounds, true);
        let backend = FakeExcel::new(vec![Some(snap.clone()), Some(snap)]);
        let reader = ExcelContentReader::with_backend(backend);
        let read = cells(read_range(&reader, "A1:B2", None, None).unwrap());
        let descriptor = read.nodes[0].clone();
        reader.issued_ranges.lock().unwrap()[0].hash = "sha1:stale".into();
        let edit_backend = FakeEdit::with_range(ExcelRangeFillOutcome::Filled(range_fill_receipt(
            bounds,
            Some("sha1:filled"),
        )));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        assert_eq!(
            apply(&reader, &editor, &edit_for(&descriptor, "x")),
            ExcelContentApply::NotDone(ExcelEditReason::TargetChanged)
        );
        assert!(edit_backend.edits().is_empty());
    }

    #[test]
    fn a_range_that_gained_content_or_moved_is_refused_before_the_write() {
        let bounds = (1, 1, 2, 2);
        let empty = range_snapshot(&[], None, bounds, true);
        let backend = FakeExcel::new(vec![
            Some(empty.clone()),
            Some(range_snapshot(&[(1, 1, "new")], None, bounds, true)),
        ]);
        let reader = ExcelContentReader::with_backend(backend);
        let read = cells(read_range(&reader, "A1:B2", None, None).unwrap());
        let descriptor = read.nodes[0].clone();
        let edit_backend = FakeEdit::with_range(ExcelRangeFillOutcome::Filled(range_fill_receipt(
            bounds,
            Some("sha1:filled"),
        )));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        assert_eq!(
            apply(&reader, &editor, &edit_for(&descriptor, "x")),
            ExcelContentApply::NotDone(ExcelEditReason::RangeNotEmpty)
        );
        assert!(edit_backend.edits().is_empty());

        let backend = FakeExcel::new(vec![
            Some(empty.clone()),
            Some(range_snapshot(&[], None, (1, 1, 2, 3), true)),
        ]);
        let reader = ExcelContentReader::with_backend(backend);
        let read = cells(read_range(&reader, "A1:B2", None, None).unwrap());
        let descriptor = read.nodes[0].clone();
        assert_eq!(
            apply(&reader, &editor, &edit_for(&descriptor, "x")),
            ExcelContentApply::NotDone(ExcelEditReason::TargetMoved)
        );
        assert!(edit_backend.edits().is_empty());
    }

    #[test]
    fn a_formula_blank_cell_counts_as_content_and_withholds_replace() {
        let bounds = (1, 1, 2, 2);
        let snap = range_snapshot(&[(1, 1, "")], None, bounds, true);
        let backend = FakeExcel::new(vec![Some(snap.clone()), Some(snap)]);
        let reader = ExcelContentReader::with_backend(backend);
        let read = cells(read_range(&reader, "A1:B2", None, None).unwrap());
        let cell = read
            .nodes
            .iter()
            .find(|node| node.kind == ContentKind::Cell)
            .expect("an occupied blank cell is still shown");
        assert_eq!(cell.text.as_deref(), Some(""));
        let descriptor = read.nodes.last().unwrap().clone();
        assert_eq!(descriptor.kind, ContentKind::Range);
        assert_eq!(
            descriptor.text.as_deref(),
            Some("1 non-empty cell(s) in this range")
        );
        assert_eq!(
            descriptor.actions,
            vec![ContentAction::Read],
            "content the display hides still withholds replace"
        );
        let edit_backend = FakeEdit::with_range(ExcelRangeFillOutcome::Filled(range_fill_receipt(
            bounds,
            Some("sha1:filled"),
        )));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        assert_eq!(
            apply(&reader, &editor, &edit_for(&descriptor, "x")),
            ExcelContentApply::NotDone(ExcelEditReason::RangeNotEmpty)
        );
        assert!(edit_backend.edits().is_empty());
    }

    #[test]
    fn a_range_descriptor_edit_after_a_sheet_switch_is_refused_as_moved() {
        let bounds = (1, 1, 2, 2);
        let empty = range_snapshot(&[], None, bounds, true);
        let mut other_sheet = empty.clone();
        other_sheet.sheet = "Other".into();
        let backend = FakeExcel::new(vec![Some(empty), Some(other_sheet)]);
        let reader = ExcelContentReader::with_backend(backend);
        let read = cells(read_range(&reader, "A1:B2", None, None).unwrap());
        let descriptor = read.nodes[0].clone();
        let edit_backend = FakeEdit::with_range(ExcelRangeFillOutcome::Filled(range_fill_receipt(
            bounds,
            Some("sha1:filled"),
        )));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        assert_eq!(
            apply(&reader, &editor, &edit_for(&descriptor, "x")),
            ExcelContentApply::NotDone(ExcelEditReason::TargetMoved)
        );
        assert!(edit_backend.edits().is_empty());
    }

    #[test]
    fn a_read_only_empty_range_is_refused_before_the_write() {
        let bounds = (1, 1, 2, 2);
        let snap = range_snapshot(&[], None, bounds, false);
        let backend = FakeExcel::new(vec![Some(snap.clone()), Some(snap)]);
        let reader = ExcelContentReader::with_backend(backend);
        let read = cells(read_range(&reader, "A1:B2", None, None).unwrap());
        let descriptor = read.nodes[0].clone();
        assert_eq!(descriptor.actions, vec![ContentAction::Read]);
        let edit_backend = FakeEdit::with_range(ExcelRangeFillOutcome::Filled(range_fill_receipt(
            bounds,
            Some("sha1:filled"),
        )));
        let editor = ExcelEditor::with_backend(edit_backend.clone());
        assert_eq!(
            apply(&reader, &editor, &edit_for(&descriptor, "x")),
            ExcelContentApply::NotDone(ExcelEditReason::ReadOnly)
        );
        assert!(edit_backend.edits().is_empty());
    }

    #[test]
    fn a_range_fill_round_trip_undo_is_refused_as_a_range_not_a_cell() {
        let bounds = (1, 1, 2, 2);
        let snap = range_snapshot(&[], None, bounds, true);
        let backend = FakeExcel::new(vec![Some(snap.clone()), Some(snap)]);
        let reader = ExcelContentReader::with_backend(backend);
        let descriptor = cells(read_range(&reader, "A1:B2", None, None).unwrap()).nodes[0].clone();
        let editor = ExcelEditor::with_backend(FakeEdit::new(ExcelEditOutcome::Refused(
            ExcelEditRefusal::new(ExcelEditReason::NotExcel),
        )));
        let issue = reader
            .apply_and_undo(
                &context(),
                &editor,
                &edit_for(&descriptor, "x"),
                None,
                &Cancel::default(),
            )
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Unsupported);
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
