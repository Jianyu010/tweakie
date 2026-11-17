//! The Windows COM binding for the WPS live adapter (#235).
//!
//! WPS registers the `KWPS.Application`, `KET.Application` and `KWPP.Application` ProgIDs. A
//! ProgID is resolved to its CLSID and attached through `GetActiveObject`, so a closed WPS is
//! never started: there is no `CoCreateInstance` path. Every call is a property get or a
//! read-only method; Open, Save, Close and Activate are never called and no text or cell value
//! is read.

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

    use crate::adapters::dispatch::{self, Object, Session};

    use super::super::{
        WpsApp, WpsBackend, WpsSnapshot, bounded_count, counted, same_path, select_document,
    };

    // Writer's read-only enum arguments, compatible with the Word object model.
    const WD_ACTIVE_END_PAGE_NUMBER: i32 = 3;
    const WD_STATISTIC_PAGES: i32 = 2;
    /// The page number Word-compatible views return when they cannot paginate.
    const WD_UNDEFINED_PAGE: i32 = 9_999_999;

    pub(crate) struct ComBackend;

    impl WpsBackend for ComBackend {
        fn snapshot(
            &self,
            app: WpsApp,
            target: Option<&Path>,
            deadline: Option<Instant>,
            cancel: &Cancel,
        ) -> Result<Option<WpsSnapshot>, Issue> {
            let _session = Session::enter("WPS")?;
            let Some(application) = attach(app)? else {
                return Ok(None);
            };
            check(deadline, cancel)?;
            let (collection_name, active_property, metadata) = match app {
                WpsApp::Writer => ("Documents", "ActiveDocument", writer_metadata as Metadata),
                WpsApp::Spreadsheet => (
                    "Workbooks",
                    "ActiveWorkbook",
                    spreadsheet_metadata as Metadata,
                ),
                WpsApp::Presentation => (
                    "Presentations",
                    "ActivePresentation",
                    presentation_metadata as Metadata,
                ),
            };
            let collection = application.object(collection_name)?;
            read_application(
                &application,
                &collection,
                active_property,
                target,
                app,
                deadline,
                cancel,
                metadata,
            )
        }
    }

    /// Attach to an already-running WPS app by ProgID. `None` means it is closed or not
    /// installed.
    fn attach(app: WpsApp) -> Result<Option<Object>, Issue> {
        dispatch::attach_progid(app.progid(), app.label())
    }

    type Metadata = fn(&Object, &Object, bool, &mut WpsSnapshot, &mut Vec<Issue>);

    struct DocumentEntry {
        /// What the focused window can be compared against: the full name, or the display name
        /// of an unsaved document.
        identifier: String,
        full_name: String,
        path_hint: String,
        name: String,
        object: Object,
    }

    struct DocumentList {
        entries: Vec<DocumentEntry>,
        notes: Vec<Issue>,
    }

    /// Enumerate a `Documents`/`Workbooks`/`Presentations` collection. An unsaved document has
    /// an empty `FullName`; it is kept by its display name so its live state can be reported.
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
            let full_name = object.text("FullName").unwrap_or_default();
            let name = object.text("Name").unwrap_or_default();
            if full_name.trim().is_empty() && name.trim().is_empty() {
                skipped += 1;
                continue;
            }
            let path_hint = object.text("Path").unwrap_or_default();
            let identifier = if full_name.trim().is_empty() {
                name.clone()
            } else {
                full_name.clone()
            };
            entries.push(DocumentEntry {
                identifier,
                full_name,
                path_hint,
                name,
                object,
            });
        }
        if skipped > 0 {
            notes.push(Issue::new(
                IssueKind::Downgraded,
                format!("{skipped} open WPS document(s) could not be read and were ignored"),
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
        app: WpsApp,
        deadline: Option<Instant>,
        cancel: &Cancel,
        metadata: Metadata,
    ) -> Result<Option<WpsSnapshot>, Issue> {
        let list = list_documents(collection, deadline, cancel)?;
        if list.entries.is_empty() {
            return Ok(None);
        }
        let identifiers: Vec<String> = list
            .entries
            .iter()
            .map(|entry| entry.identifier.clone())
            .collect();
        let active = application
            .object(active_property)
            .ok()
            .map(|document| {
                let full_name = document.text("FullName").unwrap_or_default();
                if full_name.trim().is_empty() {
                    document.text("Name").unwrap_or_default()
                } else {
                    full_name
                }
            })
            .filter(|active| !active.trim().is_empty());
        let Some(selection) = select_document(&identifiers, active.as_deref(), target, app.label())
        else {
            return Ok(None);
        };
        check(deadline, cancel)?;
        let entry = &list.entries[selection.index];
        let is_active = active
            .as_deref()
            .is_some_and(|active| same_path(active, &entry.identifier));
        let saved = entry.object.boolean("Saved").ok();
        let mut snapshot = WpsSnapshot {
            full_name: entry.full_name.clone(),
            path_hint: entry.path_hint.clone(),
            name: entry.name.clone(),
            saved,
            ..WpsSnapshot::default()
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

    fn writer_metadata(
        _application: &Object,
        document: &Object,
        active: bool,
        snapshot: &mut WpsSnapshot,
        notes: &mut Vec<Issue>,
    ) {
        let mut failed = false;
        match document.call_integer("ComputeStatistics", WD_STATISTIC_PAGES) {
            Ok(pages) if pages >= 0 => snapshot.pages = u32::try_from(pages).ok(),
            _ => notes.push(Issue::new(
                IssueKind::Downgraded,
                "WPS Writer did not report a page count",
            )),
        }
        // `ActiveWindow.Selection` belongs to the active document's window, not necessarily the
        // document the focused path named.
        if !active {
            notes.push(Issue::new(
                IssueKind::Downgraded,
                "the focused WPS Writer document is not the active one; its current page and \
                 selection were not read",
            ));
            return;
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
                        snapshot.selection =
                            Some(format!("range {start}..{end}, length {}", end - start));
                    }
                    _ => failed = true,
                }
                match selection.call_integer("Information", WD_ACTIVE_END_PAGE_NUMBER) {
                    Ok(page) if page > 0 && page < WD_UNDEFINED_PAGE => {
                        let page = u32::try_from(page).ok();
                        if page.is_some_and(|page| snapshot.pages.is_some_and(|pages| page > pages))
                        {
                            notes.push(Issue::new(
                                IssueKind::Downgraded,
                                "WPS Writer reported a current page beyond the document's page \
                                 count; it was not merged",
                            ));
                        } else {
                            snapshot.page = page;
                        }
                    }
                    Ok(_) => notes.push(Issue::new(
                        IssueKind::Downgraded,
                        "WPS Writer's current view does not report a page; the page number was \
                         not merged",
                    )),
                    Err(_) => failed = true,
                }
            }
            Err(_) => failed = true,
        }
        if failed {
            notes.push(Issue::new(
                IssueKind::Downgraded,
                "WPS Writer page/selection metadata could not be read",
            ));
        }
    }

    fn spreadsheet_metadata(
        application: &Object,
        workbook: &Object,
        active: bool,
        snapshot: &mut WpsSnapshot,
        notes: &mut Vec<Issue>,
    ) {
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
                        (Ok(areas), _) if areas > 1 => {
                            snapshot.selection = Some(counted(areas, "area"));
                        }
                        (_, Ok(address)) => snapshot.selection = Some(address),
                        _ => notes.push(Issue::new(
                            IssueKind::Downgraded,
                            "the active WPS Spreadsheet selection is not a cell range; its \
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
                "WPS Spreadsheet sheet/selection metadata could not be read",
            ));
        }
    }

    fn presentation_metadata(
        application: &Object,
        presentation: &Object,
        active: bool,
        snapshot: &mut WpsSnapshot,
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
                        // 1 = slides, 2 = shapes, 3 = text. A text selection still reports its
                        // containing shapes; no text is read.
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
                "WPS Presentation current-slide metadata could not be read",
            ));
        }
    }

    fn check(deadline: Option<Instant>, cancel: &Cancel) -> Result<(), Issue> {
        dispatch::check(deadline, cancel, "WPS")
    }
}

#[cfg(windows)]
pub(crate) use binding::ComBackend;
