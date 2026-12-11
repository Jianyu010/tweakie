//! A bounded browser content read through UI Automation text patterns (#562).
//!
//! Chrome and Edge expose the page document as a text pattern, as the web probe established, so
//! a captured browser's selection or page text can be read without the DOM, DevTools, an
//! extension, a screenshot or OCR. The read is bound to the captured process and window, bounded
//! in characters and pages, redacted with the shared sensitive-pattern rule, and versioned with
//! the existing four-part target identity. Nothing here focuses, scrolls, selects or copies.
//!
//! Another platform has no accessible browser read: the driver answers `Unsupported`, which the
//! adapter surfaces as an ordinary issue instead of a fabricated page.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::Cancel;
use contracts::{
    ContentAction, ContentKind, ContentSource, DocumentId, Issue, IssueKind, WorkspaceId,
    WorkspaceInfo,
};
use driver::{BrowserText, BrowserTextMode, BrowserTextRequest, OsDriver, Platform};
use sha1::{Digest, Sha1};

use super::live::run_bounded;
use crate::readers::ReaderContext;

/// The workspace id every browser read reports.
pub const BROWSER_WORKSPACE_ID: &str = "web";

/// The most characters one content node carries.
pub const MAX_BROWSER_NODE_CHARS: usize = 1_500;

/// The most document characters one platform read fetches; pages page within it.
const MAX_BROWSER_DOCUMENT_CHARS: u32 = 65_536;

/// The live-read bound; a page read fetches a bounded document prefix through the accessibility
/// worker.
const BROWSER_READ_TIMEOUT: Duration = Duration::from_secs(8);

/// How many issued positions a reader remembers, bounded so a long session cannot grow it.
const MAX_ISSUED_POSITIONS: usize = 256;

/// The browser channels this adapter claims. A browser outside it is not read rather than guessed
/// at: only Chrome and Edge were established by the probe.
const CHROME_EXES: [&str; 1] = ["chrome.exe"];
const EDGE_EXES: [&str; 1] = ["msedge.exe"];

/// The part of a browser page a read asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BrowserTarget {
    Selection,
    Page,
}

impl BrowserTarget {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Selection => "selection",
            Self::Page => "page",
        }
    }

    pub const fn kind(self) -> ContentKind {
        match self {
            Self::Selection => ContentKind::TextRange,
            Self::Page => ContentKind::Page,
        }
    }

    fn parse(text: &str) -> Option<Self> {
        match text {
            "selection" => Some(Self::Selection),
            "page" => Some(Self::Page),
            _ => None,
        }
    }
}

/// The page a slice was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserDocument {
    pub id: String,
    /// A sanitized display label; never the full URL or body.
    pub label: Option<String>,
}

/// One bounded slice of the selection or page, ready to become a content node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserContentSlice {
    pub document: BrowserDocument,
    pub target: BrowserTarget,
    /// The target's length in characters.
    pub total_chars: u32,
    pub chunk_start: u32,
    pub chunk_end: u32,
    /// The slice's text with recognized secrets masked.
    pub text: String,
    pub redacted: bool,
    /// The page fingerprint a ref carries, so a later read is refused after a tab or page change.
    pub fingerprint: String,
    /// `sha1:` of the raw slice, bounds and truncation flag; never of the masked text.
    pub hash: String,
    /// The page continued past the platform read bound; the slice carries a marker.
    pub truncated: bool,
    /// Where the next slice starts, when the target continues within the read bound.
    pub next: Option<u32>,
}

/// What one read found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserContentRead {
    Slice(Box<BrowserContentSlice>),
    /// The selection is empty; there is nothing to read.
    Empty,
    NotBrowser,
}

/// The platform read behind [`BrowserContentReader`]. Implemented over the OS driver.
pub(crate) trait BrowserTextBackend: Send + Sync {
    fn read(&self, request: &BrowserTextRequest) -> Result<Option<BrowserText>, Issue>;
}

impl BrowserTextBackend for Arc<dyn OsDriver> {
    fn read(&self, request: &BrowserTextRequest) -> Result<Option<BrowserText>, Issue> {
        self.browser_text(request).map_err(|error| error.issue())
    }
}

