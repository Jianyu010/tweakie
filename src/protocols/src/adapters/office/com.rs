//! The Windows COM binding for the Office live adapter (#234).
//!
//! Late binding through `IDispatch` keeps this dependency to the small property surface the
//! adapter names, without a generated Office type library. `GetActiveObject` attaches only to
//! an already-running automation server: there is no `CoCreateInstance` path, so a closed
//! Office is never started. Every call is a property get or a read-only method such as
//! `ComputeStatistics`; `DISPATCH_PROPERTYPUT` is never used and Open/Save/Close/Activate are
//! never called.

#[cfg(not(windows))]
#[path = "unsupported.rs"]
mod unsupported;
#[cfg(not(windows))]
pub(crate) use unsupported::ComBackend;

#[cfg(windows)]
mod binding {
    use std::path::Path;
    use std::time::Instant;

    use common::Cancel;
    use contracts::{Issue, IssueKind};
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    use windows::core::GUID;

    use crate::adapters::dispatch::{self, Object, Session};
    use crate::adapters::live::WritePermit;

    use super::super::content::{
        ExcelContentBackend, ExcelContentSnapshot, ExcelTarget, cell_address, cell_version_hash,
        scan_page,
    };
    use super::super::excel_edit::{
        ExcelEdit, ExcelEditBackend, ExcelEditEffects, ExcelEditOutcome, ExcelEditReason,
        ExcelEditReceipt, ExcelEditRefusal, ExcelFillOutcome, ExcelFillReceipt, ExcelFillRoundTrip,
        ExcelRegionFill, ExcelRoundTrip, ExcelUndo, ExcelUndoOutcome, ExcelUndoReceipt,
    };
    use super::super::{
        OfficeApp, OfficeBackend, OfficeSnapshot, bounded_count, counted, same_path,
        select_document, workbook_identity,
    };

    /// The CLSIDs of the three running automation servers.
    const WORD_CLSID: GUID = GUID::from_u128(0x000209FF_0000_0000_C000_000000000046);
    const EXCEL_CLSID: GUID = GUID::from_u128(0x00024500_0000_0000_C000_000000000046);
    const POWERPOINT_CLSID: GUID = GUID::from_u128(0x91493441_5A91_11CF_8700_00AA0060263B);

    // Word's read-only enum arguments.
    const WD_ACTIVE_END_PAGE_NUMBER: i32 = 3;
    const WD_STATISTIC_PAGES: i32 = 2;
    /// Word returns this page number when the current view cannot be paginated, such as Web
    /// Layout. It is not a real page.
    const WD_UNDEFINED_PAGE: i32 = 9_999_999;

    pub(crate) struct ComBackend;

    impl OfficeBackend for ComBackend {
        fn snapshot(
            &self,
            app: OfficeApp,
            target: Option<&Path>,
            deadline: Option<Instant>,
            cancel: &Cancel,
        ) -> Result<Option<OfficeSnapshot>, Issue> {
            let _session = Session::enter("Office")?;
            let Some(application) = attach(app)? else {
                return Ok(None);
            };
            check(deadline, cancel)?;
            match app {
                OfficeApp::Word => {
                    let collection = application.object("Documents")?;
                    read_application(
                        &application,
                        &collection,
                        "ActiveDocument",
                        target,
                        app,
                        deadline,
                        cancel,
                        word_metadata,
                    )
                }
                OfficeApp::Excel => {
                    let collection = application.object("Workbooks")?;
                    read_application(
                        &application,
                        &collection,
                        "ActiveWorkbook",
                        target,
                        app,
                        deadline,
                        cancel,
                        excel_metadata,
                    )
                }
                OfficeApp::PowerPoint => {
                    let collection = application.object("Presentations")?;
                    read_application(
                        &application,
                        &collection,
                        "ActivePresentation",
                        target,
                        app,
                        deadline,
                        cancel,
                        powerpoint_metadata,
                    )
                }
            }
        }
    }

