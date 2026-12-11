//! Shared helpers for the live editor adapters (#234–#235).
//!
//! The Office COM and WPS adapters report the same document identity (a rooted path, a web
//! location or an unsaved display name), choose among several open documents the same way, and
//! bound a worker thread the same way. Keeping those rules here means the two adapters cannot
//! drift on what counts as a path or on how a wedged app is handled.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use common::Cancel;
use contracts::{Issue, IssueKind};

use crate::readers::ReaderContext;
use crate::readers::url::{file_url_path, is_http_url};

/// The most open documents listed while choosing the active or focused one.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) const MAX_OPEN_DOCUMENTS: usize = 64;

/// What a running editor reports about its document's identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DocumentIdentity {
    /// The rooted file, when the document has been saved to a local file.
    pub path: Option<PathBuf>,
    /// A web location the editor reports instead of a local path. Such a document is saved, but
    /// its bytes are not on this machine.
    pub url: Option<String>,
    /// The document has no saved copy. [`Self::display_name`] is then the only locator.
    pub unsaved: bool,
    pub display_name: Option<String>,
}

/// Map the editor's `FullName`, `Path` and `Name` properties to an identity. A name that is not
/// rooted is never treated as a path: an unsaved document keeps its display name only.
///
/// `path_hint` is the editor's `Path` property, which is empty for a never-saved document. When
/// `FullName` is empty but `Path` is rooted, the file name is `Path\Name`; otherwise an empty
/// `FullName` stays unsaved.
pub(crate) fn document_identity(full_name: &str, path_hint: &str, name: &str) -> DocumentIdentity {
    let full_name = full_name.trim();
    let path_hint = path_hint.trim();
    let name = name.trim();
    let effective = if is_http_url(full_name) || is_rooted_windows_path(full_name) {
        full_name.to_owned()
    } else if is_rooted_windows_path(path_hint) && !name.is_empty() {
        // A rooted `Path` is the saved directory even when `FullName` was reported as a bare
        // name. This is still derived from the editor's own properties, never from a title.
        join_windows_path(path_hint, name)
    } else {
        full_name.to_owned()
    };
    let web = is_http_url(&effective);
    let rooted = !web && is_rooted_windows_path(&effective);
    let path = rooted.then(|| PathBuf::from(&effective));
    let url = web.then(|| effective.clone());
    let display_name = if !name.is_empty() {
        Some(name.to_owned())
    } else if let Some(path) = &path {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
    } else if !effective.is_empty() {
        Some(effective.clone())
    } else {
        None
    };
    DocumentIdentity {
        path,
        url,
        unsaved: !rooted && !web,
        display_name,
    }
}

fn join_windows_path(directory: &str, name: &str) -> String {
    let directory = directory.trim_end_matches(['\\', '/']);
    format!("{directory}\\{name}")
}

/// The focused document's path, when the context names one. A URL is not a path.
pub(crate) fn target_path(context: &ReaderContext) -> Option<PathBuf> {
    let raw = context
        .document_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())?;
    if is_http_url(raw) {
        return None;
    }
    file_url_path(raw).or_else(|| Some(PathBuf::from(raw)))
}

/// The open document to read, and the notes the choice produced.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    pub index: usize,
    pub notes: Vec<Issue>,
}

/// Prefer the open document the focused window names; otherwise the active one; otherwise the
/// first. A multi-document choice is always recorded as a note.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn select_document(
    full_names: &[String],
    active: Option<&str>,
    target: Option<&Path>,
    label: &str,
) -> Option<Selection> {
    if full_names.is_empty() {
        return None;
    }
    let count = full_names.len();
    let active_index =
        active.and_then(|active| full_names.iter().position(|name| same_path(name, active)));
    let target = target.map(|target| target.to_string_lossy().into_owned());
    let mut notes = Vec::new();
    let index = match target
        .as_deref()
        .and_then(|target| full_names.iter().position(|name| same_path(name, target)))
    {
        Some(index) => {
            if count > 1 {
                notes.push(Issue::new(
                    IssueKind::Downgraded,
                    format!(
                        "{count} {label} documents are open; the one the focused window names was \
                         read"
                    ),
                ));
            }
            index
        }
        None => {
            if let Some(target) = &target
                && full_names.iter().all(|name| !same_path(name, target))
            {
                notes.push(Issue::new(
                    IssueKind::Downgraded,
                    format!(
                        "the focused document is not among the {count} open {label} document{}",
                        if count == 1 { "" } else { "s" }
                    ),
                ));
            }
            match active_index {
                Some(index) => {
                    if count > 1 {
                        notes.push(Issue::new(
                            IssueKind::Downgraded,
                            format!("{count} {label} documents are open; the active one was read"),
                        ));
                    }
                    index
                }
                None => {
                    if count > 1 {
                        notes.push(Issue::new(
                            IssueKind::Downgraded,
                            format!(
                                "{count} {label} documents are open; the first one was read \
                                 because none was active"
                            ),
                        ));
                    }
                    notes.push(Issue::new(
                        IssueKind::Downgraded,
                        format!(
                            "{label} did not report which document is active; the first one was \
                             read"
                        ),
                    ));
                    0
                }
            }
        }
    };
    Some(Selection { index, notes })
}

