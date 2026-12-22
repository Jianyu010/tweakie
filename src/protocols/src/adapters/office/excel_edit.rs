//! Excel's live edit channel (part of #554).
//!
//! One accepted cell edit is applied to the cell the read hashed, and nothing else: the cell is
//! re-read through `Range.Text`, the workbook identity, active sheet, target bounds and cell hash
//! are compared with the read, and the value is entered natively. A refusal is an outcome, not
//! an error: the caller falls back to a read and a suggestion.
//!
//! Excel has no `UndoRecord` equivalent to Word's, and a COM write is not added to Excel's undo
//! history at all: Undo takes back the last action the user took, so an automation write cannot
//! be restored with Ctrl+Z. Measured live (Windows 11, Microsoft 365): after `Range.Value2`,
//! `Application.Undo` fails with 0x800A03EC, the Undo command is disabled, and a focused Ctrl+Z
//! leaves the cell unchanged, while the same value typed by keyboard is undoable.
//!
//! The write therefore selects the cell and types the value, then commits it with Ctrl+Enter: a
//! native entry is one Excel edit and exactly one Ctrl+Z takes it back. Typing reaches the
//! foreground window, so the apply requires Excel in front with its sheet grid focused; a
//! user-granted write may bring Excel forward from Tweakie's own panel, and the user's selection
//! is restored afterwards. The live gate also fills one rectangle it read the same way — it
//! selects the stored address, Ctrl+Enter enters one value into every selected cell — and proves
//! one undo restores them all. The tool-facing apply writes one cell, or fills one read empty
//! range with one value the same way (#631). A value that starts with `=` is typed as a real
//! formula only when the whole formula stays inside the narrow arithmetic grammar of
//! [`super::excel_formula`]; every other formula-like value keeps the literal-text entry.
//!
//! The COM binding is Windows-only. Other platforms report `Unsupported` for a recognized Excel,
//! the same convention as the read.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use common::Cancel;
use contracts::{Issue, IssueKind};

use super::super::live::{WritePermit, fresh_guards, run_bounded_write};
use super::com::ComBackend;
use super::content::{MAX_EXCEL_CELL_CHARS, MAX_EXCEL_RANGE_CELLS};
use super::excel_formula::{enters_as_formula, formula_references, is_safe_formula};
use super::{OfficeApp, office_app};
use crate::readers::ReaderContext;

/// The longest a single live edit may wait for Excel before its worker asks to write. Once the
/// write has begun the caller waits longer (see
/// [`super::super::live::WRITE_SETTLE_TIMEOUT`]) rather than abandon a value that can still land.
pub const EXCEL_WRITE_TIMEOUT: Duration = Duration::from_millis(2_000);

/// The most cells one live region fill writes. The gate reads every cell back and again after
/// the undo, so a bounded region keeps the evidence cheap; the tool-facing apply writes one cell.
pub const MAX_EXCEL_FILL_CELLS: usize = 100;

/// An accepted replacement for one read cell. The hash and the bounds are the target: the write
/// happens only while the cell still hashes to `expected_hash` and its target still has
/// `bounds`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcelEdit {
    /// The workbook id the read reported.
    pub document_id: String,
    /// The target the cell was read under; a moved selection or used region is a refusal.
    pub target: super::ExcelTarget,
    pub sheet: String,
    /// Absolute 1-based cell position.
    pub row: u32,
    pub col: u32,
    /// The target's absolute 1-based bounds at read time.
    pub bounds: (u32, u32, u32, u32),
    /// The read's hash for the cell.
    pub expected_hash: String,
    /// The text that replaces the cell, at most [`MAX_EXCEL_CELL_CHARS`] characters.
    pub replacement: String,
    /// Whether the user's own action authorizes bringing Excel forward to type. A write the app
    /// started on its own must find Excel already in the foreground; a card's click may restore
    /// it, exactly as the confirmation of a typed node action does.
    pub user_initiated: bool,
}

