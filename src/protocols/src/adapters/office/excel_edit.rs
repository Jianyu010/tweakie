//! Excel's live edit channel (part of #554).
//!
//! One accepted cell edit is applied to the cell the read hashed, and nothing else: the cell is
//! re-read through `Range.Text`, the workbook identity, active sheet, target bounds and cell hash
//! are compared with the read, and the value is written with one `Range.Value2` assignment. A
//! refusal is an outcome, not an error: the caller falls back to a read and a suggestion.
//!
//! Excel has no `UndoRecord` equivalent to Word's, and a COM write is not added to Excel's undo
//! history at all: Undo takes back the last action the user took, so an automation write cannot
//! be restored with Ctrl+Z. Measured live (Windows 11, Microsoft 365): after `Range.Value2`,
//! `Application.Undo` fails with 0x800A03EC, the Undo command is disabled, and a focused Ctrl+Z
//! leaves the cell unchanged, while the same value typed by keyboard is undoable. A single
//! `Range.Value2` assignment is still one assignment, but it is not one user undo step, so this
//! channel must not be enabled as a user-facing apply until the write can go through the native
//! type action. The round trip below is gate-only; it reports the platform refusal instead of
//! pretending an undo happened.
//!
//! The live gate also fills one user-selected rectangle with a scalar in one assignment; the same
//! undo caveat applies. The tool-facing apply would never write more than the one cell its
//! proposal named.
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
use super::content::MAX_EXCEL_CELL_CHARS;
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
    /// The value starts with `=`, which Excel would treat as a formula. Tweakie writes values,
    /// never formulas, so the edit is refused rather than setting one.
    FormulaValue,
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
            Self::FormulaValue => {
                "the value starts with `=`, which Excel would evaluate as a formula; nothing was \
                 written"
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

/// What the edit did to the app around it. A quiet COM write keeps the foreground app; that is
/// measured rather than assumed. The live selection is a cell range, not the character offsets
/// the shared effect fields carry, so it is reported as unobserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExcelEditEffects {
    pub focus_changed: bool,
}

/// One applied edit. `hash` is the hash of what the cell holds now (`None` when Excel could not
/// be read back). `verified` says the read-back hashed to the replacement itself, not merely to
/// whatever landed. `undo_record_closed` says the write was one `Range` assignment and the
/// read-back proved the cell changed, so it is one undo step.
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

/// One scalar written to every cell in a rectangle in one assignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcelRegionFill {
    /// The workbook id the selection read reported.
    pub document_id: String,
    pub sheet: String,
    pub bounds: (u32, u32, u32, u32),
    pub value: String,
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

    /// Fills a user-selected rectangle with one scalar in one assignment, then proves one undo
    /// restores every cell. Used by the live gate to size the one-undo claim.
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
        if let Some(refusal) = check_value(&fill.value)? {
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

    /// The checks that need no COM call: the app, the value's shape and its size. A formula-like
    /// value is refused here too, so no caller can reach `Range.Value2` with it.
    fn refuse(
        &self,
        context: &ReaderContext,
        edit: &ExcelEdit,
    ) -> Result<Option<ExcelEditRefusal>, Issue> {
        if office_app(context) != Some(OfficeApp::Excel) {
            return Ok(Some(ExcelEditRefusal::new(ExcelEditReason::NotExcel)));
        }
        check_value(&edit.replacement)
    }
}

/// Refuse a value that Excel would evaluate, or one longer than the read cap. A formula-like
/// value is a refusal (the reason channel the caller reports); an oversized one is over budget.
fn check_value(value: &str) -> Result<Option<ExcelEditRefusal>, Issue> {
    if value.starts_with('=') {
        return Ok(Some(ExcelEditRefusal::new(ExcelEditReason::FormulaValue)));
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

impl Default for ExcelEditor {
    fn default() -> Self {
        Self::new()
    }
}