/// How many documents of a collection to inspect, and the note when the editor reports more.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn bounded_count(count: usize) -> (usize, Vec<Issue>) {
    if count > MAX_OPEN_DOCUMENTS {
        (
            MAX_OPEN_DOCUMENTS,
            vec![Issue::new(
                IssueKind::Downgraded,
                format!(
                    "{count} documents are open; only the first {MAX_OPEN_DOCUMENTS} were \
                     inspected"
                ),
            )],
        )
    } else {
        (count, Vec::new())
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn same_path(left: &str, right: &str) -> bool {
    let left = left.replace('/', "\\");
    let right = right.replace('/', "\\");
    left.eq_ignore_ascii_case(&right)
}

/// A Windows rooted path: a drive-absolute `C:\`/`C:/` name or a UNC `\\server`/`//server`
/// name. `Path::is_absolute` follows the host's rules, which would treat these as relative on
/// the macOS test runner.
pub(crate) fn is_rooted_windows_path(value: &str) -> bool {
    let value = value.trim();
    let bytes = value.as_bytes();
    let drive_absolute = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');
    drive_absolute || value.starts_with("\\\\") || value.starts_with("//")
}

/// A count with an English plural, such as `3 areas` or `1 slide`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn counted(count: i32, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// How one bounded worker ended. The value is sent from the worker thread.
type WorkerResult<T> = Result<T, Issue>;

/// Run `work` on a short-lived thread and wait until `timeout` or the caller's deadline.
///
/// The worker owns one in-flight guard for its app: after a timeout or cancellation the guard
/// stays set until the abandoned worker returns, so a wedged app cannot grow a thread per read.
/// `work` receives the effective deadline and a clone of the cancellation token.
pub(crate) fn run_bounded<T, F>(
    busy: Arc<AtomicBool>,
    app: &'static str,
    timeout: Duration,
    deadline: Option<Instant>,
    cancel: &Cancel,
    worker_name: &str,
    work: F,
) -> WorkerResult<T>
where
    T: Send + 'static,
    F: FnOnce(Option<Instant>, Cancel) -> WorkerResult<T> + Send + 'static,
{
    run_bounded_op(
        busy,
        app,
        "read",
        timeout,
        deadline,
        cancel,
        worker_name,
        work,
    )
}

/// [`run_bounded`] under a named operation, so a write's timeout and cancellation notes say
/// what was abandoned instead of calling every call a read.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_bounded_op<T, F>(
    busy: Arc<AtomicBool>,
    app: &'static str,
    operation: &'static str,
    timeout: Duration,
    deadline: Option<Instant>,
    cancel: &Cancel,
    worker_name: &str,
    work: F,
) -> WorkerResult<T>
where
    T: Send + 'static,
    F: FnOnce(Option<Instant>, Cancel) -> WorkerResult<T> + Send + 'static,
{
    if cancel.is_cancelled() {
        return Err(Issue::new(
            IssueKind::Cancelled,
            format!("the {app} live {operation} was cancelled"),
        ));
    }
    let now = Instant::now();
    let limit = deadline
        .map(|deadline| deadline.min(now + timeout))
        .unwrap_or(now + timeout);
    if limit <= now {
        return Err(Issue::new(
            IssueKind::OverBudget,
            format!("no time remains for a {app} live {operation}"),
        ));
    }
    let wait = limit.duration_since(now);
    if busy.swap(true, Ordering::AcqRel) {
        return Err(Issue::new(
            IssueKind::Downgraded,
            format!(
                "a previous {app} live {operation} is still waiting for the app; it was not retried"
            ),
        ));
    }
    let worker_busy = Arc::clone(&busy);
    let worker_cancel = cancel.clone();
    let (sender, receiver) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name(worker_name.into())
        .spawn(move || {
            // Release the guard before publishing the result, so a caller that immediately
            // starts the next read never observes its own completed worker as still in flight.
            let result = {
                let _reset = BusyReset(worker_busy);
                work(Some(limit), worker_cancel)
            };
            let _ = sender.send(result);
        });
    if let Err(error) = spawned {
        busy.store(false, Ordering::Release);
        return Err(Issue::new(
            IssueKind::Failed,
            format!("the {app} live {operation} could not start a worker: {error}"),
        ));
    }
    loop {
        if cancel.is_cancelled() {
            return Err(Issue::new(
                IssueKind::Cancelled,
                format!("the {app} live {operation} was cancelled"),
            ));
        }
        let now = Instant::now();
        if now >= limit {
            return Err(Issue::new(
                IssueKind::OverBudget,
                format!(
                    "the {app} app did not answer within {} ms; the {operation} was abandoned",
                    wait.as_millis()
                ),
            ));
        }
        match receiver.recv_timeout((limit - now).min(Duration::from_millis(25))) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Issue::new(
                    IssueKind::Failed,
                    format!("the {app} live {operation} stopped without a result"),
                ));
            }
        }
    }
}