/// Why an edit was not applied. Every reason falls back to a read and a suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExcelEditReason {
    /// The focused app is not Excel; no COM call was made.
    NotExcel,
    /// Excel is not running or has no open workbook.
    NoDocument,
    /// The active workbook is not the one the cell was read from.
    DocumentChanged,
    /// The workbook is read-only or protected, so no edit can land.
    ReadOnly,
    /// The selection or used region moved since the cell was read.
    TargetMoved,
    /// The cell's text or the target bounds changed since it was read.
    TargetChanged,
    /// The user is composing text with an input method.
    ImeComposing,
    /// Excel is not in the foreground (or could not be brought forward), so a typed value would
    /// land in another app.
    NotForeground,
    /// Excel is in the foreground, but its sheet grid does not hold the keyboard focus, so the
    /// keys would reach the ribbon or the formula bar instead of the cell.
    GridNotFocused,
    /// The cell carries a data-validation rule the adapter cannot test; committing a value that
    /// breaks it would raise a modal dialog.
    ValidatedCell,
    /// The system accepted none of the typed key events, or only a prefix (which was abandoned
    /// with Escape), so the cell keeps its text.
    InputNotAccepted,
    /// The value contains a line break or tab, which cannot be entered into one cell as typed
    /// text without changing what the commit means.
    UnsupportedText,
    /// The value is an `=` formula outside the arithmetic grammar, so it is refused rather than
    /// stored as text or evaluated with unrestricted Excel functions.
    UnsupportedFormula,
    /// The formula refers to the cell or range being written, directly or through another
    /// filled cell, which Excel rejects as a circular reference; entering it would raise a
    /// modal dialog.
    CircularReference,
    /// The range descriptor names a rectangle that holds non-empty cells, so filling it would
    /// overwrite them; its cells are edited by their own refs instead.
    RangeNotEmpty,
    /// An undo was asked for without a verified post-edit hash, so it could take back a user's
    /// later action instead of this one.
    UnverifiedUndo,
}

impl ExcelEditReason {
    pub fn message(self) -> &'static str {
        match self {
            Self::NotExcel => "the focused app is not Excel",
            Self::NoDocument => "Excel is not running or has no open workbook",
            Self::DocumentChanged => "the active Excel workbook changed since the cell was read",
            Self::ReadOnly => "the Excel workbook is read-only or protected; nothing was written",
            Self::TargetMoved => "the Excel selection or used region moved since the cell was read",
            Self::TargetChanged => "the cell or its target bounds changed since it was read",
            Self::ImeComposing => "the user is composing text with an input method",
            Self::NotForeground => {
                "Excel is not in the foreground; bring it to the front and retry, nothing was \
                 written"
            }
            Self::GridNotFocused => {
                "Excel is in front but a cell is not focused; click a cell and retry, nothing was \
                 written"
            }
            Self::ValidatedCell => {
                "the cell has a data-validation rule; Tweakie does not type into it, nothing was \
                 written"
            }
            Self::InputNotAccepted => {
                "the system accepted only part of the typed key events; the cell may have changed"
            }
            Self::UnsupportedText => {
                "the value contains a line break or tab, which a typed cell entry cannot hold; \
                 nothing was written"
            }
            Self::UnsupportedFormula => {
                "the formula uses more than cell references, numbers, arithmetic and the listed \
                 functions; nothing was written"
            }
            Self::CircularReference => {
                "the formula refers to the cell or range being written, which Excel rejects as a \
                 circular reference; nothing was written"
            }
            Self::RangeNotEmpty => {
                "the range holds non-empty cells; edit a cell by its own ref or read an empty \
                 range; nothing was written"
            }
            Self::UnverifiedUndo => {
                "the applied value could not be verified after the edit, so it was not undone"
            }
        }
    }
}

/// An edit refused by the gate. The reason says which re-check failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExcelEditRefusal {
    pub reason: ExcelEditReason,
}

impl ExcelEditRefusal {
    pub(crate) fn new(reason: ExcelEditReason) -> Self {
        Self { reason }
    }

    pub fn message(&self) -> &'static str {
        self.reason.message()
    }
}

