//! A bounded live document text read through UI Automation text patterns (#562, #577).
//!
//! Any captured window that exposes its document as a text pattern can have its selection or
//! page read without the DOM, DevTools, an extension, a screenshot or OCR. The read is bound to
//! the captured process and window, bounded in characters and pages, redacted with the shared
//! sensitive-pattern rule, and versioned with the existing four-part target identity. Nothing
//! here focuses, scrolls, selects or copies.
//!
//! Chrome and Edge keep the `web` workspace id and `web:` refs; any other app uses `live` and
//! `live:`. The app name only decides that label and the browser workspace metadata. A platform
//! whose driver has no document-text read answers `Unsupported`, which the adapter surfaces as
//! an ordinary issue instead of a fabricated page.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::Cancel;
use common::tokens::{unique_anchor, window_around, window_forward};
use contracts::{
    ContentAction, ContentKind, ContentSource, DocumentId, Issue, IssueKind, TextBudget,
    WorkspaceId, WorkspaceInfo,
};
use driver::{DocumentText, DocumentTextMode, DocumentTextRequest, OsDriver, Platform};
use sha1::{Digest, Sha1};

use super::live::run_bounded;
use crate::readers::ReaderContext;

/// The workspace id a captured browser reports.
pub const BROWSER_WORKSPACE_ID: &str = "web";

/// The workspace id a generic live-text read reports.
pub const LIVE_WORKSPACE_ID: &str = "live";

/// The most characters one content node carries.
pub const MAX_LIVE_TEXT_NODE_CHARS: usize = 1_500;

/// The most characters a proactive selection slice carries: the look packet's selection cap
/// (`MAX_SELECTION_CHARS` in ambient-rt's work_packet), longer than a surrounding body node.
pub const MAX_LIVE_TEXT_SELECTION_CHARS: usize = 4_000;

/// The most document characters one platform read fetches; pages page within it.
const MAX_LIVE_TEXT_DOCUMENT_CHARS: u32 = 65_536;

/// The live-read bound; a page read fetches a bounded document prefix through the accessibility
/// worker.
const LIVE_TEXT_READ_TIMEOUT: Duration = Duration::from_secs(8);

/// How many issued positions a reader remembers, bounded so a long session cannot grow it.
const MAX_ISSUED_POSITIONS: usize = 256;

/// The browser channels this adapter claims. A browser outside it is not read rather than guessed
/// at: only Chrome and Edge were established by the probe.
const CHROME_EXES: [&str; 1] = ["chrome.exe"];
const EDGE_EXES: [&str; 1] = ["msedge.exe"];

/// The part of a browser page a read asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LiveTextTarget {
    Selection,
    Page,
}

impl LiveTextTarget {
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

/// The naming channel a live-text read reports. Chrome and Edge keep the `web` identity; every
/// other app is `live`. The read itself is identical.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LiveTextChannel {
    Web,
    Generic,
}

impl LiveTextChannel {
    pub const fn ref_prefix(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Generic => "live",
        }
    }

    pub const fn workspace_id(self) -> &'static str {
        match self {
            Self::Web => BROWSER_WORKSPACE_ID,
            Self::Generic => LIVE_WORKSPACE_ID,
        }
    }

    const fn identity_prefix(self) -> &'static [u8] {
        match self {
            Self::Web => b"web\0",
            Self::Generic => b"live\0",
        }
    }

    const fn worker(self) -> &'static str {
        match self {
            Self::Web => "tweakie-browser-content",
            Self::Generic => "tweakie-live-content",
        }
    }

    /// The channel the captured app names.
    pub fn of(context: &ReaderContext) -> Self {
        if browser_name(context).is_some() {
            Self::Web
        } else {
            Self::Generic
        }
    }
}

/// The page a slice was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTextDocument {
    pub id: String,
    /// A sanitized display label; never the full URL or body.
    pub label: Option<String>,
}

/// One bounded slice of the selection or page, ready to become a content node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTextSlice {
    pub channel: LiveTextChannel,
    pub document: LiveTextDocument,
    pub target: LiveTextTarget,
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
pub enum LiveTextRead {
    Slice(Box<LiveTextSlice>),
    /// The selection is empty; there is nothing to read.
    Empty,
    NotLive,
}

