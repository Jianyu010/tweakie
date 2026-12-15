//! PDF reader: locator, page count, outline and a bounded current-page text (issue #229, part of
//! #205).
//!
//! The locator is the first result: a remote PDF URL is returned for the agent to fetch, and a
//! missing or unreadable local file is still a usable locator plus an issue. A local file is
//! parsed in-process with `lopdf`; only the current page's text is inlined (16 KiB), while the
//! full-text size is a bounded lower bound over at most [`PDF_SCAN_PAGES`] pages. Encrypted PDFs
//! are refused rather than guessed at, and a page that yields no text is reported as possibly
//! scanned (OCR is out of scope).
//!
//! The current page comes from an injected [`PageProvider`] (the Chrome CDP and WPS adapters
//! provide one, #227/#235). Without a provider the page is unknown: the locator and file
//! metadata are returned with a note, never a guessed page. The reader only opens the file the
//! context reports as the document or an explicit `file://`/HTTP URL; it never derives a path
//! from a window title, never touches a live player, never navigates and never focuses an app.
//! (A viewer can show the PDF's own `Info/Title` in its window title, so a title is attacker
//! controlled and must not decide which file is opened.)

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use common::Cancel;
use contracts::{
    Budget, Confidence, Issue, IssueKind, MAX_BODY_BUDGET, SideEffect, Tier, ToolManifest,
};
use lopdf::{Document, LoadOptions, Object};

use crate::readers::context::ReaderContext;
use crate::readers::registry::{Reader, ReaderFailure};
use crate::readers::report::{
    ContentOrigin, PositionAlignment, ReaderKind, ReaderLocator, ReaderReport,
};
use crate::readers::url::{file_url_path, is_http_url, url_ends_with_extension};

/// The reader and `provenance.tool` name.
pub const PDF_TOOL: &str = "pdf_reader";

/// The largest inline current-page window, in characters. It covers the largest configured body
/// budget for all-Latin text instead of binding before it.
pub const PDF_PAGE_CHARS: usize = MAX_BODY_BUDGET.read_chars();

/// The largest number of outline entries reported.
pub const PDF_OUTLINE_ENTRIES: usize = 200;

/// The largest number of pages scanned for the full-text character lower bound.
pub const PDF_SCAN_PAGES: u32 = 64;

/// The largest local PDF the reader opens. A larger file is a locator plus an issue; parsing it
/// could pin too much memory before any page can be returned.
pub const MAX_PDF_BYTES: u64 = 64 * 1024 * 1024;

/// Bound one page's decompressed content stream. `lopdf` would otherwise inflate a crafted stream
/// without limit.
const MAX_PAGE_DECOMPRESSED_BYTES: usize = 4 * 1024 * 1024;

/// The bound on any one stream while `lopdf` loads the document. Object and cross-reference
/// streams are decompressed eagerly during load, so the page cap alone does not cover them.
const MAX_STREAM_DECOMPRESSED_BYTES: usize = 4 * 1024 * 1024;

/// The largest document title or author placed in the evidence block.
const MAX_METADATA_CHARS: usize = 1024;

/// A page position a viewer reports. `pages` is the viewer's own total, when it shows one; the
/// file's page count remains authoritative when the file can be parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewedPage {
    pub page: u32,
    pub pages: Option<u32>,
}

/// A current-page hint from a viewer that can see the document. Implementations should be
/// read-only and should not open, focus or navigate the app. A provider error is a note on the
/// report; the locator and file metadata are still returned.
pub trait PageProvider: Send + Sync {
    /// Whether this provider can handle the context. This must stay cheap and local: the
    /// registry asks it before any read, so it may inspect the focused process but must not walk
    /// a UI tree or read a document. The default provider handles only contexts whose PDF is
    /// already named, which keeps a provider that implements only `current_page` working.
    fn applies(&self, context: &ReaderContext) -> bool {
        detect(context).is_some()
    }

    /// The local file behind a live viewer when the context does not name one, such as a path
    /// recovered from the viewer's command line. The default provider knows no such path.
    fn document_path(
        &self,
        _context: &ReaderContext,
        _cancel: &Cancel,
    ) -> Result<Option<PathBuf>, Issue> {
        Ok(None)
    }