/// What the edit did to the app around it. The foreground app is measured before and after the
/// write; a user-granted apply may bring Excel forward and leaves it there for the user to see
/// the value. The live selection is a cell range, not the character offsets the shared effect
/// fields carry, so it is reported as unobserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExcelEditEffects {
    pub focus_changed: bool,
}

/// One applied edit. `hash` is the hash of what the cell holds now (`None` when Excel could not
/// be read back). `verified` says the read-back hashed to the replacement itself, not merely to
/// whatever landed; a value Excel reformats (a number, a date) is applied but not verified.
/// `undo_record_closed` says the value was entered as one native edit and the read-back proved
/// the cell changed, so one Ctrl+Z takes it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcelEditReceipt {
    pub document_id: String,
    pub target: super::ExcelTarget,
    pub sheet: String,
    pub row: u32,
    pub col: u32,
    pub bounds: (u32, u32, u32, u32),
    pub hash: Option<String>,
    pub verified: bool,
    pub undo_record_closed: bool,
    pub effects: ExcelEditEffects,
}

/// What one edit attempt found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExcelEditOutcome {
    Applied(ExcelEditReceipt),
    Refused(ExcelEditRefusal),
}

/// The immediate undo of an applied edit. `applied_hash` is the post-edit hash; the undo refuses
/// to run if the cell changed after the write. Excel has no per-record undo, so this request is
/// only used inside one round trip, before control returns to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcelUndo {
    pub document_id: String,
    pub sheet: String,
    pub row: u32,
    pub col: u32,
    pub bounds: (u32, u32, u32, u32),
    pub expected_hash: String,
    pub applied_hash: Option<String>,
}

impl ExcelUndo {
    /// The undo for `edit` whose receipt is `receipt`: one `Application.Undo` must restore the
    /// cell's `expected_hash`.
    pub fn for_edit(edit: &ExcelEdit, receipt: &ExcelEditReceipt) -> Self {
        Self {
            document_id: edit.document_id.clone(),
            sheet: edit.sheet.clone(),
            row: edit.row,
            col: edit.col,
            bounds: edit.bounds,
            expected_hash: edit.expected_hash.clone(),
            applied_hash: receipt.hash.clone(),
        }
    }
}

/// What one undo found. `restored` says the cell's pre-read hash came back after one undo;
/// `pre_state_verified` says the post-edit hash still matched before the undo ran. `hash` is
/// `None` when the cell could not be read back, so restore cannot be claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcelUndoReceipt {
    pub restored: bool,
    pub pre_state_verified: bool,
    pub hash: Option<String>,
    pub effects: ExcelEditEffects,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExcelUndoOutcome {
    Undone(ExcelUndoReceipt),
    Refused(ExcelEditRefusal),
}

/// One apply followed immediately by one undo, in the same worker and COM session.
#[derive(Debug, Clone, PartialEq)]
pub struct ExcelRoundTrip {
    pub edit: ExcelEditOutcome,
    /// `None` when the edit was refused, could not be verified, or did not change the cell: in
    /// each case nothing proves the undo would take back this write rather than an older action.
    pub undo: Option<ExcelUndoOutcome>,
    pub undo_issue: Option<Issue>,
    pub edit_time: Duration,
    pub undo_time: Duration,
}

/// One scalar entered into every cell of a rectangle by one typed commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcelRegionFill {
    /// The workbook id the selection read reported.
    pub document_id: String,
    pub sheet: String,
    pub bounds: (u32, u32, u32, u32),
    pub value: String,
    /// Whether the user's own action authorizes bringing Excel forward, as for [`ExcelEdit`].
    pub user_initiated: bool,
}

