//! Office COM live-position adapter (#234, part of #205).
//!
//! Attaches to an already-running `Word.Application`, `Excel.Application` or
//! `PowerPoint.Application` through the Windows ROT (`GetActiveObject`) and reads only
//! properties: the document's `FullName`, display name, `Saved` flag, the current
//! page/sheet/slide, totals and selection metadata. It never starts an app, opens, saves,
//! closes or modifies a document from a read, and reads no document text outside the requested
//! content page. The one write is the Excel cell apply the user authorized: it types the value
//! into the cell the read named, because only a native edit lands in Excel's undo history.
//!
//! The reader consumes this adapter through [`DocumentPositionProvider`]; [`ExcelWorkspaceReader`]
//! reuses the same snapshot for `workspace.current`, answering with the workbook's identity,
//! sheet and range metadata only, and [`ExcelContentReader`] reads a bounded page of cell text
//! through a sibling COM read. This module does not import the document-family reader. Reads
//! run on a short-lived STA thread because Office automation objects are apartment-bound. The caller's deadline (capped at
//! [`OFFICE_COM_TIMEOUT`]) and cancellation bound the wait; a worker that outlives a deadline is
//! detached and a per-app busy flag stops a second worker for the same app until it finishes, so
//! a wedged Office cannot grow threads without bound and does not gate the other two apps.
//! Every failure becomes an [`Issue`], never a panic.
//!
//! The COM binding is Windows-only. Other platforms return `Unsupported` for a recognized
//! Office app: macOS needs a separate AppleScript/accessibility adapter, which is out of scope
//! for #234.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use common::Cancel;
use contracts::{
    ContentAction, ContentKind, ContentSource, DocumentId, Issue, WorkspaceId, WorkspaceInfo,
};

use crate::readers::ReaderContext;
use crate::readers::position::{
    DocumentFormat, DocumentLiveState, DocumentPosition, DocumentPositionProvider,
};

#[cfg(windows)]
use super::live::{bounded_count, counted, same_path, select_document};
use super::live::{document_identity, fresh_guards, run_bounded, target_path};

mod com;
mod content;
mod excel_edit;
mod excel_formula;
#[cfg(windows)]
mod native_input;

pub use content::{
    ExcelContentApplied, ExcelContentApply, ExcelContentEdit, ExcelContentRead, ExcelContentReader,
    ExcelContentResult, ExcelContentRoundTrip, ExcelTarget, MAX_EXCEL_CELL_CHARS,
    MAX_EXCEL_CELL_NODES, MAX_EXCEL_RANGE_CELLS, excel_cursor, excel_range_cell_ref,
    excel_range_cursor, excel_range_ref, excel_ref,
};
pub use excel_edit::{
    EXCEL_WRITE_TIMEOUT, ExcelEdit, ExcelEditEffects, ExcelEditOutcome, ExcelEditReason,
    ExcelEditReceipt, ExcelEditRefusal, ExcelEditor, ExcelFillOutcome, ExcelFillReceipt,
    ExcelFillRoundTrip, ExcelRangeFill, ExcelRangeFillOutcome, ExcelRangeFillReceipt,
    ExcelRegionFill, ExcelRoundTrip, ExcelUndo, ExcelUndoOutcome, ExcelUndoReceipt,
    MAX_EXCEL_FILL_CELLS,
};

/// The opener property the saved flag comes from; recorded as the report's dirty source.
pub const OFFICE_DIRTY_SOURCE: &str = "office-com.Saved";

/// The longest a single live read may wait for Office, even without a caller deadline.
pub const OFFICE_COM_TIMEOUT: Duration = Duration::from_millis(2_000);

/// The live channel each position field came from.
const POSITION_SOURCE: &str = "com";

/// Which Office automation server owns the focused app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OfficeApp {
    Word,
    Excel,
    PowerPoint,
}

impl OfficeApp {
    pub(crate) const fn format(self) -> DocumentFormat {
        match self {
            Self::Word => DocumentFormat::Docx,
            Self::Excel => DocumentFormat::Xlsx,
            Self::PowerPoint => DocumentFormat::Pptx,
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Word => "Word",
            Self::Excel => "Excel",
            Self::PowerPoint => "PowerPoint",
        }
    }

    /// The app's slot in the provider's per-app in-flight guards.
    const fn index(self) -> usize {
        match self {
            Self::Word => 0,
            Self::Excel => 1,
            Self::PowerPoint => 2,
        }
    }
}