/// One issued position: page fingerprint, target and chunk start.
type IssuedPosition = (String, BrowserTarget, u32);

pub struct BrowserContentReader {
    backend: Arc<dyn BrowserTextBackend>,
    busy: Arc<AtomicBool>,
    issued: Mutex<Vec<IssuedPosition>>,
}

impl BrowserContentReader {
    pub fn new(driver: Arc<dyn OsDriver>) -> Self {
        Self::with_backend(Arc::new(driver))
    }

    pub(crate) fn with_backend(backend: Arc<dyn BrowserTextBackend>) -> Self {
        Self {
            backend,
            busy: Arc::new(AtomicBool::new(false)),
            issued: Mutex::new(Vec::new()),
        }
    }

    /// The browser channel the captured app names, or `None` for any other app.
    pub fn claimed(context: &ReaderContext) -> Option<&'static str> {
        browser_name(context)
    }

    /// Reads one bounded slice. `target` chooses the part when neither a ref nor a cursor names
    /// one (the selection by default). A ref or cursor the reader did not hand out, or one from a
    /// page that has since changed, is refused instead of read at a guessed position.
    pub fn read(
        &self,
        context: &ReaderContext,
        target: Option<BrowserTarget>,
        reference: Option<&str>,
        cursor: Option<&str>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<BrowserContentRead, Issue> {
        let Some(app) = browser_name(context) else {
            return Ok(BrowserContentRead::NotBrowser);
        };
        let Some(document_id) = browser_document_id(context) else {
            return Err(unsupported(
                "the browser read needs the captured window and process binding; nothing was read",
            ));
        };
        let Some(live) = context.live.as_ref() else {
            return Err(unsupported(
                "the browser read needs the captured window and process binding; nothing was read",
            ));
        };
        let mut selected = target.unwrap_or(BrowserTarget::Selection);
        let mut from = None;
        let mut reference_fingerprint = None;
        let mut reference_start = None;
        let mut cursor_fingerprint = None;
        let mut cursor_position = None;
        if let Some(reference) = reference {
            let (fingerprint, parsed, start) = parse_browser_ref(reference).ok_or_else(|| {
                Issue::new(
                    IssueKind::Failed,
                    "the ref was not one content.read returned; read again without a ref",
                )
            })?;
            if target.is_some_and(|target| target != parsed) {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the ref names a different target than the one asked for",
                ));
            }
            if !self.was_issued(&fingerprint, parsed, start) {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the ref was not one content.read returned; read again without a ref",
                ));
            }
            reference_fingerprint = Some(fingerprint);
            reference_start = Some(start);
            selected = parsed;
            from = Some(start);
        }
        if let Some(cursor) = cursor {
            let (fingerprint, parsed, position) =
                parse_browser_cursor(cursor).ok_or_else(|| {
                    Issue::new(
                        IssueKind::Failed,
                        "the cursor was not one content.read returned; read again without it",
                    )
                })?;
            if target.is_some_and(|target| target != parsed) {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the cursor continues a different target than the one asked for",
                ));
            }
            if reference.is_some() && parsed != selected {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the cursor continues a different target than the ref names",
                ));
            }
            cursor_fingerprint = Some(fingerprint);
            cursor_position = Some(position);
            selected = parsed;
            from = Some(position);
        }
        let request = BrowserTextRequest {
            expected_pid: live.pid,
            expected_window: live.window,
            expected_started_at: live.process_started_at,
            max_chars: MAX_BROWSER_DOCUMENT_CHARS,
        };
        let backend = Arc::clone(&self.backend);
        let text = run_bounded(
            Arc::clone(&self.busy),
            app,
            BROWSER_READ_TIMEOUT,
            deadline,
            cancel,
            "tweakie-browser-content",
            move |_, worker_cancel| {
                if worker_cancel.is_cancelled() {
                    return Err(Issue::new(
                        IssueKind::Cancelled,
                        "the browser live read was cancelled",
                    ));
                }
                backend.read(&request)
            },
        )?;
        let Some(text) = text else {
            return Err(unsupported(
                "the captured browser window is not available to read; nothing was read",
            ));
        };
        match text.mode {
            BrowserTextMode::Text => {}
            BrowserTextMode::NoPattern => {
                return Err(unsupported(
                    "the captured window exposes no readable page text; open a page and read \
                     again",
                ));
            }
            BrowserTextMode::Password => {
                return Err(unsupported(
                    "a password field has focus in the captured window; nothing was read",
                ));
            }
        }
        let document = text.document.unwrap_or_default();
        let selection = text.selection.unwrap_or_default();
        // A selection ref must detect a changed selection on the same page, so the selection's
        // own text is the fingerprint; a page ref uses the page's bounded text. Both cover the
        // truncation flag, so extending a target past the driver bound still invalidates a ref.
        let fingerprint = match selected {
            BrowserTarget::Selection => selection_fingerprint(&selection, text.selection_truncated),
            BrowserTarget::Page => page_fingerprint(&document, text.document_truncated),
        };
        if let Some(expected) = reference_fingerprint
            && expected != fingerprint
        {
            return Err(Issue::new(
                IssueKind::Failed,
                "the target changed since that ref was read; read again without a ref",
            ));
        }
        if let Some(expected) = cursor_fingerprint
            && expected != fingerprint
        {
            return Err(Issue::new(
                IssueKind::Failed,
                "the cursor's target changed since that read; read again without it",
            ));
        }
        if let Some(position) = cursor_position
            && !self.was_issued(&fingerprint, selected, position)
        {
            return Err(Issue::new(
                IssueKind::Failed,
                "the cursor's position was not one content.read returned; read again without it",
            ));
        }
        if reference_start.is_some() && reference_start != Some(from.unwrap_or_default()) {
            return Err(Issue::new(
                IssueKind::Failed,
                "the ref and cursor name different positions; read again without them",
            ));
        }
        let raw_target = match selected {
            BrowserTarget::Selection => selection,
            BrowserTarget::Page => document.clone(),
        };
        if raw_target.trim().is_empty() {
            return if selected == BrowserTarget::Selection {
                Ok(BrowserContentRead::Empty)
            } else {
                Err(unsupported(
                    "the page exposed no readable text; nothing was read",
                ))
            };
        }
        let characters: Vec<char> = raw_target.chars().collect();
        let total_chars = characters.len() as u32;
        let start = from.unwrap_or_default();
        if start > total_chars {
            return Err(Issue::new(
                IssueKind::Failed,
                "the position is past the end of the target; read again without a cursor",
            ));
        }
        let end = (start as usize + MAX_BROWSER_NODE_CHARS).min(characters.len());
        let mut raw: String = characters[start as usize..end].iter().collect();
        let continues = end < characters.len();
        let at_platform_bound = !continues
            && match selected {
                BrowserTarget::Selection => text.selection_truncated,
                BrowserTarget::Page => text.document_truncated,
            };
        let truncated = at_platform_bound;
        if truncated {
            raw.push_str(&format!(
                "\n[truncated at {MAX_BROWSER_DOCUMENT_CHARS} characters]"
            ));
        }
        let next = continues.then_some(end as u32);
        let (masked, redacted) = common::redact::redact_secrets(&raw);
        let hash = slice_hash(&document_id, selected, start, end as u32, &raw, truncated);
        self.remember(&fingerprint, selected, start);
        if let Some(next) = next {
            self.remember(&fingerprint, selected, next);
        }
        let label = context_label(context);
        Ok(BrowserContentRead::Slice(Box::new(BrowserContentSlice {
            document: BrowserDocument {
                id: document_id,
                label,
            },
            target: selected,
            total_chars,
            chunk_start: start,
            chunk_end: end as u32,
            text: masked,
            redacted,
            fingerprint: fingerprint.clone(),
            hash,
            truncated,
            next,
        })))
    }

    fn remember(&self, fingerprint: &str, target: BrowserTarget, start: u32) {
        let mut issued = self
            .issued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if issued.len() == MAX_ISSUED_POSITIONS {
            issued.remove(0);
        }
        issued.push((fingerprint.to_owned(), target, start));
    }

    fn was_issued(&self, fingerprint: &str, target: BrowserTarget, start: u32) -> bool {
        let issued = self
            .issued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        issued.iter().any(|(fingerprint_of, target_of, start_of)| {
            fingerprint_of == fingerprint && *target_of == target && *start_of == start
        })
    }
}