/// How long a caller waits for a write whose worker has already asked to start. A write that
/// passes the permit cannot be abandoned safely: Word may be in the middle of `Range.Text`, and
/// the caller must not report failure while the text can still land. The settle cap only bounds
/// a wedged app; reaching it reports that the write may have run.
pub(crate) const WRITE_SETTLE_TIMEOUT: Duration = Duration::from_secs(30);

/// The worker's permission to begin its one side-effecting call.
///
/// The worker asks; the caller answers `true` only while it is still waiting. Once the caller
/// times out or is cancelled it drops the answer channel, so `begin` returns `false` and the
/// worker must not write. Once `begin` returns `true` the caller never abandons the worker early.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct WritePermit {
    ask: Option<mpsc::Sender<()>>,
    answer: mpsc::Receiver<bool>,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl WritePermit {
    /// Whether the caller is still waiting and the side effect may run.
    pub(crate) fn begin(mut self) -> bool {
        let asked = self.ask.take().is_some_and(|ask| ask.send(()).is_ok());
        asked && matches!(self.answer.recv(), Ok(true))
    }
}

/// [`run_bounded_op`] for one commit-point write. Before the worker asks, the caller can abandon
/// it (the permit is never granted). After it asks, the caller grants only while it is still
/// waiting and then waits for the result, so a deadline or cancellation cannot abandon a write
/// that is about to run; only a wedged app past [`WRITE_SETTLE_TIMEOUT`] gets an error, and that
/// error says the write may still run.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_bounded_write<T, F>(
    busy: Arc<AtomicBool>,
    app: &'static str,
    operation: &'static str,
    timeout: Duration,
    deadline: Option<Instant>,
    cancel: &Cancel,
    worker_name: &str,
    work: F,
) -> WorkerResult<T>
where
    T: Send + 'static,
    F: FnOnce(Option<Instant>, Cancel, WritePermit) -> WorkerResult<T> + Send + 'static,
{
    if cancel.is_cancelled() {
        return Err(Issue::new(
            IssueKind::Cancelled,
            format!("the {app} live {operation} was cancelled before it started"),
        ));
    }
    let now = Instant::now();
    let limit = deadline
        .map(|deadline| deadline.min(now + timeout))
        .unwrap_or(now + timeout);
    if limit <= now {
        return Err(Issue::new(
            IssueKind::OverBudget,
            format!("no time remains for a {app} live {operation}"),
        ));
    }
    let wait = limit.duration_since(now);
    if busy.swap(true, Ordering::AcqRel) {
        return Err(Issue::new(
            IssueKind::Downgraded,
            format!(
                "a previous {app} live {operation} is still waiting for the app; it was not retried"
            ),
        ));
    }
    let worker_busy = Arc::clone(&busy);
    let worker_cancel = cancel.clone();
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let (answer_tx, answer_rx) = mpsc::channel::<bool>();
    let (result_tx, result_rx) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name(worker_name.into())
        .spawn(move || {
            let result = {
                let _reset = BusyReset(worker_busy);
                let permit = WritePermit {
                    ask: Some(ready_tx),
                    answer: answer_rx,
                };
                work(Some(limit), worker_cancel, permit)
            };
            let _ = result_tx.send(result);
        });
    if let Err(error) = spawned {
        busy.store(false, Ordering::Release);
        return Err(Issue::new(
            IssueKind::Failed,
            format!("the {app} live {operation} could not start a worker: {error}"),
        ));
    }
    let mut started: Option<Instant> = None;
    loop {
        let now = Instant::now();
        if let Some(started) = started {
            if now >= started + WRITE_SETTLE_TIMEOUT {
                return Err(Issue::new(
                    IssueKind::Failed,
                    format!(
                        "the {app} live {operation} did not report back within {} ms after it \
                         began; it may still be running, so read the target before retrying",
                        WRITE_SETTLE_TIMEOUT.as_millis()
                    ),
                ));
            }
            let wait = (started + WRITE_SETTLE_TIMEOUT - now).min(Duration::from_millis(25));
            match result_rx.recv_timeout(wait) {
                Ok(result) => return result,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Issue::new(
                        IssueKind::Failed,
                        format!("the {app} live {operation} stopped without a result"),
                    ));
                }
            }
        }
        if cancel.is_cancelled() {
            return Err(Issue::new(
                IssueKind::Cancelled,
                format!("the {app} live {operation} was cancelled before it started"),
            ));
        }
        if now >= limit {
            return Err(Issue::new(
                IssueKind::OverBudget,
                format!(
                    "the {app} app did not answer within {} ms; the {operation} was not started",
                    wait.as_millis()
                ),
            ));
        }
        match ready_rx.recv_timeout((limit - now).min(Duration::from_millis(25))) {
            Ok(()) => {
                // The worker is waiting for this answer. A cancellation that arrived here still
                // wins because the write has not begun; otherwise grant it and wait for the
                // result even past the deadline.
                if cancel.is_cancelled() {
                    return Err(Issue::new(
                        IssueKind::Cancelled,
                        format!("the {app} live {operation} was cancelled before it started"),
                    ));
                }
                let _ = answer_tx.send(true);
                started = Some(Instant::now());
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                // The worker finished without asking to write; its result is already on the way.
                match result_rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(result) => return result,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            format!("the {app} live {operation} stopped without a result"),
                        ));
                    }
                }
            }
        }
    }
}

