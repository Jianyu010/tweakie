//! Notepad live-position adapter (#236, part of #205).
//!
//! Reads the caret line, column and a bounded window of the current line from an already-open
//! Windows Notepad document through UI Automation TextPattern. It never focuses, clicks, types,
//! scrolls, writes the clipboard or changes the selection; the driver only calls
//! `GetFocusedElement`, `GetCaretRange`/`GetSelection` and reads cloned text ranges.
//!
//! The reader consumes this adapter through [`DocumentPositionProvider`]; this module does not
//! import the document-family reader. A read runs on a short-lived worker bounded by
//! [`NOTEPAD_TIMEOUT`] and the caller's deadline and cancellation, so a wedged accessibility
//! provider cannot grow threads without bound. Missing TextPattern support, a timeout and any
//! other failure become an [`Issue`], never a panic. Other editors are out of scope: the adapter
//! claims `notepad.exe` only.
//!
//! The UI Automation channel is Windows-only. Another platform that somehow reports
//! `notepad.exe` gets `Unsupported` from the driver, which this adapter reports as an issue.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use common::Cancel;
use contracts::{Issue, IssueKind};
use driver::{CaretField, CaretRequest, DriverError, OsDriver, TextCaret};

use super::live::run_bounded;
use crate::readers::ReaderContext;
use crate::readers::position::{
    DocumentFormat, DocumentLiveState, DocumentPosition, DocumentPositionProvider,
};

/// The longest a single caret read may wait for Notepad, even without a caller deadline.
pub const NOTEPAD_TIMEOUT: Duration = Duration::from_millis(2_000);

/// The most characters of the current line the adapter reports.
pub const NOTEPAD_LINE_TEXT_CHARS: usize = 300;

/// The live channel the position came from.
const POSITION_SOURCE: &str = "uia";

/// The plain-data result of the driver's caret read. Kept behind a trait so the tests can
/// exercise the provider without UI Automation.
pub(crate) trait NotepadBackend: Send + Sync {
    fn caret(&self, request: &CaretRequest) -> Result<Option<TextCaret>, Issue>;
}

struct DriverBackend {
    driver: Arc<dyn OsDriver>,
}

impl NotepadBackend for DriverBackend {
    fn caret(&self, request: &CaretRequest) -> Result<Option<TextCaret>, Issue> {
        self.driver.text_caret(request).map_err(issue_from)
    }
}

/// A read-only Notepad live-position provider for the document reader.
pub struct NotepadPositionProvider {
    backend: Arc<dyn NotepadBackend>,
    busy: Arc<AtomicBool>,
}