    /// [`document_path`](Self::document_path) with the reader's remaining budget. Providers that
    /// can bound the read override this; the default keeps the existing signature working.
    fn document_path_with_deadline(
        &self,
        context: &ReaderContext,
        _deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<PathBuf>, Issue> {
        self.document_path(context, cancel)
    }

    /// The 1-based page the viewer is showing, or `None` when it cannot tell.
    fn current_page(&self, context: &ReaderContext, cancel: &Cancel) -> Result<Option<u32>, Issue>;

    /// The viewer's page and, when it also shows a total, its page count. Providers that read a
    /// `current/total` label override this; the default keeps the single-page contract.
    fn viewed_page(
        &self,
        context: &ReaderContext,
        cancel: &Cancel,
    ) -> Result<Option<ViewedPage>, Issue> {
        Ok(self
            .current_page(context, cancel)?
            .map(|page| ViewedPage { page, pages: None }))
    }

    /// [`viewed_page`](Self::viewed_page) with the reader's remaining budget. Providers that can
    /// bound the read override this; the default keeps the existing signature working.
    fn viewed_page_with_deadline(
        &self,
        context: &ReaderContext,
        _deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<ViewedPage>, Issue> {
        self.viewed_page(context, cancel)
    }
}

/// Reads a local PDF, or names a remote PDF without downloading it.
pub struct PdfReader {
    page_provider: Option<Arc<dyn PageProvider>>,
}

impl PdfReader {
    /// A reader without a live page provider. A local PDF still yields its locator, page count,
    /// outline and metadata; the current page is unknown.
    pub fn new() -> Self {
        Self {
            page_provider: None,
        }
    }

    /// A reader whose current page comes from a read-only viewer provider (CDP or WPS).
    pub fn with_page_provider(provider: Arc<dyn PageProvider>) -> Self {
        Self {
            page_provider: Some(provider),
        }
    }
}

impl Default for PdfReader {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader for PdfReader {
    fn manifest(&self) -> ToolManifest {
        ToolManifest {
            name: PDF_TOOL.into(),
            description: "Reads a PDF's locator, page count, outline and a bounded current-page \
                          text. A remote URL is returned as a locator and never downloaded; the \
                          reader never changes the viewer or the document."
                .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            tier: Tier::Text,
            side_effect: SideEffect::ReadsUserState,
        }
    }

    fn kind(&self) -> ReaderKind {
        ReaderKind::Pdf
    }

    /// Run when the context names a PDF or the injected provider recognizes its viewer. The
    /// context check is syntactic (document path and URL); the provider check is a cheap local
    /// probe such as a process command line, never a UI tree walk or a disk read, so `applies`
    /// cannot block on a share.
    fn applies(&self, context: &ReaderContext) -> bool {
        detect(context).is_some()
            || self
                .page_provider
                .as_deref()
                .is_some_and(|provider| provider.applies(context))
    }

    /// The saved-file fallback: live document text is primary (#577).
    fn fallback(&self) -> bool {
        true
    }

    fn read(
        &self,
        context: &ReaderContext,
        budget: Budget,
        cancel: &Cancel,
    ) -> Result<ReaderReport, ReaderFailure> {
        let started = Instant::now();
        let deadline = budget.time.and_then(|limit| started.checked_add(limit));
        if cancel.is_cancelled() {
            return Err(cancelled(started));
        }
        if out_of_time(deadline) {
            return Err(over_budget(started));
        }
        // Ask whether the provider applies before any page read, as the contract requires. A
        // provider that does not apply is not asked to read a page or a path.
        let provider = self
            .page_provider
            .as_deref()
            .filter(|provider| provider.applies(context));
        let mut provider_issues = Vec::new();
        let (page_hint, provider_pages) = match provider {
            Some(provider) => match provider.viewed_page_with_deadline(context, deadline, cancel) {
                Ok(Some(viewed)) => (Some(viewed.page), viewed.pages),
                Ok(None) => (None, None),
                Err(issue) => {
                    provider_issues.push(issue);
                    (None, None)
                }
            },
            None => (None, None),
        };
        if cancel.is_cancelled() {
            return Err(cancelled(started));
        }

        let mut source = detect(context);
        let mut source_note = None;
        if source.is_none()
            && let Some(provider) = provider
        {
            match provider.document_path_with_deadline(context, deadline, cancel) {
                Ok(Some(path)) => {
                    source = Some(file_source(path, Confidence::Medium));
                    source_note = Some(Issue::new(
                        IssueKind::Downgraded,
                        "the PDF path was recovered from the viewer's command line; the context \
                         did not name the file",
                    ));
                }
                Ok(None) => {}
                // A path the viewer cannot attest is a note, not a fatal error: the page read
                // may still be valid.
                Err(issue) => provider_issues.push(issue),
            }
        }
        if cancel.is_cancelled()
            || provider_issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Cancelled)
        {
            return Err(cancelled(started));
        }
        let Some(source) = source else {
            // Without a locator the page cannot be paired with page text, but a live page the
            // viewer already reported is still useful and is not guessed.
            if let Some(page) = page_hint {
                let mut report = ReaderReport::new(ReaderKind::Pdf, ReaderLocator::none())
                    .origin(ContentOrigin::None)
                    .confidence(Confidence::Low)
                    .position("page", page.to_string());
                if let Some(pages) = provider_pages {
                    report = report.position("pages", pages.to_string());
                }
                if let Some(selection) = &context.selection {
                    report = report.attention("selection", selection);
                }
                for issue in provider_issues {
                    report = report.issue(issue);
                }
                return Ok(report.issue(Issue::new(
                    IssueKind::Downgraded,
                    "the live viewer reports a page, but the focused PDF's file could not be \
                     identified; no locator or page text is available",
                )));
            }
            return Err(ReaderFailure::spent(
                provider_issues.into_iter().next().unwrap_or_else(|| {
                    Issue::new(
                        IssueKind::Unsupported,
                        "pdf_reader does not apply: the context names no PDF",
                    )
                }),
                spent(started),
            ));
        };
        let mut report = ReaderReport::new(ReaderKind::Pdf, source.locator)
            .origin(ContentOrigin::None)
            .confidence(Confidence::Medium);
        if let Some(selection) = &context.selection {
            report = report.attention("selection", selection);
        }
        for issue in provider_issues {
            report = report.issue(issue);
        }
        if let Some(note) = source_note {
            report = report.issue(note);
        }
        if cancel.is_cancelled() {
            return Err(cancelled(started));
        }
        // The locator is already known, so a late deadline no longer justifies dropping the
        // result: return the locator with an `OverBudget` note instead.
        if out_of_time(deadline) {
            return Ok(report.issue(over_budget_note()));
        }

        let Some(path) = source.path else {
            // A live viewer can know the current page even when the file is remote. The hint
            // cannot be checked against a page count without downloading, so it is reported as
            // an unverified position rather than discarded.
            if let Some(page) = page_hint {
                if let Some(pages) = provider_pages {
                    report = report.position("pages", pages.to_string());
                }
                report = report.position("page", page.to_string()).issue(Issue::new(
                    IssueKind::Downgraded,
                    "the page hint comes from a live viewer; the remote PDF is not downloaded, so \
                     the hint is unverified and page text/count are unknown",
                ));
            }
            return Ok(report.issue(Issue::new(
                IssueKind::Downgraded,
                "remote PDF URLs are returned as a locator; Tweakie does not download them",
            )));
        };

        // Refuse a FIFO, device or directory before opening it: opening some of them can block,
        // and a symlink is followed so its target (not the link) is checked. `File::open` below
        // is followed by a second type check on the handle itself, so a swap between this
        // metadata call and the open cannot turn the read into something else.
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                return Ok(report
                    .origin(ContentOrigin::FileLocator)
                    .confidence(Confidence::Low)
                    .issue(Issue::new(
                        IssueKind::Failed,
                        format!("the PDF file could not be opened: {error}"),
                    )));
            }
        };
        if !metadata.file_type().is_file() {
            return Ok(report
                .origin(ContentOrigin::FileLocator)
                .confidence(Confidence::Low)
                .issue(Issue::new(
                    IssueKind::Unsupported,
                    "the PDF locator is not a regular file; it was not opened",
                )));
        }
        let size = metadata.len();
        if size > MAX_PDF_BYTES {
            return Ok(report
                .origin(ContentOrigin::FileLocator)
                .confidence(Confidence::Low)
                .issue(Issue::new(
                    IssueKind::Unsupported,
                    format!(
                        "the PDF is larger than {} MiB; it was not parsed",
                        MAX_PDF_BYTES / (1024 * 1024)
                    ),
                )));
        }

        let mut file = match open_pdf(&path) {
            Ok(file) => file,
            Err(error) => {
                return Ok(report
                    .origin(ContentOrigin::FileLocator)
                    .confidence(Confidence::Low)
                    .issue(Issue::new(
                        IssueKind::Failed,
                        format!("the PDF file could not be opened: {error}"),
                    )));
            }
        };
        // Check the handle that will be parsed, not just the path: a replacement between the
        // metadata call and the open is caught here.
        let held = match file.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                return Ok(report
                    .origin(ContentOrigin::FileLocator)
                    .confidence(Confidence::Low)
                    .issue(Issue::new(
                        IssueKind::Failed,
                        format!("the PDF file could not be inspected: {error}"),
                    )));
            }
        };
        if !held.file_type().is_file() || held.len() > MAX_PDF_BYTES {
            return Ok(report
                .origin(ContentOrigin::FileLocator)
                .confidence(Confidence::Low)
                .issue(Issue::new(
                    IssueKind::Unsupported,
                    "the PDF changed while it was being opened, so it is no longer a bounded \
                     regular file; it was not parsed",
                )));
        }
        if out_of_time(deadline) {
            return Ok(report.issue(over_budget_note()));
        }
        // Read from the handle that was just checked, bounded at `MAX_PDF_BYTES` plus one byte:
        // a file that grows after its metadata was read is still refused instead of parsed.
        let bytes = match read_bounded(&mut file, MAX_PDF_BYTES) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Ok(report
                    .origin(ContentOrigin::FileLocator)
                    .confidence(Confidence::Low)
                    .issue(Issue::new(
                        IssueKind::Failed,
                        format!("the PDF file could not be read: {error}"),
                    )));
            }
        };
        if bytes.len() as u64 > MAX_PDF_BYTES {
            return Ok(report
                .origin(ContentOrigin::FileLocator)
                .confidence(Confidence::Low)
                .issue(Issue::new(
                    IssueKind::Unsupported,
                    format!(
                        "the PDF is larger than {} MiB; it was not parsed",
                        MAX_PDF_BYTES / (1024 * 1024)
                    ),
                )));
        }
        // `lopdf` cannot be interrupted inside one call. The 64 MiB file cap, the per-stream
        // decompression bound below (object and xref streams are decoded during load) and the
        // per-page bound after it keep a small compressed file from inflating without limit.
        let load_options = LoadOptions::with_max_decompressed_size(MAX_STREAM_DECOMPRESSED_BYTES);
        let document = match Document::load_mem_with_options(&bytes, load_options) {
            Ok(document) => document,
            Err(error) => {
                let (kind, note) = match error {
                    lopdf::Error::Decompress(lopdf::DecompressError::MemoryLimitExceeded {
                        ..
                    }) => (
                        IssueKind::Unsupported,
                        format!(
                            "a PDF stream would decompress beyond {} MiB; the file was not parsed",
                            MAX_STREAM_DECOMPRESSED_BYTES / (1024 * 1024)
                        ),
                    ),
                    error => (
                        IssueKind::Failed,
                        format!("the PDF could not be parsed: {error}"),
                    ),
                };
                return Ok(report
                    .origin(ContentOrigin::FileLocator)
                    .confidence(Confidence::Low)
                    .issue(Issue::new(kind, note)));
            }
        };
        if out_of_time(deadline) {
            return Ok(report.issue(over_budget_note()));
        }
        // `was_encrypted` is only set when `lopdf` could authenticate an empty password.
        // A password-protected file still loads as raw objects, so check the trailer too
        // rather than parsing ciphertext.
        if document.was_encrypted() || document.is_encrypted() {
            return Ok(report
                .origin(ContentOrigin::FileLocator)
                .confidence(Confidence::Low)
                .issue(Issue::new(
                    IssueKind::Unsupported,
                    "the PDF is encrypted; Tweakie does not parse encrypted PDFs or try passwords",
                )));
        }

        report = report.origin(ContentOrigin::File);
        let pages = document.get_pages().len() as u32;
        report = report.position("pages", pages.to_string());
        if let Some(viewed_pages) = provider_pages
            && viewed_pages != pages
        {
            report = report.issue(Issue::new(
                IssueKind::Downgraded,
                format!(
                    "the viewer reports {viewed_pages} page(s) but the file has {pages}; the \
                     file's page count was used"
                ),
            ));
        }
        let mut metadata_truncated = false;
        if let Some((title, truncated)) = info_text(&document, b"Title") {
            report = report.position("title", title);
            metadata_truncated |= truncated;
        }
        if let Some((author, truncated)) = info_text(&document, b"Author") {
            report = report.position("author", author);
            metadata_truncated |= truncated;
        }
        if metadata_truncated {
            report = report.issue(Issue::new(
                IssueKind::Downgraded,
                format!(
                    "the PDF title/author metadata was capped at {MAX_METADATA_CHARS} characters"
                ),
            ));
        }
        // Count the outline ourselves instead of materializing `get_toc`: the count is capped
        // before traversal continues, and a `Next` cycle or an over-deep tree stops with a note.
        let outline = scan_outline(&document, cancel);
        if outline.entries > 0 {
            report = report.position("outline_entries", outline.entries.to_string());
        }
        if outline.truncated {
            report = report.issue(Issue::new(
                IssueKind::Downgraded,
                format!(
                    "the PDF outline has more than {PDF_OUTLINE_ENTRIES} entries; only that many \
                     were counted"
                ),
            ));
        }
        if let Some(reason) = outline.stopped {
            report = report.issue(Issue::new(
                IssueKind::Downgraded,
                format!("the PDF outline traversal stopped: {reason}"),
            ));
        }

        if pages == 0 {
            return Ok(report.confidence(Confidence::Low).issue(Issue::new(
                IssueKind::Downgraded,
                "the PDF reports no pages; no current page or text was read",
            )));
        }

        let page = match page_hint {
            Some(page) if (1..=pages).contains(&page) => Some(page),
            Some(page) => {
                report = report.issue(Issue::new(
                    IssueKind::Downgraded,
                    format!("the page hint {page} is outside 1..={pages}; no page text was read"),
                ));
                None
            }
            None => None,
        };
        let mut page_chars = 0usize;
        let mut page_extract_ok = true;
        match page {
            Some(page) => {
                report = report.position("page", page.to_string());
                match document.extract_text_with_limit(&[page], MAX_PAGE_DECOMPRESSED_BYTES) {
                    Ok(text) => {
                        page_chars = visible_chars(&text);
                        if !text.trim().is_empty() {
                            report = report
                                .content_window(text, PDF_PAGE_CHARS)
                                .position_alignment(PositionAlignment::CrossSource)
                                .confidence(Confidence::High);
                        }
                    }
                    Err(error) => {
                        page_extract_ok = false;
                        report = report.issue(Issue::new(
                            IssueKind::Failed,
                            format!("the current page text could not be read: {error}"),
                        ));
                    }
                }
            }
            None => {
                report = report.issue(Issue::new(
                    IssueKind::Downgraded,
                    "the current page is unknown; the locator and file metadata are still usable",
                ));
            }
        }
        if cancel.is_cancelled() {
            return Err(cancelled(started));
        }

        let scan = scan_text_chars(&document, pages, cancel, deadline);
        report = report.position("text_chars", scan.chars.to_string());
        if scan.scanned < pages {
            report = report.position("text_chars_lower_bound", "true");
        }
        if let Some((page, error)) = &scan.failed {
            report = report.issue(Issue::new(
                IssueKind::Failed,
                format!("the text scan could not read page {page}: {error}"),
            ));
        }
        if let Some(note) = scanned_note(page_extract_ok, page_chars, &scan, pages) {
            report = report.issue(Issue::new(IssueKind::Downgraded, note));
        }
        if cancel.is_cancelled() {
            return Err(cancelled(started));
        }
        // Everything usable has already been collected. A deadline that expires here is a note,
        // not a reason to throw the locator, page text and metadata away.
        if out_of_time(deadline) {
            report = report.issue(over_budget_note());
        }
        Ok(report)
    }
}

