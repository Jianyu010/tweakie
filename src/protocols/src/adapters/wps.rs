//! WPS Office live-position adapter (#235, part of #205).
//!
//! Attaches to an already-running WPS Writer, Spreadsheet or Presentation through its COM
//! automation server (`KWPS.Application`, `KET.Application`, `KWPP.Application`) and reads only
//! properties: the document's `FullName`/`Path`/`Name`, the `Saved` flag, the current
//! page/sheet/slide, totals and selection metadata. The WPS PDF view is not a COM server: its
//! file comes from the process command line (the `/prometheus /pdf "<path>"` form) and its
//! current page/total from the PDF window's UI Automation label.
//!
//! The adapters are read-only. They never start WPS, open, save, close, activate or modify a
//! document, and never read document text or cell contents. The document-family reader consumes
//! [`DocumentPositionProvider`]; the PDF reader consumes [`PageProvider`]. This module imports
//! neither reader.
//!
//! Every read runs on a short-lived worker, bounded by the caller's deadline (capped at
//! [`WPS_TIMEOUT`]) and cancellation. A worker that outlives a deadline is detached, and one
//! in-flight guard per app stops a second worker from stacking behind a wedged app; the PDF
//! command-line and UIA reads have separate guards so a hung tree read cannot block path
//! recovery. Every failure becomes an [`Issue`], never a panic. The COM and process bindings are
//! Windows-only; a WPS app on macOS or Linux is recognised but reports `Unsupported`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use common::Cancel;
use contracts::{Issue, IssueKind};
use driver::OsDriver;

use crate::readers::ReaderContext;
use crate::readers::position::{
    DocumentFormat, DocumentLiveState, DocumentPosition, DocumentPositionProvider,
};
use crate::readers::{PageProvider, ViewedPage};

#[cfg(windows)]
use super::live::{bounded_count, counted, same_path, select_document};
use super::live::{document_identity, fresh_guards, run_bounded, target_path};

mod com;
mod pdf;

/// The opener property the saved flag comes from; recorded as the report's dirty source.
pub const WPS_DIRTY_SOURCE: &str = "wps-com.Saved";

/// The longest a single live read may wait for WPS, even without a caller deadline.
pub const WPS_TIMEOUT: Duration = Duration::from_millis(2_000);

/// The live channel each COM position field came from.
const POSITION_SOURCE: &str = "com";

/// Which WPS automation server owns the focused app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WpsApp {
    Writer,
    Spreadsheet,
    Presentation,
}

impl WpsApp {
    pub(crate) const fn format(self) -> DocumentFormat {
        match self {
            Self::Writer => DocumentFormat::Docx,
            Self::Spreadsheet => DocumentFormat::Xlsx,
            Self::Presentation => DocumentFormat::Pptx,
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Writer => "WPS Writer",
            Self::Spreadsheet => "WPS Spreadsheet",
            Self::Presentation => "WPS Presentation",
        }
    }

    #[cfg(windows)]
    pub(crate) const fn progid(self) -> &'static str {
        match self {
            Self::Writer => "KWPS.Application",
            Self::Spreadsheet => "KET.Application",
            Self::Presentation => "KWPP.Application",
        }
    }

    /// The app's slot in the provider's per-app in-flight guards.
    const fn index(self) -> usize {
        match self {
            Self::Writer => 0,
            Self::Spreadsheet => 1,
            Self::Presentation => 2,
        }
    }
}

/// The PDF path worker's slot after the three document apps. The command-line read and the UI
/// Automation page read have separate slots so a hung tree read cannot block path recovery.
const PDF_PATH_GUARD: usize = 3;
/// The PDF page worker's slot.
const PDF_PAGE_GUARD: usize = 4;

/// The plain-data result of one COM read. COM objects never leave the worker thread.
#[derive(Debug, Clone, Default)]
pub(crate) struct WpsSnapshot {
    pub full_name: String,
    /// The editor's `Path` property. It is empty for a never-saved document and is never turned
    /// into a locator on its own.
    pub path_hint: String,
    pub name: String,
    pub saved: Option<bool>,
    pub page: Option<u32>,
    pub pages: Option<u32>,
    pub sheet: Option<String>,
    pub sheets: Option<u32>,
    pub slide: Option<u32>,
    pub slides: Option<u32>,
    pub selection: Option<String>,
    pub used_range: Option<String>,
    pub notes: Vec<Issue>,
}