/// One region fill and its one undo. `changed` says at least one cell held different text after
/// the write; `undone` says one `Application.Undo` ran; `restored` says every cell hashed back to
/// its pre-write text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcelFillReceipt {
    pub document_id: String,
    pub sheet: String,
    pub bounds: (u32, u32, u32, u32),
    pub cells: usize,
    pub verified: bool,
    pub changed: bool,
    pub undone: bool,
    pub restored: bool,
    pub pre_state_verified: bool,
    pub effects: ExcelEditEffects,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExcelFillOutcome {
    Filled(ExcelFillReceipt),
    Refused(ExcelEditRefusal),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExcelFillRoundTrip {
    pub fill: ExcelFillOutcome,
    pub undo_issue: Option<Issue>,
    pub fill_time: Duration,
    pub undo_time: Duration,
}

/// One value entered into every cell of an empty rectangle a read named (#631). The range hash
/// and bounds are the target: the write happens only while every cell is still empty and the
/// rectangle still hashes to `expected_hash`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcelRangeFill {
    /// The workbook id the read reported.
    pub document_id: String,
    pub sheet: String,
    /// The range's absolute 1-based bounds: top row, left column, bottom row, right column.
    pub bounds: (u32, u32, u32, u32),
    /// The read's hash for the rectangle.
    pub expected_hash: String,
    /// The value entered into every cell, at most [`MAX_EXCEL_CELL_CHARS`] characters.
    pub replacement: String,
    /// Whether the user's own action authorizes bringing Excel forward, as for [`ExcelEdit`].
    pub user_initiated: bool,
}

/// One range fill. `hash` is the hash of what the rectangle holds now (`None` when Excel could
/// not be read back); `verified` says every cell read back as the replacement (or, for an `=`
/// formula, every cell reports a formula and the top-left one is the proposed formula);
/// `changed` says the rectangle holds different content than before; `undo_record_closed` says
/// the fill was one native entry and changed something, so one Ctrl+Z takes it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcelRangeFillReceipt {
    pub document_id: String,
    pub sheet: String,
    pub bounds: (u32, u32, u32, u32),
    pub cells: usize,
    pub hash: Option<String>,
    pub verified: bool,
    pub changed: bool,
    pub undo_record_closed: bool,
    pub effects: ExcelEditEffects,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExcelRangeFillOutcome {
    Filled(ExcelRangeFillReceipt),
    Refused(ExcelEditRefusal),
}

/// The platform write behind [`ExcelEditor`]. A refusal is a normal answer; an [`Issue`] is a COM
/// failure. COM objects never cross the worker boundary.
pub(crate) trait ExcelEditBackend: Send + Sync {
    fn apply(
        &self,
        edit: ExcelEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
        permit: WritePermit,
    ) -> Result<ExcelEditOutcome, Issue>;

    fn apply_and_undo(
        &self,
        edit: ExcelEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
        permit: WritePermit,
    ) -> Result<ExcelRoundTrip, Issue>;

    fn fill_and_undo(
        &self,
        fill: ExcelRegionFill,
        deadline: Option<Instant>,
        cancel: &Cancel,
        permit: WritePermit,
    ) -> Result<ExcelFillRoundTrip, Issue>;

    fn fill_range(
        &self,
        fill: ExcelRangeFill,
        deadline: Option<Instant>,
        cancel: &Cancel,
        permit: WritePermit,
    ) -> Result<ExcelRangeFillOutcome, Issue>;
}

/// The only live Excel write channel. Each call runs on a bounded STA worker; a worker that has
/// not asked to write is abandoned after [`EXCEL_WRITE_TIMEOUT`] and gates the next call until it
/// returns. A worker that has asked is answered and waited for, so a reported failure never
/// overlaps a write that may still land.
pub struct ExcelEditor {
    backend: Arc<dyn ExcelEditBackend>,
    busy: Arc<AtomicBool>,
}

