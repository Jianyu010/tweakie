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
    use windows::Win32::System::Com::{
        COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize, DISPATCH_FLAGS, DISPATCH_METHOD,
        DISPATCH_PROPERTYGET, DISPPARAMS, IDispatch,
    };
    use windows::Win32::System::Ole::GetActiveObject;
    use windows::Win32::System::Variant::{
        VARIANT, VT_BOOL, VT_BSTR, VT_DISPATCH, VT_EMPTY, VT_I2, VT_I4, VT_NULL, VariantClear,
    };
    use windows::core::{GUID, IUnknown, Interface, PCWSTR};

    use super::super::{
        OfficeApp, OfficeBackend, OfficeSnapshot, bounded_count, same_path, select_document,
    };

    /// `IID_NULL` is not exported by the generated bindings; IDispatch uses it for the
    /// property/method interface when late binding.
    const IID_NULL: GUID = GUID::zeroed();

    /// The CLSIDs of the three running automation servers.
    const WORD_CLSID: GUID = GUID::from_u128(0x000209FF_0000_0000_C000_000000000046);
    const EXCEL_CLSID: GUID = GUID::from_u128(0x00024500_0000_0000_C000_000000000046);
    const POWERPOINT_CLSID: GUID = GUID::from_u128(0x91493441_5A91_11CF_8700_00AA0060263B);

    // A closed app is the normal "no live position" case, not a failure.
    const MK_E_UNAVAILABLE: i32 = 0x8004_01E3u32 as i32;
    const REGDB_E_CLASSNOTREG: i32 = 0x8004_0154u32 as i32;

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
            let _session = Session::enter()?;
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

    struct Session;

    impl Session {
        fn enter() -> Result<Self, Issue> {
            // Office automation objects are apartment-bound; the worker thread owns this STA
            // until it returns to the provider.
            unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
                .ok()
                .map_err(|error| {
                    Issue::new(
                        IssueKind::Failed,
                        format!("Office COM could not initialize an STA apartment: {error}"),
                    )
                })?;
            Ok(Self)
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }

    /// Attach to an already-running server. `None` means the app is not running: the provider
    /// reports no live state and the reader keeps its saved-file path.
    fn attach(app: OfficeApp) -> Result<Option<Object>, Issue> {
        let clsid = match app {
            OfficeApp::Word => &WORD_CLSID,
            OfficeApp::Excel => &EXCEL_CLSID,
            OfficeApp::PowerPoint => &POWERPOINT_CLSID,
        };
        let mut running: Option<IUnknown> = None;
        match unsafe { GetActiveObject(clsid, None, &mut running) } {
            Ok(()) => {}
            Err(error) if is_not_running(&error) => return Ok(None),
            Err(error) => {
                return Err(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "{} COM could not attach to the running app (HRESULT {:#010x})",
                        app.label(),
                        error.code().0 as u32
                    ),
                ));
            }
        }
        let running = running.ok_or_else(|| {
            Issue::new(
                IssueKind::Failed,
                format!("{} COM returned no running instance", app.label()),
            )
        })?;
        let dispatch: IDispatch = running.cast().map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!(
                    "{} COM did not expose IDispatch (HRESULT {:#010x})",
                    app.label(),
                    error.code().0 as u32
                ),
            )
        })?;
        Ok(Some(Object(dispatch)))
    }

    fn is_not_running(error: &windows::core::Error) -> bool {
        matches!(error.code().0, MK_E_UNAVAILABLE | REGDB_E_CLASSNOTREG)
    }

    /// A value read from one IDispatch call. COM objects are cloned (AddRef) before the result
    /// variant is cleared.
    enum Value {
        Empty,
        Int(i32),
        Bool(bool),
        Text(String),
        Object(Object),
    }

    /// One automation object. It lives and dies on the worker's STA thread.
    struct Object(IDispatch);

    impl Object {
        fn object(&self, name: &str) -> Result<Self, Issue> {
            match self.invoke(name, DISPATCH_PROPERTYGET, &mut [])? {
                Value::Object(object) => Ok(object),
                _ => Err(type_issue(name, "an object")),
            }
        }

        fn text(&self, name: &str) -> Result<String, Issue> {
            match self.invoke(name, DISPATCH_PROPERTYGET, &mut [])? {
                Value::Text(text) => Ok(text),
                _ => Err(type_issue(name, "text")),
            }
        }

        fn integer(&self, name: &str) -> Result<i32, Issue> {
            match self.invoke(name, DISPATCH_PROPERTYGET, &mut [])? {
                Value::Int(value) => Ok(value),
                _ => Err(type_issue(name, "an integer")),
            }
        }

        fn boolean(&self, name: &str) -> Result<bool, Issue> {
            match self.invoke(name, DISPATCH_PROPERTYGET, &mut [])? {
                Value::Bool(value) => Ok(value),
                _ => Err(type_issue(name, "a boolean")),
            }
        }

        fn call_object(&self, name: &str, arg: i32) -> Result<Self, Issue> {
            let mut args = [integer_argument(arg)];
            match self.invoke(name, DISPATCH_METHOD | DISPATCH_PROPERTYGET, &mut args)? {
                Value::Object(object) => Ok(object),
                _ => Err(type_issue(name, "an object")),
            }
        }

        fn call_integer(&self, name: &str, arg: i32) -> Result<i32, Issue> {
            let mut args = [integer_argument(arg)];
            match self.invoke(name, DISPATCH_METHOD | DISPATCH_PROPERTYGET, &mut args)? {
                Value::Int(value) => Ok(value),
                _ => Err(type_issue(name, "an integer")),
            }
        }

        fn invoke(
            &self,
            name: &str,
            flags: DISPATCH_FLAGS,
            args: &mut [VARIANT],
        ) -> Result<Value, Issue> {
            let mut dispid = 0;
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let pointer = PCWSTR(wide.as_ptr());
            unsafe { self.0.GetIDsOfNames(&IID_NULL, &pointer, 1, 0, &mut dispid) }.map_err(
                |error| {
                    Issue::new(
                        IssueKind::Failed,
                        format!(
                            "Office has no property named {name} (HRESULT {:#010x})",
                            error.code().0 as u32
                        ),
                    )
                },
            )?;
            let params = DISPPARAMS {
                rgvarg: args.as_mut_ptr(),
                rgdispidNamedArgs: std::ptr::null_mut(),
                cArgs: args.len() as u32,
                cNamedArgs: 0,
            };
            let mut result = ManagedVariant::default();
            let outcome = unsafe {
                self.0.Invoke(
                    dispid,
                    &IID_NULL,
                    0,
                    flags,
                    &params,
                    Some(&mut result.0),
                    None,
                    None,
                )
            };
            // Integer arguments own nothing, but clearing is still the correct contract.
            for arg in args {
                unsafe {
                    let _ = VariantClear(arg);
                }
            }
            outcome.map_err(|error| {
                Issue::new(
                    IssueKind::Failed,
                    format!(
                        "Office could not read {name} (HRESULT {:#010x})",
                        error.code().0 as u32
                    ),
                )
            })?;
            take_value(&result)
        }
    }

    #[derive(Default)]
    struct ManagedVariant(VARIANT);

    impl Drop for ManagedVariant {
        fn drop(&mut self) {
            unsafe {
                let _ = VariantClear(&mut self.0);
            }
        }
    }

    fn integer_argument(value: i32) -> VARIANT {
        let mut variant = VARIANT::default();
        unsafe {
            let inner = &mut *variant.Anonymous.Anonymous;
            inner.vt = VT_I4;
            inner.Anonymous.lVal = value;
        }
        variant
    }

    fn take_value(value: &ManagedVariant) -> Result<Value, Issue> {
        unsafe {
            let variant = &value.0.Anonymous.Anonymous;
            match variant.vt {
                VT_EMPTY | VT_NULL => Ok(Value::Empty),
                VT_BOOL => Ok(Value::Bool(variant.Anonymous.boolVal.0 != 0)),
                VT_I4 => Ok(Value::Int(variant.Anonymous.lVal)),
                VT_I2 => Ok(Value::Int(variant.Anonymous.iVal as i32)),
                VT_BSTR => Ok(Value::Text(variant.Anonymous.bstrVal.to_string())),
                VT_DISPATCH => match (*variant.Anonymous.pdispVal).clone() {
                    Some(object) => Ok(Value::Object(Object(object))),
                    None => Ok(Value::Empty),
                },
                other => Err(Issue::new(
                    IssueKind::Failed,
                    format!("Office returned an unsupported value type {}", other.0),
                )),
            }
        }
    }

    fn type_issue(name: &str, expected: &str) -> Issue {
        Issue::new(
            IssueKind::Failed,
            format!("Office reported {name} as something other than {expected}"),
        )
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
                        // A selected chart or shape has no cell address; that is not a failure
                        // of the sheet metadata that was already read.
                        _ => notes.push(Issue::new(
                            IssueKind::Downgraded,
                            "the active Excel selection is not a cell range; its address was not \
                             read",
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

    fn counted(count: i32, noun: &str) -> String {
        if count == 1 {
            format!("1 {noun}")
        } else {
            format!("{count} {noun}s")
        }
    }

    fn check(deadline: Option<Instant>, cancel: &Cancel) -> Result<(), Issue> {
        if cancel.is_cancelled() {
            return Err(Issue::new(
                IssueKind::Cancelled,
                "the Office live read was cancelled",
            ));
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(Issue::new(
                IssueKind::OverBudget,
                "the Office live read ran out of time",
            ));
        }
        Ok(())
    }
}

#[cfg(windows)]
pub(crate) use binding::ComBackend;