/// What the bounded full-text scan saw. A page that cannot be read is kept apart from a scan
/// that stopped at the page cap or the caller's deadline: the first is a failure to report, the
/// others only make the count a lower bound.
struct TextScan {
    chars: usize,
    scanned: u32,
    failed: Option<(u32, String)>,
}

/// The note about a scan that found no text, if it is safe to say anything. A failed page is a
/// read failure and a scan that examined no page at all (the deadline expired first) is not a
/// statement about the document; in both cases the failure or `OverBudget` note already explains
/// it. Only an exhaustive scan can call the document scanned.
fn scanned_note(
    page_extract_ok: bool,
    page_chars: usize,
    scan: &TextScan,
    pages: u32,
) -> Option<String> {
    if !page_extract_ok || page_chars > 0 || scan.chars > 0 || scan.failed.is_some() {
        return None;
    }
    match scan.scanned {
        scanned if scanned == pages => Some(
            "the PDF has no extractable text; it may be scanned and OCR is out of scope".into(),
        ),
        0 => None,
        scanned => Some(format!(
            "no extractable text was found in the first {scanned} of {pages} pages; the scan \
             stopped there"
        )),
    }
}

/// The full-text character count over at most [`PDF_SCAN_PAGES`] pages.
fn scan_text_chars(
    document: &Document,
    pages: u32,
    cancel: &Cancel,
    deadline: Option<Instant>,
) -> TextScan {
    let limit = pages.min(PDF_SCAN_PAGES);
    let mut scan = TextScan {
        chars: 0,
        scanned: 0,
        failed: None,
    };
    for page in 1..=limit {
        if cancel.is_cancelled() || out_of_time(deadline) {
            break;
        }
        match document.extract_text_with_limit(&[page], MAX_PAGE_DECOMPRESSED_BYTES) {
            Ok(text) => {
                scan.chars = scan.chars.saturating_add(visible_chars(&text));
                scan.scanned += 1;
            }
            Err(error) => {
                scan.failed = Some((page, error.to_string()));
                break;
            }
        }
    }
    scan
}

/// The outline count, bounded before any deeper work. A PDF without an `/Outlines` tree is
/// normal and reports zero entries.
#[derive(Debug, Default, PartialEq, Eq)]
struct OutlineScan {
    entries: usize,
    /// The tree has more entries than [`PDF_OUTLINE_ENTRIES`]; the count stopped at the cap.
    truncated: bool,
    /// Why a traversal stopped early: a `Next` cycle, an over-deep tree, or cancellation.
    stopped: Option<&'static str>,
}

/// Traverse the outline tree with an entry cap, a depth cap and a visited set. This replaces
/// `Document::get_toc`, which materializes the whole tree and follows a `Next` cycle without
/// bound.
fn scan_outline(document: &Document, cancel: &Cancel) -> OutlineScan {
    let mut scan = OutlineScan::default();
    let Ok(catalog) = document.catalog() else {
        return scan;
    };
    let Ok(root) = catalog.get(b"Outlines") else {
        return scan;
    };
    let Some(first) = outline_child(document, root, b"First") else {
        return scan;
    };
    let mut visited = BTreeSet::new();
    scan_outline_chain(document, &first, 0, cancel, &mut visited, &mut scan);
    scan
}

const MAX_OUTLINE_DEPTH: usize = 64;

