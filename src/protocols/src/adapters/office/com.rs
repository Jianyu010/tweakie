//! The Windows COM binding for the Office live adapter (#234).
//!
//! Late binding through `IDispatch` keeps this dependency to the small property surface the
//! adapter names, without a generated Office type library. `GetActiveObject` attaches only to
//! an already-running automation server: there is no `CoCreateInstance` path, so a closed
//! Office is never started. Reads are property gets and read-only methods such as
//! `ComputeStatistics`; Open/Save/Close are never called. The only write is the user-authorized
//! Excel cell apply, and it is not a COM write: the cell is selected and the value is typed
//! natively, because Excel keeps a `Range.Value2` assignment out of its undo history while a
//! typed entry is one undo step (#554).

#[cfg(not(windows))]
#[path = "unsupported.rs"]
mod unsupported;
#[cfg(not(windows))]
pub(crate) use unsupported::ComBackend;

#[cfg(windows)]
mod binding {
    use std::path::Path;
    use std::time::{Duration, Instant};

    use common::Cancel;
    use contracts::{Issue, IssueKind};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::{
        GUITHREADINFO, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo,
        GetWindowThreadProcessId, IsIconic, SetForegroundWindow,
    };
    use windows::core::GUID;

    use super::super::native_input::{self, CellKey, CommitOutcome};

    use crate::adapters::dispatch::{self, Object, Session};
    use crate::adapters::live::WritePermit;