struct BusyReset(Arc<AtomicBool>);

impl Drop for BusyReset {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// The guards a provider keeps per app.
pub(crate) fn fresh_guards<const N: usize>() -> [Arc<AtomicBool>; N] {
    std::array::from_fn(|_| Arc::new(AtomicBool::new(false)))
}

/// Whether the window's app is composing text with an input method. The composition string is
/// checked on the window that holds keyboard focus and again on the app's own window; an IME
/// context that cannot be opened has no composition to commit.
#[cfg(windows)]
pub(crate) fn ime_composing(hwnd: isize) -> bool {
    let app = windows::Win32::Foundation::HWND(hwnd as *mut core::ffi::c_void);
    // SAFETY: the handle came from the app's own window property.
    let thread =
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(app, None) };
    let mut info = windows::Win32::UI::WindowsAndMessaging::GUITHREADINFO {
        cbSize: std::mem::size_of::<windows::Win32::UI::WindowsAndMessaging::GUITHREADINFO>()
            as u32,
        ..Default::default()
    };
    // SAFETY: `cbSize` is set and the thread id is the one the window reported.
    let focus = if thread != 0
        && unsafe { windows::Win32::UI::WindowsAndMessaging::GetGUIThreadInfo(thread, &mut info) }
            .is_ok()
        && !info.hwndFocus.0.is_null()
    {
        info.hwndFocus
    } else {
        app
    };
    composing_at(focus) || (focus != app && composing_at(app))
}

