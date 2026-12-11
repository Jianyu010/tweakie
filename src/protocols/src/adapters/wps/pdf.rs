//! The WPS PDF view binding (#235).
//!
//! The PDF view does not expose a COM automation server. Its file is the argument after
//! `/pdf` on the WPS process command line (WPS opens it with
//! `/prometheus /pdf "<path>"`), and its current page/total is the `current/total` label in the
//! PDF window's UI Automation tree. Both are read-only: the process is opened with query access
//! only and the UI Automation tree is read through the driver, which does not set focus.
//!
//! A different UI tree, a missing label or a truncated tree becomes an [`Issue`] instead of a
//! guessed page. All process and UIA calls are Windows-only; other platforms report
//! `Unsupported`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use common::Cancel;
use contracts::{Issue, IssueKind};
use driver::{DriverError, OsDriver, UiNode, UiRole, UiTreeRequest, WindowId};

use crate::readers::ViewedPage;

use super::super::live::is_rooted_windows_path;
use super::WpsPdfBackend;

/// The deepest tree read while looking for the page label. WPS PDF's status bar sits near the
/// window root; a larger walk only costs provider calls.
const PDF_TREE_DEPTH: u32 = 12;

/// The most tree nodes read while looking for the page label.
const PDF_TREE_NODES: u32 = 1_500;

/// The largest process command line accepted, in UTF-16 code units.
#[cfg(windows)]
const MAX_COMMAND_LINE_CHARS: usize = 32 * 1024;

/// The process command line behind a WPS PDF window.
pub(crate) trait CommandLineSource: Send + Sync {
    fn command_line(&self, pid: u32) -> Result<Option<String>, Issue>;
}

/// The UI Automation tree of the focused window, bound to the WPS process.
pub(crate) trait UiTreeSource: Send + Sync {
    fn ui_tree(&self, request: &UiTreeRequest) -> Result<UiNode, DriverError>;
}

/// The Windows binding: the process command line and the driver's UI Automation worker.
pub(crate) struct PdfBackend {
    process: Arc<dyn CommandLineSource>,
    uia: Arc<dyn UiTreeSource>,
}