/// What one workspace read found. A browser capture is answered from the capture identity alone,
/// without reading the page.
#[derive(Debug, Clone, PartialEq)]
pub enum BrowserWorkspaceRead {
    Workspace(Box<WorkspaceInfo>),
    NotBrowser,
}

/// Answers `workspace.current` for a captured browser: a stable identity and a sanitized label,
/// never the full URL or any page text.
pub struct BrowserWorkspaceReader;

impl Default for BrowserWorkspaceReader {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserWorkspaceReader {
    pub fn new() -> Self {
        Self
    }

    pub fn read(&self, context: &ReaderContext) -> BrowserWorkspaceRead {
        // Only the Windows driver reads browser text; another platform must not advertise a
        // readable workspace whose reads the driver refuses.
        if context.platform != Platform::Windows || browser_name(context).is_none() {
            return BrowserWorkspaceRead::NotBrowser;
        }
        let Some(document_id) = browser_document_id(context) else {
            return BrowserWorkspaceRead::NotBrowser;
        };
        BrowserWorkspaceRead::Workspace(Box::new(WorkspaceInfo {
            workspace_id: WorkspaceId(BROWSER_WORKSPACE_ID.into()),
            document_id: DocumentId(document_id),
            kind: ContentKind::Document,
            label: context_label(context),
            dirty: None,
            secure: false,
            selection: None,
            location: context.url.as_deref().and_then(url_origin),
            selection_address: None,
            used_region: None,
            actions: vec![ContentAction::Read],
            source: ContentSource::Uia,
        }))
    }
}

/// The ref that names a slice: the page fingerprint at issue time, the target and the chunk start.
pub fn browser_ref(fingerprint: &str, target: BrowserTarget, start: u32) -> String {
    format!("web:{fingerprint}:{}:{start}", target.as_str())
}

/// The cursor that continues a target after one slice: the page fingerprint at issue time, the
/// target and the next position, so a cursor from another page is refused rather than applied.
pub fn browser_cursor(fingerprint: &str, target: BrowserTarget, next: u32) -> String {
    format!("{fingerprint}:{}:{next}", target.as_str())
}

fn parse_browser_ref(reference: &str) -> Option<(String, BrowserTarget, u32)> {
    let mut parts = reference.splitn(4, ':');
    if parts.next()? != "web" {
        return None;
    }
    let fingerprint = parts.next()?.to_owned();
    if fingerprint.len() != 40 || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let target = BrowserTarget::parse(parts.next()?)?;
    let start = parts.next()?.parse().ok()?;
    Some((fingerprint, target, start))
}

fn parse_browser_cursor(cursor: &str) -> Option<(String, BrowserTarget, u32)> {
    let mut parts = cursor.splitn(3, ':');
    let fingerprint = parts.next()?.to_owned();
    if fingerprint.len() != 40 || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let target = BrowserTarget::parse(parts.next()?)?;
    let position = parts.next()?.parse().ok()?;
    Some((fingerprint, target, position))
}

/// The browser channel the captured app names, or `None`.
fn browser_name(context: &ReaderContext) -> Option<&'static str> {
    let id = context.app_id().unwrap_or_default().to_ascii_lowercase();
    let leaf = id.rsplit(['\\', '/']).next().unwrap_or(&id).to_owned();
    let name = context
        .app
        .as_ref()
        .and_then(|app| app.name.as_deref())
        .unwrap_or_default();
    // An executable id is authoritative: another app's display name cannot make it a browser.
    if leaf.ends_with(".exe") {
        return if CHROME_EXES.contains(&leaf.as_str()) {
            Some("Chrome")
        } else if EDGE_EXES.contains(&leaf.as_str()) {
            Some("Edge")
        } else {
            None
        };
    }
    if id.contains("google.chrome") || name.eq_ignore_ascii_case("google chrome") {
        return Some("Chrome");
    }
    if id.contains("microsoftedge") || name.eq_ignore_ascii_case("microsoft edge") {
        return Some("Edge");
    }
    None
}