/// The selection and body slices one proactive read returns; both are already masked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTextBodyRead {
    pub channel: LiveTextChannel,
    pub document: LiveTextDocument,
    pub selection: Option<LiveTextBodySlice>,
    pub body: Option<LiveTextBodySlice>,
    /// The body window covers the selection's unique raw range, so a caller can omit the
    /// selection slice instead of sending the same text twice.
    pub selection_in_body: bool,
}

/// One bounded slice of the selection or the body window around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTextBodySlice {
    pub text: String,
    pub redacted: bool,
    /// `sha1:` of the raw slice, bounds and truncation flag; never of the masked text.
    pub hash: String,
    pub truncated: bool,
    pub chunk_start: u32,
    pub chunk_end: u32,
}

/// The fetched platform text before slicing.
struct LiveTextFetch {
    channel: LiveTextChannel,
    document_id: String,
    document: String,
    document_truncated: bool,
    selection: String,
    selection_truncated: bool,
}

/// The platform read behind [`LiveTextContentReader`]. Implemented over the OS driver.
pub(crate) trait DocumentTextBackend: Send + Sync {
    fn read(&self, request: &DocumentTextRequest) -> Result<Option<DocumentText>, Issue>;
}

impl DocumentTextBackend for Arc<dyn OsDriver> {
    fn read(&self, request: &DocumentTextRequest) -> Result<Option<DocumentText>, Issue> {
        self.document_text(request).map_err(|error| error.issue())
    }
}

/// One issued position: page fingerprint, target and chunk start.
type IssuedPosition = (String, LiveTextTarget, u32);

pub struct LiveTextContentReader {
    backend: Arc<dyn DocumentTextBackend>,
    busy: Arc<AtomicBool>,
    issued: Mutex<Vec<IssuedPosition>>,
}

impl LiveTextContentReader {
    pub fn new(driver: Arc<dyn OsDriver>) -> Self {
        Self::with_backend(Arc::new(driver))
    }

    pub(crate) fn with_backend(backend: Arc<dyn DocumentTextBackend>) -> Self {
        Self {
            backend,
            busy: Arc::new(AtomicBool::new(false)),
            issued: Mutex::new(Vec::new()),
        }
    }

    /// The live-text channel for the captured app, or `None` without a process and window
    /// binding to read. Every app is eligible: the text read is app-agnostic.
    pub fn channel(context: &ReaderContext) -> Option<LiveTextChannel> {
        (context.app_id().is_some() && context.live.is_some()).then(|| LiveTextChannel::of(context))
    }