fn scan_outline_chain(
    document: &Document,
    first: &Object,
    depth: usize,
    cancel: &Cancel,
    visited: &mut BTreeSet<lopdf::ObjectId>,
    scan: &mut OutlineScan,
) {
    if depth > MAX_OUTLINE_DEPTH {
        scan.stopped = Some("the outline is nested too deeply");
        return;
    }
    let mut next = Some(first.clone());
    while let Some(node) = next {
        if cancel.is_cancelled() {
            scan.stopped = Some("the reader was cancelled");
            return;
        }
        if scan.entries >= PDF_OUTLINE_ENTRIES {
            scan.truncated = true;
            return;
        }
        if let Ok(id) = node.as_reference()
            && !visited.insert(id)
        {
            scan.stopped = Some("the outline contains a cycle");
            return;
        }
        scan.entries += 1;
        if let Some(child) = outline_child(document, &node, b"First") {
            scan_outline_chain(document, &child, depth + 1, cancel, visited, scan);
        }
        if scan.truncated || scan.stopped.is_some() {
            return;
        }
        next = outline_child(document, &node, b"Next");
    }
}

/// One `/First` or `/Next` value, whether the node is an indirect reference or a direct
/// dictionary. A malformed value is absent rather than an error.
fn outline_child(document: &Document, node: &Object, key: &[u8]) -> Option<Object> {
    let dictionary = match node {
        Object::Reference(id) => document.get_dictionary(*id).ok()?,
        Object::Dictionary(dictionary) => dictionary,
        _ => return None,
    };
    dictionary.get(key).ok().cloned()
}

/// Whitespace produced by page layout is not text content. Counting visible characters keeps an
/// image-only page distinguishable from a page whose extraction is just line breaks.
fn visible_chars(text: &str) -> usize {
    text.chars().filter(|c| !c.is_whitespace()).count()
}

fn cancelled(started: Instant) -> ReaderFailure {
    ReaderFailure::spent(
        Issue::new(
            IssueKind::Cancelled,
            "pdf_reader was cancelled; its partial result was dropped",
        ),
        spent(started),
    )
}

fn over_budget(started: Instant) -> ReaderFailure {
    ReaderFailure::spent(
        Issue::new(
            IssueKind::OverBudget,
            "pdf_reader ran out of time; its partial result was dropped",
        ),
        spent(started),
    )
}

/// The deadline expired after the context already named a PDF. The locator, and any metadata or
/// text read before the deadline, are still returned with this note.
fn over_budget_note() -> Issue {
    Issue::new(
        IssueKind::OverBudget,
        "pdf_reader reached its deadline; the locator and whatever was read before it are \
         returned",
    )
}