    use super::super::content::{
        ExcelCellSnapshot, ExcelContentBackend, ExcelContentSnapshot, ExcelTarget,
        MAX_EXCEL_RANGE_CELLS, cell_address, cell_version_hash, range_address, range_cells,
        range_hash, scan_page,
    };
    use super::super::excel_edit::{
        ExcelEdit, ExcelEditBackend, ExcelEditEffects, ExcelEditOutcome, ExcelEditReason,
        ExcelEditReceipt, ExcelEditRefusal, ExcelFillOutcome, ExcelFillReceipt, ExcelFillRoundTrip,
        ExcelRangeFill, ExcelRangeFillOutcome, ExcelRangeFillReceipt, ExcelRegionFill,
        ExcelRoundTrip, ExcelUndo, ExcelUndoOutcome, ExcelUndoReceipt, entry_text, literal_prefix,
    };
    use super::super::excel_formula::{
        enters_as_formula, has_cycle, normalize_formula, rectangles_intersect, shifted_references,
        subtract_rectangle, tile_rectangle,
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
            requested_range: Option<(u32, u32, u32, u32)>,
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
            let sheet = workbook.object("ActiveSheet").map_err(|error| {
                Issue::new(
                    IssueKind::Failed,
                    format!(
                        "the active Excel sheet could not be read: {}",
                        error.message
                    ),
                )
            })?;
            // Every write-state property must say writable; an unreadable one leaves the cell
            // nodes with no write capability. A protected sheet blocks typing into its locked
            // cells, so it is part of the same answer.
            let writable = workbook.boolean("ReadOnly").ok() == Some(false)
                && workbook.boolean("HasPassword").ok() == Some(false)
                && sheet.boolean("ProtectContents").ok() == Some(false);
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
                ExcelTarget::Range => {
                    let Some(bounds) = requested_range else {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            "the range target needs a range such as C1:D5",
                        ));
                    };
                    sheet
                        .call_text_object("Range", &range_address(bounds))
                        .map_err(|error| {
                            Issue::new(
                                IssueKind::Failed,
                                format!("the range could not be read: {}", error.message),
                            )
                        })?
                }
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
            // region must not cost one COM call per empty cell in the sheet. The extra check for
            // hidden content only runs on a rectangle small enough for the range descriptor.
            let check_hidden = range_cells(bounds) <= MAX_EXCEL_RANGE_CELLS as u64;
            let (cells, next) = scan_page(bounds, from, |row, col| {
                check(deadline, cancel)?;
                // A cell with no content is `None`; an unreadable one is a failure, so it is
                // never skipped as if the sheet held nothing there.
                let cell = sheet
                    .call2_object("Cells", row as i32, col as i32)
                    .map_err(|error| {
                        Issue::new(
                            IssueKind::Failed,
                            format!("an Excel cell could not be read: {}", error.message),
                        )
                    })?;
                let text = cell.text_or_empty("Text").map_err(|error| {
                    Issue::new(
                        IssueKind::Failed,
                        format!("an Excel cell's text could not be read: {}", error.message),
                    )
                })?;
                let occupied = !text.is_empty() || (check_hidden && cell_occupied(&cell, &text));
                Ok(occupied.then_some(text))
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

        fn fill_range(
            &self,
            fill: ExcelRangeFill,
            deadline: Option<Instant>,
            cancel: &Cancel,
            permit: WritePermit,
        ) -> Result<ExcelRangeFillOutcome, Issue> {
            let _session = Session::enter("Office")?;
            let Some(application) = attached_excel(deadline, cancel)? else {
                return Ok(ExcelRangeFillOutcome::Refused(ExcelEditRefusal::new(
                    ExcelEditReason::NoDocument,
                )));
            };
            fill_range_inner(&application, fill, deadline, cancel, permit)
        }
    }

    /// The workbook state a write re-checks, read from the active workbook in one pass.
    struct ExcelWriteState {
        document_id: String,
        workbook_full_name: String,
        workbook_name: String,
        sheet: String,
        sheet_object: Object,
        writable: bool,
        /// Excel's own top-level window, which is where a typed value must land.
        window: isize,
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
        range_bounds: Option<(u32, u32, u32, u32)>,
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
        let sheet_object = workbook.object("ActiveSheet")?;
        // A protected sheet turns a typed value into a dialog or a silent no-op instead of an
        // error, so it is refused before any input is sent. Workbook protection that leaves
        // cells editable is not visible here and would be refused the same way.
        let writable = workbook.boolean("ReadOnly").ok() == Some(false)
            && workbook.boolean("HasPassword").ok() == Some(false)
            && sheet_object.boolean("ProtectContents").ok() == Some(false);
        let window = application.integer("Hwnd").unwrap_or(0) as isize;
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
            ExcelTarget::Range => {
                let Some(bounds) = range_bounds else {
                    return Err(Issue::new(
                        IssueKind::Failed,
                        "the range target needs a range such as C1:D5",
                    ));
                };
                sheet_object
                    .call_text_object("Range", &range_address(bounds))
                    .map_err(|error| {
                        Issue::new(
                            IssueKind::Failed,
                            format!("the range could not be read: {}", error.message),
                        )
                    })?
            }
        };
        single_area(&range)?;
        let bounds = excel_bounds(&range)?;
        Ok(ExcelWriteState {
            document_id,
            workbook_full_name: full_name,
            workbook_name: name,
            sheet,
            sheet_object,
            writable,
            window,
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
        // The rectangle is not compared with the live selection: the fill selects its own stored
        // address and proves the selection covers it, and the undo of the preceding gate run
        // legitimately resets the selection.
        if state.sheet != fill.sheet {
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

    /// Whether a cell holds content even when its displayed text is empty: a formula returning
    /// an empty string, or a stored value a number format hides. `Formula` reports the source of
    /// a formula, the stored value of a hidden constant, and an empty string for an empty cell,
    /// so one property read covers both cases. An unreadable property falls back to `Value2`, so
    /// a fill never overwrites content through a read error.
    fn cell_occupied(cell: &Object, text: &str) -> bool {
        !text.is_empty()
            || match cell.text_or_empty("Formula") {
                Ok(formula) => !formula.is_empty(),
                Err(_) => cell.value_is_blank("Value2").map_or(true, |blank| !blank),
            }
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

    /// Which window the typed value would reach.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum TypingForeground {
        /// The checked Excel window.
        Bound,
        /// A window of Tweakie's own process, such as the panel holding the authorization card.
        OwnPanel,
        /// Any other app.
        Other,
    }

    /// Classify the foreground window for typing. Split from the Win32 reads so the rule can be
    /// pinned by tests on any platform.
    fn classify_foreground(
        foreground: isize,
        bound: isize,
        foreground_pid: u32,
        own_pid: u32,
    ) -> TypingForeground {
        if bound != 0 && foreground == bound {
            TypingForeground::Bound
        } else if foreground_pid != 0 && foreground_pid == own_pid {
            TypingForeground::OwnPanel
        } else {
            TypingForeground::Other
        }
    }

    /// The grid window class of an Excel sheet. Typing is only safe while this child holds the
    /// keyboard focus: with the ribbon or the formula bar focused, the same keys would run
    /// commands or insert into an existing entry instead of replacing the cell.
    const EXCEL_GRID_CLASS: &str = "EXCEL7";

    /// Whether Excel's grid holds the keyboard focus right now.
    fn grid_has_focus(window: isize) -> bool {
        if window == 0 {
            return false;
        }
        let application = HWND(window as *mut core::ffi::c_void);
        // SAFETY: the handle came from Excel's own `Hwnd` property.
        let thread = unsafe { GetWindowThreadProcessId(application, None) };
        if thread == 0 {
            return false;
        }
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `cbSize` is set and the thread id is the one the window reported.
        if unsafe { GetGUIThreadInfo(thread, &mut info) }.is_err() || info.hwndFocus.0.is_null() {
            return false;
        }
        // SAFETY: reads the class name of the focused window into the provided buffer.
        let mut name = [0u16; 16];
        let length = unsafe { GetClassNameW(info.hwndFocus, &mut name) };
        length > 0 && String::from_utf16_lossy(&name[..length as usize]) == EXCEL_GRID_CLASS
    }

    /// Why a typed entry may not start.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum TypingReadiness {
        Ready,
        /// Excel is not the foreground app, or it could not be brought forward.
        NotForeground,
        /// Excel is in front but its sheet grid does not hold the keyboard focus.
        GridNotFocused,
    }

    /// Whether typing may proceed, after making sure Excel is in front. A user-granted write may
    /// bring Excel forward from Tweakie's own panel (the card's click is the go-ahead); any
    /// other foreground app refuses, because the value would be typed into it.
    fn typing_ready(window: isize, user_initiated: bool) -> TypingReadiness {
        if window == 0 {
            return TypingReadiness::NotForeground;
        }
        let bound = HWND(window as *mut core::ffi::c_void);
        // A minimized window cannot take keyboard input usefully; restoring it is the user's
        // decision, not a side effect of an apply.
        // SAFETY: reads a state bit of a live window handle.
        if unsafe { IsIconic(bound) }.as_bool() {
            return TypingReadiness::NotForeground;
        }
        let foreground_here = || {
            let foreground = HWND(foreground() as *mut core::ffi::c_void);
            let mut pid = 0u32;
            // SAFETY: `pid` is a valid out-pointer; a null foreground leaves it at zero.
            if !foreground.0.is_null() {
                unsafe { GetWindowThreadProcessId(foreground, Some(&mut pid)) };
            }
            // SAFETY: reads this process's id.
            classify_foreground(foreground.0 as isize, window, pid, unsafe {
                GetCurrentProcessId()
            })
        };
        match foreground_here() {
            TypingForeground::Bound => {}
            TypingForeground::OwnPanel if user_initiated => {
                // SAFETY: the foreground window is this process's, so Windows allows the switch.
                let _ = unsafe { SetForegroundWindow(bound) };
                // Activation and the app's focus restore are not instant; wait inside the
                // granted write, never before it.
                let mut bound_now = false;
                for _ in 0..20 {
                    std::thread::sleep(Duration::from_millis(10));
                    if foreground_here() == TypingForeground::Bound {
                        bound_now = true;
                        break;
                    }
                }
                if !bound_now {
                    return TypingReadiness::NotForeground;
                }
            }
            _ => return TypingReadiness::NotForeground,
        }
        if !grid_has_focus(window) {
            return TypingReadiness::GridNotFocused;
        }
        TypingReadiness::Ready
    }

    /// The cell's own rules that make a typed entry unsafe: a data-validation rule can turn the
    /// commit into a modal dialog that blocks the app, and the adapter cannot predict whether
    /// the value passes it. A cell without a rule reports no type (Excel raises instead of
    /// returning the input-only value), so `None` means the cell is clear.
    fn cell_input_blocker(cell: &Object) -> Result<Option<ExcelEditReason>, Issue> {
        let unreadable = |error: Issue| {
            Issue::new(
                IssueKind::Failed,
                format!(
                    "the cell's validation rule could not be read; nothing was written: {}",
                    error.message
                ),
            )
        };
        let validation = match cell.object("Validation") {
            Ok(validation) => validation,
            Err(error) => return Err(unreadable(error)),
        };
        match validation.integer_or_raised("Type") {
            Ok(Some(0)) | Ok(None) => Ok(None),
            Ok(Some(_)) => Ok(Some(ExcelEditReason::ValidatedCell)),
            Err(error) => Err(unreadable(error)),
        }
    }

    fn active_cell_is(application: &Object, row: u32, col: u32) -> bool {
        let (Ok(row), Ok(col)) = (i32::try_from(row), i32::try_from(col)) else {
            return false;
        };
        let Ok(active) = application.object("ActiveCell") else {
            return false;
        };
        active.integer("Row").ok() == Some(row) && active.integer("Column").ok() == Some(col)
    }

    /// Whether the live selection is exactly the rectangle the fill will write.
    fn selection_covers(
        application: &Object,
        top: u32,
        left: u32,
        bottom: u32,
        right: u32,
    ) -> bool {
        let Ok(selection) = application.object("Selection") else {
            return false;
        };
        excel_bounds(&selection).ok() == Some((top, left, bottom, right))
    }

    fn restore_selection(previous: Option<&Object>) {
        if let Some(previous) = previous {
            // Best effort: the write has landed, and a selection that cannot be restored must
            // not be reported as a failed write.
            let _ = previous.call("Select");
        }
    }

    /// Enter `value` into the selected cell(s) as one native edit: Delete for an empty value,
    /// otherwise the typed entry committed with Ctrl+Enter. Returns false only when no commit was
    /// sent; a partial entry is abandoned with Escape so the cell keeps its text.
    fn enter_entry(value: &str, entry: &str) -> bool {
        if value.is_empty() {
            return native_input::press(CellKey::Delete).is_ok();
        }
        if native_input::type_text(entry).is_err() {
            // Even a fully refused batch may follow one that landed, so the editor can hold a
            // prefix; Escape abandons it uncommitted.
            let _ = native_input::press(CellKey::Escape);
            return false;
        }
        match native_input::commit_entry() {
            // The Return key-down landed, so the value may be committed even though the batch
            // was not completed; the caller's read-back decides, and Escape is not pressed
            // because it could cancel or narrow an entry that already committed.
            CommitOutcome::Delivered | CommitOutcome::MaybeDelivered => true,
            CommitOutcome::NotDelivered => {
                // The text is in the editor but not committed; Escape abandons it.
                let _ = native_input::press(CellKey::Escape);
                false
            }
        }
    }

    /// Enter `value` for a cell edit. Only an arithmetic formula inside the narrow grammar is
    /// typed as a formula; every other formula-like value carries the literal-text prefix so
    /// Excel stores it as text.
    fn enter_value(value: &str) -> bool {
        let entry = entry_text(value);
        enter_entry(value, &entry)
    }

    /// Enter `value` as literal text even when it looks like a formula. The live gate's region
    /// fill types this way, so its read-back compares displayed text to the value it typed.
    fn enter_literal(value: &str) -> bool {
        let entry = format!("{}{value}", literal_prefix(value));
        enter_entry(value, &entry)
    }

    /// A cell read that tolerates the moment right after a typed commit, while Excel may still
    /// be busy. A read that never succeeds stays `None` rather than guessing.
    fn settled_cell_text(sheet: &Object, row: u32, col: u32) -> Option<String> {
        for _ in 0..10 {
            if let Ok(text) = cell_text(sheet, row, col) {
                return Some(text);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }

    /// The formula source of a cell: `Ok(None)` when the cell plainly holds no formula and `Err`
    /// when the property could not be read.
    fn cell_formula(sheet: &Object, row: u32, col: u32) -> Result<Option<String>, Issue> {
        let cell = sheet.call2_object("Cells", row as i32, col as i32)?;
        if !cell.boolean("HasFormula")? {
            return Ok(None);
        }
        Ok(Some(cell.text("Formula")?))
    }

    /// The formula a cell holds right after a commit. A cell without a formula needs no retry;
    /// only a failed property read is retried while Excel may still be busy.
    fn settled_cell_formula(sheet: &Object, row: u32, col: u32) -> Option<String> {
        for attempt in 0..10 {
            match cell_formula(sheet, row, col) {
                Ok(formula) => return formula,
                Err(_) if attempt + 1 < 10 => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => return None,
            }
        }
        None
    }

    fn refused(reason: ExcelEditReason) -> ExcelEditOutcome {
        ExcelEditOutcome::Refused(ExcelEditRefusal::new(reason))
    }

    /// The write half. The full gate runs before the permit and again immediately before any
    /// input is sent, so a document switch, moved target, new composition or changed cell in the
    /// meantime is refused instead of overwritten.
    fn apply_inner(
        application: &Object,
        edit: ExcelEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
        permit: WritePermit,
    ) -> Result<ExcelEditOutcome, Issue> {
        // A range-cell ref keeps the range target so its receipt maps back to the same ref
        // form; the write still reads the rectangle's bounds to confirm the target did not move.
        let range_bounds = (edit.target == ExcelTarget::Range).then_some(edit.bounds);
        let state = excel_write_state(application, edit.target, range_bounds)?;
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
        let state = excel_write_state(application, edit.target, range_bounds)?;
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
        if let Some(reason) = cell_input_blocker(&cell)? {
            return Ok(refused(reason));
        }
        let formula_before = cell_formula(&state.sheet_object, edit.row, edit.col)
            .unwrap_or(None)
            .map(|formula| normalize_formula(&formula));
        // A formula may point at an existing cell that already depends on this one, which Excel
        // rejects with a circular-reference modal. This probe makes COM calls, so it runs before
        // the selection work and the final readiness checks that guard the keys.
        match dependents_circular(
            &state.sheet_object,
            &state.document_id,
            &state.workbook_full_name,
            &state.workbook_name,
            &state.sheet,
            (edit.row, edit.col, edit.row, edit.col),
            &edit.replacement,
            deadline,
            cancel,
        )? {
            Some(true) => return Ok(refused(ExcelEditReason::CircularReference)),
            None => return Ok(refused(ExcelEditReason::DependencyCheckIncomplete)),
            Some(false) => {}
        }
        // Typing reaches the foreground window's focused control, so Excel must be in front with
        // its grid focused. A user-granted write may bring it forward from Tweakie's own panel.
        match typing_ready(state.window, edit.user_initiated) {
            TypingReadiness::Ready => {}
            TypingReadiness::NotForeground => {
                return Ok(refused(ExcelEditReason::NotForeground));
            }
            TypingReadiness::GridNotFocused => {
                return Ok(refused(ExcelEditReason::GridNotFocused));
            }
        }
        let previous = application.object("Selection").ok();
        cell.call("Select")?;
        if !active_cell_is(application, edit.row, edit.col) {
            restore_selection(previous.as_ref());
            return Ok(refused(ExcelEditReason::TargetMoved));
        }
        if !grid_has_focus(state.window) {
            restore_selection(previous.as_ref());
            return Ok(refused(ExcelEditReason::GridNotFocused));
        }
        if excel_ime_composing(application) {
            restore_selection(previous.as_ref());
            return Ok(refused(ExcelEditReason::ImeComposing));
        }
        // The selection work above makes COM calls; the foreground can change before the input,
        // so the last check sits immediately before the keys.
        match typing_ready(state.window, edit.user_initiated) {
            TypingReadiness::Ready => {}
            TypingReadiness::NotForeground => {
                restore_selection(previous.as_ref());
                return Ok(refused(ExcelEditReason::NotForeground));
            }
            TypingReadiness::GridNotFocused => {
                restore_selection(previous.as_ref());
                return Ok(refused(ExcelEditReason::GridNotFocused));
            }
        }
        // The one side-effecting step: a native entry of the value, committed as a single Excel
        // edit so one Ctrl+Z takes it back.
        if !enter_value(&edit.replacement) {
            restore_selection(previous.as_ref());
            return Ok(refused(ExcelEditReason::InputNotAccepted));
        }

        // The write is done. Every observation below is best effort: an unreadable receipt must
        // not become an error the caller retries, because that would write twice.
        let formula_entry = enters_as_formula(&edit.replacement);
        let read_back = settled_cell_text(&state.sheet_object, edit.row, edit.col);
        let formula_after = if formula_entry {
            settled_cell_formula(&state.sheet_object, edit.row, edit.col)
                .map(|formula| normalize_formula(&formula))
        } else {
            None
        };
        let verified = if formula_entry {
            formula_after.as_deref() == Some(normalize_formula(&edit.replacement).as_str())
        } else {
            read_back.as_deref() == Some(edit.replacement.as_str())
        };
        restore_selection(previous.as_ref());
        let hash = read_back
            .as_deref()
            .map(|text| cell_hash(&state.sheet, edit.row, edit.col, text, &edit));
        // A formula can display the same text as before (3 → =1+2) or replace a formula with a
        // literal of the same text, so equal display hashes alone do not mean nothing changed.
        let changed = match &hash {
            None => false,
            Some(hash) if hash != &edit.expected_hash => true,
            Some(_) if formula_entry => formula_after.as_deref() != formula_before.as_deref(),
            Some(_) => formula_before.is_some(),
        };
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
        let hash = settled_cell_text(&sheet, undo.row, undo.col).map(|text| {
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
        let state = excel_write_state(application, ExcelTarget::Selection, None)?;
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
        // A validation rule anywhere in the rectangle can turn the one commit into a modal
        // dialog; the gate refuses the whole fill before the permission is asked for.
        for (cell_row, cell_col, _) in &before {
            let cell =
                state
                    .sheet_object
                    .call2_object("Cells", *cell_row as i32, *cell_col as i32)?;
            if let Some(reason) = cell_input_blocker(&cell)? {
                return Ok(fill_refused(reason));
            }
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
        let state = excel_write_state(application, ExcelTarget::Selection, None)?;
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
        match typing_ready(state.window, fill.user_initiated) {
            TypingReadiness::Ready => {}
            TypingReadiness::NotForeground => {
                return Ok(fill_refused(ExcelEditReason::NotForeground));
            }
            TypingReadiness::GridNotFocused => {
                return Ok(fill_refused(ExcelEditReason::GridNotFocused));
            }
        }
        range.call("Select")?;
        if !selection_covers(application, top, left, bottom, right) {
            return Ok(fill_refused(ExcelEditReason::TargetMoved));
        }
        if !grid_has_focus(state.window) {
            return Ok(fill_refused(ExcelEditReason::GridNotFocused));
        }
        if excel_ime_composing(application) {
            return Ok(fill_refused(ExcelEditReason::ImeComposing));
        }
        // The selection work above makes COM calls; the foreground can change before the input,
        // so the last check sits immediately before the keys.
        match typing_ready(state.window, fill.user_initiated) {
            TypingReadiness::Ready => {}
            TypingReadiness::NotForeground => {
                return Ok(fill_refused(ExcelEditReason::NotForeground));
            }
            TypingReadiness::GridNotFocused => {
                return Ok(fill_refused(ExcelEditReason::GridNotFocused));
            }
        }
        // One typed entry committed into the selected rectangle: one Excel edit, one undo step.
        // The gate fill types literal text so a formula-like value is stored as proposed.
        if !enter_literal(&fill.value) {
            return Ok(fill_refused(ExcelEditReason::InputNotAccepted));
        }
        let fill_time = started.elapsed();

        let mut verified = true;
        let mut changed = false;
        let mut readable = true;
        let mut after = Vec::with_capacity(before.len());
        for (cell_row, cell_col, _) in &before {
            let Some(text) = settled_cell_text(&state.sheet_object, *cell_row, *cell_col) else {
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
                        let Some(now) =
                            settled_cell_text(&state.sheet_object, *cell_row, *cell_col)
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

    fn check_range_fill_target(
        state: &ExcelWriteState,
        fill: &ExcelRangeFill,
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

    /// Read every cell of a rectangle as snapshot cells; an unreadable one is an error, never
    /// skipped as if the cell were empty.
    fn read_range_cells(
        sheet: &Object,
        bounds: (u32, u32, u32, u32),
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Vec<ExcelCellSnapshot>, Issue> {
        let (top, left, bottom, right) = bounds;
        let mut cells = Vec::new();
        let mut row = top;
        while row <= bottom {
            let mut col = left;
            while col <= right {
                check(deadline, cancel)?;
                let cell = sheet
                    .call2_object("Cells", row as i32, col as i32)
                    .map_err(|error| {
                        Issue::new(
                            IssueKind::Failed,
                            format!("an Excel cell could not be read: {}", error.message),
                        )
                    })?;
                let text = cell.text_or_empty("Text").map_err(|error| {
                    Issue::new(
                        IssueKind::Failed,
                        format!("an Excel cell's text could not be read: {}", error.message),
                    )
                })?;
                let occupied = cell_occupied(&cell, &text);
                cells.push(ExcelCellSnapshot {
                    row,
                    col,
                    text,
                    occupied,
                });
                col += 1;
            }
            row += 1;
        }
        Ok(cells)
    }

    /// Refuse a rectangle when any cell carries a data-validation rule.
    fn range_input_blocker(
        sheet: &Object,
        cells: &[ExcelCellSnapshot],
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<ExcelEditReason>, Issue> {
        for cell in cells {
            check(deadline, cancel)?;
            let object = sheet.call2_object("Cells", cell.row as i32, cell.col as i32)?;
            if let Some(reason) = cell_input_blocker(&object)? {
                return Ok(Some(reason));
            }
        }
        Ok(None)
    }

    fn range_refused(reason: ExcelEditReason) -> ExcelRangeFillOutcome {
        ExcelRangeFillOutcome::Refused(ExcelEditRefusal::new(reason))
    }

    /// One rectangle in absolute 1-based sheet bounds.
    type ExcelRect = (u32, u32, u32, u32);

    /// One dependency area with the worksheet it lives on, so a cross-sheet dependent can still
    /// be traversed through its own sheet.
    #[derive(Clone)]
    struct DependencyArea {
        worksheet: Object,
        document_id: String,
        workbook_full_name: String,
        workbook_name: String,
        sheet_name: String,
        bounds: ExcelRect,
    }

    /// One dependency answer: Excel could not provide the property, an area answer was partly
    /// unreadable, it was too large to inspect, or it is the areas it named.
    enum DependencyAreas {
        Unavailable,
        Incomplete,
        Overflow,
        Areas(Vec<DependencyArea>),
    }

    /// The most areas one dependency property result may hold before the formula-cycle check
    /// treats the answer as overflow rather than enumerating it.
    const MAX_DEPENDENCY_AREAS: i32 = 64;

    /// The most dependency answers one formula-cycle check may read while walking dependents
    /// transitively. Covers a 100-cell range fill with a few hops per filled cell.
    const MAX_DEPENDENCY_QUERIES: usize = 512;

    /// The most cells one dependency probe rectangle may cover before its answer is treated as
    /// unavailable instead of asking Excel to enumerate a sheet-sized range.
    const MAX_PRECEDENT_CELLS: u64 = 1024;

    /// The areas of the `Dependents` or `Precedents` range property for `bounds` on `worksheet`,
    /// retaining each area's owning worksheet. A missing property is an empty answer (Excel
    /// returns `Nothing` when nothing depends on the range); a failed property read is
    /// `Unavailable`; an unreadable or oversized area answer is `Incomplete` or `Overflow`.
    fn worksheet_dependency_areas(
        worksheet: &Object,
        bounds: ExcelRect,
        property: &str,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<DependencyAreas, Issue> {
        check(deadline, cancel)?;
        let Ok(target) = worksheet.call_text_object("Range", &range_address(bounds)) else {
            return Ok(DependencyAreas::Unavailable);
        };
        let relation = match target.object_or_missing(property) {
            Ok(Some(relation)) => relation,
            Ok(None) => return Ok(DependencyAreas::Areas(Vec::new())),
            Err(_) => return Ok(DependencyAreas::Unavailable),
        };
        let areas = match relation.object_or_missing("Areas") {
            Ok(Some(areas)) => areas,
            Ok(None) => return Ok(DependencyAreas::Areas(Vec::new())),
            Err(_) => return Ok(DependencyAreas::Unavailable),
        };
        let Ok(count) = areas.integer("Count") else {
            return Ok(DependencyAreas::Incomplete);
        };
        if count <= 0 {
            return Ok(DependencyAreas::Areas(Vec::new()));
        }
        if count > MAX_DEPENDENCY_AREAS {
            return Ok(DependencyAreas::Overflow);
        }
        let mut rectangles = Vec::with_capacity(count as usize);
        for index in 1..=count {
            check(deadline, cancel)?;
            let Ok(area) = areas.call_object("Item", index) else {
                return Ok(DependencyAreas::Incomplete);
            };
            let Ok(area_worksheet) = area.object("Worksheet") else {
                return Ok(DependencyAreas::Incomplete);
            };
            let Ok(area_sheet) = area_worksheet.text("Name") else {
                return Ok(DependencyAreas::Incomplete);
            };
            let Ok(workbook) = area_worksheet.object("Parent") else {
                return Ok(DependencyAreas::Incomplete);
            };
            let full_name = workbook.text("FullName");
            let name = workbook.text("Name");
            let (full_name, name) = match (full_name, name) {
                (Ok(full_name), Ok(name))
                    if !full_name.trim().is_empty() || !name.trim().is_empty() =>
                {
                    (full_name, name)
                }
                (Ok(full_name), _) if !full_name.trim().is_empty() => (full_name, String::new()),
                (_, Ok(name)) if !name.trim().is_empty() => (String::new(), name),
                _ => return Ok(DependencyAreas::Incomplete),
            };
            let area_document_id = workbook_identity(&full_name, &name).0;
            if area_document_id.is_empty() {
                return Ok(DependencyAreas::Incomplete);
            }
            let Ok(area_bounds) = excel_bounds(&area) else {
                return Ok(DependencyAreas::Incomplete);
            };
            rectangles.push(DependencyArea {
                worksheet: area_worksheet,
                document_id: area_document_id,
                workbook_full_name: full_name,
                workbook_name: name,
                sheet_name: area_sheet,
                bounds: area_bounds,
            });
        }
        Ok(DependencyAreas::Areas(rectangles))
    }

    /// Whether entering `value` into every cell of `bounds` would close a dependency cycle
    /// through a formula already on the sheet. Cycles inside the rectangle are checked purely
    /// earlier; here Excel's own dependency information is walked transitively in the dependents
    /// direction from each filled cell that has references, so a chain of existing formulas
    /// between a new reference and a filled cell is followed to its end, across sheets when the
    /// chain leaves the active sheet. Every reached active-sheet cell is compared with every new
    /// formula reference, and a hit adds an edge from that cell to the filled cell whose
    /// dependents reached it; a cycle in that graph over the filled cells is the circular
    /// reference Excel would reject. Large dependent areas are tiled into bounded probes. `Ok(None)`
    /// means a dependency answer was unreadable or overflowed or the walk exceeded its budget,
    /// so the caller refuses without claiming a circular reference.
    #[allow(clippy::too_many_arguments)]
    fn dependents_circular(
        sheet: &Object,
        document_id: &str,
        workbook_full_name: &str,
        workbook_name: &str,
        sheet_name: &str,
        bounds: ExcelRect,
        value: &str,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<bool>, Issue> {
        if !enters_as_formula(value) {
            return Ok(Some(false));
        }
        let (top, left, bottom, right) = bounds;
        let mut cells = Vec::new();
        for row in top..=bottom {
            for col in left..=right {
                cells.push((row, col));
            }
        }
        let references: Vec<Vec<ExcelRect>> = cells
            .iter()
            .map(|&(row, col)| {
                shifted_references(value, i64::from(row - top), i64::from(col - left))
            })
            .collect();
        if references.iter().all(Vec::is_empty) {
            return Ok(Some(false));
        }
        let reached = |rectangles: &[ExcelRect]| -> Vec<usize> {
            cells
                .iter()
                .enumerate()
                .filter(|&(_, &(row, col))| {
                    rectangles
                        .iter()
                        .any(|&(r1, c1, r2, c2)| row >= r1 && row <= r2 && col >= c1 && col <= c2)
                })
                .map(|(index, _)| index)
                .collect()
        };
        let mut edges = vec![Vec::new(); cells.len()];
        for (from, references) in references.iter().enumerate() {
            for reference in references {
                edges[from].extend(reached(std::slice::from_ref(reference)));
            }
        }
        if has_cycle(&edges) {
            return Ok(Some(true));
        }
        let initial =
            match worksheet_dependency_areas(sheet, bounds, "Dependents", deadline, cancel)? {
                DependencyAreas::Unavailable
                | DependencyAreas::Incomplete
                | DependencyAreas::Overflow => return Ok(None),
                DependencyAreas::Areas(areas) if areas.is_empty() => return Ok(Some(false)),
                DependencyAreas::Areas(areas) => areas,
            };
        let mut queries = 1usize;
        // The same queried rectangle on the same sheet yields the same dependents, so it is
        // asked only once.
        let mut cache: Vec<(String, String, String, ExcelRect, Vec<DependencyArea>)> =
            if cells.len() == 1 {
                vec![(
                    document_id.to_owned(),
                    workbook_full_name.to_owned(),
                    sheet_name.to_owned(),
                    bounds,
                    initial,
                )]
            } else {
                Vec::new()
            };
        let on_active_sheet = |area: &DependencyArea| -> bool {
            let same_workbook = area.document_id == document_id
                || (area.workbook_name == workbook_name
                    && (area.workbook_full_name.trim().is_empty()
                        || workbook_full_name.trim().is_empty()));
            same_workbook && area.sheet_name == sheet_name
        };
        for (origin_index, &(origin_row, origin_col)) in cells.iter().enumerate() {
            if references[origin_index].is_empty() {
                continue;
            }
            let origin = DependencyArea {
                worksheet: sheet.clone(),
                document_id: document_id.to_owned(),
                workbook_full_name: workbook_full_name.to_owned(),
                workbook_name: workbook_name.to_owned(),
                sheet_name: sheet_name.to_owned(),
                bounds: (origin_row, origin_col, origin_row, origin_col),
            };
            let origin_bounds = origin.bounds;
            let mut frontier = vec![origin];
            let mut seen = vec![(
                document_id.to_owned(),
                workbook_full_name.to_owned(),
                sheet_name.to_owned(),
                origin_bounds,
            )];
            while !frontier.is_empty() {
                check(deadline, cancel)?;
                let mut next = Vec::new();
                for area in frontier {
                    if on_active_sheet(&area) {
                        for (from, references) in references.iter().enumerate() {
                            if references.is_empty() {
                                continue;
                            }
                            if rectangles_intersect(references, std::slice::from_ref(&area.bounds))
                                && !edges[from].contains(&origin_index)
                            {
                                edges[from].push(origin_index);
                            }
                        }
                        if has_cycle(&edges) {
                            return Ok(Some(true));
                        }
                    }
                    let tiles = if range_cells(area.bounds) <= MAX_PRECEDENT_CELLS {
                        1u64
                    } else {
                        let width = u64::from(area.bounds.3 - area.bounds.1 + 1);
                        let height = u64::from(area.bounds.2 - area.bounds.0 + 1);
                        if width > MAX_PRECEDENT_CELLS {
                            width.div_ceil(MAX_PRECEDENT_CELLS).saturating_mul(height)
                        } else {
                            let rows = (MAX_PRECEDENT_CELLS / width).max(1);
                            height.div_ceil(rows)
                        }
                    };
                    if tiles > (MAX_DEPENDENCY_QUERIES - queries).max(1) as u64 {
                        return Ok(None);
                    }
                    let probes = if tiles == 1 {
                        vec![area.bounds]
                    } else {
                        tile_rectangle(area.bounds, MAX_PRECEDENT_CELLS)
                    };
                    for probe in probes {
                        check(deadline, cancel)?;
                        let dependents = if let Some((_, _, _, _, cached)) = cache.iter().find(
                            |(document_id, workbook_full_name, sheet_name, rectangle, _)| {
                                *document_id == area.document_id
                                    && *workbook_full_name == area.workbook_full_name
                                    && *sheet_name == area.sheet_name
                                    && *rectangle == probe
                            },
                        ) {
                            cached.clone()
                        } else {
                            if queries >= MAX_DEPENDENCY_QUERIES {
                                return Ok(None);
                            }
                            queries += 1;
                            match worksheet_dependency_areas(
                                &area.worksheet,
                                probe,
                                "Dependents",
                                deadline,
                                cancel,
                            )? {
                                DependencyAreas::Areas(areas) => {
                                    cache.push((
                                        area.document_id.clone(),
                                        area.workbook_full_name.clone(),
                                        area.sheet_name.clone(),
                                        probe,
                                        areas.clone(),
                                    ));
                                    areas
                                }
                                DependencyAreas::Overflow
                                | DependencyAreas::Incomplete
                                | DependencyAreas::Unavailable => return Ok(None),
                            }
                        };
                        for dependent in dependents {
                            let pieces = if on_active_sheet(&dependent) {
                                subtract_rectangle(dependent.bounds, bounds)
                            } else {
                                vec![dependent.bounds]
                            };
                            for piece in pieces {
                                if seen.iter().any(
                                    |(seen_document, seen_full, seen_sheet, outer)| {
                                        *seen_document == dependent.document_id
                                            && *seen_full == dependent.workbook_full_name
                                            && *seen_sheet == dependent.sheet_name
                                            && rectangle_contains(*outer, piece)
                                    },
                                ) {
                                    continue;
                                }
                                seen.push((
                                    dependent.document_id.clone(),
                                    dependent.workbook_full_name.clone(),
                                    dependent.sheet_name.clone(),
                                    piece,
                                ));
                                if !next.iter().any(|existing: &DependencyArea| {
                                    existing.document_id == dependent.document_id
                                        && existing.workbook_full_name
                                            == dependent.workbook_full_name
                                        && existing.sheet_name == dependent.sheet_name
                                        && existing.bounds == piece
                                }) {
                                    next.push(DependencyArea {
                                        worksheet: dependent.worksheet.clone(),
                                        document_id: dependent.document_id.clone(),
                                        workbook_full_name: dependent.workbook_full_name.clone(),
                                        workbook_name: dependent.workbook_name.clone(),
                                        sheet_name: dependent.sheet_name.clone(),
                                        bounds: piece,
                                    });
                                }
                            }
                        }
                    }
                }
                frontier = next;
            }
        }
        Ok(Some(has_cycle(&edges)))
    }

    fn rectangle_contains(outer: ExcelRect, inner: ExcelRect) -> bool {
        outer.0 <= inner.0 && outer.1 <= inner.1 && outer.2 >= inner.2 && outer.3 >= inner.3
    }

    /// The tool-facing range fill. Every cell must still be empty and the rectangle must still
    /// hash to the read's hash; one typed commit enters the value into the selected rectangle as
    /// one native edit, and the read-back names the rectangle's new hash. The undo is left to
    /// the user, so `undo_record_closed` only says one Ctrl+Z would take it back.
    fn fill_range_inner(
        application: &Object,
        fill: ExcelRangeFill,
        deadline: Option<Instant>,
        cancel: &Cancel,
        permit: WritePermit,
    ) -> Result<ExcelRangeFillOutcome, Issue> {
        let state = excel_write_state(application, ExcelTarget::Range, Some(fill.bounds))?;
        check(deadline, cancel)?;
        if let Some(reason) = check_range_fill_target(&state, &fill) {
            return Ok(range_refused(reason));
        }
        let before = read_range_cells(&state.sheet_object, fill.bounds, deadline, cancel)?;
        if before.iter().any(|cell| cell.occupied) {
            return Ok(range_refused(ExcelEditReason::RangeNotEmpty));
        }
        if range_hash(&fill.document_id, &state.sheet, fill.bounds, &before) != fill.expected_hash {
            return Ok(range_refused(ExcelEditReason::TargetChanged));
        }
        // A validation rule anywhere in the rectangle can turn the one commit into a modal
        // dialog; the gate refuses the whole fill before the permission is asked for.
        if let Some(reason) = range_input_blocker(&state.sheet_object, &before, deadline, cancel)? {
            return Ok(range_refused(reason));
        }
        if excel_ime_composing(application) {
            return Ok(range_refused(ExcelEditReason::ImeComposing));
        }
        if !permit.begin() {
            return Err(Issue::new(
                IssueKind::Cancelled,
                "the Excel range fill was not started because its caller stopped waiting",
            ));
        }
        let state = excel_write_state(application, ExcelTarget::Range, Some(fill.bounds))?;
        if let Some(reason) = check_range_fill_target(&state, &fill) {
            return Ok(range_refused(reason));
        }
        let before_now = read_range_cells(&state.sheet_object, fill.bounds, deadline, cancel)?;
        if before_now != before {
            let reason = if before_now.iter().any(|cell| cell.occupied) {
                ExcelEditReason::RangeNotEmpty
            } else {
                ExcelEditReason::TargetChanged
            };
            return Ok(range_refused(reason));
        }
        // A rule added while the permit was answered would also raise a modal on commit.
        if let Some(reason) =
            range_input_blocker(&state.sheet_object, &before_now, deadline, cancel)?
        {
            return Ok(range_refused(reason));
        }
        if excel_ime_composing(application) {
            return Ok(range_refused(ExcelEditReason::ImeComposing));
        }
        // A formula may point at an existing cell that already depends on a filled cell, which
        // Excel rejects with a circular-reference modal. This probe makes COM calls, so it runs
        // before the selection work and the final readiness checks that guard the keys.
        match dependents_circular(
            &state.sheet_object,
            &state.document_id,
            &state.workbook_full_name,
            &state.workbook_name,
            &state.sheet,
            fill.bounds,
            &fill.replacement,
            deadline,
            cancel,
        )? {
            Some(true) => return Ok(range_refused(ExcelEditReason::CircularReference)),
            None => return Ok(range_refused(ExcelEditReason::DependencyCheckIncomplete)),
            Some(false) => {}
        }
        let (top, left, bottom, right) = fill.bounds;
        let focus_before = foreground();
        let previous = application.object("Selection").ok();
        let range = state
            .sheet_object
            .call_text_object("Range", &range_address(fill.bounds))?;
        match typing_ready(state.window, fill.user_initiated) {
            TypingReadiness::Ready => {}
            TypingReadiness::NotForeground => {
                return Ok(range_refused(ExcelEditReason::NotForeground));
            }
            TypingReadiness::GridNotFocused => {
                return Ok(range_refused(ExcelEditReason::GridNotFocused));
            }
        }
        range.call("Select")?;
        if !selection_covers(application, top, left, bottom, right) {
            restore_selection(previous.as_ref());
            return Ok(range_refused(ExcelEditReason::TargetMoved));
        }
        if !grid_has_focus(state.window) {
            restore_selection(previous.as_ref());
            return Ok(range_refused(ExcelEditReason::GridNotFocused));
        }
        if excel_ime_composing(application) {
            restore_selection(previous.as_ref());
            return Ok(range_refused(ExcelEditReason::ImeComposing));
        }
        // The selection work above makes COM calls; the foreground can change before the input,
        // so the last check sits immediately before the keys.
        match typing_ready(state.window, fill.user_initiated) {
            TypingReadiness::Ready => {}
            TypingReadiness::NotForeground => {
                restore_selection(previous.as_ref());
                return Ok(range_refused(ExcelEditReason::NotForeground));
            }
            TypingReadiness::GridNotFocused => {
                restore_selection(previous.as_ref());
                return Ok(range_refused(ExcelEditReason::GridNotFocused));
            }
        }
        // One typed entry committed into the selected rectangle: one Excel edit, one undo step.
        if !enter_value(&fill.replacement) {
            restore_selection(previous.as_ref());
            return Ok(range_refused(ExcelEditReason::InputNotAccepted));
        }
        let formula_entry = enters_as_formula(&fill.replacement);
        let target_formula = normalize_formula(&fill.replacement);
        let mut verified = true;
        let mut readable = true;
        let mut after = Vec::with_capacity(before.len());
        for cell in &before {
            let Some(text) = settled_cell_text(&state.sheet_object, cell.row, cell.col) else {
                readable = false;
                verified = false;
                continue;
            };
            // A formula fill leaves content even when its displayed text is empty, and an empty
            // literal entry must report a leftover formula as content, so both read the formula.
            let formula = if formula_entry || text.is_empty() {
                settled_cell_formula(&state.sheet_object, cell.row, cell.col)
            } else {
                None
            };
            // Ctrl+Enter adjusts relative references for each selected cell, so only the
            // top-left cell must hold the entered source; every other cell must hold a formula.
            let cell_verified = if formula_entry {
                match ((cell.row, cell.col) == (top, left), &formula) {
                    (true, Some(formula)) => normalize_formula(formula) == target_formula,
                    (false, Some(_)) => true,
                    _ => false,
                }
            } else {
                text == fill.replacement
            };
            verified &= cell_verified;
            let occupied = formula.is_some() || !text.is_empty();
            after.push(ExcelCellSnapshot {
                row: cell.row,
                col: cell.col,
                text,
                occupied,
            });
        }
        restore_selection(previous.as_ref());
        let hash =
            readable.then(|| range_hash(&fill.document_id, &state.sheet, fill.bounds, &after));
        let changed = readable && hash.as_deref() != Some(fill.expected_hash.as_str());
        Ok(ExcelRangeFillOutcome::Filled(ExcelRangeFillReceipt {
            document_id: fill.document_id.clone(),
            sheet: state.sheet,
            bounds: fill.bounds,
            cells: before.len(),
            hash,
            verified,
            changed,
            undo_record_closed: verified && changed,
            effects: ExcelEditEffects {
                focus_changed: focus_before != foreground(),
            },
        }))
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
        fn typing_targets_only_the_bound_window_or_our_own_panel() {
            let bound = 40;
            let own = 9;
            assert_eq!(
                classify_foreground(bound, bound, 7, own),
                TypingForeground::Bound
            );
            assert_eq!(
                classify_foreground(50, bound, own, own),
                TypingForeground::OwnPanel
            );
            // Another app's window: its pid is neither Excel's nor ours.
            assert_eq!(
                classify_foreground(50, bound, 7, own),
                TypingForeground::Other
            );
            // No foreground window at all.
            assert_eq!(
                classify_foreground(0, bound, 0, own),
                TypingForeground::Other
            );
        }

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