    /// Reads one bounded slice. `target` chooses the part when neither a ref nor a cursor names
    /// one (the selection by default). A ref or cursor the reader did not hand out, or one from a
    /// page that has since changed, is refused instead of read at a guessed position.
    pub fn read(
        &self,
        context: &ReaderContext,
        target: Option<LiveTextTarget>,
        reference: Option<&str>,
        cursor: Option<&str>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<LiveTextRead, Issue> {
        let Some(channel) = Self::channel(context) else {
            return Ok(LiveTextRead::NotLive);
        };
        if live_text_document_id(context, channel).is_none() || context.live.is_none() {
            return Ok(LiveTextRead::NotLive);
        }
        let mut selected = target.unwrap_or(LiveTextTarget::Selection);
        let mut from = None;
        let mut reference_fingerprint = None;
        let mut reference_start = None;
        let mut cursor_fingerprint = None;
        let mut cursor_position = None;
        if let Some(reference) = reference {
            let (fingerprint, parsed, start) =
                parse_live_text_ref(reference, channel).ok_or_else(|| {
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
                parse_live_text_cursor(cursor).ok_or_else(|| {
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
        let Some(fetch) = self.fetch(context, deadline, cancel)? else {
            return Ok(LiveTextRead::NotLive);
        };
        // A selection ref must detect a changed selection on the same page, so the selection's
        // own text is the fingerprint; a page ref uses the page's bounded text. Both cover the
        // truncation flag, so extending a target past the driver bound still invalidates a ref.
        let fingerprint = match selected {
            LiveTextTarget::Selection => {
                selection_fingerprint(&fetch.selection, fetch.selection_truncated)
            }
            LiveTextTarget::Page => page_fingerprint(&fetch.document, fetch.document_truncated),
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
            LiveTextTarget::Selection => fetch.selection.clone(),
            LiveTextTarget::Page => fetch.document.clone(),
        };
        if raw_target.trim().is_empty() {
            return if selected == LiveTextTarget::Selection {
                Ok(LiveTextRead::Empty)
            } else {
                Err(unsupported(
                    "the captured window exposed no readable text; nothing was read",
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
        let end = (start as usize + MAX_LIVE_TEXT_NODE_CHARS).min(characters.len());
        let mut raw: String = characters[start as usize..end].iter().collect();
        let continues = end < characters.len();
        let at_platform_bound = !continues
            && match selected {
                LiveTextTarget::Selection => fetch.selection_truncated,
                LiveTextTarget::Page => fetch.document_truncated,
            };
        let truncated = at_platform_bound;
        if truncated {
            raw.push_str(&format!(
                "\n[truncated at {MAX_LIVE_TEXT_DOCUMENT_CHARS} characters]"
            ));
        }
        let next = continues.then_some(end as u32);
        let (masked, redacted) = common::redact::redact_secrets(&raw);
        let hash = slice_hash(
            &fetch.document_id,
            selected.as_str(),
            start,
            end as u32,
            &raw,
            truncated,
        );
        self.remember(&fingerprint, selected, start);
        if let Some(next) = next {
            self.remember(&fingerprint, selected, next);
        }
        let label = context_label(context);
        Ok(LiveTextRead::Slice(Box::new(LiveTextSlice {
            channel,
            document: LiveTextDocument {
                id: fetch.document_id,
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

    /// One platform document read: the captured window's text and selection, before any slicing.
    fn fetch(
        &self,
        context: &ReaderContext,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<LiveTextFetch>, Issue> {
        let Some(channel) = Self::channel(context) else {
            return Ok(None);
        };
        let Some(document_id) = live_text_document_id(context, channel) else {
            return Ok(None);
        };
        let Some(live) = context.live.as_ref() else {
            return Ok(None);
        };
        let request = DocumentTextRequest {
            expected_pid: live.pid,
            expected_window: live.window,
            expected_started_at: live.process_started_at,
            max_chars: MAX_LIVE_TEXT_DOCUMENT_CHARS,
            // The live page reader keeps the viewport marker and reads from the head.
            from_end: false,
            time_limit: Some(LIVE_TEXT_READ_TIMEOUT),
        };
        let backend = Arc::clone(&self.backend);
        let text = run_bounded(
            Arc::clone(&self.busy),
            channel.ref_prefix(),
            LIVE_TEXT_READ_TIMEOUT,
            deadline,
            cancel,
            channel.worker(),
            move |_, worker_cancel| {
                if worker_cancel.is_cancelled() {
                    return Err(Issue::new(
                        IssueKind::Cancelled,
                        "the live document text read was cancelled",
                    ));
                }
                backend.read(&request)
            },
        )?;
        let Some(text) = text else {
            return Err(unsupported(
                "the captured window is not available to read; nothing was read",
            ));
        };
        match text.mode {
            DocumentTextMode::Text => {}
            DocumentTextMode::NoPattern => {
                return Err(unsupported(
                    "the captured window exposes no document text; use desktop.snapshot or \
                     desktop.read for its UI elements",
                ));
            }
            DocumentTextMode::Password => {
                return Err(unsupported(
                    "a password field has focus in the captured window; nothing was read",
                ));
            }
        }
        Ok(Some(LiveTextFetch {
            channel,
            document_id,
            document: text.document.unwrap_or_default(),
            document_truncated: text.document_truncated,
            selection: text.selection.unwrap_or_default(),
            selection_truncated: text.selection_truncated,
        }))
    }

    /// Reads the selection and the body around it in one platform read for the proactive look.
    /// Without `include_selection` the selected text is not read out and the body starts at the
    /// document head. The body spends `budget` around a unique selection anchor (half before it,
    /// the rest after it), capped to one node; text is masked like any read.
    pub fn read_body(
        &self,
        context: &ReaderContext,
        budget: TextBudget,
        include_selection: bool,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<Box<LiveTextBodyRead>>, Issue> {
        let Some(fetch) = self.fetch(context, deadline, cancel)? else {
            return Ok(None);
        };
        // Mask the whole document first and cut the masked text: cutting raw text before
        // masking can split a `name=value` or private-key pattern at the window edge and leave
        // the rest of the secret in clear text.
        let (masked_document, _) = common::redact::redact_secrets(&fetch.document);
        let masked_chars: Vec<char> = masked_document.chars().collect();
        let anchor = include_selection
            .then(|| unique_anchor(&fetch.document, &fetch.selection))
            .flatten();
        let selection = include_selection
            .then(|| selection_body_slice(&fetch, anchor))
            .flatten();
        let chars: Vec<char> = fetch.document.chars().collect();
        let body = (!fetch.document.trim().is_empty())
            .then(|| body_slice(&fetch, &chars, &masked_chars, anchor, budget));
        // Compare raw ranges, not masked text: two different secrets mask to the same token,
        // and an ambiguous selection has no one range to drop.
        let selection_in_body = match (anchor, selection.as_ref(), body.as_ref()) {
            (Some(at), Some(selection), Some(body)) if !selection.truncated => {
                let needle_chars = fetch.selection.trim().chars().count();
                at >= body.chunk_start as usize && at + needle_chars <= body.chunk_end as usize
            }
            _ => false,
        };
        Ok(Some(Box::new(LiveTextBodyRead {
            channel: fetch.channel,
            document: LiveTextDocument {
                id: fetch.document_id,
                label: context_label(context),
            },
            selection,
            body,
            selection_in_body,
        })))
    }

    fn remember(&self, fingerprint: &str, target: LiveTextTarget, start: u32) {
        let mut issued = self
            .issued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if issued.len() == MAX_ISSUED_POSITIONS {
            issued.remove(0);
        }
        issued.push((fingerprint.to_owned(), target, start));
    }

    fn was_issued(&self, fingerprint: &str, target: LiveTextTarget, start: u32) -> bool {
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
        // Only the Windows browser workspace channel is established; another platform must not
        // advertise a readable workspace whose reads the driver refuses.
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

/// The ref that names a slice: the channel, the page fingerprint at issue time, the target and
/// the chunk start. The channel prefix keeps a `web:` ref out of a `live:` channel and back.
pub fn live_text_ref(
    channel: LiveTextChannel,
    fingerprint: &str,
    target: LiveTextTarget,
    start: u32,
) -> String {
    format!(
        "{}:{fingerprint}:{}:{start}",
        channel.ref_prefix(),
        target.as_str()
    )
}

/// The cursor that continues a target after one slice: the page fingerprint at issue time, the
/// target and the next position, so a cursor from another page is refused rather than applied.
pub fn live_text_cursor(fingerprint: &str, target: LiveTextTarget, next: u32) -> String {
    format!("{fingerprint}:{}:{next}", target.as_str())
}

fn parse_live_text_ref(
    reference: &str,
    channel: LiveTextChannel,
) -> Option<(String, LiveTextTarget, u32)> {
    let mut parts = reference.splitn(4, ':');
    if parts.next()? != channel.ref_prefix() {
        return None;
    }
    let fingerprint = parts.next()?.to_owned();
    if fingerprint.len() != 40 || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let target = LiveTextTarget::parse(parts.next()?)?;
    let start = parts.next()?.parse().ok()?;
    Some((fingerprint, target, start))
}

fn parse_live_text_cursor(cursor: &str) -> Option<(String, LiveTextTarget, u32)> {
    let mut parts = cursor.splitn(3, ':');
    let fingerprint = parts.next()?.to_owned();
    if fingerprint.len() != 40 || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let target = LiveTextTarget::parse(parts.next()?)?;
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

/// A stable id for the captured document: the channel, app, process, window, creation stamp and
/// captured title. The title makes a tab or document switch a different id; the page
/// fingerprint in the ref covers a switch between pages that share a title.
pub fn live_text_document_id(context: &ReaderContext, channel: LiveTextChannel) -> Option<String> {
    let app_id = context.app_id()?;
    let live = context.live.as_ref()?;
    let title = context
        .app
        .as_ref()
        .and_then(|app| app.window_title.as_deref())
        .unwrap_or_default();
    let mut hasher = Sha1::new();
    hasher.update(channel.identity_prefix());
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
    Some(format!("{}:{:x}", channel.ref_prefix(), hasher.finalize()))
}

/// The browser workspace identity; the same `web:` id a browser live-text read reports.
pub fn browser_document_id(context: &ReaderContext) -> Option<String> {
    live_text_document_id(context, LiveTextChannel::Web)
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
    target: &str,
    chunk_start: u32,
    chunk_end: u32,
    raw: &str,
    truncated: bool,
) -> String {
    let mut hasher = Sha1::new();
    hasher.update(document_id.as_bytes());
    hasher.update([0]);
    hasher.update(target.as_bytes());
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

fn selection_body_slice(fetch: &LiveTextFetch, anchor: Option<usize>) -> Option<LiveTextBodySlice> {
    if fetch.selection.trim().is_empty() {
        return None;
    }
    let chars: Vec<char> = fetch.selection.chars().collect();
    let end = chars.len().min(MAX_LIVE_TEXT_SELECTION_CHARS);
    let raw: String = chars[..end].iter().collect();
    let truncated = end < chars.len() || fetch.selection_truncated;
    let chunk_start = anchor.unwrap_or(0) as u32;
    let chunk_end = chunk_start + end as u32;
    let (masked_selection, _) = common::redact::redact_secrets(&fetch.selection);
    let masked: Vec<char> = masked_selection.chars().collect();
    let masked_end = common::redact::masked_offset(&fetch.selection, masked.len(), end);
    let text: String = masked[..masked_end].iter().collect();
    let redacted = text != raw;
    Some(LiveTextBodySlice {
        text,
        redacted,
        hash: slice_hash(
            &fetch.document_id,
            "selection",
            chunk_start,
            chunk_end,
            &raw,
            truncated,
        ),
        truncated,
        chunk_start,
        chunk_end,
    })
}

fn body_slice(
    fetch: &LiveTextFetch,
    chars: &[char],
    masked_chars: &[char],
    anchor: Option<usize>,
    budget: TextBudget,
) -> LiveTextBodySlice {
    let (start, end) = match anchor {
        Some(at) => {
            let (start, end) = window_around(chars, at, budget.tokens());
            capped_around(start, end, at, MAX_LIVE_TEXT_NODE_CHARS)
        }
        None => {
            let (start, end) = window_forward(chars, 0, budget.tokens());
            (start, end.min(start + MAX_LIVE_TEXT_NODE_CHARS))
        }
    };
    let raw: String = chars[start..end].iter().collect();
    let truncated = start > 0 || end < chars.len() || fetch.document_truncated;
    let masked_start = common::redact::masked_offset(&fetch.document, masked_chars.len(), start);
    let masked_end =
        common::redact::masked_offset(&fetch.document, masked_chars.len(), end).max(masked_start);
    let text: String = masked_chars[masked_start..masked_end].iter().collect();
    let redacted = text != raw;
    LiveTextBodySlice {
        text,
        redacted,
        hash: slice_hash(
            &fetch.document_id,
            "body",
            start as u32,
            end as u32,
            &raw,
            truncated,
        ),
        truncated,
        chunk_start: start as u32,
        chunk_end: end as u32,
    }
}

/// Caps a budgeted window to one node without dropping the anchor.
fn capped_around(start: usize, end: usize, anchor: usize, max: usize) -> (usize, usize) {
    if end - start <= max {
        return (start, end);
    }
    let start = anchor.saturating_sub(max / 2).max(start).min(end - max);
    (start, start + max)
}

fn unsupported(message: &'static str) -> Issue {
    Issue::new(IssueKind::Unsupported, message)
}

#[cfg(test)]
mod tests;