/// The plain-data result of one COM read. COM objects never leave the worker thread.
#[derive(Debug, Clone, Default)]
pub(crate) struct OfficeSnapshot {
    pub full_name: String,
    pub name: String,
    pub saved: Option<bool>,
    pub page: Option<u32>,
    pub pages: Option<u32>,
    pub sheet: Option<String>,
    pub sheets: Option<u32>,
    pub slide: Option<u32>,
    pub slides: Option<u32>,
    pub selection: Option<String>,
    /// Workbook only: the selection's address when its area count confirmed a single range. The
    /// position channel keeps a multi-area selection as an area count in `selection`; the
    /// workspace reports no address for it.
    pub selection_address: Option<String>,
    pub used_range: Option<String>,
    /// Workbook only: Excel reports the workbook as read-only. An unreadable state is `None`
    /// and the workspace then reports itself secure.
    pub read_only: Option<bool>,
    /// Workbook only: modifying the workbook needs a password. Unreadable is `None`.
    pub has_password: Option<bool>,
    pub notes: Vec<Issue>,
}

impl OfficeSnapshot {
    /// The provider state. A `FullName` that is not rooted means the document has never been
    /// saved, unless it is a web location: an online SharePoint/OneDrive document is saved but
    /// has no local path to read. Either way it becomes a display name, never a fabricated path.
    fn into_live_state(self) -> DocumentLiveState {
        let identity = document_identity(&self.full_name, "", &self.name);
        let dirty_source = self.saved.map(|_| OFFICE_DIRTY_SOURCE.to_string());
        DocumentLiveState {
            position: DocumentPosition {
                page: self.page,
                pages: self.pages,
                sheet: self.sheet,
                sheets: self.sheets,
                slide: self.slide,
                slides: self.slides,
                selection: self.selection,
                used_range: self.used_range,
                source: Some(POSITION_SOURCE.into()),
                ..DocumentPosition::default()
            },
            saved: self.saved,
            dirty_source,
            path: identity.path,
            url: identity.url,
            unsaved: identity.unsaved,
            display_name: identity.display_name,
            notes: self.notes,
        }
    }
}

/// The native reader. It returns `Ok(None)` when the app is not running or has no open
/// document, and an [`Issue`] for a COM failure, a timeout or a cancellation.
pub(crate) trait OfficeBackend: Send + Sync {
    fn snapshot(
        &self,
        app: OfficeApp,
        target: Option<&Path>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<OfficeSnapshot>, Issue>;
}

/// A read-only Office live-position provider for the document reader.
pub struct OfficePositionProvider {
    backend: Arc<dyn OfficeBackend>,
    /// One in-flight guard per Office app: a wedged Word worker must not stop Excel or
    /// PowerPoint reads.
    busy: [Arc<AtomicBool>; 3],
}

impl OfficePositionProvider {
    pub fn new() -> Self {
        Self {
            backend: Arc::new(com::ComBackend),
            busy: fresh_guards(),
        }
    }

    #[cfg(test)]
    fn with_backend(backend: Arc<dyn OfficeBackend>) -> Self {
        Self {
            backend,
            busy: fresh_guards(),
        }
    }