impl WpsSnapshot {
    /// The provider state. An empty or non-rooted `FullName` means the document has never been
    /// saved, unless it is a web location; either way the display name is the only locator.
    fn into_live_state(self) -> DocumentLiveState {
        let identity = document_identity(&self.full_name, &self.path_hint, &self.name);
        let dirty_source = self.saved.map(|_| WPS_DIRTY_SOURCE.to_string());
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

/// The native document reader. `Ok(None)` means WPS is not running or has no open document.
pub(crate) trait WpsBackend: Send + Sync {
    fn snapshot(
        &self,
        app: WpsApp,
        target: Option<&Path>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<WpsSnapshot>, Issue>;
}

/// The native PDF view reader: the command-line path and the UIA page label.
pub(crate) trait WpsPdfBackend: Send + Sync {
    fn document_path(
        &self,
        pid: u32,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<PathBuf>, Issue>;

    fn viewed_page(
        &self,
        pid: u32,
        window: Option<driver::WindowId>,
        started_at: Option<u64>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<ViewedPage>, Issue>;
}

/// A read-only WPS live-position provider for the document and PDF readers.
pub struct WpsPositionProvider {
    backend: Arc<dyn WpsBackend>,
    pdf: Arc<dyn WpsPdfBackend>,
    /// One in-flight guard per WPS app plus one each for the PDF command-line path and the PDF
    /// UI Automation page: a wedged Writer must not stop Spreadsheet, Presentation or PDF reads,
    /// and a hung page read must not block the cheap path read.
    busy: [Arc<AtomicBool>; 5],
}

impl WpsPositionProvider {
    pub fn new(driver: Arc<dyn OsDriver>) -> Self {
        Self {
            backend: Arc::new(com::ComBackend),
            pdf: Arc::new(pdf::PdfBackend::new(driver)),
            busy: fresh_guards(),
        }
    }

    #[cfg(test)]
    fn with_backends(backend: Arc<dyn WpsBackend>, pdf: Arc<dyn WpsPdfBackend>) -> Self {
        Self {
            backend,
            pdf,
            busy: fresh_guards(),
        }
    }

    fn run(
        &self,
        app: WpsApp,
        target: Option<PathBuf>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<WpsSnapshot>, Issue> {
        let busy = Arc::clone(&self.busy[app.index()]);
        let backend = Arc::clone(&self.backend);
        run_bounded(
            busy,
            app.label(),
            WPS_TIMEOUT,
            deadline,
            cancel,
            "tweakie-wps-com",
            move |limit, worker_cancel| {
                backend.snapshot(app, target.as_deref(), limit, &worker_cancel)
            },
        )
    }

    fn run_pdf<T, F>(
        &self,
        guard: usize,
        worker_name: &'static str,
        deadline: Option<Instant>,
        cancel: &Cancel,
        work: F,
    ) -> Result<T, Issue>
    where
        T: Send + 'static,
        F: FnOnce(Option<Instant>, Cancel) -> Result<T, Issue> + Send + 'static,
    {
        let busy = Arc::clone(&self.busy[guard]);
        run_bounded(
            busy,
            "WPS PDF",
            WPS_TIMEOUT,
            deadline,
            cancel,
            worker_name,
            work,
        )
    }

    fn app_for(&self, context: &ReaderContext, format: DocumentFormat) -> Option<WpsApp> {
        wps_app(context).filter(|app| app.format() == format)
    }
}

impl Default for WpsPositionProvider {
    /// A provider without a platform driver. Only the PDF view needs one; a document app read
    /// still works, and the PDF path stays out of reach until the caller passes a real driver.
    fn default() -> Self {
        Self::new(Arc::new(driver::UnsupportedDriver))
    }
}

impl DocumentPositionProvider for WpsPositionProvider {
    fn live_format(&self, context: &ReaderContext) -> Option<DocumentFormat> {
        wps_app(context).map(WpsApp::format)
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
            Some(snapshot)
                if !wps_document_matches(
                    context,
                    &snapshot.full_name,
                    &snapshot.path_hint,
                    &snapshot.name,
                ) =>
            {
                Err(Issue::new(
                    IssueKind::Downgraded,
                    "the focused WPS window names a different document than the active WPS \
                     document; its position was not read",
                ))
            }
            Some(snapshot) => Ok(Some(snapshot.into_live_state())),
            None => Ok(None),
        }
    }
}

impl PageProvider for WpsPositionProvider {
    /// The focused context must itself name a PDF (a `.pdf` document path, URL or window-title
    /// token). `wps.exe` serves Writer and the PDF view in one process and its command line is
    /// fixed at launch, so a `/pdf` argument alone does not make a Writer tab a PDF view.
    fn applies(&self, context: &ReaderContext) -> bool {
        wps_pdf_pid(context).is_some() && looks_like_pdf_context(context)
    }

    fn current_page(&self, context: &ReaderContext, cancel: &Cancel) -> Result<Option<u32>, Issue> {
        Ok(self.viewed_page(context, cancel)?.map(|viewed| viewed.page))
    }

    fn document_path(
        &self,
        context: &ReaderContext,
        cancel: &Cancel,
    ) -> Result<Option<PathBuf>, Issue> {
        self.document_path_with_deadline(context, None, cancel)
    }

    fn document_path_with_deadline(
        &self,
        context: &ReaderContext,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<PathBuf>, Issue> {
        let Some(pid) = wps_pdf_pid(context) else {
            return Ok(None);
        };
        let pdf = Arc::clone(&self.pdf);
        let path = self.run_pdf(
            PDF_PATH_GUARD,
            "tweakie-wps-pdf-path",
            deadline,
            cancel,
            move |limit, cancel| pdf.document_path(pid, limit, &cancel),
        )?;
        // A second PDF tab in the same process still carries the launch file on the command
        // line. When the focused title names a different file, that path is not its locator.
        if path.as_deref().is_some_and(|path| {
            focused_pdf_name(context).is_some_and(|name| !same_file_name(path, &name))
        }) {
            return Err(Issue::new(
                IssueKind::Downgraded,
                "the focused WPS PDF is not the file named on the process command line; the \
                 launch path was not used as a locator",
            ));
        }
        Ok(path)
    }

    fn viewed_page(
        &self,
        context: &ReaderContext,
        cancel: &Cancel,
    ) -> Result<Option<ViewedPage>, Issue> {
        self.viewed_page_with_deadline(context, None, cancel)
    }

    fn viewed_page_with_deadline(
        &self,
        context: &ReaderContext,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<ViewedPage>, Issue> {
        let Some(pid) = wps_pdf_pid(context) else {
            return Ok(None);
        };
        // The capture binding lets the page label be read after Tweakie's own panel takes
        // focus (#423). It is used only when it names the same process this read targets, and
        // its creation stamp is sent only alongside a window: a stamp without a window would
        // revalidate nothing. Without a binding the read stays foreground-only, as before.
        let binding = context.live.as_ref().filter(|live| live.pid == pid);
        let (window, started_at) = match binding.and_then(|live| live.window) {
            Some(window) => (
                Some(window),
                binding.and_then(|live| live.process_started_at),
            ),
            None => (None, None),
        };
        let pdf = Arc::clone(&self.pdf);
        self.run_pdf(
            PDF_PAGE_GUARD,
            "tweakie-wps-pdf-page",
            deadline,
            cancel,
            move |limit, cancel| pdf.viewed_page(pid, window, started_at, limit, &cancel),
        )
    }
}

/// The file name the focused context names for the PDF, from its document path, URL or a `.pdf`
/// token in the window title.
fn focused_pdf_name(context: &ReaderContext) -> Option<String> {
    let title = context
        .app
        .as_ref()
        .and_then(|app| app.window_title.as_deref());
    for value in [
        context.document_path.as_deref(),
        context.url.as_deref(),
        title,
    ]
    .into_iter()
    .flatten()
    {
        if let Some(name) = pdf_name_in(value) {
            return Some(name);
        }
    }
    None
}

/// The PDF file name a context value names. A path or URL names its file directly; a window
/// title may append an app suffix, so the longest prefix before a ` - ` separator that is a
/// complete `.pdf` name (spaces included) wins. A bare token fallback covers titles without a
/// suffix.
fn pdf_name_in(value: &str) -> Option<String> {
    let value = value.trim().trim_matches('"');
    let file_name = |value: &str| {
        let path = value.split(['?', '#']).next().unwrap_or(value);
        let name = path.rsplit(['\\', '/']).next().unwrap_or(path);
        name.trim_matches('"').to_owned()
    };
    if is_pdf_name(value) {
        return Some(file_name(value));
    }
    // Use the longest prefix before an app suffix that is a complete PDF file name.
    let mut end = value.len();
    while let Some(index) = value[..end].rfind(" - ") {
        let stem = value[..index].trim().trim_matches('"');
        if is_pdf_name(stem) {
            return Some(file_name(stem));
        }
        end = index;
    }
    let token = value.split_whitespace().find(|token| is_pdf_token(token))?;
    // A title may wrap the name in quotes or brackets.
    let token = token.trim_matches(|character: char| {
        matches!(
            character,
            '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';' | ':'
        )
    });
    Some(file_name(token))
}

fn same_file_name(path: &Path, name: &str) -> bool {
    // Compare by both separators so a Windows path matches on a Unix test host too.
    path.to_string_lossy()
        .rsplit(['\\', '/'])
        .next()
        .is_some_and(|file| file.eq_ignore_ascii_case(name))
}

/// The WPS document app behind the focused window. A PDF context is not a writer document even
/// when the same `wps.exe` process serves both. A WPS app on macOS or Linux is still recognized
/// so the provider reports `Unsupported` instead of silently claiming nothing is running.
/// Whether the captured app is WPS Writer, for a caller choosing a channel before any COM call.
pub fn is_wps_writer(context: &ReaderContext) -> bool {
    matches!(wps_app(context), Some(WpsApp::Writer))
}

pub(crate) fn wps_app(context: &ReaderContext) -> Option<WpsApp> {
    if looks_like_pdf_context(context) {
        return None;
    }
    let id = context.app_id().unwrap_or_default().to_ascii_lowercase();
    let executable = id.rsplit(['\\', '/']).next().unwrap_or(&id);
    match executable {
        // WPS Office 12 runs Writer, Spreadsheet and Presentation through one `wps.exe` (the
        // `/wps`, `/et` and `/wpp` switches), so the focused document names the module.
        "wps.exe" => {
            if let Some(app) = focused_document_module(context) {
                return Some(app);
            }
        }
        "et.exe" => return Some(WpsApp::Spreadsheet),
        "wpp.exe" => return Some(WpsApp::Presentation),
        _ => {}
    }
    let named = match context
        .app_name()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "wps writer" | "wps 文字" | "wps文字" => Some(WpsApp::Writer),
        "wps spreadsheet" | "wps 表格" | "wps表格" => Some(WpsApp::Spreadsheet),
        "wps presentation" | "wps 演示" | "wps演示" => Some(WpsApp::Presentation),
        _ => None,
    };
    // An untitled `wps.exe` window keeps the Writer default.
    named.or((executable == "wps.exe").then_some(WpsApp::Writer))
}

/// The WPS module that owns the document named by the focused context: its document path, URL
/// or window title. `None` when none of them names a supported WPS document.
fn focused_document_module(context: &ReaderContext) -> Option<WpsApp> {
    [
        context.document_path.as_deref(),
        context.url.as_deref(),
        context
            .app
            .as_ref()
            .and_then(|app| app.window_title.as_deref()),
    ]
    .into_iter()
    .flatten()
    .find_map(module_in_value)
}

/// The module of a document name, path or title. A title ends with ` - <app>` and a file name
/// may itself contain ` - `, so the longest prefix before a separator is tried first.
fn module_in_value(value: &str) -> Option<WpsApp> {
    let value = value.trim().trim_matches('"');
    if let Some(app) = module_of_name(value) {
        return Some(app);
    }
    let mut end = value.len();
    while let Some(index) = value[..end].rfind(" -") {
        if let Some(app) = module_of_name(value[..index].trim()) {
            return Some(app);
        }
        end = index;
    }
    value.split_whitespace().find_map(|token| {
        module_of_name(token.trim_matches(|character: char| {
            matches!(
                character,
                '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';' | ':'
            )
        }))
    })
}

fn module_of_name(name: &str) -> Option<WpsApp> {
    module_of_file_name(name).or_else(|| unsaved_document_module(name))
}

/// The file name part of a path, URL or document name. A URL's query or fragment is dropped; a
/// local file name may itself contain `?` or `#`, so those stay.
fn document_file_name(value: &str) -> &str {
    let value = value.trim().trim_matches('"');
    let path = if value.contains("://") {
        value.split(['?', '#']).next().unwrap_or(value)
    } else {
        value
    };
    path.rsplit(['\\', '/']).next().unwrap_or(path).trim()
}

/// A name without trailing editor markers (`[兼容模式]`, `(只读)`, `*`), so its extension is
/// still found.
fn strip_document_markers(name: &str) -> &str {
    let mut name = name.trim().trim_end_matches('*').trim_end();
    loop {
        let trimmed = name.trim_end().trim_end_matches('*').trim_end();
        let Some(head) = attached_bracket_head(trimmed) else {
            break;
        };
        let head = head.trim_end();
        if head.is_empty() {
            break;
        }
        name = head;
    }
    name
}

fn module_of_file_name(name: &str) -> Option<WpsApp> {
    let file = document_file_name(name);
    module_of_extension(file).or_else(|| {
        let stripped = strip_document_markers(file);
        (stripped != file)
            .then(|| module_of_extension(stripped))
            .flatten()
    })
}

fn module_of_extension(file: &str) -> Option<WpsApp> {
    let (_, extension) = file.rsplit_once('.')?;
    match extension.to_ascii_lowercase().as_str() {
        "doc" | "docx" | "docm" | "dot" | "dotx" | "dotm" | "wps" | "wpt" | "rtf" | "txt" => {
            Some(WpsApp::Writer)
        }
        "xls" | "xlsx" | "xlsm" | "xlsb" | "xlt" | "xltx" | "xltm" | "et" | "ett" | "csv" => {
            Some(WpsApp::Spreadsheet)
        }
        "ppt" | "pptx" | "pptm" | "pps" | "ppsx" | "ppsm" | "pot" | "potx" | "potm" | "dps"
        | "dpt" => Some(WpsApp::Presentation),
        _ => None,
    }
}

/// The module of an unsaved document's default name: WPS numbers new documents per module
/// (`文字文稿1`, `工作簿1`, `演示文稿1`; `Document1`, `Book1`, `Presentation1` in English).
fn unsaved_document_module(name: &str) -> Option<WpsApp> {
    let file = document_file_name(name);
    let base = strip_document_markers(file).to_ascii_lowercase();
    let numbered = |prefixes: &[&str]| {
        prefixes.iter().any(|prefix| {
            base.strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
        })
    };
    if numbered(&["演示文稿", "presentation"]) {
        Some(WpsApp::Presentation)
    } else if numbered(&["工作簿", "book"]) {
        Some(WpsApp::Spreadsheet)
    } else if numbered(&["文字文稿", "文档", "document", "writer"]) {
        Some(WpsApp::Writer)
    } else {
        None
    }
}

/// The document name the focused window shows, from its document path, URL or window title. A
/// title is `<document> - <app>`, or a bare document name; `None` when the context names no
/// document.
pub(crate) fn focused_document_name(context: &ReaderContext) -> Option<String> {
    if let Some(path) = context
        .document_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        let name = document_file_name(path);
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    if let Some(url) = context
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        let name = document_file_name(url);
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    let app = context.app.as_ref()?;
    let title = app
        .window_title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())?
        .trim_matches('"');
    let app_name = app
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    if let Some(head) = app_name.and_then(|name| {
        title
            .strip_suffix(name)
            .and_then(|head| head.strip_suffix(" - ").or_else(|| head.strip_suffix(" -")))
    }) {
        let name = document_file_name(head);
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    // A bare title names the document itself when it has a document extension or an unsaved
    // document's default name.
    if module_of_name(title).is_some() {
        let name = document_file_name(title);
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    // Otherwise take the document prefix before the app suffix; a recognized document name wins
    // over a shorter prefix, and an unnamed unsaved document still yields its title prefix.
    let mut fallback = None;
    let mut end = title.len();
    while let Some(index) = title[..end].rfind(" -") {
        let head = title[..index].trim();
        let name = document_file_name(head);
        if !name.is_empty() {
            if module_of_name(head).is_some() {
                return Some(name.to_owned());
            }
            fallback.get_or_insert_with(|| name.to_owned());
        }
        end = index;
    }
    fallback
}

/// Whether the active WPS document is the one the focused window shows. A context with no
/// document path, URL or window title cannot contradict the document and passes; a titled WPS
/// window whose title names no document cannot be confirmed and is refused.
pub(crate) fn wps_document_matches(
    context: &ReaderContext,
    full_name: &str,
    path_hint: &str,
    name: &str,
) -> bool {
    // Two absolute locations decide on their own: same-named files in different folders or on
    // different sites are different documents.
    if let (Some(focused_location), Some(live_location)) = (
        focused_document_location(context),
        com_document_location(full_name, path_hint, name),
    ) {
        return focused_location == live_location;
    }
    let untitled = || {
        context
            .app
            .as_ref()
            .and_then(|app| app.window_title.as_deref())
            .map(str::trim)
            .is_none_or(str::is_empty)
    };
    let Some(focused) = focused_document_name(context) else {
        return untitled();
    };
    let focused = normalize_document_name(&focused);
    if focused.is_empty() {
        return untitled();
    }
    let file_name = document_file_name(full_name);
    [name, file_name]
        .into_iter()
        .map(normalize_document_name)
        .filter(|candidate| !candidate.is_empty())
        .any(|candidate| same_document_name(&focused, &candidate))
}

/// The normalized full location the focused context names, from its document path, URL or a
/// path- or URL-shaped window title.
fn focused_document_location(context: &ReaderContext) -> Option<String> {
    if let Some(key) = context.document_path.as_deref().and_then(location_key) {
        return Some(key);
    }
    if let Some(key) = context.url.as_deref().and_then(location_key) {
        return Some(key);
    }
    let app = context.app.as_ref()?;
    let title = app
        .window_title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())?
        .trim_matches('"');
    let app_name = app
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    if let Some(head) = app_name.and_then(|name| {
        title
            .strip_suffix(name)
            .and_then(|head| head.strip_suffix(" - ").or_else(|| head.strip_suffix(" -")))
    }) && let Some(key) = location_candidate_key(head)
    {
        return Some(key);
    }
    // A bare title that names a document file is the location itself, even when its own name
    // contains the separator.
    if module_of_name(title).is_some()
        && let Some(key) = location_candidate_key(title)
    {
        return Some(key);
    }
    let mut end = title.len();
    while let Some(index) = title[..end].rfind(" -") {
        if let Some(key) = location_candidate_key(&title[..index]) {
            return Some(key);
        }
        end = index;
    }
    location_candidate_key(title)
}

/// The normalized full location of the COM snapshot: its `FullName`, or its rooted `Path` joined
/// with its name.
fn com_document_location(full_name: &str, path_hint: &str, name: &str) -> Option<String> {
    if let Some(key) = location_key(full_name) {
        return Some(key);
    }
    let hint = path_hint.trim();
    let name = name.trim().trim_matches('"');
    if hint.is_empty() || name.is_empty() || local_path_key(hint).is_none() {
        return None;
    }
    let joined = format!("{}\\{}", hint.trim_end_matches(['\\', '/']), name);
    location_key(&joined)
}

/// A key for an absolute local path or a URL; paths and URLs carry distinct prefixes so one never
/// equals the other. A relative path or bare name has no location key.
fn location_key(value: &str) -> Option<String> {
    let value = value.trim().trim_matches('"');
    if value.contains("://") {
        let path = value.split(['?', '#']).next().unwrap_or(value);
        return Some(format!(
            "u:{}",
            path.trim_end_matches('/').to_ascii_lowercase()
        ));
    }
    local_path_key(value).map(|key| format!("p:{key}"))
}

/// The location key of a title-derived path or URL after removing editor markers and one outer
/// bracket pair, so a decorated title still keys its real document.
fn location_candidate_key(value: &str) -> Option<String> {
    let trimmed = trim_editor_markers(value.trim().trim_matches('"'));
    [trimmed, trim_editor_markers(unwrap_document_name(trimmed))]
        .into_iter()
        .find_map(location_key)
}

/// A comparable key for an absolute local path (drive, UNC or POSIX): separators unified and
/// ASCII case folded. A URL or a bare name is not a local path.
fn local_path_key(value: &str) -> Option<String> {
    let value = value.trim().trim_matches('"');
    if value.is_empty() || value.contains("://") {
        return None;
    }
    let bytes = value.as_bytes();
    let drive = bytes.get(1) == Some(&b':') && matches!(bytes.get(2), Some(b'\\' | b'/'));
    if !(drive || value.starts_with(r"\\") || value.starts_with('/')) {
        return None;
    }
    let key = value.replace('\\', "/").to_ascii_lowercase();
    Some(key.trim_end_matches('/').to_owned())
}

fn normalize_document_name(name: &str) -> String {
    name.trim()
        .trim_matches('"')
        .trim_matches('*')
        .trim()
        .to_ascii_lowercase()
}

/// A title may decorate the document name with editor markers: one outer bracket pair
/// (`(notes.docx)`), a dirty symbol before it (`● notes.docx`), or dirty and status marker tokens
/// after it (`notes.docx*`, `notes.docx [兼容模式]`, `notes.docx (只读)`, `notes.docx 已修改`).
/// Only whole tokens count, so `notes.docx backup.docx` and a real file name containing marker
/// text never match here.
fn same_document_name(focused: &str, document: &str) -> bool {
    // An exact name always wins, so a real file name that looks like a marker is not trimmed.
    if focused == document || unwrap_document_name(focused) == document {
        return true;
    }
    [focused, unwrap_document_name(focused)]
        .into_iter()
        .any(|candidate| {
            let trimmed = trim_editor_markers(candidate);
            trimmed == document || trim_editor_markers(unwrap_document_name(trimmed)) == document
        })
}

/// The name without a leading dirty symbol (`● notes.docx`, `●notes.docx`) or trailing dirty and
/// status markers, attached or spaced (`notes.docx*`, `notes.docx [兼容模式]`,
/// `notes.docx[兼容模式]`, `notes.docx (只读)`, `notes.docx 已修改`). Marker words and brackets
/// count only as whole trailing tokens after a document name, so a real file name containing
/// marker text and a distinct file such as `notes.docx backup.docx` are left unchanged.
fn trim_editor_markers(name: &str) -> &str {
    let mut rest = name.trim();
    while let Some(character) = rest.chars().next() {
        if !is_dirty_symbol(character) {
            break;
        }
        rest = rest[character.len_utf8()..].trim_start();
    }
    if rest.is_empty() {
        return "";
    }
    loop {
        let trimmed = rest.trim_end();
        if let Some(head) = trimmed.strip_suffix('*') {
            rest = head.trim_end();
            continue;
        }
        if let Some(head) = attached_bracket_head(trimmed) {
            let head = head.trim_end();
            if module_of_name(head).is_some() {
                rest = head;
                continue;
            }
        }
        let Some(split) = trimmed.rfind(char::is_whitespace) else {
            break;
        };
        let sep = trimmed[split..].chars().next().map_or(0, char::len_utf8);
        if !is_trailing_marker(&trimmed[split + sep..]) {
            break;
        }
        rest = trimmed[..split].trim_end();
    }
    rest
}

/// The head before a bracketed or parenthesized group attached at the end (`notes.docx[兼容模式]`).
fn attached_bracket_head(name: &str) -> Option<&str> {
    for (open, close) in [('[', ']'), ('(', ')')] {
        let Some(body) = name.strip_suffix(close) else {
            continue;
        };
        let Some(index) = body.rfind(open) else {
            continue;
        };
        let inner = &body[index + open.len_utf8()..];
        if index > 0 && !inner.is_empty() && !inner.contains(open) {
            return Some(&name[..index]);
        }
    }
    None
}

fn unwrap_document_name(name: &str) -> &str {
    let name = name.trim();
    for (open, close) in [('(', ')'), ('[', ']')] {
        if let Some(inner) = name
            .strip_prefix(open)
            .and_then(|inner| inner.strip_suffix(close))
        {
            let inner = inner.trim();
            if !inner.is_empty() {
                return inner;
            }
        }
    }
    name
}

fn is_dirty_symbol(character: char) -> bool {
    matches!(character, '*' | '●' | '•')
}

/// A trailing status token: a dirty marker from [`crate::readers::DIRTY_MARKERS`] or a bracketed
/// or parenthesized status marker such as `[兼容模式]` or `(只读)`.
fn is_trailing_marker(token: &str) -> bool {
    let lower = token.to_lowercase();
    let dirty = crate::readers::DIRTY_MARKERS
        .iter()
        .any(|marker| lower == marker.to_lowercase());
    let bracketed = token.len() > 2
        && ((token.starts_with('[') && token.ends_with(']'))
            || (token.starts_with('(') && token.ends_with(')')));
    dirty || bracketed
}

/// The process behind a focused WPS PDF view, when the context names one. The command line
/// decides whether it really is a PDF view; this is only the cheap app check.
fn wps_pdf_pid(context: &ReaderContext) -> Option<u32> {
    let id = context.app_id().unwrap_or_default().to_ascii_lowercase();
    let executable = id.rsplit(['\\', '/']).next().unwrap_or(&id);
    if !matches!(executable, "wps.exe" | "wpspdf.exe") {
        return None;
    }
    context.app.as_ref().and_then(|app| app.pid)
}

/// Whether the context itself already says PDF. `wps.exe` serves both Writer and the PDF view;
/// only a `.pdf` path, a `.pdf` URL, a window title with a `.pdf` name or an explicit WPS PDF app
/// name counts. A folder or document name that merely contains "pdf" is still a document.
fn looks_like_pdf_context(context: &ReaderContext) -> bool {
    let path = context.document_path.as_deref().is_some_and(is_pdf_name);
    let url = context.url.as_deref().is_some_and(|url| {
        let path = url.split(['?', '#']).next().unwrap_or(url);
        is_pdf_name(path)
    });
    let title = context
        .app
        .as_ref()
        .and_then(|app| app.window_title.as_deref())
        .is_some_and(|title| title.split_whitespace().any(is_pdf_token));
    let name = context.app_name().unwrap_or_default().to_ascii_lowercase();
    path || url || title || name.contains("wps pdf") || name.contains("wpspdf")
}

/// Whether a path (or a URL's path) ends with the PDF extension, after splitting the file name.
fn is_pdf_name(value: &str) -> bool {
    let value = value.trim().trim_matches('"');
    value
        .rsplit(['\\', '/'])
        .next()
        .is_some_and(|file| file.to_ascii_lowercase().ends_with(".pdf"))
}

/// Whether one whitespace-separated title token is a `.pdf` file name.
fn is_pdf_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    let trimmed = lower.trim_end_matches(&[',', ';', ':', ')', ']', '}', '"', '\''][..]);
    trimmed.ends_with(".pdf") && trimmed.len() > 4
}

#[cfg(test)]
mod tests;