#[cfg(windows)]
fn composing_at(hwnd: windows::Win32::Foundation::HWND) -> bool {
    use windows::Win32::UI::Input::Ime::{
        GCS_COMPSTR, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext,
    };
    // SAFETY: `hwnd` is a live window handle; the context is released before returning.
    let context = unsafe { ImmGetContext(hwnd) };
    if context.0.is_null() {
        return false;
    }
    // SAFETY: a null buffer asks only for the length of the composition string.
    let length = unsafe { ImmGetCompositionStringW(context, GCS_COMPSTR, None, 0) };
    // SAFETY: the context came from `ImmGetContext` and is released exactly once.
    unsafe {
        let _ = ImmReleaseContext(hwnd, context);
    }
    length > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rooted_full_name_is_a_path() {
        let identity = document_identity(r"C:\Users\example\Report.docx", "", "Report.docx");
        assert_eq!(
            identity.path.as_deref(),
            Some(Path::new(r"C:\Users\example\Report.docx"))
        );
        assert!(!identity.unsaved);
        assert_eq!(identity.display_name.as_deref(), Some("Report.docx"));
    }

    #[test]
    fn an_empty_path_with_a_bare_name_is_unsaved() {
        let identity = document_identity("Document1", "", "Document1");
        assert_eq!(identity.path, None);
        assert!(identity.unsaved);
        assert_eq!(identity.display_name.as_deref(), Some("Document1"));
    }

    #[test]
    fn a_rooted_path_hint_and_name_form_the_file() {
        let identity = document_identity("", r"C:\Users\example", "Report.docx");
        assert_eq!(
            identity.path.as_deref(),
            Some(Path::new(r"C:\Users\example\Report.docx"))
        );
        assert!(!identity.unsaved);
    }

    #[test]
    fn a_web_full_name_is_a_saved_location_without_a_local_path() {
        let identity = document_identity("https://example.sharepoint.com/a.docx", "", "a.docx");
        assert_eq!(identity.path, None);
        assert!(!identity.unsaved);
        assert_eq!(
            identity.url.as_deref(),
            Some("https://example.sharepoint.com/a.docx")
        );
    }

    #[test]
    fn a_rooted_path_hint_wins_over_a_bare_full_name() {
        let identity = document_identity("Report.docx", r"C:\Users\example", "Report.docx");
        assert_eq!(
            identity.path.as_deref(),
            Some(Path::new(r"C:\Users\example\Report.docx"))
        );
        assert!(!identity.unsaved);
    }

    #[test]
    fn a_drive_relative_name_is_not_a_path() {
        let identity = document_identity(r"C:Book1", "", "Book1");
        assert_eq!(identity.path, None);
        assert!(identity.unsaved);
        assert_eq!(identity.display_name.as_deref(), Some("Book1"));
    }

    #[test]
    fn a_worker_that_has_not_asked_to_write_is_abandoned_without_writing() {
        let busy = Arc::new(AtomicBool::new(false));
        let wrote = Arc::new(AtomicBool::new(false));
        let worker_wrote = Arc::clone(&wrote);
        let started = Instant::now();
        let result: WorkerResult<()> = run_bounded_write(
            Arc::clone(&busy),
            "Example",
            "edit",
            Duration::from_millis(30),
            None,
            &Cancel::default(),
            "tweakie-test-write",
            move |_, _, permit| {
                std::thread::sleep(Duration::from_millis(120));
                if permit.begin() {
                    worker_wrote.store(true, Ordering::SeqCst);
                }
                Ok(())
            },
        );
        assert_eq!(result.unwrap_err().kind, IssueKind::OverBudget);
        assert!(started.elapsed() < Duration::from_millis(100));
        std::thread::sleep(Duration::from_millis(150));
        assert!(!wrote.load(Ordering::SeqCst));
        assert!(!busy.load(Ordering::Acquire));
    }

    #[test]
    fn a_permitted_write_is_waited_for_past_the_timeout() {
        let busy = Arc::new(AtomicBool::new(false));
        let result: WorkerResult<&'static str> = run_bounded_write(
            Arc::clone(&busy),
            "Example",
            "edit",
            Duration::from_millis(30),
            None,
            &Cancel::default(),
            "tweakie-test-write",
            |_, _, permit| {
                assert!(permit.begin());
                std::thread::sleep(Duration::from_millis(80));
                Ok("done")
            },
        );
        assert_eq!(result.unwrap(), "done");
        assert!(!busy.load(Ordering::Acquire));
    }

    #[test]
    fn a_completed_read_releases_its_guard_before_the_caller_returns() {
        let busy = Arc::new(AtomicBool::new(false));
        for _ in 0..2 {
            run_bounded(
                Arc::clone(&busy),
                "Example",
                Duration::from_secs(1),
                None,
                &Cancel::default(),
                "tweakie-test-live",
                |_, _| Ok(()),
            )
            .expect("a completed read is not refused as busy");
        }
        assert!(!busy.load(Ordering::Acquire));
    }
}