fn out_of_time(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

/// Read at most `max` bytes plus one from an already opened file. The caller rejects a length
/// above `max`, so a file that grows after its metadata was checked cannot exceed the bound.
fn read_bounded(file: &mut std::fs::File, max: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Open a candidate PDF for reading. On Unix the open is non-blocking so a FIFO swapped in after
/// the pre-open metadata check returns immediately instead of waiting for a writer; the handle
/// metadata check then refuses it. `O_NONBLOCK` does not change reads from a regular file, the
/// only kind that is ever read.
#[cfg(unix)]
fn open_pdf(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    /// `O_NONBLOCK` on the Unix targets Tweakie builds for.
    #[cfg(target_os = "linux")]
    const O_NONBLOCK: i32 = 0o4000;
    #[cfg(not(target_os = "linux"))]
    const O_NONBLOCK: i32 = 0x0004;

    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_pdf(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

fn spent(started: Instant) -> Budget {
    Budget {
        time: Some(started.elapsed()),
        ..Budget::default()
    }
}

/// The PDF the context names, if any.
struct PdfSource {
    locator: ReaderLocator,
    /// The local file to parse. `None` means a remote URL the reader only names.
    path: Option<PathBuf>,
}

fn detect(context: &ReaderContext) -> Option<PdfSource> {
    if let Some(path) = context
        .document_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        let path = PathBuf::from(path);
        if is_pdf_path(&path) {
            return Some(file_source(path, Confidence::High));
        }
    }

    if let Some(url) = context.url.as_deref().map(str::trim) {
        if is_http_url(url) && url_ends_with_extension(url, "pdf") {
            return Some(PdfSource {
                locator: ReaderLocator::url(url),
                path: None,
            });
        }
        if let Some(path) = file_url_path(url)
            && is_pdf_path(&path)
        {
            return Some(file_source(path, Confidence::High));
        }
    }

    // A window title is not a locator. A PDF viewer can display the document's own `Info/Title`
    // metadata in its title, so a malicious PDF can put any absolute local path there and make
    // the reader open a different file (or a network mount). Only the app-reported document path
    // and an explicit file/HTTP URL are trusted.
    None
}

fn file_source(path: PathBuf, confidence: Confidence) -> PdfSource {
    let locator =
        ReaderLocator::file(path.to_string_lossy().into_owned()).with_confidence(confidence);
    PdfSource {
        locator,
        path: Some(path),
    }
}

fn is_pdf_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
}

/// One document-information string, sanitized later by the report, and whether it was capped.
/// A value that is not a text string is treated as absent rather than guessed at.
fn info_text(document: &Document, key: &[u8]) -> Option<(String, bool)> {
    let info = document.trailer.get(b"Info").ok()?;
    // The trailer usually holds an indirect reference, but an inline dictionary is legal too.
    let dictionary = match info {
        Object::Reference(id) => document.get_dictionary(*id).ok()?,
        Object::Dictionary(dictionary) => dictionary,
        _ => return None,
    };
    let value = dictionary.get(key).ok()?;
    let text = lopdf::decode_text_string(value).ok()?;
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let truncated = text.chars().count() > MAX_METADATA_CHARS;
    let text = if truncated {
        text.chars().take(MAX_METADATA_CHARS).collect()
    } else {
        text.to_owned()
    };
    Some((text, truncated))
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::path::PathBuf;

    use contracts::{EvidenceContent, IssueKind};
    use lopdf::content::{Content, Operation};
    use lopdf::{Object, Stream, dictionary};

    use super::*;

    struct TempPdf {
        path: PathBuf,
    }

    impl Drop for TempPdf {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn scratch_dir() -> PathBuf {
        // The test binary's private scratch area under `target/`, not the shared system temp
        // directory, which the test sandbox may restrict.
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("pdf-reader-tests");
        std::fs::create_dir_all(&directory).expect("the test scratch directory");
        directory
    }

    fn temp_pdf(name: &str, mut document: Document) -> TempPdf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = scratch_dir().join(format!(
            "tweakie-pdf-{}-{}-{name}",
            std::process::id(),
            unique
        ));
        let mut file = std::fs::File::create(&path).expect("a temporary PDF");
        document.save_to(&mut file).expect("the PDF is written");
        file.flush().expect("the PDF is flushed");
        TempPdf { path }
    }

    fn pdf_document(texts: &[&str]) -> Document {
        let mut document = Document::with_version("1.5");
        let info_id = document.add_object(dictionary! {
            "Title" => Object::string_literal("Test paper"),
            "Author" => Object::string_literal("Tweakie tests"),
        });
        let pages_id = document.new_object_id();
        let font_id = document.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Courier",
        });
        let resources_id = document.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let mut kids = Vec::new();
        for text in texts {
            let content = Content {
                operations: vec![
                    Operation::new("BT", vec![]),
                    Operation::new("Tf", vec!["F1".into(), 24.into()]),
                    Operation::new("Td", vec![100.into(), 700.into()]),
                    Operation::new("Tj", vec![Object::string_literal(*text)]),
                    Operation::new("ET", vec![]),
                ],
            }
            .encode()
            .expect("a content stream");
            let content_id = document.add_object(Stream::new(dictionary! {}, content));
            let page_id = document.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "Contents" => content_id,
                "Resources" => resources_id,
                "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            });
            kids.push(Object::Reference(page_id));
        }
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => kids,
            "Count" => texts.len() as i64,
        };
        document.objects.insert(pages_id, Object::Dictionary(pages));
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        document.trailer.set("Info", info_id);
        document
    }

    fn pdf_with_pages(texts: &[&str]) -> TempPdf {
        temp_pdf("paper.pdf", pdf_document(texts))
    }

    /// Two sibling outline entries whose `Next` chain loops back to the first.
    fn pdf_with_outline_cycle() -> TempPdf {
        let mut document = pdf_document(&["page"]);
        let catalog_id = document
            .trailer
            .get(b"Root")
            .expect("a root")
            .as_reference()
            .expect("a root reference");
        let outlines_id = document.new_object_id();
        let first_id = document.new_object_id();
        let second_id = document.new_object_id();
        document.objects.insert(
            first_id,
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal("One"),
                "Parent" => outlines_id,
                "Next" => second_id,
            }),
        );
        document.objects.insert(
            second_id,
            Object::Dictionary(dictionary! {
                "Title" => Object::string_literal("Two"),
                "Parent" => outlines_id,
                "Next" => first_id,
            }),
        );
        document.objects.insert(
            outlines_id,
            Object::Dictionary(dictionary! {
                "Type" => "Outlines",
                "First" => first_id,
                "Last" => second_id,
            }),
        );
        if let Object::Dictionary(catalog) =
            document.objects.get_mut(&catalog_id).expect("the catalog")
        {
            catalog.set("Outlines", outlines_id);
        }
        temp_pdf("outline.pdf", document)
    }

    /// One page whose `/Parent` names itself, so resolving its resources fails with a reference
    /// cycle and text extraction returns an error instead of an empty page.
    fn pdf_with_unreadable_page() -> TempPdf {
        let mut document = Document::with_version("1.5");
        let pages_id = document.new_object_id();
        let page_id = document.new_object_id();
        document.objects.insert(
            page_id,
            Object::Dictionary(dictionary! {
                "Type" => "Page",
                "Parent" => page_id,
                "Contents" => Object::Reference((9999, 0)),
                "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            }),
        );
        document.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages",
                "Kids" => vec![Object::Reference(page_id)],
                "Count" => 1,
            }),
        );
        let catalog_id = document.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        document.trailer.set("Root", catalog_id);
        temp_pdf("broken-stream.pdf", document)
    }

    struct FixedPage(Option<u32>);

    impl PageProvider for FixedPage {
        fn applies(&self, _: &ReaderContext) -> bool {
            true
        }

        fn current_page(&self, _: &ReaderContext, _: &Cancel) -> Result<Option<u32>, Issue> {
            Ok(self.0)
        }
    }

    /// A provider that would report a page but says it does not apply. The reader must not ask
    /// it anything, even when the context names a PDF.
    #[derive(Default)]
    struct NotApplicablePage {
        calls: std::sync::atomic::AtomicUsize,
    }

    impl PageProvider for NotApplicablePage {
        fn applies(&self, _: &ReaderContext) -> bool {
            false
        }

        fn current_page(&self, _: &ReaderContext, _: &Cancel) -> Result<Option<u32>, Issue> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Some(2))
        }

        fn viewed_page(&self, _: &ReaderContext, _: &Cancel) -> Result<Option<ViewedPage>, Issue> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Some(ViewedPage {
                page: 2,
                pages: Some(2),
            }))
        }
    }

    struct LivePdf {
        path: Option<PathBuf>,
        page: Option<ViewedPage>,
    }

    impl PageProvider for LivePdf {
        fn applies(&self, _: &ReaderContext) -> bool {
            self.path.is_some() || self.page.is_some()
        }

        fn document_path(&self, _: &ReaderContext, _: &Cancel) -> Result<Option<PathBuf>, Issue> {
            Ok(self.path.clone())
        }

        fn current_page(&self, _: &ReaderContext, _: &Cancel) -> Result<Option<u32>, Issue> {
            Ok(self.page.map(|page| page.page))
        }

        fn viewed_page(&self, _: &ReaderContext, _: &Cancel) -> Result<Option<ViewedPage>, Issue> {
            Ok(self.page)
        }
    }

    fn live_context() -> ReaderContext {
        ReaderContext {
            app: Some(crate::readers::context::ReaderApp {
                id: Some(r"C:\WPS\wps.exe".into()),
                pid: Some(7),
                ..crate::readers::context::ReaderApp::default()
            }),
            ..ReaderContext::default()
        }
    }

    fn context_for(path: &Path) -> ReaderContext {
        ReaderContext {
            document_path: Some(path.to_string_lossy().into_owned()),
            app: Some(crate::readers::context::ReaderApp {
                id: Some("Acrobat.exe".into()),
                name: Some("Acrobat".into()),
                pid: Some(7),
                window_title: Some("paper.pdf - Acrobat".into()),
            }),
            ..ReaderContext::default()
        }
    }

    fn read(reader: &PdfReader, context: &ReaderContext) -> ReaderReport {
        reader
            .read(context, Budget::default(), &Cancel::default())
            .expect("a report")
    }

    fn text_of(report: &ReaderReport) -> String {
        report.render()
    }

    #[test]
    fn a_local_pdf_yields_locator_pages_and_the_hinted_page_text() {
        let pdf = pdf_with_pages(&["first page", "second page"]);
        let context = context_for(&pdf.path);
        let reader = PdfReader::with_page_provider(Arc::new(FixedPage(Some(2))));
        let report = read(&reader, &context);
        let text = text_of(&report);
        assert!(text.contains("kind: pdf"), "{text}");
        assert!(text.contains("locator.type: file"), "{text}");
        assert!(text.contains("position.page: 2"), "{text}");
        assert!(text.contains("position.pages: 2"), "{text}");
        assert!(text.contains("position.title: Test paper"), "{text}");
        assert!(text.contains("position.author: Tweakie tests"), "{text}");
        assert!(text.contains("second page"), "{text}");
        assert!(!text.contains("first page"), "{text}");
        assert!(
            text.contains("content.position_alignment: cross-source"),
            "{text}"
        );
        assert!(!text.contains("issue."), "{text}");
    }

    #[test]
    fn without_a_provider_the_page_is_unknown_and_the_locator_survives() {
        let pdf = pdf_with_pages(&["first page"]);
        let report = read(&PdfReader::new(), &context_for(&pdf.path));
        let text = text_of(&report);
        assert!(text.contains("locator.type: file"), "{text}");
        assert!(text.contains("position.pages: 1"), "{text}");
        assert!(!text.contains("position.page:"), "{text}");
        assert!(text.contains("the current page is unknown"), "{text}");
        assert!(text.contains("issue.0.downgraded:"), "{text}");
    }

    #[test]
    fn a_provider_that_does_not_apply_is_not_asked_for_a_page() {
        let pdf = pdf_with_pages(&["first page", "second page"]);
        let provider = Arc::new(NotApplicablePage::default());
        let reader = PdfReader::with_page_provider(provider.clone());
        let text = text_of(&read(&reader, &context_for(&pdf.path)));
        assert!(text.contains("position.pages: 2"), "{text}");
        assert!(!text.contains("position.page:"), "{text}");
        assert_eq!(provider.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn a_remote_pdf_is_a_locator_and_is_not_downloaded() {
        let context = ReaderContext {
            url: Some("https://example.test/paper.pdf?download=1".into()),
            ..ReaderContext::default()
        };
        assert!(PdfReader::new().applies(&context));
        let report = read(&PdfReader::new(), &context);
        let text = text_of(&report);
        assert!(text.contains("locator.type: url"), "{text}");
        assert!(
            text.contains("https://example.test/paper.pdf?download=1"),
            "{text}"
        );
        assert!(text.contains("does not download"), "{text}");
        assert!(text.contains("position: unknown"), "{text}");
    }

    #[test]
    fn a_remote_pdf_keeps_an_unverified_page_hint() {
        let context = ReaderContext {
            url: Some("https://example.test/paper.pdf".into()),
            ..ReaderContext::default()
        };
        let reader = PdfReader::with_page_provider(Arc::new(FixedPage(Some(3))));
        let text = text_of(&read(&reader, &context));
        assert!(text.contains("locator.type: url"), "{text}");
        assert!(text.contains("position.page: 3"), "{text}");
        assert!(text.contains("the hint is unverified"), "{text}");
        assert!(text.contains("does not download"), "{text}");
    }

    #[test]
    fn a_live_provider_can_supply_the_path_page_and_total() {
        let pdf = pdf_with_pages(&["first page", "second page"]);
        let reader = PdfReader::with_page_provider(Arc::new(LivePdf {
            path: Some(pdf.path.clone()),
            page: Some(ViewedPage {
                page: 2,
                pages: Some(2),
            }),
        }));
        let context = live_context();
        assert!(reader.applies(&context));
        let text = text_of(&read(&reader, &context));
        assert!(text.contains("locator.type: file"), "{text}");
        assert!(text.contains("position.page: 2"), "{text}");
        assert!(text.contains("position.pages: 2"), "{text}");
        assert!(text.contains("second page"), "{text}");
        assert!(!text.contains("first page"), "{text}");
        assert!(
            text.contains("recovered from the viewer's command line"),
            "{text}"
        );
        assert!(!text.contains("Failed"), "{text}");
    }

    #[test]
    fn a_page_without_an_attested_path_is_reported_without_a_locator() {
        struct UnattestedPathPage;

        impl PageProvider for UnattestedPathPage {
            fn applies(&self, _: &ReaderContext) -> bool {
                true
            }

            fn document_path(
                &self,
                _: &ReaderContext,
                _: &Cancel,
            ) -> Result<Option<PathBuf>, Issue> {
                Err(Issue::new(
                    IssueKind::Downgraded,
                    "the focused PDF is not the file named on the process command line",
                ))
            }

            fn current_page(&self, _: &ReaderContext, _: &Cancel) -> Result<Option<u32>, Issue> {
                Ok(Some(2))
            }

            fn viewed_page(
                &self,
                _: &ReaderContext,
                _: &Cancel,
            ) -> Result<Option<ViewedPage>, Issue> {
                Ok(Some(ViewedPage {
                    page: 2,
                    pages: Some(7),
                }))
            }
        }

        let reader = PdfReader::with_page_provider(Arc::new(UnattestedPathPage));
        let text = text_of(&read(&reader, &live_context()));
        assert!(text.contains("locator.type: none"), "{text}");
        assert!(text.contains("position.page: 2"), "{text}");
        assert!(text.contains("position.pages: 7"), "{text}");
        assert!(text.contains("not the file named"), "{text}");
        assert!(text.contains("could not be identified"), "{text}");
        assert!(!text.contains("does not apply"), "{text}");
    }

    #[test]
    fn a_failed_path_read_keeps_the_page_read_issue() {
        struct BothFail;

        impl PageProvider for BothFail {
            fn applies(&self, _: &ReaderContext) -> bool {
                true
            }

            fn document_path(
                &self,
                _: &ReaderContext,
                _: &Cancel,
            ) -> Result<Option<PathBuf>, Issue> {
                Err(Issue::new(
                    IssueKind::Downgraded,
                    "the focused PDF is not the file named on the process command line",
                ))
            }

            fn current_page(&self, _: &ReaderContext, _: &Cancel) -> Result<Option<u32>, Issue> {
                Ok(None)
            }

            fn viewed_page(
                &self,
                _: &ReaderContext,
                _: &Cancel,
            ) -> Result<Option<ViewedPage>, Issue> {
                Err(Issue::new(
                    IssueKind::Downgraded,
                    "the WPS PDF window has no readable current/total page label",
                ))
            }
        }

        let reader = PdfReader::with_page_provider(Arc::new(BothFail));
        let failure = reader
            .read(&live_context(), Budget::default(), &Cancel::default())
            .expect_err("there is no locator and no page");
        assert!(
            failure.issue.message.contains("no readable current/total"),
            "{}",
            failure.issue.message
        );
    }

    #[test]
    fn a_cancelled_path_read_does_not_return_a_page_only_report() {
        struct CancelledPath;

        impl PageProvider for CancelledPath {
            fn applies(&self, _: &ReaderContext) -> bool {
                true
            }

            fn document_path(
                &self,
                _: &ReaderContext,
                _: &Cancel,
            ) -> Result<Option<PathBuf>, Issue> {
                Err(Issue::new(
                    IssueKind::Cancelled,
                    "the WPS PDF read was cancelled",
                ))
            }

            fn current_page(&self, _: &ReaderContext, _: &Cancel) -> Result<Option<u32>, Issue> {
                Ok(Some(2))
            }

            fn viewed_page(
                &self,
                _: &ReaderContext,
                _: &Cancel,
            ) -> Result<Option<ViewedPage>, Issue> {
                Ok(Some(ViewedPage {
                    page: 2,
                    pages: Some(7),
                }))
            }
        }

        let reader = PdfReader::with_page_provider(Arc::new(CancelledPath));
        let failure = reader
            .read(&live_context(), Budget::default(), &Cancel::default())
            .expect_err("a cancelled path read is not a result");
        assert_eq!(failure.issue.kind, IssueKind::Cancelled);
    }

    #[test]
    fn a_remote_pdf_keeps_the_viewers_page_and_total_as_unverified() {
        let reader = PdfReader::with_page_provider(Arc::new(LivePdf {
            path: None,
            page: Some(ViewedPage {
                page: 3,
                pages: Some(9),
            }),
        }));
        let context = ReaderContext {
            url: Some("https://example.com/paper.pdf".into()),
            ..ReaderContext::default()
        };
        let text = text_of(&read(&reader, &context));
        assert!(text.contains("locator.type: url"), "{text}");
        assert!(text.contains("position.page: 3"), "{text}");
        assert!(text.contains("position.pages: 9"), "{text}");
        assert!(text.contains("the hint is unverified"), "{text}");
    }

    #[test]
    fn a_provider_path_is_not_used_when_the_context_names_the_pdf() {
        let pdf = pdf_with_pages(&["only page"]);
        let context = context_for(&pdf.path);
        let reader = PdfReader::with_page_provider(Arc::new(LivePdf {
            path: Some(PathBuf::from(r"C:\elsewhere\wrong.pdf")),
            page: Some(ViewedPage {
                page: 1,
                pages: Some(1),
            }),
        }));
        let text = text_of(&read(&reader, &context));
        assert!(!text.contains("elsewhere"), "{text}");
        assert!(!text.contains("recovered from"), "{text}");
        assert!(text.contains("only page"), "{text}");
    }

    #[test]
    fn oversized_document_metadata_is_capped() {
        let mut document = pdf_document(&["page"]);
        let info_id = document
            .trailer
            .get(b"Info")
            .expect("an info dictionary")
            .as_reference()
            .expect("an info reference");
        document
            .get_dictionary_mut(info_id)
            .expect("the info dictionary")
            .set(
                "Title",
                Object::string_literal("x".repeat(MAX_METADATA_CHARS + 500)),
            );
        let pdf = temp_pdf("long-title.pdf", document);
        let text = text_of(&read(&PdfReader::new(), &context_for(&pdf.path)));
        let title = text
            .lines()
            .find(|line| line.starts_with("position.title: "))
            .expect("a title line");
        assert!(title.ends_with('…'), "{title}");
        assert!(
            title.chars().count() <= "position.title: ".len() + MAX_METADATA_CHARS,
            "{title}"
        );
        assert!(text.contains("capped at 1024 characters"), "{text}");
    }

    #[test]
    fn an_inline_info_dictionary_is_read() {
        let mut document = pdf_document(&["page"]);
        document.trailer.set(
            "Info",
            dictionary! {
                "Title" => Object::string_literal("Inline title"),
                "Author" => Object::string_literal("Inline author"),
            },
        );
        let pdf = temp_pdf("inline-info.pdf", document);
        let text = text_of(&read(&PdfReader::new(), &context_for(&pdf.path)));
        assert!(text.contains("position.title: Inline title"), "{text}");
        assert!(text.contains("position.author: Inline author"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_pdf_is_followed_to_its_target() {
        let pdf = pdf_with_pages(&["linked page"]);
        let link = scratch_dir().join(format!("tweakie-pdf-{}-link.pdf", std::process::id()));
        let _cleanup = TempPdf { path: link.clone() };
        std::os::unix::fs::symlink(&pdf.path, &link).expect("a symlink");
        let reader = PdfReader::with_page_provider(Arc::new(FixedPage(Some(1))));
        let text = text_of(&read(&reader, &context_for(&link)));
        assert!(text.contains("linked page"), "{text}");
        assert!(!text.contains("not a regular file"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_non_file_is_not_opened() {
        let directory = scratch_dir().join(format!("tweakie-pdf-{}-link-dir", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let link = scratch_dir().join(format!("tweakie-pdf-{}-dir-link.pdf", std::process::id()));
        let _cleanup = TempPdf { path: link.clone() };
        std::os::unix::fs::symlink(&directory, &link).expect("a symlink");
        let text = text_of(&read(&PdfReader::new(), &context_for(&link)));
        assert!(text.contains("not a regular file"), "{text}");
        let _ = std::fs::remove_dir(&directory);
    }

    #[test]
    fn a_scan_that_examined_no_page_claims_nothing() {
        let none = TextScan {
            chars: 0,
            scanned: 0,
            failed: None,
        };
        assert_eq!(scanned_note(true, 0, &none, 5), None);

        let partial = TextScan {
            chars: 0,
            scanned: 3,
            failed: None,
        };
        assert!(
            scanned_note(true, 0, &partial, 5)
                .expect("a note")
                .contains("first 3 of 5 pages")
        );

        let whole = TextScan {
            chars: 0,
            scanned: 5,
            failed: None,
        };
        assert!(
            scanned_note(true, 0, &whole, 5)
                .expect("a note")
                .contains("may be scanned")
        );

        let failed = TextScan {
            chars: 0,
            scanned: 2,
            failed: Some((3, "boom".into())),
        };
        assert_eq!(scanned_note(true, 0, &failed, 5), None);

        let with_text = TextScan {
            chars: 5,
            scanned: 1,
            failed: None,
        };
        assert_eq!(scanned_note(true, 0, &with_text, 5), None);
    }

    #[test]
    fn an_unreadable_page_is_a_failure_not_a_scanned_document() {
        let pdf = pdf_with_unreadable_page();
        let text = text_of(&read(&PdfReader::new(), &context_for(&pdf.path)));
        assert!(
            text.contains("the text scan could not read page 1"),
            "{text}"
        );
        assert!(!text.contains("may be scanned"), "{text}");
        assert!(!text.contains("no extractable text"), "{text}");
        assert!(!text.contains("first 0 of 1 pages"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn opening_a_fifo_does_not_block() {
        let path = scratch_dir().join(format!("tweakie-pdf-{}-fifo", std::process::id()));
        let _cleanup = TempPdf { path: path.clone() };
        let status = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("mkfifo");
        assert!(status.success());
        // A plain open would wait for a writer; the non-blocking open returns so the handle
        // check can refuse the FIFO.
        let file = open_pdf(&path).expect("a non-blocking open");
        assert!(!file.metadata().expect("metadata").file_type().is_file());
    }

    #[test]
    fn a_bounded_read_never_exceeds_the_cap() {
        let path = scratch_dir().join(format!("tweakie-pdf-{}-bounded.bin", std::process::id()));
        std::fs::write(&path, [0u8; 16]).expect("a file");
        let _cleanup = TempPdf { path: path.clone() };
        let mut file = std::fs::File::open(&path).expect("the file");
        // One byte over the cap is enough for the caller to detect that it grew.
        assert_eq!(read_bounded(&mut file, 8).expect("a read").len(), 9);
    }

    #[test]
    fn a_late_deadline_keeps_the_locator_and_reports_over_budget() {
        struct SlowPage;

        impl PageProvider for SlowPage {
            fn applies(&self, _: &ReaderContext) -> bool {
                true
            }

            fn current_page(&self, _: &ReaderContext, _: &Cancel) -> Result<Option<u32>, Issue> {
                std::thread::sleep(std::time::Duration::from_millis(20));
                Ok(Some(1))
            }
        }

        let pdf = pdf_with_pages(&["first page"]);
        let reader = PdfReader::with_page_provider(Arc::new(SlowPage));
        let report = reader
            .read(
                &context_for(&pdf.path),
                Budget {
                    time: Some(std::time::Duration::from_millis(1)),
                    ..Budget::default()
                },
                &Cancel::default(),
            )
            .expect("the locator is still a result");
        let text = text_of(&report);
        assert!(text.contains("locator.type: file"), "{text}");
        assert!(text.contains("reached its deadline"), "{text}");
        assert!(text.contains("pdf_reader reached its deadline"), "{text}");
    }

    #[test]
    fn a_missing_file_keeps_its_locator_and_reports_the_failure() {
        let path =
            std::env::temp_dir().join(format!("tweakie-missing-{}-paper.pdf", std::process::id()));
        let report = read(&PdfReader::new(), &context_for(&path));
        let text = text_of(&report);
        assert!(text.contains("locator.type: file"), "{text}");
        assert!(text.contains("content.origin: file-locator"), "{text}");
        assert!(text.contains("the PDF file could not be opened"), "{text}");
    }

    #[test]
    fn an_encrypted_pdf_is_refused_not_parsed_as_ciphertext() {
        use std::collections::BTreeMap;

        use lopdf::Permissions;
        use lopdf::encryption::crypt_filters::{Aes256CryptFilter, CryptFilter};
        use lopdf::encryption::{EncryptionState, EncryptionVersion};

        let mut document = pdf_document(&["secret page"]);
        let filters: BTreeMap<Vec<u8>, Arc<dyn CryptFilter>> = BTreeMap::from([(
            b"StdCF".to_vec(),
            Arc::new(Aes256CryptFilter) as Arc<dyn CryptFilter>,
        )]);
        let key = [7u8; 32];
        let state = EncryptionState::try_from(EncryptionVersion::V5 {
            encrypt_metadata: true,
            crypt_filters: filters,
            file_encryption_key: &key,
            stream_filter: b"StdCF".to_vec(),
            string_filter: b"StdCF".to_vec(),
            owner_password: "owner",
            user_password: "user",
            permissions: Permissions::all(),
        })
        .expect("an encryption state");
        document.encrypt(&state).expect("an encrypted PDF");
        let pdf = temp_pdf("encrypted.pdf", document);
        let report = read(&PdfReader::new(), &context_for(&pdf.path));
        let text = text_of(&report);
        assert!(text.contains("locator.type: file"), "{text}");
        assert!(text.contains("the PDF is encrypted"), "{text}");
        assert!(!text.contains("secret page"), "{text}");
    }

    #[test]
    fn an_oversized_pdf_is_a_locator_not_a_parse() {
        let path = scratch_dir().join(format!("tweakie-pdf-{}-large.pdf", std::process::id()));
        let file = std::fs::File::create(&path).expect("an oversized file");
        file.set_len(MAX_PDF_BYTES + 1)
            .expect("a sparse file length");
        drop(file);
        let _cleanup = TempPdf { path: path.clone() };
        let report = read(&PdfReader::new(), &context_for(&path));
        let text = text_of(&report);
        assert!(text.contains("locator.type: file"), "{text}");
        assert!(text.contains("content.origin: file-locator"), "{text}");
        assert!(text.contains("larger than 64 MiB"), "{text}");
    }

    #[test]
    fn a_page_hint_outside_the_document_is_not_guessed() {
        let pdf = pdf_with_pages(&["only page"]);
        let reader = PdfReader::with_page_provider(Arc::new(FixedPage(Some(9))));
        let report = read(&reader, &context_for(&pdf.path));
        let text = text_of(&report);
        assert!(!text.contains("position.page: 9"), "{text}");
        assert!(text.contains("outside 1..=1"), "{text}");
    }

    #[test]
    fn a_scanned_page_is_a_note_not_invented_text() {
        let pdf = pdf_with_pages(&[""]);
        let reader = PdfReader::with_page_provider(Arc::new(FixedPage(Some(1))));
        let report = read(&reader, &context_for(&pdf.path));
        let text = text_of(&report);
        assert!(text.contains("may be scanned"), "{text}");
        assert!(text.contains("no extractable text"), "{text}");
    }

    /// A viewer shows the PDF's own `Info/Title`, so a malicious file can put any path there.
    /// A title must never become a locator, however plausible the path and the opener look.
    #[test]
    fn a_window_title_path_is_never_a_locator() {
        let pdf = pdf_with_pages(&["title page"]);
        for (id, name) in [
            ("Acrobat.exe", "Acrobat"),
            ("chrome.exe", "Chrome"),
            ("unknown.exe", "Other"),
        ] {
            let context = ReaderContext {
                app: Some(crate::readers::context::ReaderApp {
                    id: Some(id.into()),
                    name: Some(name.into()),
                    pid: Some(7),
                    window_title: Some(format!("paper.pdf - {}", pdf.path.display())),
                }),
                ..ReaderContext::default()
            };
            assert!(!PdfReader::new().applies(&context), "{name}");
            let failure = PdfReader::new()
                .read(&context, Budget::default(), &Cancel::default())
                .expect_err("no locator");
            assert_eq!(failure.issue.kind, IssueKind::Unsupported, "{name}");
        }
    }

    #[test]
    fn a_title_that_only_mentions_a_pdf_is_not_a_locator() {
        let context = ReaderContext {
            app: Some(crate::readers::context::ReaderApp {
                id: Some("chrome.exe".into()),
                window_title: Some("How to read a PDF - Chrome".into()),
                ..crate::readers::context::ReaderApp::default()
            }),
            ..ReaderContext::default()
        };
        assert!(!PdfReader::new().applies(&context));
    }

    #[test]
    fn an_outline_cycle_stops_with_a_note() {
        let pdf = pdf_with_outline_cycle();
        let report = read(&PdfReader::new(), &context_for(&pdf.path));
        let text = text_of(&report);
        assert!(text.contains("position.outline_entries: 2"), "{text}");
        assert!(text.contains("the outline contains a cycle"), "{text}");
    }

    #[test]
    fn a_non_regular_file_is_not_opened() {
        let directory =
            scratch_dir().join(format!("tweakie-pdf-{}-directory.pdf", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory with a .pdf name");
        let report = read(&PdfReader::new(), &context_for(&directory));
        let text = text_of(&report);
        assert!(text.contains("not a regular file"), "{text}");
        assert!(text.contains("content.origin: file-locator"), "{text}");
        let _ = std::fs::remove_dir(&directory);
    }

    #[test]
    fn an_expired_deadline_is_over_budget_not_a_partial_report() {
        let pdf = pdf_with_pages(&["first page"]);
        let failure = PdfReader::new()
            .read(
                &context_for(&pdf.path),
                Budget {
                    time: Some(std::time::Duration::ZERO),
                    ..Budget::default()
                },
                &Cancel::default(),
            )
            .expect_err("no time");
        assert_eq!(failure.issue.kind, IssueKind::OverBudget);
    }

    #[test]
    fn a_partial_scan_does_not_claim_the_whole_pdf_has_no_text() {
        let pdf = pdf_with_pages(&[""; 65]);
        let report = read(&PdfReader::new(), &context_for(&pdf.path));
        let text = text_of(&report);
        assert!(
            text.contains("position.text_chars_lower_bound: true"),
            "{text}"
        );
        assert!(text.contains("first 64 of 65 pages"), "{text}");
        assert!(!text.contains("may be scanned"), "{text}");
    }

    #[test]
    fn a_file_url_is_local_and_percent_decoded() {
        let pdf = pdf_with_pages(&["url page"]);
        let url = format!(
            "file:///{}#page=1",
            pdf.path.to_string_lossy().replace('\\', "/")
        );
        let context = ReaderContext {
            url: Some(url),
            ..ReaderContext::default()
        };
        let reader = PdfReader::with_page_provider(Arc::new(FixedPage(Some(1))));
        let report = read(&reader, &context);
        assert!(
            text_of(&report).contains("url page"),
            "{}",
            text_of(&report)
        );
    }

    #[test]
    fn a_double_slash_file_url_cannot_become_a_unc_path() {
        #[cfg(windows)]
        {
            assert!(file_url_path("file:////server/share/a.pdf").is_none());
            assert!(file_url_path("file://localhost//server/share/a.pdf").is_none());
            assert!(file_url_path("file:///%2Fserver/share/a.pdf").is_none());
            // Separators may arrive mixed or encoded; `Path` accepts any of them as a UNC
            // introducer, so a string prefix check on `/` alone would miss these.
            assert!(file_url_path("file:///\\server/share/a.pdf").is_none());
            assert!(file_url_path("file:///\\/server/share/a.pdf").is_none());
            assert!(file_url_path("file:///%5C%5Cserver/share/a.pdf").is_none());
            // `\\?\GLOBALROOT\...` is a verbatim device-namespace path, not a local drive.
            assert!(file_url_path("file:///%5C%3F%5CGLOBALROOT%5CDevice%5Cx.pdf").is_none());
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                file_url_path("file:////server/share/a.pdf"),
                Some(PathBuf::from("/server/share/a.pdf"))
            );
            assert_eq!(
                file_url_path("file://localhost//server/share/a.pdf"),
                Some(PathBuf::from("/server/share/a.pdf"))
            );
        }
    }

    #[test]
    fn a_non_pdf_context_does_not_run() {
        let context = ReaderContext {
            url: Some("https://example.test/article".into()),
            app: Some(crate::readers::context::ReaderApp {
                id: Some("chrome.exe".into()),
                window_title: Some("Article - Chrome".into()),
                ..crate::readers::context::ReaderApp::default()
            }),
            ..ReaderContext::default()
        };
        assert!(!PdfReader::new().applies(&context));
        let failure = PdfReader::new()
            .read(&context, Budget::default(), &Cancel::default())
            .expect_err("no PDF");
        assert_eq!(failure.issue.kind, IssueKind::Unsupported);
    }

    #[test]
    fn a_cancelled_read_drops_its_partial_report() {
        let pdf = pdf_with_pages(&["first page"]);
        let cancel = Cancel::default();
        cancel.cancel();
        let failure = PdfReader::new()
            .read(&context_for(&pdf.path), Budget::default(), &cancel)
            .expect_err("cancelled");
        assert_eq!(failure.issue.kind, IssueKind::Cancelled);
    }

    #[test]
    fn the_text_scan_is_bounded_and_reports_a_lower_bound() {
        let pdf = pdf_with_pages(&["one", "two"]);
        let reader = PdfReader::with_page_provider(Arc::new(FixedPage(Some(1))));
        let report = read(&reader, &context_for(&pdf.path));
        let text = text_of(&report);
        assert!(text.contains("position.text_chars: "), "{text}");
        assert!(!text.contains("position.text_chars_lower_bound"), "{text}");
    }

    #[test]
    fn the_manifest_is_read_only_text() {
        let manifest = PdfReader::new().manifest();
        assert_eq!(manifest.name, PDF_TOOL);
        assert_eq!(manifest.tier, Tier::Text);
        assert_eq!(manifest.side_effect, SideEffect::ReadsUserState);
    }

    #[test]
    fn the_locator_is_untrusted_text_evidence() {
        let pdf = pdf_with_pages(&["first page"]);
        let reader = PdfReader::with_page_provider(Arc::new(FixedPage(Some(1))));
        let context = context_for(&pdf.path);
        let registry = crate::readers::registry::ReaderRegistry::new(vec![Arc::new(reader)]);
        let evidence = registry
            .invoke(
                PDF_TOOL,
                &context,
                Budget::default(),
                &Cancel::default(),
                None,
            )
            .expect("evidence");
        assert_eq!(evidence.provenance.tool, PDF_TOOL);
        assert_eq!(evidence.trust, contracts::Trust::Untrusted);
        assert!(matches!(evidence.content, EvidenceContent::Text(_)));
    }

    #[test]
    fn a_pdf_url_needs_http_and_the_extension() {
        assert!(
            is_http_url("HTTPS://example.test/A.PDF#page=2")
                && url_ends_with_extension("HTTPS://example.test/A.PDF#page=2", "pdf")
        );
        assert!(!url_ends_with_extension(
            "https://example.test/a.html",
            "pdf"
        ));
    }
}