/// A stable id for the captured page: the app, process, window, creation stamp and captured
/// title. The title makes a tab switch a different page; the page fingerprint in the ref covers
/// a switch between pages that share a title.
pub fn browser_document_id(context: &ReaderContext) -> Option<String> {
    let app_id = context.app_id()?;
    let live = context.live.as_ref()?;
    let title = context
        .app
        .as_ref()
        .and_then(|app| app.window_title.as_deref())
        .unwrap_or_default();
    let mut hasher = Sha1::new();
    hasher.update(b"web\0");
    hasher.update(app_id.as_bytes());
    hasher.update([0]);
    hasher.update(live.pid.to_le_bytes());
    hasher.update([0]);
    if let Some(window) = live.window {
        hasher.update(window.0.to_le_bytes());
    }
    hasher.update([0]);
    if let Some(started_at) = live.process_started_at {
        hasher.update(started_at.to_le_bytes());
    }
    hasher.update([0]);
    hasher.update(title.as_bytes());
    Some(format!("web:{:x}", hasher.finalize()))
}

/// The page fingerprint a ref carries: the bounded document prefix and whether it continued.
fn page_fingerprint(document: &str, truncated: bool) -> String {
    let mut hasher = Sha1::new();
    hasher.update(document.as_bytes());
    hasher.update([u8::from(truncated)]);
    format!("{:x}", hasher.finalize())
}