    impl ExcelContentBackend for ComBackend {
        fn read(
            &self,
            target: ExcelTarget,
            from: Option<(u32, u32)>,
            deadline: Option<Instant>,
            cancel: &Cancel,
        ) -> Result<Option<ExcelContentSnapshot>, Issue> {
            let _session = Session::enter("Office")?;
            let Some(application) = attach(OfficeApp::Excel)? else {
                return Ok(None);
            };
            check(deadline, cancel)?;
            let workbook = match application.object("ActiveWorkbook") {
                Ok(workbook) => workbook,
                // No open workbook is an ordinary answer. A workbook that exists but cannot be
                // read is a failure with its reason, so the two are not conflated.
                Err(error) => {
                    let open = application
                        .object("Workbooks")
                        .and_then(|workbooks| workbooks.integer("Count"));
                    return match open {
                        Ok(count) if count <= 0 => Ok(None),
                        Ok(count) => Err(Issue::new(
                            IssueKind::Failed,
                            format!(
                                "Excel has {count} workbook(s) open but the active one could not \
                                 be read: {}",
                                error.message
                            ),
                        )),
                        Err(count_error) => Err(Issue::new(
                            IssueKind::Failed,
                            format!(
                                "the active Excel workbook could not be read: {}; the \
                                 open-workbook count also failed: {}",
                                error.message, count_error.message
                            ),
                        )),
                    };
                }
            };
            let full_name = workbook.text("FullName").unwrap_or_default();
            let name = workbook.text("Name").unwrap_or_default();
            if full_name.trim().is_empty() && name.trim().is_empty() {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the active Excel workbook could not be identified; no cells were read",
                ));
            }
            let saved = workbook.boolean("Saved").ok();
            // Both write-state properties must say the workbook is writable; an unreadable one
            // leaves the cell nodes with no write capability.
            let writable = workbook.boolean("ReadOnly").ok() == Some(false)
                && workbook.boolean("HasPassword").ok() == Some(false);
            let sheet = workbook.object("ActiveSheet").map_err(|error| {
                Issue::new(
                    IssueKind::Failed,
                    format!(
                        "the active Excel sheet could not be read: {}",
                        error.message
                    ),
                )
            })?;
            let sheet_name = sheet.text("Name").map_err(|error| {
                Issue::new(
                    IssueKind::Failed,
                    format!(
                        "the active Excel sheet name could not be read: {}",
                        error.message
                    ),
                )
            })?;
            check(deadline, cancel)?;
            let range = match target {
                ExcelTarget::Selection => application.object("Selection").map_err(|error| {
                    Issue::new(
                        IssueKind::Failed,
                        format!(
                            "the active Excel selection could not be read: {}",
                            error.message
                        ),
                    )
                })?,
                ExcelTarget::Region => sheet.object("UsedRange").map_err(|error| {
                    Issue::new(
                        IssueKind::Failed,
                        format!("the used region could not be read: {}", error.message),
                    )
                })?,
            };
            if range.object("Areas").is_err() {
                return Err(Issue::new(
                    IssueKind::Unsupported,
                    "the active Excel selection is not a cell range; select one range or read \
                     the used region",
                ));
            }
            let areas = range
                .object("Areas")
                .and_then(|areas| areas.integer("Count"))
                .ok();
            if let Some(areas) = areas
                && areas > 1
            {
                return Err(Issue::new(
                    IssueKind::Unsupported,
                    format!(
                        "the active Excel selection has {areas} areas; select one range or read \
                         the used region"
                    ),
                ));
            }
            let bounds = excel_bounds(&range)?;
            // Empty cells carry no content, but scanning them must stay bounded: a sparse used
            // region must not cost one COM call per empty cell in the sheet.
            let (cells, next) = scan_page(bounds, from, |row, col| {
                check(deadline, cancel)?;
                // An empty cell is `Some("")`; an unreadable one is a failure, so it is never
                // skipped as if the sheet held nothing there.
                let cell = sheet
                    .call2_object("Cells", row as i32, col as i32)
                    .map_err(|error| {
                        Issue::new(
                            IssueKind::Failed,
                            format!("an Excel cell could not be read: {}", error.message),
                        )
                    })?;
                cell.text_or_empty("Text").map(Some).map_err(|error| {
                    Issue::new(
                        IssueKind::Failed,
                        format!("an Excel cell's text could not be read: {}", error.message),
                    )
                })
            })?;
            Ok(Some(ExcelContentSnapshot {
                full_name,
                name,
                saved,
                writable,
                sheet: sheet_name,
                target,
                bounds,
                cells,
                next,
            }))
        }
    }

    impl ExcelEditBackend for ComBackend {
        fn apply(
            &self,
            edit: ExcelEdit,
            deadline: Option<Instant>,
            cancel: &Cancel,
            permit: WritePermit,
        ) -> Result<ExcelEditOutcome, Issue> {
            let _session = Session::enter("Office")?;
            let Some(application) = attached_excel(deadline, cancel)? else {
                return Ok(refused(ExcelEditReason::NoDocument));
            };
            apply_inner(&application, edit, deadline, cancel, permit)
        }

        fn apply_and_undo(
            &self,
            edit: ExcelEdit,
            deadline: Option<Instant>,
            cancel: &Cancel,
            permit: WritePermit,
        ) -> Result<ExcelRoundTrip, Issue> {
            let _session = Session::enter("Office")?;
            let Some(application) = attached_excel(deadline, cancel)? else {
                return Ok(ExcelRoundTrip {
                    edit: refused(ExcelEditReason::NoDocument),
                    undo: None,
                    undo_issue: None,
                    edit_time: std::time::Duration::ZERO,
                    undo_time: std::time::Duration::ZERO,
                });
            };
            let started = Instant::now();
            let edit_outcome = apply_inner(&application, edit.clone(), deadline, cancel, permit)?;
            let edit_time = started.elapsed();
            let (undo, undo_issue, undo_time) = match &edit_outcome {
                ExcelEditOutcome::Refused(_) => (None, None, std::time::Duration::ZERO),
                // The undo runs only when the read-back proved the write landed and changed the
                // cell. An unchanged value may leave no undo entry, so `Application.Undo` could
                // then take back an older user action instead.
                ExcelEditOutcome::Applied(receipt)
                    if receipt.verified && receipt.undo_record_closed && receipt.hash.is_some() =>
                {
                    let undo = ExcelUndo::for_edit(&edit, receipt);
                    let started = Instant::now();
                    match undo_inner(&application, undo) {
                        Ok(outcome) => (Some(outcome), None, started.elapsed()),
                        Err(issue) => (None, Some(issue), started.elapsed()),
                    }
                }
                ExcelEditOutcome::Applied(_) => (None, None, std::time::Duration::ZERO),
            };
            Ok(ExcelRoundTrip {
                edit: edit_outcome,
                undo,
                undo_issue,
                edit_time,
                undo_time,
            })
        }

        fn fill_and_undo(
            &self,
            fill: ExcelRegionFill,
            deadline: Option<Instant>,
            cancel: &Cancel,
            permit: WritePermit,
        ) -> Result<ExcelFillRoundTrip, Issue> {
            let _session = Session::enter("Office")?;
            let Some(application) = attached_excel(deadline, cancel)? else {
                return Ok(ExcelFillRoundTrip {
                    fill: ExcelFillOutcome::Refused(ExcelEditRefusal::new(
                        ExcelEditReason::NoDocument,
                    )),
                    undo_issue: None,
                    fill_time: std::time::Duration::ZERO,
                    undo_time: std::time::Duration::ZERO,
                });
            };
            fill_inner(&application, fill, deadline, cancel, permit)
        }
    }

    /// The workbook state a write re-checks, read from the active workbook in one pass.
    struct ExcelWriteState {
        document_id: String,
        sheet: String,
        sheet_object: Object,
        writable: bool,
        bounds: (u32, u32, u32, u32),
    }

    /// Attach to a running Excel with an open workbook, or `None` when there is nothing to act
    /// on. Never starts Excel.
    fn attached_excel(deadline: Option<Instant>, cancel: &Cancel) -> Result<Option<Object>, Issue> {
        let Some(application) = attach(OfficeApp::Excel)? else {
            return Ok(None);
        };
        check(deadline, cancel)?;
        let workbooks = application.object("Workbooks")?;
        if workbooks.integer("Count")? <= 0 {
            return Ok(None);
        }
        Ok(Some(application))
    }

    fn excel_write_state(
        application: &Object,
        target: ExcelTarget,
    ) -> Result<ExcelWriteState, Issue> {
        let workbook = application.object("ActiveWorkbook").map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!(
                    "the active Excel workbook could not be read: {}",
                    error.message
                ),
            )
        })?;
        let full_name = workbook.text("FullName").unwrap_or_default();
        let name = workbook.text("Name").unwrap_or_default();
        if full_name.trim().is_empty() && name.trim().is_empty() {
            return Err(Issue::new(
                IssueKind::Failed,
                "the active Excel workbook could not be identified; nothing was written",
            ));
        }
        let (document_id, _) = workbook_identity(&full_name, &name);
        let writable = workbook.boolean("ReadOnly").ok() == Some(false)
            && workbook.boolean("HasPassword").ok() == Some(false);
        let sheet_object = workbook.object("ActiveSheet")?;
        let sheet = sheet_object.text("Name")?;
        let range = match target {
            ExcelTarget::Selection => application.object("Selection").map_err(|error| {
                Issue::new(
                    IssueKind::Failed,
                    format!(
                        "the active Excel selection could not be read: {}",
                        error.message
                    ),
                )
            })?,
            ExcelTarget::Region => sheet_object.object("UsedRange").map_err(|error| {
                Issue::new(
                    IssueKind::Failed,
                    format!("the used region could not be read: {}", error.message),
                )
            })?,
        };
        single_area(&range)?;
        let bounds = excel_bounds(&range)?;
        Ok(ExcelWriteState {
            document_id,
            sheet,
            sheet_object,
            writable,
            bounds,
        })
    }

    /// A selection with several areas has no single `Range` to write; refuse it like the read.
    fn single_area(range: &Object) -> Result<(), Issue> {
        if range.object("Areas").is_err() {
            return Err(Issue::new(
                IssueKind::Unsupported,
                "the active Excel selection is not a cell range; select one range",
            ));
        }
        if let Some(areas) = range
            .object("Areas")
            .and_then(|areas| areas.integer("Count"))
            .ok()
            && areas > 1
        {
            return Err(Issue::new(
                IssueKind::Unsupported,
                format!("the active Excel selection has {areas} areas; select one range"),
            ));
        }
        Ok(())
    }

    fn check_edit_target(state: &ExcelWriteState, edit: &ExcelEdit) -> Option<ExcelEditReason> {
        if state.document_id != edit.document_id {
            return Some(ExcelEditReason::DocumentChanged);
        }
        if !state.writable {
            return Some(ExcelEditReason::ReadOnly);
        }
        if state.sheet != edit.sheet || state.bounds != edit.bounds {
            return Some(ExcelEditReason::TargetMoved);
        }
        None
    }

    fn check_fill_target(
        state: &ExcelWriteState,
        fill: &ExcelRegionFill,
    ) -> Option<ExcelEditReason> {
        if state.document_id != fill.document_id {
            return Some(ExcelEditReason::DocumentChanged);
        }
        if !state.writable {
            return Some(ExcelEditReason::ReadOnly);
        }
        if state.sheet != fill.sheet || state.bounds != fill.bounds {
            return Some(ExcelEditReason::TargetMoved);
        }
        None
    }

    fn cell_text(sheet: &Object, row: u32, col: u32) -> Result<String, Issue> {
        let cell = sheet
            .call2_object("Cells", row as i32, col as i32)
            .map_err(|error| {
                Issue::new(
                    IssueKind::Failed,
                    format!("an Excel cell could not be read: {}", error.message),
                )
            })?;
        cell.text_or_empty("Text").map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("an Excel cell's text could not be read: {}", error.message),
            )
        })
    }

    fn cell_hash(state_sheet: &str, row: u32, col: u32, text: &str, edit: &ExcelEdit) -> String {
        cell_version_hash(&edit.document_id, state_sheet, row, col, text, edit.bounds)
    }

    /// Whether the user is composing in Excel. The window comes from Excel's own `Hwnd`
    /// property; the IME rules are shared with Word.
    fn excel_ime_composing(application: &Object) -> bool {
        let Ok(raw) = application.integer("Hwnd") else {
            return false;
        };
        raw != 0 && crate::adapters::live::ime_composing(raw as isize)
    }

    fn foreground() -> isize {
        // SAFETY: the call reads the thread's foreground window handle.
        unsafe { GetForegroundWindow().0 as isize }
    }

    fn refused(reason: ExcelEditReason) -> ExcelEditOutcome {
        ExcelEditOutcome::Refused(ExcelEditRefusal::new(reason))
    }

    /// The write half. The full gate runs before the permit and again immediately before the one
    /// assignment, so a document switch, moved target, new composition or changed cell in the
    /// meantime is refused instead of overwritten.
    fn apply_inner(
        application: &Object,
        edit: ExcelEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
        permit: WritePermit,
    ) -> Result<ExcelEditOutcome, Issue> {
        let state = excel_write_state(application, edit.target)?;
        check(deadline, cancel)?;
        if let Some(reason) = check_edit_target(&state, &edit) {
            return Ok(refused(reason));
        }
        let current = cell_text(&state.sheet_object, edit.row, edit.col)?;
        if cell_hash(&state.sheet, edit.row, edit.col, &current, &edit) != edit.expected_hash {
            return Ok(refused(ExcelEditReason::TargetChanged));
        }
        if excel_ime_composing(application) {
            return Ok(refused(ExcelEditReason::ImeComposing));
        }
        if !permit.begin() {
            return Err(Issue::new(
                IssueKind::Cancelled,
                "the Excel edit was not started because its caller stopped waiting",
            ));
        }
        let state = excel_write_state(application, edit.target)?;
        if let Some(reason) = check_edit_target(&state, &edit) {
            return Ok(refused(reason));
        }
        let current = cell_text(&state.sheet_object, edit.row, edit.col)?;
        if cell_hash(&state.sheet, edit.row, edit.col, &current, &edit) != edit.expected_hash {
            return Ok(refused(ExcelEditReason::TargetChanged));
        }
        if excel_ime_composing(application) {
            return Ok(refused(ExcelEditReason::ImeComposing));
        }
        let focus_before = foreground();
        let cell = state
            .sheet_object
            .call2_object("Cells", edit.row as i32, edit.col as i32)?;
        // The one side-effecting call. One assignment is one undo unit; the channel never
        // splits it.
        cell.put_text("Value2", &edit.replacement)?;

        // The write is done. Every observation below is best effort: an unreadable receipt must
        // not become an error the caller retries, because that would write twice.
        let read_back = cell.text_or_empty("Text").ok();
        let hash = read_back
            .as_deref()
            .map(|text| cell_hash(&state.sheet, edit.row, edit.col, text, &edit));
        let expected_written =
            cell_hash(&state.sheet, edit.row, edit.col, &edit.replacement, &edit);
        let verified = hash.as_deref() == Some(expected_written.as_str());
        let changed = hash.as_deref() != Some(edit.expected_hash.as_str());
        Ok(ExcelEditOutcome::Applied(ExcelEditReceipt {
            document_id: edit.document_id.clone(),
            target: edit.target,
            sheet: state.sheet,
            row: edit.row,
            col: edit.col,
            bounds: edit.bounds,
            hash,
            verified,
            undo_record_closed: verified && changed,
            effects: ExcelEditEffects {
                focus_changed: focus_before != foreground(),
            },
        }))
    }

    /// The undo half, run immediately after an applied edit in the same worker. No deadline or
    /// cancellation check: the write has been granted and the caller is waiting for this result.
    fn undo_inner(application: &Object, undo: ExcelUndo) -> Result<ExcelUndoOutcome, Issue> {
        let workbook = application.object("ActiveWorkbook")?;
        let full_name = workbook.text("FullName").unwrap_or_default();
        let name = workbook.text("Name").unwrap_or_default();
        let (document_id, _) = workbook_identity(&full_name, &name);
        if document_id != undo.document_id {
            return Ok(ExcelUndoOutcome::Refused(ExcelEditRefusal::new(
                ExcelEditReason::DocumentChanged,
            )));
        }
        let sheet = workbook.object("ActiveSheet")?;
        if sheet.text("Name")? != undo.sheet {
            return Ok(ExcelUndoOutcome::Refused(ExcelEditRefusal::new(
                ExcelEditReason::TargetMoved,
            )));
        }
        // Only undo when the cell still holds what the edit wrote; otherwise the newest action
        // may belong to someone else. This proves the target, not that no user action happened
        // outside the cell since the read-back; Excel offers no per-record undo.
        let Some(applied_hash) = &undo.applied_hash else {
            return Ok(ExcelUndoOutcome::Refused(ExcelEditRefusal::new(
                ExcelEditReason::UnverifiedUndo,
            )));
        };
        let text = cell_text(&sheet, undo.row, undo.col)?;
        let hash = cell_version_hash(
            &document_id,
            &undo.sheet,
            undo.row,
            undo.col,
            &text,
            undo.bounds,
        );
        if hash != *applied_hash {
            return Ok(ExcelUndoOutcome::Refused(ExcelEditRefusal::new(
                ExcelEditReason::TargetChanged,
            )));
        }
        let focus_before = foreground();
        application.call("Undo")?;
        let hash = cell_text(&sheet, undo.row, undo.col).ok().map(|text| {
            cell_version_hash(
                &document_id,
                &undo.sheet,
                undo.row,
                undo.col,
                &text,
                undo.bounds,
            )
        });
        let restored = hash.as_deref() == Some(undo.expected_hash.as_str());
        Ok(ExcelUndoOutcome::Undone(ExcelUndoReceipt {
            restored,
            pre_state_verified: true,
            hash,
            effects: ExcelEditEffects {
                focus_changed: focus_before != foreground(),
            },
        }))
    }

    /// Fill one rectangle with one scalar in one assignment and prove one undo restores every
    /// cell. Every cell's hash is read before the write, after the write and after the undo, so
    /// a claim of one undo step is measured, not assumed.
    fn fill_inner(
        application: &Object,
        fill: ExcelRegionFill,
        deadline: Option<Instant>,
        cancel: &Cancel,
        permit: WritePermit,
    ) -> Result<ExcelFillRoundTrip, Issue> {
        let started = Instant::now();
        let state = excel_write_state(application, ExcelTarget::Selection)?;
        check(deadline, cancel)?;
        if let Some(reason) = check_fill_target(&state, &fill) {
            return Ok(fill_refused(reason));
        }
        let (top, left, bottom, right) = fill.bounds;
        let mut before = Vec::new();
        let mut row = top;
        while row <= bottom {
            let mut col = left;
            while col <= right {
                check(deadline, cancel)?;
                let text = cell_text(&state.sheet_object, row, col)?;
                before.push((row, col, text));
                col += 1;
            }
            row += 1;
        }
        if excel_ime_composing(application) {
            return Ok(fill_refused(ExcelEditReason::ImeComposing));
        }
        if !permit.begin() {
            return Err(Issue::new(
                IssueKind::Cancelled,
                "the Excel fill was not started because its caller stopped waiting",
            ));
        }
        let state = excel_write_state(application, ExcelTarget::Selection)?;
        if let Some(reason) = check_fill_target(&state, &fill) {
            return Ok(fill_refused(reason));
        }
        // Nothing may be overwritten that changed while the permit was answered.
        for (cell_row, cell_col, text) in &before {
            let now = cell_text(&state.sheet_object, *cell_row, *cell_col)?;
            if now != *text {
                return Ok(fill_refused(ExcelEditReason::TargetChanged));
            }
        }
        if excel_ime_composing(application) {
            return Ok(fill_refused(ExcelEditReason::ImeComposing));
        }
        let address = format!(
            "{}:{}",
            cell_address(top, left),
            cell_address(bottom, right)
        );
        let range = state.sheet_object.call_text_object("Range", &address)?;
        let focus_before = foreground();
        // One assignment over the whole rectangle: one undo unit by construction.
        range.put_text("Value2", &fill.value)?;
        let fill_time = started.elapsed();

        let mut verified = true;
        let mut changed = false;
        let mut readable = true;
        let mut after = Vec::with_capacity(before.len());
        for (cell_row, cell_col, _) in &before {
            let Some(text) = cell_text(&state.sheet_object, *cell_row, *cell_col).ok() else {
                readable = false;
                verified = false;
                continue;
            };
            let hash = cell_version_hash(
                &fill.document_id,
                &fill.sheet,
                *cell_row,
                *cell_col,
                &text,
                fill.bounds,
            );
            let expected = cell_version_hash(
                &fill.document_id,
                &fill.sheet,
                *cell_row,
                *cell_col,
                &fill.value,
                fill.bounds,
            );
            verified &= hash == expected;
            after.push((*cell_row, *cell_col, text));
        }
        if readable {
            changed = before
                .iter()
                .zip(&after)
                .any(|((_, _, before), (_, _, after))| before != after);
        }
        let cells = before.len();
        let mut receipt = ExcelFillReceipt {
            document_id: fill.document_id.clone(),
            sheet: fill.sheet.clone(),
            bounds: fill.bounds,
            cells,
            verified,
            changed,
            undone: false,
            restored: false,
            pre_state_verified: verified,
            effects: ExcelEditEffects {
                focus_changed: focus_before != foreground(),
            },
        };
        let mut undo_issue = None;
        let mut undo_time = std::time::Duration::ZERO;
        // An unchanged fill may leave no undo entry, so `Application.Undo` could then take back
        // an older user action instead of this one.
        if verified && changed {
            let undo_started = Instant::now();
            match application.call("Undo") {
                Ok(()) => {
                    receipt.undone = true;
                    let mut restored = true;
                    for (cell_row, cell_col, text) in &before {
                        let Some(now) = cell_text(&state.sheet_object, *cell_row, *cell_col).ok()
                        else {
                            restored = false;
                            break;
                        };
                        let hash = cell_version_hash(
                            &fill.document_id,
                            &fill.sheet,
                            *cell_row,
                            *cell_col,
                            &now,
                            fill.bounds,
                        );
                        let expected = cell_version_hash(
                            &fill.document_id,
                            &fill.sheet,
                            *cell_row,
                            *cell_col,
                            text,
                            fill.bounds,
                        );
                        restored &= hash == expected;
                    }
                    receipt.restored = restored;
                }
                Err(error) => undo_issue = Some(error),
            }
            undo_time = undo_started.elapsed();
        }
        Ok(ExcelFillRoundTrip {
            fill: ExcelFillOutcome::Filled(receipt),
            undo_issue,
            fill_time,
            undo_time,
        })
    }

    fn fill_refused(reason: ExcelEditReason) -> ExcelFillRoundTrip {
        ExcelFillRoundTrip {
            fill: ExcelFillOutcome::Refused(ExcelEditRefusal::new(reason)),
            undo_issue: None,
            fill_time: std::time::Duration::ZERO,
            undo_time: std::time::Duration::ZERO,
        }
    }

    /// The target range's absolute 1-based bounds.
    fn excel_bounds(range: &Object) -> Result<(u32, u32, u32, u32), Issue> {
        let invalid = || {
            Issue::new(
                IssueKind::Failed,
                "the Excel target's bounds could not be read",
            )
        };
        let top =
            u32::try_from(range.integer("Row").map_err(|_| invalid())?).map_err(|_| invalid())?;
        let left = u32::try_from(range.integer("Column").map_err(|_| invalid())?)
            .map_err(|_| invalid())?;
        let rows = u32::try_from(
            range
                .object("Rows")
                .and_then(|rows| rows.integer("Count"))
                .map_err(|_| invalid())?,
        )
        .map_err(|_| invalid())?;
        let cols = u32::try_from(
            range
                .object("Columns")
                .and_then(|columns| columns.integer("Count"))
                .map_err(|_| invalid())?,
        )
        .map_err(|_| invalid())?;
        if rows == 0 || cols == 0 {
            return Err(invalid());
        }
        Ok((top, left, top + rows - 1, left + cols - 1))
    }

    /// Attach to an already-running server. `None` means the app is not running: the provider
    /// reports no live state and the reader keeps its saved-file path.
    fn attach(app: OfficeApp) -> Result<Option<Object>, Issue> {
        let clsid = match app {
            OfficeApp::Word => &WORD_CLSID,
            OfficeApp::Excel => &EXCEL_CLSID,
            OfficeApp::PowerPoint => &POWERPOINT_CLSID,
        };
        dispatch::attach_clsid(clsid, app.label())
    }

    struct DocumentEntry {
        full_name: String,
        name: String,
        object: Object,
    }

    struct DocumentList {
        entries: Vec<DocumentEntry>,
        notes: Vec<Issue>,
    }

    /// Enumerate a `Documents`/`Workbooks`/`Presentations` collection. An item that cannot be
    /// read is skipped with one counted note rather than failing the whole read.
    fn list_documents(
        collection: &Object,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<DocumentList, Issue> {
        let reported = collection.integer("Count")?;
        let reported = usize::try_from(reported.max(0)).unwrap_or(0);
        let (count, mut notes) = bounded_count(reported);
        let mut entries = Vec::with_capacity(count);
        let mut skipped = 0usize;
        for index in 1..=count {
            check(deadline, cancel)?;
            let Some(object) = collection.call_object("Item", index as i32).ok() else {
                skipped += 1;
                continue;
            };
            let full_name = match object.text("FullName") {
                Ok(name) if !name.trim().is_empty() => name,
                _ => {
                    skipped += 1;
                    continue;
                }
            };
            let name = object.text("Name").unwrap_or_default();
            entries.push(DocumentEntry {
                full_name,
                name,
                object,
            });
        }
        if skipped > 0 {
            notes.push(Issue::new(
                IssueKind::Downgraded,
                format!("{skipped} open Office document(s) could not be read and were ignored"),
            ));
        }
        Ok(DocumentList { entries, notes })
    }

    /// Read the selected document and its app-specific position. `None` when no document is
    /// open.
    #[allow(clippy::too_many_arguments)]
    fn read_application(
        application: &Object,
        collection: &Object,
        active_property: &str,
        target: Option<&Path>,
        app: OfficeApp,
        deadline: Option<Instant>,
        cancel: &Cancel,
        metadata: fn(&Object, &Object, bool, &mut OfficeSnapshot, &mut Vec<Issue>),
    ) -> Result<Option<OfficeSnapshot>, Issue> {
        let list = list_documents(collection, deadline, cancel)?;
        if list.entries.is_empty() {
            // Entries are empty when every open document's identity was unreadable, not only
            // when the app has no document open. The skip note says which; carry it as the
            // failure so an unreadable document is never answered as an empty app.
            empty_collection(list.notes)?;
            return Ok(None);
        }
        let full_names: Vec<String> = list
            .entries
            .iter()
            .map(|entry| entry.full_name.clone())
            .collect();
        let active = application
            .object(active_property)
            .ok()
            .and_then(|document| document.text("FullName").ok());
        let Some(selection) = select_document(&full_names, active.as_deref(), target, app.label())
        else {
            return Ok(None);
        };
        check(deadline, cancel)?;
        let entry = &list.entries[selection.index];
        let is_active = active
            .as_deref()
            .is_some_and(|active| same_path(active, &entry.full_name));
        let saved = entry.object.boolean("Saved").ok();
        let mut snapshot = OfficeSnapshot {
            full_name: entry.full_name.clone(),
            name: entry.name.clone(),
            saved,
            ..OfficeSnapshot::default()
        };
        let mut notes = list.notes;
        notes.extend(selection.notes);
        metadata(
            application,
            &entry.object,
            is_active,
            &mut snapshot,
            &mut notes,
        );
        snapshot.notes = notes;
        Ok(Some(snapshot))
    }

    fn word_metadata(
        _application: &Object,
        document: &Object,
        _active: bool,
        snapshot: &mut OfficeSnapshot,
        notes: &mut Vec<Issue>,
    ) {
        let mut failed = false;
        // Read the page count first so an undefined current page can be checked against it.
        match document.call_integer("ComputeStatistics", WD_STATISTIC_PAGES) {
            Ok(pages) if pages >= 0 => snapshot.pages = u32::try_from(pages).ok(),
            _ => failed = true,
        }
        match document
            .object("ActiveWindow")
            .and_then(|window| window.object("Selection"))
        {
            Ok(selection) => {
                match selection
                    .object("Range")
                    .and_then(|range| Ok((range.integer("Start")?, range.integer("End")?)))
                {
                    Ok((start, end)) if end >= start => {
                        snapshot.selection = Some(format!("range {start}..{end}"));
                    }
                    _ => failed = true,
                }
                match selection.call_integer("Information", WD_ACTIVE_END_PAGE_NUMBER) {
                    // `wdUndefined` means the view cannot paginate; the page count bounds a
                    // real page as well.
                    Ok(page) if page > 0 && page < WD_UNDEFINED_PAGE => {
                        let page = u32::try_from(page).ok();
                        if page.is_some_and(|page| snapshot.pages.is_some_and(|pages| page > pages))
                        {
                            notes.push(Issue::new(
                                IssueKind::Downgraded,
                                "Word reported a current page beyond the document's page count; \
                                 it was not merged",
                            ));
                        } else {
                            snapshot.page = page;
                        }
                    }
                    Ok(_) => notes.push(Issue::new(
                        IssueKind::Downgraded,
                        "Word's current view does not report a page; the page number was not \
                         merged",
                    )),
                    Err(_) => failed = true,
                }
            }
            Err(_) => failed = true,
        }
        if failed {
            notes.push(Issue::new(
                IssueKind::Downgraded,
                "Word page/selection metadata could not be read",
            ));
        }
    }

    fn excel_metadata(
        application: &Object,
        workbook: &Object,
        active: bool,
        snapshot: &mut OfficeSnapshot,
        notes: &mut Vec<Issue>,
    ) {
        // Write capability comes from these two properties alone; an unreadable one stays `None`
        // and the workspace reports itself secure.
        snapshot.read_only = workbook.boolean("ReadOnly").ok();
        snapshot.has_password = workbook.boolean("HasPassword").ok();
        let mut failed = false;
        match workbook
            .object("Sheets")
            .and_then(|sheets| sheets.integer("Count"))
        {
            Ok(sheets) if sheets >= 0 => snapshot.sheets = u32::try_from(sheets).ok(),
            _ => failed = true,
        }
        match workbook.object("ActiveSheet") {
            Ok(sheet) => {
                match sheet.text("Name") {
                    Ok(name) => snapshot.sheet = Some(name),
                    Err(_) => failed = true,
                }
                match sheet
                    .object("UsedRange")
                    .and_then(|range| range.text("Address"))
                {
                    Ok(address) => snapshot.used_range = Some(address),
                    Err(_) => failed = true,
                }
            }
            Err(_) => failed = true,
        }
        // `Application.Selection` belongs to the active workbook's window, not necessarily the
        // workbook the focused path named.
        if active {
            match application.object("Selection") {
                Ok(selection) => {
                    let areas = selection
                        .object("Areas")
                        .and_then(|areas| areas.integer("Count"));
                    let address = selection.text("Address");
                    match (areas, address) {
                        // Only an address whose area count was read as one is a single range; a
                        // multi-area address is comma-joined, and an unread count cannot rule
                        // one out.
                        (Ok(1), Ok(address)) => {
                            snapshot.selection_address = Some(address.clone());
                            snapshot.selection = Some(address);
                        }
                        (Ok(areas), _) if areas > 1 => {
                            // The position channel still reports the area count; only the
                            // workspace address needs a single range.
                            snapshot.selection = Some(counted(areas, "area"));
                            notes.push(Issue::new(
                                IssueKind::Downgraded,
                                format!(
                                    "the active Excel selection has {areas} areas; no single \
                                     range address was read"
                                ),
                            ));
                        }
                        // The position channel can still show an unconfirmed address; the
                        // workspace does not use it as one.
                        (_, Ok(address)) => snapshot.selection = Some(address),
                        // A selected chart or shape has no cell address; that is not a failure
                        // of the sheet metadata that was already read.
                        _ => notes.push(Issue::new(
                            IssueKind::Downgraded,
                            "the active Excel selection is not a confirmed single range; its \
                             address was not read",
                        )),
                    }
                }
                Err(_) => failed = true,
            }
        } else {
            notes.push(Issue::new(
                IssueKind::Downgraded,
                "the focused workbook is not the active one; its selection was not read",
            ));
        }
        if failed {
            notes.push(Issue::new(
                IssueKind::Downgraded,
                "Excel sheet/selection metadata could not be read",
            ));
        }
    }

    fn powerpoint_metadata(
        application: &Object,
        presentation: &Object,
        active: bool,
        snapshot: &mut OfficeSnapshot,
        notes: &mut Vec<Issue>,
    ) {
        let mut failed = false;
        match presentation
            .object("Slides")
            .and_then(|slides| slides.integer("Count"))
        {
            Ok(slides) if slides >= 0 => snapshot.slides = u32::try_from(slides).ok(),
            _ => failed = true,
        }
        // `ActiveWindow` follows the active presentation, so a focused non-active presentation
        // keeps its slide count but not a current slide or selection from another window.
        if !active {
            notes.push(Issue::new(
                IssueKind::Downgraded,
                "the focused presentation is not the active one; its current slide and selection \
                 were not read",
            ));
        } else {
            match application.object("ActiveWindow") {
                Ok(window) => {
                    let slide = window
                        .object("View")
                        .and_then(|view| view.object("Slide"))
                        .and_then(|slide| slide.integer("SlideIndex"))
                        .or_else(|_| {
                            window
                                .object("Selection")
                                .and_then(|selection| selection.object("SlideRange"))
                                .and_then(|range| range.integer("SlideIndex"))
                        });
                    match slide {
                        Ok(slide) if slide > 0 => snapshot.slide = u32::try_from(slide).ok(),
                        _ => failed = true,
                    }
                    if let Ok(selection) = window.object("Selection") {
                        // ppSelectionSlides = 1, ppSelectionShapes = 2, ppSelectionText = 3.
                        // A text selection still reports its containing shapes; no text is read.
                        snapshot.selection = match selection.integer("Type").ok() {
                            Some(1) => selection
                                .object("SlideRange")
                                .and_then(|range| range.integer("Count"))
                                .ok()
                                .filter(|count| *count > 0)
                                .map(|count| counted(count, "slide")),
                            Some(2) | Some(3) => selection
                                .object("ShapeRange")
                                .and_then(|range| range.integer("Count"))
                                .ok()
                                .filter(|count| *count > 0)
                                .map(|count| counted(count, "shape")),
                            _ => None,
                        };
                    }
                }
                Err(_) => failed = true,
            }
        }
        if failed {
            notes.push(Issue::new(
                IssueKind::Downgraded,
                "PowerPoint current-slide metadata could not be read",
            ));
        }
    }

    fn check(deadline: Option<Instant>, cancel: &Cancel) -> Result<(), Issue> {
        dispatch::check(deadline, cancel, "Office")
    }

    /// Whether an empty document collection means no document is open. A skip note means
    /// documents exist but none could be identified; that is a failure, not an empty app.
    fn empty_collection(notes: Vec<Issue>) -> Result<(), Issue> {
        match notes.into_iter().next() {
            Some(note) => Err(Issue::new(IssueKind::Failed, note.message)),
            None => Ok(()),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn an_empty_collection_with_a_skip_note_is_a_failure() {
            let note = Issue::new(
                IssueKind::Downgraded,
                "1 open Office document(s) could not be read and were ignored",
            );
            let issue = empty_collection(vec![note]).unwrap_err();
            assert_eq!(issue.kind, IssueKind::Failed);
            assert!(issue.message.contains("could not be read"));
        }

        #[test]
        fn an_empty_collection_without_notes_is_no_document() {
            assert_eq!(empty_collection(Vec::new()), Ok(()));
        }
    }
}

#[cfg(windows)]
pub(crate) use binding::ComBackend;