impl NotepadPositionProvider {
    pub fn new(driver: Arc<dyn OsDriver>) -> Self {
        Self {
            backend: Arc::new(DriverBackend { driver }),
            busy: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(test)]
    fn with_backend(backend: Arc<dyn NotepadBackend>) -> Self {
        Self {
            backend,
            busy: Arc::new(AtomicBool::new(false)),
        }
    }

    fn run(
        &self,
        pid: u32,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<TextCaret>, Issue> {
        let busy = Arc::clone(&self.busy);
        let backend = Arc::clone(&self.backend);
        run_bounded(
            busy,
            "Notepad",
            NOTEPAD_TIMEOUT,
            deadline,
            cancel,
            "tweakie-notepad-uia",
            move |_limit, worker_cancel| {
                if worker_cancel.is_cancelled() {
                    return Err(Issue::new(
                        IssueKind::Cancelled,
                        "the Notepad live read was cancelled",
                    ));
                }
                backend.caret(&CaretRequest {
                    expected_pid: Some(pid),
                    max_line_chars: NOTEPAD_LINE_TEXT_CHARS as u32,
                })
            },
        )
    }
}

impl Default for NotepadPositionProvider {
    /// A provider without a platform driver: a recognized Notepad reports `Unsupported`.
    fn default() -> Self {
        Self::new(Arc::new(driver::UnsupportedDriver))
    }
}

impl DocumentPositionProvider for NotepadPositionProvider {
    fn live_format(&self, context: &ReaderContext) -> Option<DocumentFormat> {
        is_notepad(context).then_some(DocumentFormat::Text)
    }

    fn live_state(
        &self,
        context: &ReaderContext,
        format: DocumentFormat,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<DocumentLiveState>, Issue> {
        if !is_notepad(context) || !is_text_format(format) {
            return Ok(None);
        }
        // The caret must be bound to the process the context checked. Without a pid an unbound
        // read could report another foreground app's caret; fail closed instead.
        let Some(pid) = context.app.as_ref().and_then(|app| app.pid) else {
            return Ok(Some(unidentified_state()));
        };
        let caret = self.run(pid, deadline, cancel)?;
        Ok(Some(match caret {
            Some(caret) => caret_state(caret),
            None => no_caret_state(),
        }))
    }
}

/// Whether the focused app is Windows Notepad. A package AUMID is accepted as well as the
/// executable name, because a packaged Notepad can report either.
fn is_notepad(context: &ReaderContext) -> bool {
    let id = context.app_id().unwrap_or_default().to_ascii_lowercase();
    let executable = id.rsplit(['\\', '/']).next().unwrap_or(&id);
    if executable == "notepad.exe" || id.contains("microsoft.windowsnotepad") {
        return true;
    }
    context
        .app_name()
        .unwrap_or_default()
        .eq_ignore_ascii_case("notepad")
}

/// Notepad edits plain text: a `.txt` file, a `.md` file, or an unsaved buffer. Office package
/// formats and other document kinds are not this adapter's.
const fn is_text_format(format: DocumentFormat) -> bool {
    matches!(format, DocumentFormat::Text | DocumentFormat::Markdown)
}

fn caret_state(caret: TextCaret) -> DocumentLiveState {
    let mut notes = Vec::new();
    let (line_text, clipped) = clip_line(caret.line_text.as_deref());
    if caret.truncated || clipped {
        notes.push(Issue::new(
            IssueKind::Downgraded,
            format!(
                "the current line is longer than {NOTEPAD_LINE_TEXT_CHARS} characters; only its \
                 first {NOTEPAD_LINE_TEXT_CHARS} characters were reported"
            ),
        ));
    }
    if caret.line.is_none() {
        notes.push(Issue::new(
            IssueKind::Downgraded,
            if caret.unread.contains(&CaretField::Line) {
                "the caret's line number could not be read from the accessibility provider"
            } else {
                "the caret's line number was not computed: the text before it exceeds the \
                 bounded accessibility read"
            },
        ));
    }
    if caret.column.is_none() {
        notes.push(Issue::new(
            IssueKind::Downgraded,
            if caret.unread.contains(&CaretField::Column) {
                "the caret's column could not be read from the accessibility provider"
            } else {
                "the caret's column was not computed: the text before it on the line exceeds \
                 the bounded accessibility read"
            },
        ));
    }
    if caret.unread.contains(&CaretField::LineText) {
        notes.push(Issue::new(
            IssueKind::Downgraded,
            "the caret's current line text could not be read from the accessibility provider",
        ));
    }
    DocumentLiveState {
        position: DocumentPosition {
            line: caret.line,
            column: caret.column,
            line_text,
            source: Some(POSITION_SOURCE.into()),
            ..DocumentPosition::default()
        },
        notes,
        ..DocumentLiveState::default()
    }
}

/// A context without a process id cannot bind the caret to the checked app, so no read runs.
fn unidentified_state() -> DocumentLiveState {
    DocumentLiveState {
        position: DocumentPosition {
            source: Some(POSITION_SOURCE.into()),
            ..DocumentPosition::default()
        },
        notes: vec![Issue::new(
            IssueKind::Unsupported,
            "the Notepad process could not be identified; its live line and column were not read",
        )],
        ..DocumentLiveState::default()
    }
}

/// `None` from the driver means the focused element exposed no active caret: a Notepad window
/// without accessibility, the find bar with focus, or a control without TextPattern. The position
/// stays unknown and the report says why.
fn no_caret_state() -> DocumentLiveState {
    DocumentLiveState {
        position: DocumentPosition {
            source: Some(POSITION_SOURCE.into()),
            ..DocumentPosition::default()
        },
        notes: vec![Issue::new(
            IssueKind::Unsupported,
            "Notepad exposes no active UI Automation text caret; the live line and column are \
             unknown",
        )],
        ..DocumentLiveState::default()
    }
}

/// Cap the line window at the adapter's published bound even when a backend returns more, and
/// drop an empty line to no text.
fn clip_line(text: Option<&str>) -> (Option<String>, bool) {
    let Some(text) = text.filter(|text| !text.is_empty()) else {
        return (None, false);
    };
    let mut chars = text.chars();
    let window: String = chars.by_ref().take(NOTEPAD_LINE_TEXT_CHARS).collect();
    let clipped = chars.next().is_some();
    (Some(window), clipped)
}

fn issue_from(error: DriverError) -> Issue {
    let kind = match &error {
        DriverError::Unsupported { .. } => IssueKind::Unsupported,
        DriverError::PermissionDenied(_) => IssueKind::PermissionDenied,
        DriverError::Expired { .. } => IssueKind::Expired,
        DriverError::Skipped { .. } => IssueKind::Downgraded,
        DriverError::Ambiguous { .. } => IssueKind::Ambiguous,
        DriverError::HotKeyTaken(_) | DriverError::Os { .. } => IssueKind::Failed,
    };
    Issue::new(kind, error.to_string())
}

#[cfg(test)]
mod tests;