/// The selection fingerprint a selection ref carries: the bounded selected text and whether it
/// continued, so changing the selection on the same page invalidates the ref and extending a
/// selection past the driver bound cannot keep a stale one valid.
fn selection_fingerprint(selection: &str, truncated: bool) -> String {
    let mut hasher = Sha1::new();
    hasher.update(b"selection\0");
    hasher.update(selection.as_bytes());
    hasher.update([u8::from(truncated)]);
    format!("{:x}", hasher.finalize())
}

/// `sha1:` of the raw slice, its bounds and truncation flag. Never the masked text: a later read
/// compares against what the page holds.
#[allow(clippy::too_many_arguments)]
fn slice_hash(
    document_id: &str,
    target: BrowserTarget,
    chunk_start: u32,
    chunk_end: u32,
    raw: &str,
    truncated: bool,
) -> String {
    let mut hasher = Sha1::new();
    hasher.update(document_id.as_bytes());
    hasher.update([0]);
    hasher.update(target.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(chunk_start.to_le_bytes());
    hasher.update(chunk_end.to_le_bytes());
    hasher.update([u8::from(truncated)]);
    hasher.update(raw.as_bytes());
    format!("sha1:{:x}", hasher.finalize())
}

/// A sanitized title for display: secrets masked, control characters flattened, bounded.
fn context_label(context: &ReaderContext) -> Option<String> {
    let title = context
        .app
        .as_ref()
        .and_then(|app| app.window_title.as_deref())?
        .trim();
    if title.is_empty() {
        return None;
    }
    let (masked, _) = common::redact::redact_secrets(title);
    let mut label: String = masked
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .take(200)
        .collect();
    label = label.split_whitespace().collect::<Vec<_>>().join(" ");
    (!label.is_empty()).then_some(label)
}

/// The URL's scheme and host only. A path, query or fragment can name a private resource, so it
/// never leaves the adapter.
fn url_origin(url: &str) -> Option<String> {
    let url = url.trim();
    let scheme_end = url.find("://")?;
    let scheme = &url[..scheme_end];
    if scheme.is_empty()
        || !scheme.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
        })
    {
        return None;
    }
    let rest = &url[scheme_end + 3..];
    let host_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let host = &rest[..host_end];
    if host.is_empty() || host.contains('@') {
        return None;
    }
    Some(format!(
        "{}://{}",
        scheme.to_ascii_lowercase(),
        host.to_ascii_lowercase()
    ))
}

fn unsupported(message: &'static str) -> Issue {
    Issue::new(IssueKind::Unsupported, message)
}

#[cfg(test)]
mod tests;