impl ExcelEditor {
    pub fn new() -> Self {
        Self {
            backend: Arc::new(ComBackend),
            busy: fresh_guards::<1>().into_iter().next().expect("one guard"),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_backend(backend: Arc<dyn ExcelEditBackend>) -> Self {
        Self {
            backend,
            busy: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Applies an accepted edit, or refuses it when the target no longer matches.
    pub fn apply(
        &self,
        context: &ReaderContext,
        edit: &ExcelEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<ExcelEditOutcome, Issue> {
        if let Some(refusal) = self.refuse(context, edit)? {
            return Ok(ExcelEditOutcome::Refused(refusal));
        }
        let backend = Arc::clone(&self.backend);
        let edit = edit.clone();
        run_bounded_write(
            Arc::clone(&self.busy),
            "Excel",
            "edit",
            EXCEL_WRITE_TIMEOUT,
            deadline,
            cancel,
            "tweakie-excel-edit",
            move |limit, worker_cancel, permit| backend.apply(edit, limit, &worker_cancel, permit),
        )
    }

    /// Applies an accepted edit and immediately undoes it, proving the cell came back. The pair
    /// is the only safe programmatic undo: Excel cannot target one action once a newer action
    /// exists, so a delayed undo could take back the user's own edit.
    pub fn apply_and_undo(
        &self,
        context: &ReaderContext,
        edit: &ExcelEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<ExcelRoundTrip, Issue> {
        if let Some(refusal) = self.refuse(context, edit)? {
            return Ok(ExcelRoundTrip {
                edit: ExcelEditOutcome::Refused(refusal),
                undo: None,
                undo_issue: None,
                edit_time: Duration::ZERO,
                undo_time: Duration::ZERO,
            });
        }
        let backend = Arc::clone(&self.backend);
        let edit = edit.clone();
        run_bounded_write(
            Arc::clone(&self.busy),
            "Excel",
            "edit",
            EXCEL_WRITE_TIMEOUT,
            deadline,
            cancel,
            "tweakie-excel-edit",
            move |limit, worker_cancel, permit| {
                backend.apply_and_undo(edit, limit, &worker_cancel, permit)
            },
        )
    }

    /// Fills a user-selected rectangle by typing one scalar into it and committing once, then
    /// proves one undo restores every cell. Used by the live gate to size the one-undo claim.
    pub fn fill_and_undo(
        &self,
        context: &ReaderContext,
        fill: &ExcelRegionFill,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<ExcelFillRoundTrip, Issue> {
        if office_app(context) != Some(OfficeApp::Excel) {
            return Ok(ExcelFillRoundTrip {
                fill: ExcelFillOutcome::Refused(ExcelEditRefusal::new(ExcelEditReason::NotExcel)),
                undo_issue: None,
                fill_time: Duration::ZERO,
                undo_time: Duration::ZERO,
            });
        }
        if let Some(refusal) = check_literal(&fill.value)? {
            return Ok(ExcelFillRoundTrip {
                fill: ExcelFillOutcome::Refused(refusal),
                undo_issue: None,
                fill_time: Duration::ZERO,
                undo_time: Duration::ZERO,
            });
        }
        let (top, left, bottom, right) = fill.bounds;
        if top == 0 || left == 0 || top > bottom || left > right {
            return Err(Issue::new(
                IssueKind::Failed,
                "the region is empty or its bounds are not absolute positions",
            ));
        }
        let cells = u64::from(bottom - top + 1) * u64::from(right - left + 1);
        if cells > MAX_EXCEL_FILL_CELLS as u64 {
            return Err(Issue::new(
                IssueKind::OverBudget,
                format!(
                    "the region holds {cells} cells; a live gate fill writes at most \
                     {MAX_EXCEL_FILL_CELLS}"
                ),
            ));
        }
        let backend = Arc::clone(&self.backend);
        let fill = fill.clone();
        run_bounded_write(
            Arc::clone(&self.busy),
            "Excel",
            "edit",
            EXCEL_WRITE_TIMEOUT,
            deadline,
            cancel,
            "tweakie-excel-fill",
            move |limit, worker_cancel, permit| {
                backend.fill_and_undo(fill, limit, &worker_cancel, permit)
            },
        )
    }

    /// Fills one rectangle a read named with one value, without undoing it. The worker re-checks
    /// the workbook, sheet and range hash and every cell's validation rule before typing.
    pub fn fill_range(
        &self,
        context: &ReaderContext,
        fill: &ExcelRangeFill,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<ExcelRangeFillOutcome, Issue> {
        if office_app(context) != Some(OfficeApp::Excel) {
            return Ok(ExcelRangeFillOutcome::Refused(ExcelEditRefusal::new(
                ExcelEditReason::NotExcel,
            )));
        }
        if let Some(refusal) = check_value(&fill.replacement)? {
            return Ok(ExcelRangeFillOutcome::Refused(refusal));
        }
        let (top, left, bottom, right) = fill.bounds;
        if top == 0 || left == 0 || top > bottom || left > right {
            return Err(Issue::new(
                IssueKind::Failed,
                "the range is empty or its bounds are not absolute positions",
            ));
        }
        let cells = u64::from(bottom - top + 1) * u64::from(right - left + 1);
        if cells > MAX_EXCEL_RANGE_CELLS as u64 {
            return Err(Issue::new(
                IssueKind::OverBudget,
                format!(
                    "the range holds {cells} cells; a range fill writes at most \
                     {MAX_EXCEL_RANGE_CELLS}"
                ),
            ));
        }
        if formula_circular(&fill.replacement, (top, left, bottom, right)) {
            return Ok(ExcelRangeFillOutcome::Refused(ExcelEditRefusal::new(
                ExcelEditReason::CircularReference,
            )));
        }
        let backend = Arc::clone(&self.backend);
        let fill = fill.clone();
        run_bounded_write(
            Arc::clone(&self.busy),
            "Excel",
            "edit",
            EXCEL_WRITE_TIMEOUT,
            deadline,
            cancel,
            "tweakie-excel-range-fill",
            move |limit, worker_cancel, permit| {
                backend.fill_range(fill, limit, &worker_cancel, permit)
            },
        )
    }

    /// The checks that need no COM call: the app and the value's shape and size. A multi-line
    /// value is refused here too, so no caller can type it into a cell.
    fn refuse(
        &self,
        context: &ReaderContext,
        edit: &ExcelEdit,
    ) -> Result<Option<ExcelEditRefusal>, Issue> {
        if office_app(context) != Some(OfficeApp::Excel) {
            return Ok(Some(ExcelEditRefusal::new(ExcelEditReason::NotExcel)));
        }
        if let Some(refusal) = check_value(&edit.replacement)? {
            return Ok(Some(refusal));
        }
        if formula_circular(&edit.replacement, (edit.row, edit.col, edit.row, edit.col)) {
            return Ok(Some(ExcelEditRefusal::new(
                ExcelEditReason::CircularReference,
            )));
        }
        Ok(None)
    }
}

/// Refuse a value longer than the read cap or one a typed entry cannot carry, without the
/// formula grammar check: the live gate's region fill always types literal text.
fn check_literal(value: &str) -> Result<Option<ExcelEditRefusal>, Issue> {
    // A typed entry cannot carry a line break or tab into one cell: those keys commit or move
    // the selection instead of adding text, so the value would land differently than proposed.
    if value.contains(['\r', '\n', '\t']) {
        return Ok(Some(ExcelEditRefusal::new(
            ExcelEditReason::UnsupportedText,
        )));
    }
    if value.chars().count() > MAX_EXCEL_CELL_CHARS {
        return Err(Issue::new(
            IssueKind::OverBudget,
            format!(
                "the value is longer than {MAX_EXCEL_CELL_CHARS} characters; it was not applied"
            ),
        ));
    }
    Ok(None)
}

/// Refuse a value longer than the read cap or one a typed entry cannot carry. A value starting
/// with `=` must stay inside the arithmetic formula grammar; every other formula-like value is
/// not refused: [`literal_prefix`] makes the entry text, so Excel stores it as proposed.
pub(super) fn check_value(value: &str) -> Result<Option<ExcelEditRefusal>, Issue> {
    // A typed entry cannot carry a line break or tab into one cell: those keys commit or move
    // the selection instead of adding text, so the value would land differently than proposed.
    if value.contains(['\r', '\n', '\t']) {
        return Ok(Some(ExcelEditRefusal::new(
            ExcelEditReason::UnsupportedText,
        )));
    }
    if value.starts_with('=') && !is_safe_formula(value) {
        return Ok(Some(ExcelEditRefusal::new(
            ExcelEditReason::UnsupportedFormula,
        )));
    }
    if value.chars().count() > MAX_EXCEL_CELL_CHARS {
        return Err(Issue::new(
            IssueKind::OverBudget,
            format!(
                "the value is longer than {MAX_EXCEL_CELL_CHARS} characters; it was not applied"
            ),
        ));
    }
    Ok(None)
}

/// Whether entering `value` into every cell of `bounds` as Ctrl+Enter would make a filled cell
/// depend on itself, directly or through another filled cell. Relative references shift per
/// cell the way Excel adjusts them; a cycle through an existing formula outside the rectangle
/// is checked separately against Excel's dependency information because this function is pure.
/// Excel answers such a commit with a circular-reference modal.
pub(super) fn formula_circular(value: &str, bounds: (u32, u32, u32, u32)) -> bool {
    if !enters_as_formula(value) {
        return false;
    }
    let Some(references) = formula_references(value) else {
        return false;
    };
    let (top, left, bottom, right) = bounds;
    let width = (right - left + 1) as usize;
    let height = (bottom - top + 1) as usize;
    let index = |row: u32, col: u32| (row - top) as usize * width + (col - left) as usize;
    let mut edges = vec![Vec::new(); width * height];
    for row in top..=bottom {
        for col in left..=right {
            let row_shift = i64::from(row - top);
            let col_shift = i64::from(col - left);
            let from = index(row, col);
            for reference in &references {
                let Some((r1, c1, r2, c2)) = reference.shifted(row_shift, col_shift) else {
                    continue;
                };
                if r2 < top || r1 > bottom || c2 < left || c1 > right {
                    continue;
                }
                for r in r1.max(top)..=r2.min(bottom) {
                    for c in c1.max(left)..=c2.min(right) {
                        edges[from].push(index(r, c));
                    }
                }
            }
        }
    }
    // Kahn's algorithm: a cell that keeps a non-zero indegree once every source cell is peeled
    // off lies on a cycle.
    let mut indegree = vec![0usize; edges.len()];
    for targets in &edges {
        for &to in targets {
            indegree[to] += 1;
        }
    }
    let mut ready: Vec<usize> = (0..edges.len()).filter(|&i| indegree[i] == 0).collect();
    let mut removed = 0;
    while let Some(cell) = ready.pop() {
        removed += 1;
        for &to in &edges[cell] {
            indegree[to] -= 1;
            if indegree[to] == 0 {
                ready.push(to);
            }
        }
    }
    removed < edges.len()
}

/// The prefix that makes a typed entry store `value` as literal text. Excel parses a leading
/// `=`, `+` or `@` (and a `-` that does not start a number) as a formula, so such an entry is
/// preceded by the apostrophe text marker, which Excel stores nothing of. A leading apostrophe
/// in the value itself is a text marker too, so it needs one more to survive. A negative number
/// is typed as is: Excel stores it as a value, not a formula.
pub(super) fn literal_prefix(value: &str) -> &'static str {
    let trimmed = value.trim_start();
    let formula_like = match trimmed.chars().next() {
        Some('=' | '+' | '@') => true,
        Some('-') => trimmed.trim().parse::<f64>().is_err(),
        _ => false,
    };
    if formula_like || value.starts_with('\'') {
        "'"
    } else {
        ""
    }
}

/// The text typed for one entry: an accepted arithmetic formula is typed as is so Excel
/// evaluates it; every other value keeps [`literal_prefix`] and is stored as text.
#[cfg_attr(not(windows), allow(dead_code))]
pub(super) fn entry_text(value: &str) -> String {
    if enters_as_formula(value) {
        value.to_owned()
    } else {
        format!("{}{value}", literal_prefix(value))
    }
}

impl Default for ExcelEditor {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(value: &str) -> Option<ExcelEditReason> {
        check_value(value).unwrap().map(|refusal| refusal.reason)
    }

    #[test]
    fn a_formula_like_value_is_typed_literally() {
        for value in ["=SUM(A1:A2)", "+1 555 0100", "+5", "@5", "-5 items", "-"] {
            assert_eq!(literal_prefix(value), "'", "{value:?}");
        }
        for value in ["done", "5", "-5", "-0.5", "", "a-b"] {
            assert_eq!(literal_prefix(value), "", "{value:?}");
        }
        // The apostrophe is Excel's text marker, so a literal one needs a second.
        assert_eq!(literal_prefix("'quoted"), "'");
    }

    #[test]
    fn a_value_a_typed_entry_cannot_hold_is_refused() {
        for value in ["two\nlines", "tab\there", "carriage\rreturn"] {
            assert_eq!(
                reason(value),
                Some(ExcelEditReason::UnsupportedText),
                "{value:?}"
            );
        }
    }

    #[test]
    fn plain_text_numbers_and_an_empty_value_pass() {
        // An empty value is a Delete, which clears the cell and is one undo step like a typed
        // entry.
        for value in ["done", "-5", "0.5", "", "a b  c"] {
            assert_eq!(reason(value), None, "{value:?}");
        }
    }

    #[test]
    fn a_safe_arithmetic_formula_is_typed_as_a_formula() {
        for value in ["=SUM(A1:A2)", "=A1+B1*2", "=ROUND(A1,2)"] {
            assert_eq!(reason(value), None, "{value:?}");
            assert_eq!(entry_text(value), value, "{value:?}");
        }
    }

    #[test]
    fn a_formula_outside_the_grammar_is_refused_before_it_is_written() {
        for value in [
            "=TODAY()",
            "=HYPERLINK(\"http://example.com\")",
            "=SUM(A1:A2",
            "=A1&\"x\"",
        ] {
            assert_eq!(
                reason(value),
                Some(ExcelEditReason::UnsupportedFormula),
                "{value:?}"
            );
        }
    }

    #[test]
    fn other_formula_like_values_keep_their_literal_entry() {
        assert_eq!(entry_text("+1 555 0100"), "'+1 555 0100");
        assert_eq!(entry_text("@5"), "'@5");
        assert_eq!(entry_text("-5 items"), "'-5 items");
        assert_eq!(entry_text("'quoted"), "''quoted");
        assert_eq!(entry_text("done"), "done");
    }

    #[test]
    fn the_gate_fill_checks_only_the_text_shape() {
        assert!(
            check_literal("=TODAY()").unwrap().is_none(),
            "the gate types literal text, not formulas"
        );
        assert_eq!(
            check_literal("two\nlines").unwrap().unwrap().reason,
            ExcelEditReason::UnsupportedText
        );
    }

    #[test]
    fn a_formula_that_reaches_the_cell_or_range_being_written_is_circular() {
        assert!(formula_circular("=A1", (1, 1, 1, 1)));
        assert!(formula_circular("=SUM(A1:B2)", (2, 2, 2, 2)));
        assert!(!formula_circular("=B1", (1, 1, 1, 1)));
        assert!(!formula_circular("=SUM(A1:A2)", (1, 2, 1, 2)));
        // Filled down a column, =A2+1 refers to A2 in A1 and to A3 in A2: no cycle.
        assert!(!formula_circular("=A2+1", (1, 1, 2, 1)));
        // A1 refers to itself when Ctrl+Enter fills A1:A2.
        assert!(formula_circular("=A1+1", (1, 1, 2, 1)));
        // A2 refers to A3 and A3 refers back to A2, without either referring to itself.
        assert!(formula_circular("=A1+A3", (2, 1, 3, 1)));
        // An absolute reference stays on A1 in both cells.
        assert!(!formula_circular("=$A$1+1", (2, 1, 3, 1)));
        // Unsafe formulas are already refused by the grammar and stored as literal text.
        assert!(!formula_circular("=TODAY()", (1, 1, 1, 1)));
    }
}