impl WpsPdfBackend for PdfBackend {
    fn document_path(
        &self,
        pid: u32,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<PathBuf>, Issue> {
        PdfBackend::document_path(self, pid, deadline, cancel)
    }

    fn viewed_page(
        &self,
        pid: u32,
        window: Option<WindowId>,
        started_at: Option<u64>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<ViewedPage>, Issue> {
        PdfBackend::viewed_page(self, pid, window, started_at, deadline, cancel)
    }
}

impl PdfBackend {
    pub(crate) fn new(driver: Arc<dyn OsDriver>) -> Self {
        #[cfg(windows)]
        {
            Self {
                process: Arc::new(WindowsProcess),
                uia: Arc::new(DriverUia::new(driver)),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = driver;
            Self {
                process: Arc::new(UnsupportedProcess),
                uia: Arc::new(UnsupportedUia),
            }
        }
    }

    pub(crate) fn document_path(
        &self,
        pid: u32,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<PathBuf>, Issue> {
        check(deadline, cancel)?;
        let line = self.process.command_line(pid)?.ok_or_else(|| {
            Issue::new(
                IssueKind::Failed,
                "the WPS PDF process command line could not be read",
            )
        })?;
        let Some(path) = pdf_path_from_arguments(&split_command_line(&line)) else {
            return Ok(None);
        };
        if !is_rooted_windows_path(&path) {
            return Err(Issue::new(
                IssueKind::Downgraded,
                "the WPS PDF command line names a relative path; it was not used as a locator",
            ));
        }
        let path = PathBuf::from(path);
        if !is_pdf_path(&path) {
            return Err(Issue::new(
                IssueKind::Unsupported,
                "the WPS PDF command line names a file that is not a PDF",
            ));
        }
        check(deadline, cancel)?;
        Ok(Some(path))
    }

    pub(crate) fn viewed_page(
        &self,
        pid: u32,
        window: Option<WindowId>,
        started_at: Option<u64>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<ViewedPage>, Issue> {
        check(deadline, cancel)?;
        // The capture binding lets the read continue after Tweakie's own panel takes focus
        // (#423): the driver verifies the captured window and process before reading it, and
        // refuses a foreground app the user switched to.
        let request = UiTreeRequest {
            max_depth: PDF_TREE_DEPTH,
            max_nodes: PDF_TREE_NODES,
            expected_pid: Some(pid),
            expected_window: window,
            expected_started_at: started_at,
            allow_background: false,
        };
        let tree = self.uia.ui_tree(&request).map_err(|error| {
            Issue::new(
                IssueKind::Downgraded,
                format!("the WPS PDF window's UI Automation tree could not be read: {error}"),
            )
        })?;
        check(deadline, cancel)?;
        if tree.children.is_empty() && tree.name.is_none() {
            return Err(Issue::new(
                IssueKind::Downgraded,
                "the WPS PDF window exposed no UI Automation tree; the current page was not read",
            ));
        }
        find_page_label(&tree).map(Some)
    }
}

fn is_pdf_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
}

fn check(deadline: Option<Instant>, cancel: &Cancel) -> Result<(), Issue> {
    if cancel.is_cancelled() {
        return Err(Issue::new(
            IssueKind::Cancelled,
            "the WPS PDF read was cancelled",
        ));
    }
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(Issue::new(
            IssueKind::OverBudget,
            "the WPS PDF read ran out of time",
        ));
    }
    Ok(())
}

/// The path after `/pdf` on a command line. The argument list is already split, so a quoted
/// path arrives as one value.
pub(crate) fn pdf_path_from_arguments(args: &[String]) -> Option<String> {
    for (index, arg) in args.iter().enumerate() {
        let arg = arg.trim();
        if arg.eq_ignore_ascii_case("/pdf") || arg.eq_ignore_ascii_case("--pdf") {
            let path = args.get(index + 1)?.trim().trim_matches('"');
            if !path.is_empty() {
                return Some(path.to_owned());
            }
        }
        for prefix in ["/pdf:", "--pdf="] {
            // A fixed byte offset can fall inside a multibyte character (a non-ASCII path or
            // argument); `get` returns `None` instead of panicking when it does.
            let Some(head) = arg.get(..prefix.len()) else {
                continue;
            };
            if head.eq_ignore_ascii_case(prefix) {
                let path = arg.get(prefix.len()..).unwrap_or_default().trim();
                let path = path.trim_matches('"');
                if !path.is_empty() {
                    return Some(path.to_owned());
                }
            }
        }
    }
    None
}

/// Split a Windows command line into arguments. `CommandLineToArgvW` applies the same quoting
/// rules the process's own argv received.
#[cfg(windows)]
pub(crate) fn split_command_line(line: &str) -> Vec<String> {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::UI::Shell::CommandLineToArgvW;
    use windows::core::PCWSTR;

    let wide: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
    let mut count = 0i32;
    let pointer = unsafe { CommandLineToArgvW(PCWSTR(wide.as_ptr()), &mut count) };
    if pointer.is_null() || count <= 0 {
        return Vec::new();
    }
    let args = unsafe { std::slice::from_raw_parts(pointer, count as usize) }
        .iter()
        .map(|argument| unsafe { argument.to_string() }.unwrap_or_default())
        .collect();
    unsafe {
        let _ = LocalFree(Some(HLOCAL(pointer as *mut core::ffi::c_void)));
    }
    args
}

#[cfg(not(windows))]
pub(crate) fn split_command_line(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_owned).collect()
}

/// The current/total label in a UI Automation tree. A strong label names a page (`Page 3 of 10`,
/// `第 3 页/共 10 页`); a bare `3/10` is accepted only inside the status-bar subtree and only when
/// it is the single distinct ratio there, so page text, a form value or a date cannot silently
/// become a page number. Document content is skipped entirely for both shapes.
pub(crate) fn find_page_label(tree: &UiNode) -> Result<ViewedPage, Issue> {
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut truncated = tree.truncated;
    let mut stack = vec![(tree, is_status_node(tree))];
    while let Some((node, in_status)) = stack.pop() {
        truncated |= node.truncated;
        if node.role == UiRole::Document {
            continue;
        }
        for text in [node.name.as_deref(), node.value.as_deref()]
            .into_iter()
            .flatten()
        {
            let Some((page, strong)) = parse_page_label(text) else {
                continue;
            };
            if !strong && !in_status {
                continue;
            }
            match candidates.iter_mut().find(|candidate| {
                candidate.page.page == page.page && candidate.page.pages == page.pages
            }) {
                Some(existing) => existing.strong |= strong,
                None => candidates.push(Candidate { page, strong }),
            }
        }
        for child in &node.children {
            stack.push((child, in_status || is_status_node(child)));
        }
    }
    let strong: Vec<&Candidate> = candidates
        .iter()
        .filter(|candidate| candidate.strong)
        .collect();
    match strong.len() {
        1 => return Ok(strong[0].page),
        0 => {}
        _ => {
            return Err(Issue::new(
                IssueKind::Downgraded,
                "the WPS PDF window shows several current/total page labels; the page was not \
                 chosen",
            ));
        }
    }
    match candidates.len() {
        1 => Ok(candidates[0].page),
        0 if truncated => Err(Issue::new(
            IssueKind::Downgraded,
            "the WPS PDF accessibility tree was truncated before a current/total page label was \
             found; the page was not read",
        )),
        0 => Err(Issue::new(
            IssueKind::Downgraded,
            "the WPS PDF window has no readable current/total page label; this UIA tree is \
             unverified and the page was not read",
        )),
        _ => Err(Issue::new(
            IssueKind::Downgraded,
            "the WPS PDF window shows several page-like numbers; the page was not chosen",
        )),
    }
}

struct Candidate {
    page: ViewedPage,
    strong: bool,
}

/// Whether this node is (or is marked as part of) the window's status bar. A bare `x/y` is only
/// trusted there; a date, zoom or document value elsewhere is not a viewer position.
fn is_status_node(node: &UiNode) -> bool {
    let role = node.platform_role.to_ascii_lowercase();
    role.contains("statusbar")
        || role.contains("status bar")
        || node
            .name
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case("status bar"))
}

fn viewed(page: u32, pages: u32) -> Option<ViewedPage> {
    (page >= 1 && pages >= 1 && page <= pages).then_some(ViewedPage {
        page,
        pages: Some(pages),
    })
}

/// Parse one label, returning the page and whether the text named it explicitly.
fn parse_page_label(text: &str) -> Option<(ViewedPage, bool)> {
    let trimmed = text.trim();
    if let Some(page) = parse_page_of(trimmed) {
        return Some((page, true));
    }
    if let Some(page) = parse_chinese(trimmed) {
        return Some((page, true));
    }
    parse_ratio(trimmed).map(|page| (page, false))
}

fn parse_ratio(text: &str) -> Option<ViewedPage> {
    let (left, right) = text.split_once(['/', '／'])?;
    let page = number(left.trim())?;
    let pages = number(right.trim())?;
    viewed(page, pages)
}

fn parse_page_of(text: &str) -> Option<ViewedPage> {
    let lower = text.to_ascii_lowercase();
    let rest = lower.strip_prefix("page")?.trim_start();
    let (page, rest) = leading_number(rest)?;
    let rest = rest.trim_start().strip_prefix("of")?.trim_start();
    let (pages, rest) = leading_number(rest)?;
    if !rest.trim().is_empty() {
        return None;
    }
    viewed(page, pages)
}

fn parse_chinese(text: &str) -> Option<ViewedPage> {
    let compact: String = text
        .chars()
        .filter(|character| !character.is_whitespace() && *character != '，' && *character != ',')
        .collect();
    let rest = compact.strip_prefix('第').unwrap_or(&compact);
    let (page, rest) = leading_number(rest)?;
    let rest = rest.strip_prefix('页')?;
    let rest = rest.strip_prefix('/')?;
    let rest = rest.strip_prefix("共").unwrap_or(rest);
    let (pages, rest) = leading_number(rest)?;
    let rest = rest.strip_prefix('页')?;
    if !rest.is_empty() {
        return None;
    }
    viewed(page, pages)
}

fn leading_number(text: &str) -> Option<(u32, &str)> {
    let end = text
        .char_indices()
        .find(|(_, character)| !character.is_ascii_digit())
        .map(|(index, _)| index)
        .unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    Some((number(&text[..end])?, &text[end..]))
}

fn number(text: &str) -> Option<u32> {
    if text.is_empty()
        || text.len() > 7
        || !text.chars().all(|character| character.is_ascii_digit())
    {
        return None;
    }
    text.parse().ok()
}

#[cfg(windows)]
struct DriverUia {
    driver: Arc<dyn OsDriver>,
}

#[cfg(windows)]
impl DriverUia {
    fn new(driver: Arc<dyn OsDriver>) -> Self {
        Self { driver }
    }
}

#[cfg(windows)]
impl UiTreeSource for DriverUia {
    fn ui_tree(&self, request: &UiTreeRequest) -> Result<UiNode, DriverError> {
        self.driver.ui_tree(request)
    }
}

#[cfg(windows)]
struct WindowsProcess;

#[cfg(windows)]
impl CommandLineSource for WindowsProcess {
    fn command_line(&self, pid: u32) -> Result<Option<String>, Issue> {
        use windows::Wdk::System::Threading::{
            NtQueryInformationProcess, ProcessCommandLineInformation,
        };
        use windows::Win32::Foundation::{CloseHandle, STATUS_SUCCESS, UNICODE_STRING};
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

        struct Handle(windows::Win32::Foundation::HANDLE);

        impl Drop for Handle {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }

        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            .map_err(|error| {
                Issue::new(
                    IssueKind::Failed,
                    format!("the WPS PDF process could not be opened for query: {error}"),
                )
            })?;
        let _handle = Handle(handle);

        let mut needed = 0u32;
        // The first call reports the required buffer size in `needed`.
        unsafe {
            let _ = NtQueryInformationProcess(
                handle,
                ProcessCommandLineInformation,
                std::ptr::null_mut(),
                0,
                &mut needed,
            );
        }
        if needed == 0 {
            return Ok(None);
        }
        if needed as usize > MAX_COMMAND_LINE_CHARS * 2 + std::mem::size_of::<UNICODE_STRING>() {
            return Err(Issue::new(
                IssueKind::Unsupported,
                "the WPS PDF process command line is too large to read",
            ));
        }
        let mut buffer = vec![0u8; needed as usize];
        let status = unsafe {
            NtQueryInformationProcess(
                handle,
                ProcessCommandLineInformation,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if status != STATUS_SUCCESS {
            return Err(Issue::new(
                IssueKind::Failed,
                format!(
                    "the WPS PDF process command line could not be read (NTSTATUS {:#010x})",
                    status.0 as u32
                ),
            ));
        }
        if buffer.len() < std::mem::size_of::<UNICODE_STRING>() {
            return Ok(None);
        }
        let string = unsafe { &*(buffer.as_ptr() as *const UNICODE_STRING) };
        let bytes = string.Length as usize;
        if bytes == 0 || !bytes.is_multiple_of(2) || bytes / 2 > MAX_COMMAND_LINE_CHARS {
            return Ok(None);
        }
        if string.Buffer.is_null() {
            return Ok(None);
        }
        let wide = unsafe { std::slice::from_raw_parts(string.Buffer.0, bytes / 2) };
        Ok(Some(String::from_utf16_lossy(wide)))
    }
}

#[cfg(not(windows))]
struct UnsupportedProcess;

#[cfg(not(windows))]
impl CommandLineSource for UnsupportedProcess {
    fn command_line(&self, _: u32) -> Result<Option<String>, Issue> {
        Err(Issue::new(
            IssueKind::Unsupported,
            "WPS PDF positions use the Windows process command line and UI Automation",
        ))
    }
}

#[cfg(not(windows))]
struct UnsupportedUia;

#[cfg(not(windows))]
impl UiTreeSource for UnsupportedUia {
    fn ui_tree(&self, _: &UiTreeRequest) -> Result<UiNode, DriverError> {
        Err(DriverError::unsupported(
            "WPS PDF page",
            driver::Platform::current(),
        ))
    }
}

#[cfg(test)]
mod tests;