    /// Run one bounded worker. The busy flag stays set until that worker returns, including
    /// after a deadline or cancellation that abandons it.
    fn run(
        &self,
        app: OfficeApp,
        target: Option<PathBuf>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<OfficeSnapshot>, Issue> {
        let busy = Arc::clone(&self.busy[app.index()]);
        let backend = Arc::clone(&self.backend);
        run_bounded(
            busy,
            app.label(),
            OFFICE_COM_TIMEOUT,
            deadline,
            cancel,
            "tweakie-office-com",
            move |limit, worker_cancel| {
                backend.snapshot(app, target.as_deref(), limit, &worker_cancel)
            },
        )
    }

    fn app_for(&self, context: &ReaderContext, format: DocumentFormat) -> Option<OfficeApp> {
        office_app(context).filter(|app| app.format() == format)
    }

    /// The raw metadata for the app's open document, for the workspace adapter. `Ok(None)` is
    /// the app running with no open document.
    fn read_snapshot(
        &self,
        app: OfficeApp,
        context: &ReaderContext,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<OfficeSnapshot>, Issue> {
        self.run(app, target_path(context), deadline, cancel)
    }
}

impl Default for OfficePositionProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl DocumentPositionProvider for OfficePositionProvider {
    fn live_format(&self, context: &ReaderContext) -> Option<DocumentFormat> {
        office_app(context).map(OfficeApp::format)
    }

    fn live_state(
        &self,
        context: &ReaderContext,
        format: DocumentFormat,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<DocumentLiveState>, Issue> {
        let Some(app) = self.app_for(context, format) else {
            return Ok(None);
        };
        let target = target_path(context);
        match self.run(app, target, deadline, cancel)? {
            Some(snapshot) => Ok(Some(snapshot.into_live_state())),
            None => Ok(None),
        }
    }
}

/// The workspace id Excel workbooks are read under; the document id names the workbook.
pub const EXCEL_WORKSPACE_ID: &str = "excel";

/// What one workbook metadata read found. `Workbook` carries nothing but metadata: no cell
/// contents are read. Its `issues` are the adapter's non-fatal notes, so a partial read reaches
/// the model beside the metadata it degraded. The metadata block is boxed so the common
/// no-document answers stay small.
#[derive(Debug, Clone, PartialEq)]
pub enum ExcelWorkspaceRead {
    Workbook {
        workspace: Box<WorkspaceInfo>,
        issues: Vec<Issue>,
    },
    NoDocument,
    NotExcel,
}

/// A read-only Excel workspace reader for `workspace.current`: workbook identity, the
/// saved/secure state, the active sheet, and the selection's and used region's addresses. It
/// reads no cell contents and never activates Excel or moves the selection.
pub struct ExcelWorkspaceReader {
    provider: OfficePositionProvider,
}

impl ExcelWorkspaceReader {
    pub fn new() -> Self {
        Self {
            provider: OfficePositionProvider::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_backend(backend: Arc<dyn OfficeBackend>) -> Self {
        Self {
            provider: OfficePositionProvider::with_backend(backend),
        }
    }

    /// Reads the open workbook's metadata. A non-Excel capture costs no COM call.
    pub fn read(
        &self,
        context: &ReaderContext,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<ExcelWorkspaceRead, Issue> {
        if office_app(context) != Some(OfficeApp::Excel) {
            return Ok(ExcelWorkspaceRead::NotExcel);
        }
        match self
            .provider
            .read_snapshot(OfficeApp::Excel, context, deadline, cancel)?
        {
            Some(snapshot) => Ok(ExcelWorkspaceRead::Workbook {
                workspace: Box::new(into_workspace(&snapshot)),
                issues: snapshot.notes.clone(),
            }),
            None => Ok(ExcelWorkspaceRead::NoDocument),
        }
    }
}

impl Default for ExcelWorkspaceReader {
    fn default() -> Self {
        Self::new()
    }
}

/// The workbook metadata as `workspace.current` answers it. The identity names the workbook; the
/// sheet and range addresses are display metadata, never cell contents. Only `read` is declared
/// until an edit channel exists.
fn into_workspace(snapshot: &OfficeSnapshot) -> WorkspaceInfo {
    let (document_id, label) = workbook_identity(&snapshot.full_name, &snapshot.name);
    WorkspaceInfo {
        workspace_id: WorkspaceId(EXCEL_WORKSPACE_ID.into()),
        document_id: DocumentId(document_id),
        kind: ContentKind::Document,
        label,
        dirty: snapshot.saved.map(|saved| !saved),
        // Both write-state properties must say the workbook is writable; an unreadable one is
        // reported as secure, so the model never sees a write capability the workbook did not
        // confirm.
        secure: snapshot.read_only.unwrap_or(true) || snapshot.has_password.unwrap_or(true),
        selection: None,
        location: snapshot.sheet.clone(),
        selection_address: snapshot.selection_address.clone(),
        used_region: snapshot.used_range.clone(),
        actions: vec![ContentAction::Read],
        source: ContentSource::Com,
    }
}

/// The workbook's document id and display label: the saved path, a web location, or the display
/// name of an unsaved workbook. The id is never a fabricated path.
pub(super) fn workbook_identity(full_name: &str, name: &str) -> (String, Option<String>) {
    let identity = document_identity(full_name, "", name);
    let document_id = identity
        .path
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
        .or_else(|| identity.url.clone())
        .or_else(|| identity.display_name.clone())
        .unwrap_or_else(|| name.to_owned());
    let label = identity.display_name.filter(|label| label != &document_id);
    (document_id, label)
}

/// The Office automation server behind the focused app, from its executable name, AppUserModelID
/// or macOS bundle id. WPS and other suites are deliberately not claimed here.
pub(crate) fn office_app(context: &ReaderContext) -> Option<OfficeApp> {
    let id = context.app_id().unwrap_or_default().to_ascii_lowercase();
    let executable = id.rsplit(['\\', '/']).next().unwrap_or(&id);
    match executable {
        "winword.exe" => return Some(OfficeApp::Word),
        "excel.exe" => return Some(OfficeApp::Excel),
        "powerpnt.exe" | "powerpoint.exe" => return Some(OfficeApp::PowerPoint),
        _ => {}
    }
    if id.contains("microsoft.office.winword") || id == "com.microsoft.word" {
        return Some(OfficeApp::Word);
    }
    if id.contains("microsoft.office.excel") || id == "com.microsoft.excel" {
        return Some(OfficeApp::Excel);
    }
    if id.contains("microsoft.office.powerpnt")
        || id.contains("microsoft.office.powerpoint")
        || id == "com.microsoft.powerpoint"
    {
        return Some(OfficeApp::PowerPoint);
    }
    match context
        .app_name()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "microsoft word" | "word" => Some(OfficeApp::Word),
        "microsoft excel" | "excel" => Some(OfficeApp::Excel),
        "microsoft powerpoint" | "powerpoint" => Some(OfficeApp::PowerPoint),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::adapters::live::{MAX_OPEN_DOCUMENTS, bounded_count, select_document};
    use crate::readers::ReaderApp;
    use contracts::IssueKind;

    #[derive(Default)]
    struct FakeBackend {
        snapshot: Mutex<Option<OfficeSnapshot>>,
        calls: AtomicUsize,
        delay: Duration,
    }

    impl FakeBackend {
        fn with(snapshot: OfficeSnapshot) -> Arc<Self> {
            Arc::new(Self {
                snapshot: Mutex::new(Some(snapshot)),
                ..Self::default()
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl OfficeBackend for FakeBackend {
        fn snapshot(
            &self,
            _: OfficeApp,
            _: Option<&Path>,
            deadline: Option<Instant>,
            cancel: &Cancel,
        ) -> Result<Option<OfficeSnapshot>, Issue> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            if cancel.is_cancelled() {
                return Err(Issue::new(IssueKind::Cancelled, "cancelled in the worker"));
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(Issue::new(IssueKind::OverBudget, "deadline in the worker"));
            }
            Ok(self.snapshot.lock().unwrap().clone())
        }
    }

    fn context(id: &str, path: Option<&str>) -> ReaderContext {
        ReaderContext {
            app: Some(ReaderApp {
                id: Some(id.into()),
                ..ReaderApp::default()
            }),
            document_path: path.map(str::to_owned),
            ..ReaderContext::default()
        }
    }

    fn word_snapshot() -> OfficeSnapshot {
        OfficeSnapshot {
            full_name: r"C:\Users\example\Report.docx".into(),
            name: "Report.docx".into(),
            saved: Some(true),
            page: Some(3),
            pages: Some(10),
            selection: Some("range 5..20".into()),
            ..OfficeSnapshot::default()
        }
    }

    fn state(provider: &OfficePositionProvider, context: &ReaderContext) -> DocumentLiveState {
        let format = office_app(context).expect("an Office app").format();
        provider
            .live_state(context, format, None, &Cancel::default())
            .expect("the fake backend reads")
            .expect("a live document")
    }

    #[test]
    fn a_saved_document_yields_a_path_page_selection_and_saved_flag() {
        let backend = FakeBackend::with(word_snapshot());
        let provider = OfficePositionProvider::with_backend(backend);
        let state = state(
            &provider,
            &context(
                "C:/Program Files/Microsoft Office/root/Office16/WINWORD.EXE",
                Some(r"C:\Users\example\Report.docx"),
            ),
        );
        assert_eq!(
            state.path.as_deref(),
            Some(Path::new(r"C:\Users\example\Report.docx"))
        );
        assert_eq!(state.display_name.as_deref(), Some("Report.docx"));
        assert!(!state.unsaved);
        assert_eq!(state.saved, Some(true));
        assert_eq!(state.dirty_source.as_deref(), Some(OFFICE_DIRTY_SOURCE));
        assert_eq!(state.position.page, Some(3));
        assert_eq!(state.position.pages, Some(10));
        assert_eq!(state.position.selection.as_deref(), Some("range 5..20"));
        assert_eq!(state.position.source.as_deref(), Some("com"));
    }

    #[test]
    fn an_unsaved_document_keeps_its_display_name_and_has_no_path() {
        let backend = FakeBackend::with(OfficeSnapshot {
            full_name: "Book1".into(),
            name: "Book1".into(),
            saved: Some(false),
            sheet: Some("Sheet1".into()),
            sheets: Some(1),
            ..OfficeSnapshot::default()
        });
        let provider = OfficePositionProvider::with_backend(backend);
        let state = provider
            .live_state(
                &context("excel.exe", None),
                DocumentFormat::Xlsx,
                None,
                &Cancel::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(state.path, None);
        assert!(state.unsaved);
        assert_eq!(state.display_name.as_deref(), Some("Book1"));
        assert_eq!(state.saved, Some(false));
        assert_eq!(state.position.sheet.as_deref(), Some("Sheet1"));
    }

    #[test]
    fn a_web_hosted_document_is_saved_with_a_url_and_no_path() {
        let backend = FakeBackend::with(OfficeSnapshot {
            full_name: "https://example.sharepoint.com/sites/team/Report.docx".into(),
            name: "Report.docx".into(),
            saved: Some(true),
            pages: Some(4),
            ..OfficeSnapshot::default()
        });
        let provider = OfficePositionProvider::with_backend(backend);
        let state = state(&provider, &context("winword.exe", None));
        assert_eq!(state.path, None);
        assert!(!state.unsaved);
        assert_eq!(
            state.url.as_deref(),
            Some("https://example.sharepoint.com/sites/team/Report.docx")
        );
        assert_eq!(state.display_name.as_deref(), Some("Report.docx"));
        assert_eq!(state.saved, Some(true));
    }

    #[test]
    fn a_drive_relative_full_name_is_not_a_path() {
        let backend = FakeBackend::with(OfficeSnapshot {
            full_name: r"C:Book1".into(),
            name: "Book1".into(),
            ..OfficeSnapshot::default()
        });
        let provider = OfficePositionProvider::with_backend(backend);
        let state = state(&provider, &context("excel.exe", None));
        assert_eq!(state.path, None);
        assert!(state.unsaved);
        assert_eq!(state.display_name.as_deref(), Some("Book1"));
    }

    #[test]
    fn a_format_mismatch_does_not_attach() {
        let backend = FakeBackend::with(word_snapshot());
        let provider =
            OfficePositionProvider::with_backend(backend.clone() as Arc<dyn OfficeBackend>);
        let result = provider
            .live_state(
                &context("winword.exe", Some(r"C:\Users\example\deck.pptx")),
                DocumentFormat::Pptx,
                None,
                &Cancel::default(),
            )
            .unwrap();
        assert!(result.is_none());
        assert_eq!(backend.calls(), 0);
    }

    #[test]
    fn a_non_office_app_does_not_attach() {
        let backend = FakeBackend::with(word_snapshot());
        let provider = OfficePositionProvider::with_backend(backend);
        assert!(
            provider
                .live_state(
                    &context("notepad.exe", None),
                    DocumentFormat::Docx,
                    None,
                    &Cancel::default(),
                )
                .unwrap()
                .is_none()
        );
        assert!(provider.live_format(&context("wps.exe", None)).is_none());
    }

    #[test]
    fn office_apps_are_recognized_by_executable_aumid_and_bundle_id() {
        assert_eq!(
            office_app(&context(r"C:\Office\WINWORD.EXE", None)),
            Some(OfficeApp::Word)
        );
        assert_eq!(
            office_app(&context("Microsoft.Office.EXCEL.EXE.15", None)),
            Some(OfficeApp::Excel)
        );
        assert_eq!(
            office_app(&context("com.microsoft.powerpoint", None)),
            Some(OfficeApp::PowerPoint)
        );
        assert_eq!(office_app(&context("wps.exe", None)), None);
        assert_eq!(office_app(&context("notepad.exe", None)), None);
    }

    #[test]
    fn the_live_format_is_syntactic_and_names_the_office_suite() {
        let backend = FakeBackend::with(word_snapshot());
        let provider = OfficePositionProvider::with_backend(backend);
        assert_eq!(
            provider.live_format(&context("winword.exe", None)),
            Some(DocumentFormat::Docx)
        );
        assert_eq!(
            provider.live_format(&context("powerpnt.exe", None)),
            Some(DocumentFormat::Pptx)
        );
        assert_eq!(provider.live_format(&context("notepad.exe", None)), None);
    }

    #[test]
    fn backend_failures_are_issues_not_panics() {
        struct Failing;
        impl OfficeBackend for Failing {
            fn snapshot(
                &self,
                _: OfficeApp,
                _: Option<&Path>,
                _: Option<Instant>,
                _: &Cancel,
            ) -> Result<Option<OfficeSnapshot>, Issue> {
                Err(Issue::new(IssueKind::Failed, "the app is busy"))
            }
        }
        let provider = OfficePositionProvider::with_backend(Arc::new(Failing));
        let issue = provider
            .live_state(
                &context("winword.exe", None),
                DocumentFormat::Docx,
                None,
                &Cancel::default(),
            )
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Failed);
        assert!(issue.message.contains("busy"));
    }

    #[test]
    fn cancellation_before_the_worker_returns_cancelled() {
        let backend = FakeBackend::with(word_snapshot());
        let provider =
            OfficePositionProvider::with_backend(backend.clone() as Arc<dyn OfficeBackend>);
        let cancel = Cancel::default();
        cancel.cancel();
        let issue = provider
            .live_state(
                &context("winword.exe", None),
                DocumentFormat::Docx,
                None,
                &cancel,
            )
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Cancelled);
        assert_eq!(backend.calls(), 0);
    }

    #[test]
    fn a_hung_worker_is_abandoned_and_the_next_call_is_not_stacked() {
        let backend = Arc::new(FakeBackend {
            snapshot: Mutex::new(Some(word_snapshot())),
            delay: Duration::from_millis(150),
            ..FakeBackend::default()
        });
        let provider =
            OfficePositionProvider::with_backend(backend.clone() as Arc<dyn OfficeBackend>);
        let deadline = Instant::now() + Duration::from_millis(30);
        let issue = provider
            .live_state(
                &context("winword.exe", None),
                DocumentFormat::Docx,
                Some(deadline),
                &Cancel::default(),
            )
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::OverBudget);

        // The abandoned worker still owns COM; a second call must not start another one.
        let issue = provider
            .live_state(
                &context("winword.exe", None),
                DocumentFormat::Docx,
                None,
                &Cancel::default(),
            )
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Downgraded);
        assert_eq!(backend.calls(), 1);

        // Once it finishes, the flag clears and the next read runs again.
        std::thread::sleep(Duration::from_millis(250));
        assert!(
            provider
                .live_state(
                    &context("winword.exe", None),
                    DocumentFormat::Docx,
                    None,
                    &Cancel::default(),
                )
                .unwrap()
                .is_some()
        );
        assert_eq!(backend.calls(), 2);
    }

    #[test]
    fn a_wedged_word_worker_does_not_block_excel() {
        let backend = Arc::new(FakeBackend {
            snapshot: Mutex::new(Some(word_snapshot())),
            delay: Duration::from_millis(150),
            ..FakeBackend::default()
        });
        let provider =
            OfficePositionProvider::with_backend(backend.clone() as Arc<dyn OfficeBackend>);
        let word = context("winword.exe", None);
        let deadline = Instant::now() + Duration::from_millis(30);
        assert_eq!(
            provider
                .live_state(
                    &word,
                    DocumentFormat::Docx,
                    Some(deadline),
                    &Cancel::default()
                )
                .unwrap_err()
                .kind,
            IssueKind::OverBudget
        );
        // Word's worker still owns its guard; a different app must not be gated by it.
        let state = provider
            .live_state(
                &context("excel.exe", None),
                DocumentFormat::Xlsx,
                None,
                &Cancel::default(),
            )
            .unwrap();
        assert!(state.is_some());
        assert_eq!(backend.calls(), 2);
    }

    fn excel_reader(snapshot: OfficeSnapshot) -> (ExcelWorkspaceReader, Arc<FakeBackend>) {
        let backend = FakeBackend::with(snapshot);
        (
            ExcelWorkspaceReader::with_backend(backend.clone() as Arc<dyn OfficeBackend>),
            backend,
        )
    }

    fn workbook(reader: &ExcelWorkspaceReader) -> (WorkspaceInfo, Vec<Issue>) {
        let read = reader
            .read(&context("excel.exe", None), None, &Cancel::default())
            .expect("the fake backend reads");
        match read {
            ExcelWorkspaceRead::Workbook { workspace, issues } => (*workspace, issues),
            other => panic!("expected a workbook, got {other:?}"),
        }
    }

    #[test]
    fn an_open_workbook_answers_identity_location_and_ranges() {
        let (reader, backend) = excel_reader(OfficeSnapshot {
            full_name: r"C:\Users\example\Book1.xlsx".into(),
            name: "Book1.xlsx".into(),
            saved: Some(true),
            sheet: Some("Sheet1".into()),
            sheets: Some(2),
            selection_address: Some("$B$2:$D$8".into()),
            used_range: Some("$A$1:$F$120".into()),
            read_only: Some(false),
            has_password: Some(false),
            ..OfficeSnapshot::default()
        });
        let (workspace, issues) = workbook(&reader);
        assert!(issues.is_empty());
        assert_eq!(workspace.workspace_id.0, EXCEL_WORKSPACE_ID);
        assert_eq!(
            workspace.document_id.0,
            r"C:\Users\example\Book1.xlsx".to_owned()
        );
        assert_eq!(workspace.label.as_deref(), Some("Book1.xlsx"));
        assert_eq!(workspace.kind, ContentKind::Document);
        assert_eq!(workspace.dirty, Some(false));
        assert!(!workspace.secure);
        assert_eq!(workspace.location.as_deref(), Some("Sheet1"));
        assert_eq!(workspace.selection_address.as_deref(), Some("$B$2:$D$8"));
        assert_eq!(workspace.used_region.as_deref(), Some("$A$1:$F$120"));
        assert_eq!(workspace.actions, vec![ContentAction::Read]);
        assert_eq!(workspace.source, ContentSource::Com);
        assert_eq!(backend.calls(), 1);
    }

    #[test]
    fn a_position_selection_is_not_the_workbook_address() {
        // A multi-area selection keeps its area count on the position channel, while the
        // workspace reports no address unless the area count confirmed a single range.
        let (reader, backend) = excel_reader(OfficeSnapshot {
            full_name: r"C:\Users\example\Book1.xlsx".into(),
            name: "Book1.xlsx".into(),
            saved: Some(true),
            sheet: Some("Sheet1".into()),
            selection: Some("2 areas".into()),
            ..OfficeSnapshot::default()
        });
        let (workspace, _) = workbook(&reader);
        assert_eq!(workspace.selection_address, None);
        let provider = OfficePositionProvider::with_backend(backend);
        let state = state(&provider, &context("excel.exe", None));
        assert_eq!(state.position.selection.as_deref(), Some("2 areas"));
    }

    #[test]
    fn a_partial_workbook_read_carries_its_notes() {
        let note = Issue::new(
            IssueKind::Downgraded,
            "the active Excel selection is not a cell range; its address was not read",
        );
        let (reader, _) = excel_reader(OfficeSnapshot {
            full_name: "Book1".into(),
            name: "Book1".into(),
            notes: vec![note.clone()],
            ..OfficeSnapshot::default()
        });
        let (workspace, issues) = workbook(&reader);
        assert_eq!(issues, vec![note]);
        assert_eq!(workspace.document_id.0, "Book1");
    }

    #[test]
    fn a_web_hosted_workbook_identifies_by_url_and_is_not_unsaved() {
        let (reader, _) = excel_reader(OfficeSnapshot {
            full_name: "https://example.sharepoint.com/sites/team/Book1.xlsx".into(),
            name: "Book1.xlsx".into(),
            saved: Some(true),
            ..OfficeSnapshot::default()
        });
        let (workspace, issues) = workbook(&reader);
        assert!(issues.is_empty());
        assert_eq!(
            workspace.document_id.0,
            "https://example.sharepoint.com/sites/team/Book1.xlsx"
        );
        assert_eq!(workspace.label.as_deref(), Some("Book1.xlsx"));
        assert_eq!(workspace.dirty, Some(false));
    }

    #[test]
    fn an_unsaved_workbook_keeps_its_display_name_and_is_dirty() {
        let (reader, _) = excel_reader(OfficeSnapshot {
            full_name: "Book1".into(),
            name: "Book1".into(),
            saved: Some(false),
            sheet: Some("Sheet1".into()),
            ..OfficeSnapshot::default()
        });
        let (workspace, issues) = workbook(&reader);
        assert!(issues.is_empty());
        assert_eq!(workspace.document_id.0, "Book1");
        assert_eq!(workspace.label, None);
        assert_eq!(workspace.dirty, Some(true));
    }

    #[test]
    fn an_unconfirmed_write_state_reports_the_workbook_secure() {
        for (read_only, has_password, secure) in [
            (Some(true), Some(false), true),
            (Some(false), Some(true), true),
            (None, None, true),
            (None, Some(false), true),
            (Some(false), None, true),
            (Some(false), Some(false), false),
        ] {
            let (reader, _) = excel_reader(OfficeSnapshot {
                full_name: "Book1".into(),
                name: "Book1".into(),
                read_only,
                has_password,
                ..OfficeSnapshot::default()
            });
            assert_eq!(
                workbook(&reader).0.secure,
                secure,
                "read_only={read_only:?} has_password={has_password:?}"
            );
        }
    }

    #[test]
    fn excel_without_a_workbook_and_a_non_excel_app_are_distinct() {
        let backend = Arc::new(FakeBackend::default());
        let reader = ExcelWorkspaceReader::with_backend(backend.clone() as Arc<dyn OfficeBackend>);
        assert_eq!(
            reader
                .read(&context("excel.exe", None), None, &Cancel::default())
                .unwrap(),
            ExcelWorkspaceRead::NoDocument
        );
        assert_eq!(backend.calls(), 1);

        let (reader, backend) = excel_reader(OfficeSnapshot {
            full_name: "Book1".into(),
            name: "Book1".into(),
            ..OfficeSnapshot::default()
        });
        assert_eq!(
            reader
                .read(&context("winword.exe", None), None, &Cancel::default())
                .unwrap(),
            ExcelWorkspaceRead::NotExcel
        );
        assert_eq!(backend.calls(), 0);
    }

    #[test]
    fn a_workbook_read_failure_is_an_issue() {
        struct Failing;
        impl OfficeBackend for Failing {
            fn snapshot(
                &self,
                _: OfficeApp,
                _: Option<&Path>,
                _: Option<Instant>,
                _: &Cancel,
            ) -> Result<Option<OfficeSnapshot>, Issue> {
                Err(Issue::new(IssueKind::Failed, "the workbook is busy"))
            }
        }
        let reader = ExcelWorkspaceReader::with_backend(Arc::new(Failing));
        let issue = reader
            .read(&context("excel.exe", None), None, &Cancel::default())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Failed);
        assert!(issue.message.contains("busy"));
    }

    #[test]
    fn the_focused_path_is_preferred_over_the_active_document() {
        let names = vec![
            r"C:\docs\one.docx".into(),
            r"C:\docs\two.docx".into(),
            r"C:\docs\three.docx".into(),
        ];
        let selected = select_document(
            &names,
            Some(&names[0]),
            Some(Path::new(r"c:/docs/TWO.docx")),
            "Word",
        )
        .unwrap();
        assert_eq!(selected.index, 1);
        assert_eq!(selected.notes.len(), 1);
        assert!(
            selected.notes[0]
                .message
                .contains("3 Word documents are open")
        );
    }

    #[test]
    fn without_a_focused_match_the_active_document_is_read() {
        let names = vec![r"C:\docs\one.docx".into(), r"C:\docs\two.docx".into()];
        let selected = select_document(
            &names,
            Some(&names[1]),
            Some(Path::new(r"C:\docs\missing.docx")),
            "Word",
        )
        .unwrap();
        assert_eq!(selected.index, 1);
        assert_eq!(selected.notes.len(), 2);
        assert!(
            selected.notes[0]
                .message
                .contains("not among the 2 open Word documents")
        );
        assert!(
            selected.notes[1]
                .message
                .contains("the active one was read")
        );
    }

    #[test]
    fn without_an_active_document_the_first_is_read_and_noted() {
        let names = vec![r"C:\docs\one.docx".into(), r"C:\docs\two.docx".into()];
        let selected = select_document(&names, None, None, "Word").unwrap();
        assert_eq!(selected.index, 0);
        assert!(
            selected
                .notes
                .iter()
                .any(|note| note.message.contains("the first one was read"))
        );
    }

    #[test]
    fn a_huge_open_document_list_is_capped_and_noted() {
        let (count, notes) = bounded_count(MAX_OPEN_DOCUMENTS + 5);
        assert_eq!(count, MAX_OPEN_DOCUMENTS);
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0]
                .message
                .contains(&format!("only the first {MAX_OPEN_DOCUMENTS}"))
        );
    }

    #[test]
    fn a_single_document_choice_has_no_note() {
        let names = vec![r"C:\docs\one.docx".into()];
        let selected = select_document(
            &names,
            Some(&names[0]),
            Some(Path::new(r"C:\docs\one.docx")),
            "Word",
        )
        .unwrap();
        assert_eq!(selected.index, 0);
        assert!(selected.notes.is_empty());
    }
}
