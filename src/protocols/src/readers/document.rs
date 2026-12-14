//! Document-family reader: TXT, Markdown, DOCX, XLSX and PPTX (issue #233, part of #205).
//!
//! The locator comes first, then the format, a bounded file-content window and the structure
//! the file itself carries: line count and heading outline for text, a heading outline and
//! paragraph text for Word, sheet names/dimensions and a bounded grid preview for Excel, and
//! per-slide text plus speaker notes for PowerPoint. Word/Excel/PowerPoint content is read from
//! the ZIP package with bounded parts; macros are never run, formulas are never evaluated,
//! external links are never followed and embedded objects are never extracted.
//!
//! The document position is not in the file: it belongs to the running editor. This reader
//! composes an injected [`DocumentPositionProvider`] (the Office COM, WPS and Notepad adapters
//! of #234–#236 implement it) and never imports or calls those adapters. A file-only read says
//! the live position is unknown and carries an issue; an opener's `Saved` flag can make the
//! file content `saved` or `stale`, but file content is never silently called `live`.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use common::Cancel;
use contracts::{Budget, Confidence, Issue, IssueKind, SideEffect, Tier, ToolManifest};
use quick_xml::Reader as XmlReader;
use quick_xml::events::{BytesStart, Event};

use crate::readers::context::ReaderContext;
use crate::readers::freshness::freshness_for;
use crate::readers::package::{MAX_DECOMPRESSED_BYTES, MAX_PACKAGE_BYTES, Package};
use crate::readers::registry::{Reader, ReaderFailure};

// The live-position seam lives apart from this reader so an adapter can implement it without
// importing the document-family module. Re-exported here because this is where the reader's
// public types were first named.
pub use crate::readers::position::{
    DocumentFormat, DocumentLiveState, DocumentPosition, DocumentPositionProvider,
};
use crate::readers::report::{
    ContentOrigin, PositionAlignment, ReaderKind, ReaderLocator, ReaderReport,
};
use crate::readers::url::{file_url_path, is_http_url, url_ends_with_extension};

/// The reader and `provenance.tool` name.
pub const DOCUMENT_TOOL: &str = "document_reader";

/// The largest inline content window for any document format.
pub const DOCUMENT_CONTENT_CHARS: usize = 64 * 1024;

/// The largest number of outline entries reported for Markdown or Word.
pub const DOCUMENT_OUTLINE_ENTRIES: usize = 200;

/// The largest number of sheets whose names and dimensions are reported.
pub const DOCUMENT_SHEETS: usize = 100;

/// The number of sheets whose cells are previewed.
pub const DOCUMENT_PREVIEW_SHEETS: usize = 3;

/// The largest previewed row number in a sheet.
pub const DOCUMENT_PREVIEW_ROWS: usize = 20;

/// The largest previewed column number in a sheet.
pub const DOCUMENT_PREVIEW_COLUMNS: usize = 8;

/// The largest local document the reader opens. A larger file is a locator plus an issue.
pub const MAX_DOCUMENT_BYTES: u64 = MAX_PACKAGE_BYTES;

/// One heading, at its depth (1–9); text is already one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentHeading {
    pub level: u8,
    pub title: String,
}

/// Reads a TXT/Markdown/Word/Excel/PowerPoint document's locator, structure and a bounded text
/// window from the saved file, with an optional live position from an open editor.
pub struct DocumentReader {
    provider: Option<Arc<dyn DocumentPositionProvider>>,
}

impl DocumentReader {
    /// A reader that parses the saved file only. The live position is then unknown and the
    /// report says so with an issue.
    pub fn new() -> Self {
        Self { provider: None }
    }

    /// A reader whose live position comes from an injected read-only adapter.
    pub fn with_position_provider(provider: Arc<dyn DocumentPositionProvider>) -> Self {
        Self {
            provider: Some(provider),
        }
    }
}

impl Default for DocumentReader {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader for DocumentReader {
    fn manifest(&self) -> ToolManifest {
        ToolManifest {
            name: DOCUMENT_TOOL.into(),
            description: "Reads a TXT/Markdown/Word/Excel/PowerPoint document's locator, format, \
                          structure (headings, sheets or slides) and a bounded saved-file content \
                          window. It never opens the editor, runs macros, evaluates formulas or \
                          follows external links."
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
        ReaderKind::Document
    }

    /// Run when the context names a supported document, or when an injected provider
    /// syntactically recognizes the focused app as one holding a live document (an unsaved one
    /// has no path or URL). Nothing is probed on disk or through a live channel here.
    fn applies(&self, context: &ReaderContext) -> bool {
        detect(context, self.provider.as_deref()).is_some()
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
        let Some(mut source) = detect(context, self.provider.as_deref()) else {
            return Err(ReaderFailure::spent(
                Issue::new(
                    IssueKind::Unsupported,
                    "document_reader does not apply: the context names no supported document",
                ),
                spent(started),
            ));
        };

        // The live state is independent of the file parse: a viewer can know where the user is
        // even when the saved file is missing or unreadable. Ask once, before building the
        // report, because a live-only document takes its locator from this state.
        let mut live_issue = None;
        let mut live = match &self.provider {
            Some(provider) => match provider.live_state(context, source.format, deadline, cancel) {
                Ok(state) => state,
                Err(issue) => {
                    if source.live_only {
                        return Err(ReaderFailure::spent(issue, spent(started)));
                    }
                    live_issue = Some(issue);
                    None
                }
            },
            None => None,
        };
        let mut live_unsaved = false;
        let mut live_unidentified = false;
        let mut live_unparsed = false;
        if source.live_only {
            let Some(state) = live.take() else {
                return Err(ReaderFailure::spent(
                    Issue::new(
                        IssueKind::Unsupported,
                        "the focused app reports no live document; there is no saved file to read",
                    ),
                    spent(started),
                ));
            };
            match (&state.url, &state.path) {
                (Some(url), _) => {
                    source.locator = ReaderLocator::url(url.clone());
                    match url_document_format(url) {
                        Some(format) => source.format = format,
                        // A web document outside the parsed set (macro-enabled or legacy)
                        // gets the same real-extension label as a local one.
                        None => {
                            source.format_label = url_extension(url);
                            live_unparsed = true;
                        }
                    }
                }
                (None, Some(path)) => {
                    let path = path.clone();
                    source.locator = ReaderLocator::file(path.to_string_lossy().into_owned());
                    match DocumentFormat::from_path(&path) {
                        Some(format) => {
                            // The provider found a saved file the reader can parse: switch to
                            // the normal bounded file read instead of a metadata-only report.
                            source.format = format;
                            source.path = Some(path);
                            source.live_only = false;
                        }
                        None => {
                            // An extension outside the parsed set (a macro-enabled or legacy
                            // file): keep live metadata only, and label the report with the
                            // real extension rather than the app's package format.
                            source.format_label = path
                                .extension()
                                .and_then(|extension| extension.to_str())
                                .map(str::to_ascii_lowercase);
                            live_unparsed = true;
                        }
                    }
                }
                // No path and no URL: only `unsaved` says the document has no saved copy. A
                // provider that reports neither identity nor `unsaved` simply did not locate it.
                (None, None) if state.unsaved => {
                    live_unsaved = true;
                    let name = state
                        .display_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|name| !name.is_empty())
                        .unwrap_or("untitled document");
                    source.locator = ReaderLocator::unsaved(name);
                }
                (None, None) => {
                    live_unidentified = true;
                    source.locator = ReaderLocator::none();
                }
            }
            live = Some(state);
        } else if let Some(state) = &live
            && !state_matches_source(&source, state)
        {
            live_issue = Some(Issue::new(
                IssueKind::Downgraded,
                "the running app's active document does not match the focused document; its live \
                 position was not merged",
            ));
            live = None;
        }

        let mut report = ReaderReport::new(ReaderKind::Document, source.locator.clone())
            .origin(ContentOrigin::None)
            .confidence(if source.live_only && live_unsaved {
                Confidence::Low
            } else {
                Confidence::Medium
            })
            .position(
                "format",
                source
                    .format_label
                    .as_deref()
                    .unwrap_or(source.format.as_str()),
            );
        if let Some(issue) = live_issue {
            report = report.issue(issue);
        }
        if let Some(selection) = &context.selection {
            report = report.attention("selection", selection);
        }
        let saved = live.as_ref().and_then(|state| state.saved);
        let dirty_source = live
            .as_ref()
            .and_then(|state| state.dirty_source.clone())
            .unwrap_or_else(|| "none".into());
        report = report
            .source_state(saved, dirty_source)
            .freshness(freshness_for(saved, false, source.path.is_some()));
        if let Some(state) = &live {
            for note in &state.notes {
                report = report.issue(note.clone());
            }
        }
        let position = live
            .as_ref()
            .map(|state| state.position.clone())
            .filter(|position| !position.is_empty());
        if let Some(position) = &position {
            report = with_live_position(report, position);
        }
        if cancel.is_cancelled() {
            return Err(cancelled(started));
        }
        if out_of_time(deadline) {
            return Ok(report.issue(over_budget_note()));
        }

        if source.live_only {
            report = report.origin(ContentOrigin::None).issue(Issue::new(
                IssueKind::Downgraded,
                if live_unsaved {
                    "the document has no saved file; only live metadata is reported"
                } else if live_unidentified {
                    "the running app did not report the document's location; only live metadata \
                     is reported"
                } else {
                    "the document was located through the running app; its content was not read \
                     in this live-only read"
                },
            ));
            if live_unparsed {
                report = report.issue(Issue::new(
                    IssueKind::Downgraded,
                    "the document's extension is not one the reader parses; no content was \
                     read",
                ));
            }
            if position.is_none() {
                report = report.issue(live_only_position_unknown_note());
            }
            return Ok(report);
        }

        let Some(path) = source.path else {
            report = report
                .origin(ContentOrigin::FileLocator)
                .confidence(Confidence::Low)
                .issue(Issue::new(
                    IssueKind::Downgraded,
                    "remote document URLs are returned as a locator; Tweakie does not download \
                     them",
                ));
            if position.is_none() {
                report = report.issue(live_position_unknown_note());
            }
            return Ok(report);
        };

        // Refuse a FIFO, device or directory before opening it. A symlink is followed, so its
        // target is what is checked; the opened handle is checked again below.
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                return Ok(report
                    .origin(ContentOrigin::FileLocator)
                    .confidence(Confidence::Low)
                    .issue(Issue::new(
                        IssueKind::Failed,
                        format!("the document file could not be opened: {error}"),
                    )));
            }
        };
        if !metadata.file_type().is_file() {
            return Ok(report
                .origin(ContentOrigin::FileLocator)
                .confidence(Confidence::Low)
                .issue(Issue::new(
                    IssueKind::Unsupported,
                    "the document locator is not a regular file; it was not opened",
                )));
        }
        if metadata.len() > MAX_DOCUMENT_BYTES {
            return Ok(report
                .origin(ContentOrigin::FileLocator)
                .confidence(Confidence::Low)
                .issue(Issue::new(
                    IssueKind::Unsupported,
                    format!(
                        "the document is larger than {} MiB; it was not parsed",
                        MAX_DOCUMENT_BYTES / (1024 * 1024)
                    ),
                )));
        }
        let mut file = match open_document(&path) {
            Ok(file) => file,
            Err(error) => {
                return Ok(report
                    .origin(ContentOrigin::FileLocator)
                    .confidence(Confidence::Low)
                    .issue(Issue::new(
                        IssueKind::Failed,
                        format!("the document file could not be opened: {error}"),
                    )));
            }
        };
        let held = match file.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                return Ok(report
                    .origin(ContentOrigin::FileLocator)
                    .confidence(Confidence::Low)
                    .issue(Issue::new(
                        IssueKind::Failed,
                        format!("the document file could not be inspected: {error}"),
                    )));
            }
        };
        if !held.file_type().is_file() || held.len() > MAX_DOCUMENT_BYTES {
            return Ok(report
                .origin(ContentOrigin::FileLocator)
                .confidence(Confidence::Low)
                .issue(Issue::new(
                    IssueKind::Unsupported,
                    "the document changed while it was being opened, so it is no longer a \
                     bounded regular file; it was not parsed",
                )));
        }
        if out_of_time(deadline) {
            return Ok(report.issue(over_budget_note()));
        }
        let bytes = match read_bounded(&mut file, MAX_DOCUMENT_BYTES) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Ok(report
                    .origin(ContentOrigin::FileLocator)
                    .confidence(Confidence::Low)
                    .issue(Issue::new(
                        IssueKind::Failed,
                        format!("the document file could not be read: {error}"),
                    )));
            }
        };
        if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
            return Ok(report
                .origin(ContentOrigin::FileLocator)
                .confidence(Confidence::Low)
                .issue(Issue::new(
                    IssueKind::Unsupported,
                    format!(
                        "the document is larger than {} MiB; it was not parsed",
                        MAX_DOCUMENT_BYTES / (1024 * 1024)
                    ),
                )));
        }
        if cancel.is_cancelled() {
            return Err(cancelled(started));
        }
        if out_of_time(deadline) {
            return Ok(report.issue(over_budget_note()));
        }

        let scan = match if source.format.is_package() {
            scan_package(&bytes, source.format, deadline, cancel)
        } else {
            scan_text(&bytes, source.format, deadline, cancel)
        } {
            Ok(scan) => scan,
            Err(issue) if issue.kind == IssueKind::Cancelled => {
                return Err(cancelled(started));
            }
            Err(issue) if issue.kind == IssueKind::OverBudget => {
                return Ok(report.issue(over_budget_note()));
            }
            Err(issue) => {
                if cancel.is_cancelled() {
                    return Err(cancelled(started));
                }
                return Ok(report
                    .origin(ContentOrigin::FileLocator)
                    .confidence(Confidence::Low)
                    .issue(issue));
            }
        };
        for note in scan.notes {
            report = report.issue(note);
        }
        report = report
            .origin(ContentOrigin::File)
            .position_alignment(if position.is_some() {
                PositionAlignment::CrossSource
            } else {
                PositionAlignment::Unknown
            });
        if let Some(title) = &scan.title {
            report = report.position("title", title);
        }
        if let Some(author) = &scan.author {
            report = report.position("author", author);
        }
        let mut structure = scan.positions;
        if let Some(paragraphs) = scan.paragraphs {
            structure.push(("paragraphs".into(), paragraphs.to_string()));
        }
        for (name, value) in structure {
            report = report.position(name, value);
        }
        report = with_outline(report, scan.outline);
        if scan.content_lower_bound {
            report = report
                .position("content_lower_bound", "true")
                .issue(Issue::new(
                    IssueKind::Downgraded,
                    "the document's counted content stops at the reader's character cap; the \
                     counts are a lower bound",
                ));
        }
        if scan.content_total == 0 {
            report = report.confidence(Confidence::Medium).issue(Issue::new(
                IssueKind::Downgraded,
                "the document contains no readable text",
            ));
        } else {
            report = report
                .content_window(scan.content, DOCUMENT_CONTENT_CHARS)
                .confidence(Confidence::High);
        }
        if position.is_none() {
            report = report.issue(live_position_unknown_note());
        }
        if cancel.is_cancelled() {
            return Err(cancelled(started));
        }
        if out_of_time(deadline) {
            report = report.issue(over_budget_note());
        }
        Ok(report)
    }
}

/// A document named by the context, and whether it is a local file, a remote locator or only a
/// live document the provider recognizes (an unsaved one has no path or URL to detect).
struct DocumentSource {
    locator: ReaderLocator,
    path: Option<PathBuf>,
    /// The remote document URL, when the context named one; used to check a live state's
    /// identity before merging its position.
    url: Option<String>,
    format: DocumentFormat,
    /// The format name to render when the file's extension is outside the parsed set, so a
    /// `.docm` is not labelled `docx`.
    format_label: Option<String>,
    live_only: bool,
}

fn detect(
    context: &ReaderContext,
    provider: Option<&dyn DocumentPositionProvider>,
) -> Option<DocumentSource> {
    if let Some(path) = context
        .document_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        let path = PathBuf::from(path);
        let format = DocumentFormat::from_path(&path)?;
        return Some(file_source(path, format));
    }
    if let Some(url) = context.url.as_deref().map(str::trim) {
        if is_http_url(url) {
            let format = url_document_format(url)?;
            return Some(DocumentSource {
                locator: ReaderLocator::url(url),
                path: None,
                url: Some(url.to_owned()),
                format,
                format_label: None,
                live_only: false,
            });
        }
        if let Some(path) = file_url_path(url) {
            let format = DocumentFormat::from_path(&path)?;
            return Some(file_source(path, format));
        }
    }
    // An unsaved document has no path or URL. The provider's syntactic app check is the only
    // way the reader can know the focused app is an editor with a live document; its state then
    // supplies the display name, never a fabricated path.
    let format = provider?.live_format(context)?;
    Some(DocumentSource {
        locator: ReaderLocator::unsaved("untitled"),
        path: None,
        url: None,
        format,
        format_label: None,
        live_only: true,
    })
}

fn file_source(path: PathBuf, format: DocumentFormat) -> DocumentSource {
    let locator = ReaderLocator::file(path.to_string_lossy().into_owned());
    DocumentSource {
        locator,
        path: Some(path),
        url: None,
        format,
        format_label: None,
        live_only: false,
    }
}

/// Whether a provider's state describes the document the context named. A provider that cannot
/// prove identity must not have its position merged into another file's report.
fn state_matches_source(source: &DocumentSource, state: &DocumentLiveState) -> bool {
    match (&source.path, &source.url) {
        (Some(context), _) => match &state.path {
            Some(live) => same_document_path(context, live),
            // A file source whose app reports no path is a different document when the app
            // says it is unsaved or reports a web location; a provider that simply does not
            // report identity keeps the state it read.
            None => !state.unsaved && state.url.is_none(),
        },
        // A URL source accepts only the same URL or an identity-less state; a local path or
        // another URL belongs to a different document.
        (None, Some(context)) => match (&state.url, &state.path) {
            (Some(live), _) => same_url(context, live),
            (None, Some(_)) => false,
            (None, None) => !state.unsaved,
        },
        // A live-only source has no identity of its own to compare.
        (None, None) => true,
    }
}

fn same_url(left: &str, right: &str) -> bool {
    left.trim_end_matches('/') == right.trim_end_matches('/')
}

fn same_document_path(left: &Path, right: &Path) -> bool {
    // Windows paths are case-insensitive and accept either separator; other hosts compare the
    // paths as they are.
    #[cfg(windows)]
    {
        let left = left.to_string_lossy().replace('/', "\\");
        let right = right.to_string_lossy().replace('/', "\\");
        left.eq_ignore_ascii_case(&right)
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

fn url_document_format(url: &str) -> Option<DocumentFormat> {
    [
        ("txt", DocumentFormat::Text),
        ("text", DocumentFormat::Text),
        ("md", DocumentFormat::Markdown),
        ("markdown", DocumentFormat::Markdown),
        ("docx", DocumentFormat::Docx),
        ("xlsx", DocumentFormat::Xlsx),
        ("pptx", DocumentFormat::Pptx),
    ]
    .into_iter()
    .find(|(extension, _)| url_ends_with_extension(url, extension))
    .map(|(_, format)| format)
}

fn url_extension(url: &str) -> Option<String> {
    let path = url.trim().split(['?', '#']).next().unwrap_or(url);
    let name = path.rsplit('/').next()?;
    let (_, extension) = name.rsplit_once('.')?;
    (!extension.is_empty()
        && extension.len() <= 12
        && extension
            .chars()
            .all(|character| character.is_ascii_alphanumeric()))
    .then(|| extension.to_ascii_lowercase())
}

fn with_live_position(mut report: ReaderReport, position: &DocumentPosition) -> ReaderReport {
    if let Some(page) = position.page {
        report = report.position("page", page.to_string());
    }
    if let Some(pages) = position.pages {
        report = report.position("pages", pages.to_string());
    }
    if let Some(sheet) = &position.sheet {
        report = report.position("sheet", sheet.clone());
    }
    if let Some(sheets) = position.sheets {
        report = report.position("sheets", sheets.to_string());
    }
    if let Some(slide) = position.slide {
        report = report.position("slide", slide.to_string());
    }
    if let Some(slides) = position.slides {
        report = report.position("slides", slides.to_string());
    }
    if let Some(line) = position.line {
        report = report.position("line", line.to_string());
    }
    if let Some(column) = position.column {
        report = report.position("column", column.to_string());
    }
    if let Some(line_text) = &position.line_text
        && !line_text.is_empty()
    {
        report = report.position("line_text", line_text.clone());
    }
    if let Some(selection) = &position.selection {
        report = report.position("selection", selection.clone());
    }
    if let Some(used_range) = &position.used_range {
        report = report.position("used_range", used_range.clone());
    }
    if let Some(source) = &position.source {
        report = report.position("position_source", source.clone());
    }
    report
}

fn with_outline(mut report: ReaderReport, outline: Outline) -> ReaderReport {
    if outline.entries.is_empty() {
        return report;
    }
    report = report.position("outline_entries", outline.entries.len().to_string());
    let mut rendered = 0usize;
    let mut truncated = outline.truncated;
    for (index, heading) in outline.entries.iter().enumerate() {
        let value = format!("h{} {}", heading.level, heading.title);
        let cost = value.chars().count();
        if rendered.saturating_add(cost) > MAX_OUTLINE_FIELD_CHARS {
            truncated = true;
            break;
        }
        rendered += cost;
        report = report.position(format!("outline.{}", index + 1), value);
    }
    if truncated {
        report = report
            .position("outline_truncated", "true")
            .issue(Issue::new(
                IssueKind::Downgraded,
                format!(
                    "the outline was cut to at most {DOCUMENT_OUTLINE_ENTRIES} entries and \
                     {MAX_OUTLINE_FIELD_CHARS} characters"
                ),
            ));
    }
    report
}

fn live_position_unknown_note() -> Issue {
    Issue::new(
        IssueKind::Downgraded,
        "the live document position is unknown; the saved file was read",
    )
}

/// A live-only read has no saved file, so the file-only wording would be false.
fn live_only_position_unknown_note() -> Issue {
    Issue::new(
        IssueKind::Downgraded,
        "the live document position is unknown; no document content was read",
    )
}

fn cancelled(started: Instant) -> ReaderFailure {
    ReaderFailure::spent(
        Issue::new(IssueKind::Cancelled, "the document read was cancelled"),
        spent(started),
    )
}

fn over_budget(started: Instant) -> ReaderFailure {
    ReaderFailure::spent(
        Issue::new(
            IssueKind::OverBudget,
            "document_reader reached its deadline before the document could be located",
        ),
        spent(started),
    )
}

fn over_budget_note() -> Issue {
    Issue::new(
        IssueKind::OverBudget,
        "document_reader reached its deadline; the locator and whatever was read before it are \
         returned",
    )
}

fn out_of_time(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

fn spent(started: Instant) -> Budget {
    Budget {
        time: Some(started.elapsed()),
        ..Budget::default()
    }
}

fn read_bounded(file: &mut std::fs::File, max: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Open a candidate document for reading. On Unix the open is non-blocking so a FIFO swapped in
/// after the pre-open metadata check returns immediately; the handle metadata check then refuses
/// it. `O_NONBLOCK` does not change reads from a regular file, the only kind that is ever read.
#[cfg(unix)]
fn open_document(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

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
fn open_document(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::File::open(path)
}

// --- Text and Markdown -----------------------------------------------------------------------

/// The most document characters the reader keeps while it counts; the inline window is smaller.
const MAX_COUNTED_CONTENT_CHARS: usize = 1024 * 1024;

/// The largest outline value total rendered into the block.
const MAX_OUTLINE_FIELD_CHARS: usize = 8 * 1024;

/// The largest one heading title kept.
const MAX_OUTLINE_TITLE_CHARS: usize = 120;

/// The largest heading source line considered.
const MAX_HEADING_LINE_CHARS: usize = 8 * 1024;

/// The largest one spreadsheet cell value kept.
const MAX_CELL_CHARS: usize = 200;

/// The largest one sheet name or dimension kept.
const MAX_SHEET_CHARS: usize = 256;

/// The largest one document title or author kept; the report's own cap is smaller.
const MAX_METADATA_CHARS: usize = 1024;

/// The most shared strings parsed from a workbook.
const MAX_SHARED_STRINGS: usize = 200_000;

/// The most relationships parsed from one part's relationship file.
const MAX_RELATIONSHIPS: usize = 10_000;

/// The largest relationship target kept.
const MAX_RELATIONSHIP_TARGET_CHARS: usize = 512;

/// The most slides one presentation may list and the reader will read.
const MAX_DOCUMENT_SLIDES: usize = 10_000;

/// What one format scan collected.
#[derive(Default)]
struct DocumentScan {
    /// The retained text, already capped at [`MAX_COUNTED_CONTENT_CHARS`].
    content: String,
    /// The number of characters retained or counted.
    content_total: usize,
    /// Whether more text existed than the reader counted.
    content_lower_bound: bool,
    outline: Outline,
    title: Option<String>,
    author: Option<String>,
    positions: Vec<(String, String)>,
    notes: Vec<Issue>,
    paragraphs: Option<usize>,
}

#[derive(Default)]
struct Outline {
    entries: Vec<DocumentHeading>,
    truncated: bool,
}

impl Outline {
    fn push(&mut self, level: u8, title: &str) -> bool {
        if self.entries.len() >= DOCUMENT_OUTLINE_ENTRIES {
            self.truncated = true;
            return false;
        }
        if title.chars().count() > MAX_OUTLINE_TITLE_CHARS {
            self.truncated = true;
        }
        self.entries.push(DocumentHeading {
            level,
            title: common::one_line(title, MAX_OUTLINE_TITLE_CHARS),
        });
        true
    }
}

struct DecodedText {
    text: String,
    encoding: String,
}

fn decode_text(bytes: &[u8]) -> DecodedText {
    if let Some((encoding, bom_len)) = encoding_rs::Encoding::for_bom(bytes) {
        let (text, _, _) = encoding.decode(&bytes[bom_len..]);
        return DecodedText {
            text: text.into_owned(),
            encoding: encoding.name().to_ascii_lowercase(),
        };
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => DecodedText {
            text: text.to_owned(),
            encoding: "utf-8".into(),
        },
        Err(_) => {
            let (text, _, _) = encoding_rs::WINDOWS_1252.decode(bytes);
            DecodedText {
                text: text.into_owned(),
                encoding: "windows-1252".into(),
            }
        }
    }
}

fn line_count(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let newlines = text.bytes().filter(|byte| *byte == b'\n').count();
    newlines + usize::from(!text.ends_with('\n'))
}

fn scan_text(
    bytes: &[u8],
    format: DocumentFormat,
    deadline: Option<Instant>,
    cancel: &Cancel,
) -> Result<DocumentScan, Issue> {
    check_text_budget(deadline, cancel)?;
    let decoded = decode_text(bytes);
    check_text_budget(deadline, cancel)?;
    let full_chars = decoded.text.chars().count();
    let mut content = String::with_capacity(full_chars.min(MAX_COUNTED_CONTENT_CHARS));
    for (index, character) in decoded
        .text
        .chars()
        .take(MAX_COUNTED_CONTENT_CHARS)
        .enumerate()
    {
        if index % 16_384 == 0 {
            check_text_budget(deadline, cancel)?;
        }
        content.push(character);
    }
    let mut scan = DocumentScan {
        content,
        content_total: full_chars.min(MAX_COUNTED_CONTENT_CHARS),
        content_lower_bound: full_chars > MAX_COUNTED_CONTENT_CHARS,
        ..DocumentScan::default()
    };
    scan.positions
        .push(("line_count".into(), line_count(&decoded.text).to_string()));
    scan.positions.push(("encoding".into(), decoded.encoding));
    if format == DocumentFormat::Markdown {
        scan.outline = markdown_outline(&decoded.text, deadline, cancel)?;
        scan.title = scan
            .outline
            .entries
            .iter()
            .find(|heading| heading.level == 1)
            .map(|heading| heading.title.clone());
    }
    Ok(scan)
}

fn check_text_budget(deadline: Option<Instant>, cancel: &Cancel) -> Result<(), Issue> {
    if cancel.is_cancelled() {
        return Err(Issue::new(IssueKind::Cancelled, "the read was cancelled"));
    }
    if out_of_time(deadline) {
        return Err(Issue::new(
            IssueKind::OverBudget,
            "the document reader reached its deadline while reading the text",
        ));
    }
    Ok(())
}

/// Cancellation and an exhausted deadline end the read; every other failure of an optional
/// part is a note, so one malformed notes/relationship/shared-strings part does not discard the
/// content that was already read.
fn is_terminal(issue: &Issue) -> bool {
    matches!(issue.kind, IssueKind::Cancelled | IssueKind::OverBudget)
}

fn tolerate<T>(result: Result<T, Issue>, notes: &mut Vec<Issue>, fallback: T) -> Result<T, Issue> {
    match result {
        Ok(value) => Ok(value),
        Err(issue) if is_terminal(&issue) => Err(issue),
        Err(issue) => {
            notes.push(Issue::new(IssueKind::Downgraded, issue.message));
            Ok(fallback)
        }
    }
}

/// ATX headings (`# …`) and setext headings (a line underlined by `===` or `---`), capped at
/// [`DOCUMENT_OUTLINE_ENTRIES`]. Fenced code blocks are skipped, a `#` run with no following
/// whitespace is a tag, not a heading, and only a whitespace-preceded closing sequence is
/// removed. A line longer than the heading cap is not treated as a heading.
fn markdown_outline(
    text: &str,
    deadline: Option<Instant>,
    cancel: &Cancel,
) -> Result<Outline, Issue> {
    let mut outline = Outline::default();
    let mut fence: Option<&str> = None;
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        check_text_budget(deadline, cancel)?;
        if line.len() > MAX_HEADING_LINE_CHARS {
            continue;
        }
        let trimmed = line.trim_start();
        if let Some(open) = fence {
            if trimmed.starts_with(open) {
                fence = None;
            }
            continue;
        }
        if let Some(open) = fence_marker(trimmed) {
            fence = Some(open);
            continue;
        }
        if let Some((level, title)) = atx_heading(trimmed) {
            outline.push(level, title);
        } else if setext_level(trimmed).is_none()
            && let Some(next) = lines.peek()
            && fence_marker(next.trim_start()).is_none()
            && let Some(level) = setext_level(next)
            && !trimmed.trim().is_empty()
        {
            outline.push(level, trimmed.trim());
        }
    }
    Ok(outline)
}

/// A code-fence opening line (` ``` ` or `~~~`, at least three), returned as the marker that
/// closes it.
fn fence_marker(line: &str) -> Option<&'static str> {
    if line.starts_with("```") {
        Some("```")
    } else if line.starts_with("~~~") {
        Some("~~~")
    } else {
        None
    }
}

fn atx_heading(line: &str) -> Option<(u8, &str)> {
    let level = line.bytes().take_while(|byte| *byte == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &line[level..];
    if !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }
    let mut title = rest.trim_end();
    let closing = title.len() - title.trim_end_matches('#').len();
    if closing > 0 {
        let before = &title[..title.len() - closing];
        if before.trim_end().is_empty() || before.ends_with([' ', '\t']) {
            title = before.trim_end();
        }
    }
    let title = title.trim_start();
    (!title.is_empty()).then_some((level as u8, title))
}

fn setext_level(line: &str) -> Option<u8> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let first = trimmed.as_bytes()[0];
    if (first == b'=' || first == b'-') && trimmed.as_bytes().iter().all(|byte| *byte == first) {
        Some(if first == b'=' { 1 } else { 2 })
    } else {
        None
    }
}

/// A Word heading depth from a style id or name: `Heading 2`, `heading3`, or the numeric style
/// ids non-English Word/WPS saves (`2`).
fn heading_level(style: &str) -> Option<u8> {
    let lower = style.trim().to_ascii_lowercase();
    let digits = lower
        .strip_prefix("heading")
        .map(str::trim)
        .filter(|rest| !rest.is_empty())
        .unwrap_or(&lower);
    if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
        digits
            .parse::<u8>()
            .ok()
            .filter(|level| (1..=9).contains(level))
    } else {
        None
    }
}

// --- OOXML packages --------------------------------------------------------------------------

fn scan_package(
    bytes: &[u8],
    format: DocumentFormat,
    deadline: Option<Instant>,
    cancel: &Cancel,
) -> Result<DocumentScan, Issue> {
    let package = Package::parse(bytes)?;
    let mut budget = MAX_DECOMPRESSED_BYTES;
    let mut scan = match format {
        DocumentFormat::Docx => scan_docx(&package, deadline, cancel, &mut budget)?,
        DocumentFormat::Xlsx => scan_xlsx(&package, deadline, cancel, &mut budget)?,
        DocumentFormat::Pptx => scan_pptx(&package, deadline, cancel, &mut budget)?,
        DocumentFormat::Text | DocumentFormat::Markdown => {
            return Err(Issue::new(
                IssueKind::Unsupported,
                "the document format is not a package",
            ));
        }
    };
    let (title, author, note) = core_metadata(&package, deadline, cancel, &mut budget);
    scan.title = title;
    scan.author = author;
    if let Some(note) = note {
        if matches!(note.kind, IssueKind::Cancelled | IssueKind::OverBudget) {
            return Err(note);
        }
        scan.notes.push(note);
    }
    if package.has("word/vbaProject.bin")
        || package.has("xl/vbaProject.bin")
        || package.has("ppt/vbaProject.bin")
    {
        scan.notes.push(Issue::new(
            IssueKind::Downgraded,
            "the package contains macros; they were not run and their code was not read",
        ));
    }
    Ok(scan)
}

fn append_counted(content: &mut String, total: &mut usize, text: &str) -> bool {
    if *total >= MAX_COUNTED_CONTENT_CHARS {
        return !text.is_empty();
    }
    let room = MAX_COUNTED_CONTENT_CHARS - *total;
    let mut remaining = text.chars();
    for _ in 0..room {
        let Some(character) = remaining.next() else {
            return false;
        };
        content.push(character);
        *total += 1;
    }
    remaining.next().is_some()
}

fn read_part(
    package: &Package,
    name: &str,
    deadline: Option<Instant>,
    cancel: &Cancel,
    budget: &mut usize,
) -> Result<Option<Vec<u8>>, Issue> {
    package.read(name, deadline, cancel, budget)
}

fn scan_docx(
    package: &Package,
    deadline: Option<Instant>,
    cancel: &Cancel,
    budget: &mut usize,
) -> Result<DocumentScan, Issue> {
    let Some(bytes) = read_part(package, "word/document.xml", deadline, cancel, budget)? else {
        return Err(Issue::new(
            IssueKind::Failed,
            "the package has no word/document.xml; it is not a Word document",
        ));
    };
    let mut scan = DocumentScan::default();
    let mut reader = XmlReader::from_reader(bytes.as_slice());
    reader.config_mut().trim_text(false);
    let mut in_text = 0i32;
    let mut in_paragraph = 0i32;
    let mut level: Option<u8> = None;
    let mut heading = String::new();
    let mut paragraphs = 0usize;
    loop {
        if cancel.is_cancelled() {
            return Err(Issue::new(IssueKind::Cancelled, "the read was cancelled"));
        }
        if out_of_time(deadline) {
            return Err(Issue::new(
                IssueKind::OverBudget,
                "the document reader reached its deadline while parsing Word text",
            ));
        }
        let event = reader.read_event().map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("the Word document XML could not be parsed: {error}"),
            )
        })?;
        match event {
            Event::Start(element) => match local_name(element.name().as_ref()) {
                b"p" => {
                    in_paragraph += 1;
                    level = None;
                    heading.clear();
                }
                b"t" => in_text += 1,
                b"pStyle" => {
                    if let Some(style) = attr_local(&element, &reader, b"val") {
                        level = heading_level(&style);
                    }
                }
                b"outlineLvl" => {
                    if let Some(value) = attr_local(&element, &reader, b"val")
                        && let Ok(value) = value.parse::<u8>()
                    {
                        // 0–8 are heading levels 1–9; 9 is body text and ends the heading.
                        level = (value <= 8).then_some(value + 1);
                    }
                }
                _ => {}
            },
            Event::Empty(element) => match local_name(element.name().as_ref()) {
                b"p" => {
                    append_counted(&mut scan.content, &mut scan.content_total, "\n");
                    paragraphs += 1;
                }
                b"pStyle" => {
                    if let Some(style) = attr_local(&element, &reader, b"val") {
                        level = heading_level(&style);
                    }
                }
                b"outlineLvl" => {
                    if let Some(value) = attr_local(&element, &reader, b"val")
                        && let Ok(value) = value.parse::<u8>()
                    {
                        // 0–8 are heading levels 1–9; 9 is body text and ends the heading.
                        level = (value <= 8).then_some(value + 1);
                    }
                }
                b"tab" if in_paragraph > 0 => {
                    append_counted(&mut scan.content, &mut scan.content_total, "\t");
                    push_heading(&mut heading, "\t");
                }
                b"br" if in_paragraph > 0 => {
                    append_counted(&mut scan.content, &mut scan.content_total, "\n");
                }
                _ => {}
            },
            Event::End(element) => match local_name(element.name().as_ref()) {
                b"t" => in_text = in_text.saturating_sub(1),
                b"p" => {
                    in_paragraph = in_paragraph.saturating_sub(1);
                    if let Some(level) = level.take()
                        && !heading.trim().is_empty()
                    {
                        scan.outline.push(level, &heading);
                    }
                    append_counted(&mut scan.content, &mut scan.content_total, "\n");
                    paragraphs += 1;
                }
                _ => {}
            },
            Event::Text(text) => {
                if in_text > 0
                    && let Some(value) = event_text(&text)
                {
                    append_counted(&mut scan.content, &mut scan.content_total, &value);
                    push_heading(&mut heading, &value);
                }
            }
            Event::CData(text) => {
                if in_text > 0
                    && let Some(value) = event_cdata(&text)
                {
                    append_counted(&mut scan.content, &mut scan.content_total, &value);
                    push_heading(&mut heading, &value);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if scan.content_total >= MAX_COUNTED_CONTENT_CHARS {
        scan.content_lower_bound = true;
    }
    scan.paragraphs = Some(paragraphs);
    Ok(scan)
}

fn push_heading(heading: &mut String, text: &str) {
    let room = MAX_OUTLINE_TITLE_CHARS.saturating_sub(heading.chars().count());
    if room == 0 {
        return;
    }
    heading.extend(text.chars().take(room));
}

fn scan_xlsx(
    package: &Package,
    deadline: Option<Instant>,
    cancel: &Cancel,
    budget: &mut usize,
) -> Result<DocumentScan, Issue> {
    let Some(workbook) = read_part(package, "xl/workbook.xml", deadline, cancel, budget)? else {
        return Err(Issue::new(
            IssueKind::Failed,
            "the package has no xl/workbook.xml; it is not an Excel workbook",
        ));
    };
    let mut optional_notes: Vec<Issue> = Vec::new();
    let relationships = tolerate(
        relationships(package, "xl/workbook.xml", deadline, cancel, budget),
        &mut optional_notes,
        HashMap::new(),
    )?;
    let mut sheets: Vec<WorkbookSheet> = Vec::new();
    let mut sheet_total = 0usize;
    let mut reader = XmlReader::from_reader(workbook.as_slice());
    reader.config_mut().trim_text(false);
    loop {
        check_text_budget(deadline, cancel)?;
        let event = reader.read_event().map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("the workbook XML could not be parsed: {error}"),
            )
        })?;
        match event {
            Event::Start(element) | Event::Empty(element) => {
                if local_name(element.name().as_ref()) == b"sheet" {
                    sheet_total += 1;
                    if sheets.len() >= DOCUMENT_SHEETS {
                        continue;
                    }
                    let name = attr_local(&element, &reader, b"name")
                        .map(|name| common::one_line(&name, MAX_SHEET_CHARS))
                        .unwrap_or_default();
                    let hidden = attr_local(&element, &reader, b"state").is_some_and(|state| {
                        state.eq_ignore_ascii_case("hidden")
                            || state.eq_ignore_ascii_case("veryHidden")
                    });
                    let relation = attr_relationship_id(&element, &reader);
                    sheets.push(WorkbookSheet {
                        name,
                        hidden,
                        relation,
                    });
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if sheet_total == 0 {
        return Err(Issue::new(
            IssueKind::Failed,
            "the workbook lists no sheets",
        ));
    }
    let shared = if package.has("xl/sharedStrings.xml") {
        match read_part(package, "xl/sharedStrings.xml", deadline, cancel, budget)? {
            Some(bytes) => tolerate(
                parse_shared_strings(&bytes, deadline, cancel),
                &mut optional_notes,
                Vec::new(),
            )?,
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let mut scan = DocumentScan {
        notes: optional_notes,
        ..DocumentScan::default()
    };
    scan.positions
        .push(("sheet_count".into(), sheet_total.to_string()));
    if sheet_total > DOCUMENT_SHEETS {
        scan.notes.push(Issue::new(
            IssueKind::Downgraded,
            format!(
                "the workbook has more than {DOCUMENT_SHEETS} sheets; only the first ones are \
                 reported"
            ),
        ));
        scan.positions
            .push(("sheet_truncated".into(), "true".into()));
    }
    let mut formula_seen = false;
    let mut unreadable_sheets = 0usize;
    for (index, sheet) in sheets.iter().take(DOCUMENT_SHEETS).enumerate() {
        let number = index + 1;
        if !sheet.name.is_empty() {
            scan.positions
                .push((format!("sheet.{number}.name"), sheet.name.clone()));
        }
        if sheet.hidden {
            scan.positions
                .push((format!("sheet.{number}.hidden"), "true".into()));
        }
        if cancel.is_cancelled() {
            return Err(Issue::new(IssueKind::Cancelled, "the read was cancelled"));
        }
        let part = sheet_part(sheet, &relationships, number);
        if !part.starts_with("xl/") || !part.ends_with(".xml") {
            unreadable_sheets += 1;
            continue;
        }
        let Some(bytes) = read_part(package, &part, deadline, cancel, budget)? else {
            unreadable_sheets += 1;
            continue;
        };
        let sheet_scan = scan_sheet(
            &bytes,
            number <= DOCUMENT_PREVIEW_SHEETS,
            &shared,
            deadline,
            cancel,
        )?;
        formula_seen |= sheet_scan.formula_seen;
        if let Some(dimension) = &sheet_scan.dimension {
            scan.positions
                .push((format!("sheet.{number}.dimension"), dimension.clone()));
        }
        if sheet_scan.preview_truncated {
            scan.positions
                .push((format!("sheet.{number}.preview_truncated"), "true".into()));
        }
        if !sheet_scan.preview.is_empty() {
            append_counted(&mut scan.content, &mut scan.content_total, "== ");
            append_counted(&mut scan.content, &mut scan.content_total, &sheet.name);
            if let Some(dimension) = &sheet_scan.dimension {
                append_counted(&mut scan.content, &mut scan.content_total, " (");
                append_counted(&mut scan.content, &mut scan.content_total, dimension);
                append_counted(&mut scan.content, &mut scan.content_total, ")");
            }
            append_counted(&mut scan.content, &mut scan.content_total, " ==\n");
            append_counted(
                &mut scan.content,
                &mut scan.content_total,
                &sheet_scan.preview,
            );
            append_counted(&mut scan.content, &mut scan.content_total, "\n");
        }
    }
    if unreadable_sheets > 0 {
        scan.notes.push(Issue::new(
            IssueKind::Downgraded,
            format!("worksheet parts missing or outside xl/ were not read: {unreadable_sheets}"),
        ));
    }
    if formula_seen {
        scan.notes.push(Issue::new(
            IssueKind::Downgraded,
            "the workbook contains formulas; they were not evaluated; only cached values \
             are shown",
        ));
    }
    if scan.content_total >= MAX_COUNTED_CONTENT_CHARS {
        scan.content_lower_bound = true;
    }
    Ok(scan)
}

struct WorkbookSheet {
    name: String,
    hidden: bool,
    relation: Option<String>,
}

fn sheet_part(
    sheet: &WorkbookSheet,
    relationships: &HashMap<String, String>,
    number: usize,
) -> String {
    if let Some(relation) = &sheet.relation
        && let Some(part) = relationships.get(relation)
    {
        return part.clone();
    }
    // A workbook without a usable relationship file still follows the conventional layout.
    format!("xl/worksheets/sheet{number}.xml")
}

#[derive(Default)]
struct SheetScan {
    dimension: Option<String>,
    preview: String,
    preview_truncated: bool,
    formula_seen: bool,
}

fn scan_sheet(
    bytes: &[u8],
    preview: bool,
    shared: &[String],
    deadline: Option<Instant>,
    cancel: &Cancel,
) -> Result<SheetScan, Issue> {
    let mut scan = SheetScan::default();
    let mut reader = XmlReader::from_reader(bytes);
    reader.config_mut().trim_text(false);
    let mut cells: HashMap<(u32, u32), String> = HashMap::new();
    let mut row = 0u32;
    let mut column = 0u32;
    let mut cell_type: Option<String> = None;
    let mut in_value = 0i32;
    let mut in_text = 0i32;
    let mut value = String::new();
    let mut max_row = 0u32;
    let mut max_column = 0u32;
    loop {
        check_text_budget(deadline, cancel)?;
        let event = reader.read_event().map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("a worksheet XML could not be parsed: {error}"),
            )
        })?;
        match event {
            Event::Start(element) => match local_name(element.name().as_ref()) {
                b"dimension" => {
                    scan.dimension = attr_local(&element, &reader, b"ref")
                        .map(|value| common::one_line(&value, MAX_SHEET_CHARS));
                }
                b"c" => {
                    let reference = attr_local(&element, &reader, b"r");
                    if let Some((cell_row, cell_column)) =
                        reference.as_deref().and_then(parse_cell_ref)
                    {
                        row = cell_row;
                        column = cell_column;
                        max_row = max_row.max(row);
                        max_column = max_column.max(column);
                    }
                    cell_type = attr_local(&element, &reader, b"t");
                    value.clear();
                }
                b"v" => in_value += 1,
                b"t" => in_text += 1,
                b"f" => scan.formula_seen = true,
                _ => {}
            },
            Event::Empty(element) => match local_name(element.name().as_ref()) {
                b"dimension" => {
                    scan.dimension = attr_local(&element, &reader, b"ref")
                        .map(|value| common::one_line(&value, MAX_SHEET_CHARS));
                }
                b"f" => scan.formula_seen = true,
                _ => {}
            },
            Event::End(element) => match local_name(element.name().as_ref()) {
                b"v" => in_value = in_value.saturating_sub(1),
                b"t" => in_text = in_text.saturating_sub(1),
                b"c" if preview => {
                    if row == 0
                        || column == 0
                        || row as usize > DOCUMENT_PREVIEW_ROWS
                        || column as usize > DOCUMENT_PREVIEW_COLUMNS
                    {
                        scan.preview_truncated = true;
                    } else {
                        let text = match cell_type.as_deref() {
                            Some("b") => match value.trim() {
                                "0" => "FALSE".into(),
                                "1" => "TRUE".into(),
                                other => other.into(),
                            },
                            Some("s") => value
                                .trim()
                                .parse::<usize>()
                                .ok()
                                .and_then(|index| shared.get(index))
                                .cloned()
                                .unwrap_or_default(),
                            _ => value.clone(),
                        };
                        cells.insert((row, column), common::one_line(&text, MAX_CELL_CHARS));
                    }
                }
                _ => {}
            },
            Event::Text(text) => {
                if (in_value > 0 || in_text > 0)
                    && let Some(text) = event_text(&text)
                {
                    value.push_str(&text);
                }
            }
            Event::CData(text) => {
                if (in_value > 0 || in_text > 0)
                    && let Some(text) = event_cdata(&text)
                {
                    value.push_str(&text);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !preview || cells.is_empty() {
        return Ok(scan);
    }
    let mut preview_lines = String::new();
    for row in 1..=max_row.min(DOCUMENT_PREVIEW_ROWS as u32) {
        let mut line = String::new();
        let mut any = false;
        for column in 1..=max_column.min(DOCUMENT_PREVIEW_COLUMNS as u32) {
            if column > 1 {
                line.push_str(" | ");
            }
            if let Some(value) = cells.get(&(row, column)) {
                line.push_str(value);
                any = true;
            }
        }
        if any {
            preview_lines.push_str(&format!("{row} | {line}\n"));
        }
    }
    scan.preview = preview_lines;
    Ok(scan)
}

fn parse_cell_ref(reference: &str) -> Option<(u32, u32)> {
    let mut column = 0u32;
    let mut row = 0u32;
    let mut seen_column = false;
    let mut seen_row = false;
    for character in reference.chars() {
        if character.is_ascii_alphabetic() {
            if seen_row {
                return None;
            }
            seen_column = true;
            column = column
                .checked_mul(26)?
                .checked_add(u32::from(character.to_ascii_uppercase()) - u32::from('A') + 1)?;
            if column > 16_384 {
                return None;
            }
        } else if character.is_ascii_digit() {
            if !seen_column {
                return None;
            }
            seen_row = true;
            row = row.checked_mul(10)?.checked_add(character.to_digit(10)?)?;
            if row > 1_048_576 {
                return None;
            }
        } else {
            return None;
        }
    }
    (seen_column && row > 0).then_some((row, column))
}

fn parse_shared_strings(
    bytes: &[u8],
    deadline: Option<Instant>,
    cancel: &Cancel,
) -> Result<Vec<String>, Issue> {
    let mut strings = Vec::new();
    let mut reader = XmlReader::from_reader(bytes);
    reader.config_mut().trim_text(false);
    let mut in_string = 0i32;
    let mut in_text = 0i32;
    let mut current = String::new();
    loop {
        check_text_budget(deadline, cancel)?;
        let event = reader.read_event().map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("shared strings could not be parsed: {error}"),
            )
        })?;
        match event {
            Event::Start(element) => match local_name(element.name().as_ref()) {
                b"si" => {
                    in_string += 1;
                    current.clear();
                }
                b"t" => in_text += 1,
                _ => {}
            },
            Event::Empty(element) if local_name(element.name().as_ref()) == b"si" => {
                if strings.len() < MAX_SHARED_STRINGS {
                    strings.push(String::new());
                }
            }
            Event::Empty(_) => {}
            Event::End(element) => match local_name(element.name().as_ref()) {
                b"t" => in_text = in_text.saturating_sub(1),
                b"si" => {
                    in_string = in_string.saturating_sub(1);
                    if in_string == 0 && strings.len() < MAX_SHARED_STRINGS {
                        strings.push(common::one_line(&current, MAX_CELL_CHARS));
                    }
                }
                _ => {}
            },
            Event::Text(text) => {
                if in_string > 0
                    && in_text > 0
                    && let Some(text) = event_text(&text)
                    && current.chars().count() < MAX_CELL_CHARS
                {
                    current.push_str(&text);
                }
            }
            Event::CData(text) => {
                if in_string > 0
                    && in_text > 0
                    && let Some(text) = event_cdata(&text)
                    && current.chars().count() < MAX_CELL_CHARS
                {
                    current.push_str(&text);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(strings)
}

fn scan_pptx(
    package: &Package,
    deadline: Option<Instant>,
    cancel: &Cancel,
    budget: &mut usize,
) -> Result<DocumentScan, Issue> {
    let presentation = read_part(package, "ppt/presentation.xml", deadline, cancel, budget)?;
    let mut optional_notes: Vec<Issue> = Vec::new();
    let relationships = tolerate(
        relationships(package, "ppt/presentation.xml", deadline, cancel, budget),
        &mut optional_notes,
        HashMap::new(),
    )?;
    let mut slide_parts: Vec<String> = Vec::new();
    let mut slide_total = 0usize;
    if let Some(bytes) = presentation {
        let mut reader = XmlReader::from_reader(bytes.as_slice());
        reader.config_mut().trim_text(false);
        loop {
            check_text_budget(deadline, cancel)?;
            let event = reader.read_event().map_err(|error| {
                Issue::new(
                    IssueKind::Failed,
                    format!("the presentation XML could not be parsed: {error}"),
                )
            })?;
            match event {
                Event::Start(element) | Event::Empty(element)
                    if local_name(element.name().as_ref()) == b"sldId" =>
                {
                    slide_total += 1;
                    if slide_parts.len() >= MAX_DOCUMENT_SLIDES {
                        continue;
                    }
                    if let Some(relation) = attr_relationship_id(&element, &reader) {
                        if let Some(part) = relationships.get(&relation) {
                            slide_parts.push(part.clone());
                        } else {
                            slide_parts.push(String::new());
                        }
                    }
                }
                Event::Eof => break,
                _ => {}
            }
        }
    }
    if slide_parts.is_empty() {
        // Presentation order is unavailable; still count and read the conventional slide parts.
        let mut slides: Vec<(u32, String)> = package
            .names()
            .filter_map(|name| {
                let number = name
                    .strip_prefix("ppt/slides/slide")?
                    .strip_suffix(".xml")?
                    .parse::<u32>()
                    .ok()?;
                Some((number, name.to_owned()))
            })
            .collect();
        slides.sort_by_key(|(number, _)| *number);
        slide_total = slides.len();
        slide_parts = slides
            .into_iter()
            .take(MAX_DOCUMENT_SLIDES)
            .map(|(_, name)| name)
            .collect();
    }
    if slide_total == 0 {
        return Err(Issue::new(
            IssueKind::Failed,
            "the package lists no slides; it is not a PowerPoint presentation",
        ));
    }
    let mut scan = DocumentScan::default();
    scan.positions
        .push(("slide_count".into(), slide_total.to_string()));
    if slide_total > slide_parts.len() {
        scan.content_lower_bound = true;
        scan.positions
            .push(("slide_truncated".into(), "true".into()));
        scan.notes.push(Issue::new(
            IssueKind::Downgraded,
            format!(
                "the presentation has {slide_total} slides; only the first \
                 {MAX_DOCUMENT_SLIDES} were read"
            ),
        ));
    }
    let mut parsed = 0usize;
    let mut skipped = 0usize;
    let mut unreadable_notes = 0usize;
    for (index, part) in slide_parts.iter().enumerate() {
        let number = index + 1;
        if scan.content_total >= MAX_COUNTED_CONTENT_CHARS {
            scan.content_lower_bound = true;
            break;
        }
        if part.is_empty() || !part.starts_with("ppt/slides/") || !part.ends_with(".xml") {
            skipped += 1;
            continue;
        }
        check_text_budget(deadline, cancel)?;
        let Some(bytes) = read_part(package, part, deadline, cancel, budget)? else {
            skipped += 1;
            continue;
        };
        let body = match drawing_text(&bytes, deadline, cancel) {
            Ok(body) => body,
            Err(issue) if is_terminal(&issue) => return Err(issue),
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        let notes = match slide_notes(package, part, deadline, cancel, budget) {
            Ok(notes) => notes,
            Err(issue) if is_terminal(&issue) => return Err(issue),
            Err(_) => {
                unreadable_notes += 1;
                String::new()
            }
        };
        append_counted(
            &mut scan.content,
            &mut scan.content_total,
            &format!("== Slide {number} ==\n"),
        );
        if !body.trim().is_empty() {
            append_counted(&mut scan.content, &mut scan.content_total, &body);
            append_counted(&mut scan.content, &mut scan.content_total, "\n");
        }
        if !notes.trim().is_empty() {
            append_counted(&mut scan.content, &mut scan.content_total, "[Notes]\n");
            append_counted(&mut scan.content, &mut scan.content_total, &notes);
            append_counted(&mut scan.content, &mut scan.content_total, "\n");
        }
        parsed += 1;
    }
    scan.notes.extend(optional_notes);
    if skipped > 0 {
        scan.content_lower_bound = true;
        scan.notes.push(Issue::new(
            IssueKind::Downgraded,
            format!("slide parts that were missing or unreadable were skipped: {skipped}"),
        ));
    }
    if unreadable_notes > 0 {
        scan.notes.push(Issue::new(
            IssueKind::Downgraded,
            format!(
                "speaker-note parts that could not be read: {unreadable_notes}; slide text was \
                 still read"
            ),
        ));
    }
    if parsed < slide_parts.len() {
        scan.content_lower_bound = true;
    }
    scan.positions
        .push(("slides_read".into(), parsed.to_string()));
    Ok(scan)
}

/// Collect DrawingML paragraph text: text runs and line breaks, one line per paragraph.
fn drawing_text(bytes: &[u8], deadline: Option<Instant>, cancel: &Cancel) -> Result<String, Issue> {
    let mut scanner = DrawingText::default();
    let mut reader = XmlReader::from_reader(bytes);
    reader.config_mut().trim_text(false);
    let mut in_text = 0i32;
    let mut in_paragraph = 0i32;
    loop {
        check_text_budget(deadline, cancel)?;
        let event = reader.read_event().map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("the slide XML could not be parsed: {error}"),
            )
        })?;
        match event {
            Event::Start(element) => match local_name(element.name().as_ref()) {
                b"p" => in_paragraph += 1,
                b"t" => in_text += 1,
                _ => {}
            },
            Event::Empty(element) => match local_name(element.name().as_ref()) {
                b"p" => scanner.push('\n'),
                b"br" if in_paragraph > 0 => scanner.push('\n'),
                _ => {}
            },
            Event::End(element) => match local_name(element.name().as_ref()) {
                b"t" => in_text = in_text.saturating_sub(1),
                b"p" => {
                    in_paragraph = in_paragraph.saturating_sub(1);
                    scanner.push('\n');
                }
                _ => {}
            },
            Event::Text(text) => {
                if in_text > 0
                    && let Some(text) = event_text(&text)
                {
                    scanner.push_str(&text);
                }
            }
            Event::CData(text) => {
                if in_text > 0
                    && let Some(text) = event_cdata(&text)
                {
                    scanner.push_str(&text);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(scanner.finish())
}

#[derive(Default)]
struct DrawingText {
    text: String,
    chars: usize,
}

impl DrawingText {
    fn push(&mut self, character: char) {
        if self.chars < MAX_COUNTED_CONTENT_CHARS {
            self.text.push(character);
            self.chars += 1;
        }
    }

    fn push_str(&mut self, value: &str) {
        for character in value.chars() {
            self.push(character);
        }
    }

    fn finish(self) -> String {
        self.text
    }
}

fn slide_notes(
    package: &Package,
    slide_part: &str,
    deadline: Option<Instant>,
    cancel: &Cancel,
    budget: &mut usize,
) -> Result<String, Issue> {
    let relationships = relationships(package, slide_part, deadline, cancel, budget)?;
    let Some(note_part) = relationships
        .values()
        .find(|part| part.starts_with("ppt/notesSlides/") && part.ends_with(".xml"))
    else {
        return Ok(String::new());
    };
    let Some(bytes) = read_part(package, note_part, deadline, cancel, budget)? else {
        return Ok(String::new());
    };
    drawing_text(&bytes, deadline, cancel)
}

// --- XML helpers -----------------------------------------------------------------------------

fn local_name(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|byte| *byte == b':') {
        Some(index) => &name[index + 1..],
        None => name,
    }
}

fn event_text(event: &quick_xml::events::BytesText<'_>) -> Option<String> {
    decode_event(event.decode().ok()?)
}

fn event_cdata(event: &quick_xml::events::BytesCData<'_>) -> Option<String> {
    decode_event(event.decode().ok()?)
}

fn decode_event(decoded: std::borrow::Cow<'_, str>) -> Option<String> {
    match quick_xml::escape::unescape(&decoded) {
        Ok(text) => Some(text.into_owned()),
        Err(_) => Some(decoded.into_owned()),
    }
}

fn attr_local(element: &BytesStart<'_>, reader: &XmlReader<&[u8]>, key: &[u8]) -> Option<String> {
    element
        .attributes()
        .flatten()
        .find(|attribute| local_name(attribute.key.as_ref()) == key)
        .and_then(|attribute| {
            attribute
                .decode_and_unescape_value(reader.decoder())
                .ok()
                .map(|value| value.into_owned())
        })
}

/// The `r:id` attribute. Its local name is also `id` (sldId carries both `id` and `r:id`), so a
/// prefixed attribute is required; `ends_with(":id")` accepts the standard `r:id` without a
/// length floor and still rejects the bare `id`.
fn attr_relationship_id(element: &BytesStart<'_>, reader: &XmlReader<&[u8]>) -> Option<String> {
    element
        .attributes()
        .flatten()
        .find(|attribute| attribute.key.as_ref().ends_with(b":id"))
        .and_then(|attribute| {
            attribute
                .decode_and_unescape_value(reader.decoder())
                .ok()
                .map(|value| value.into_owned())
        })
}

/// Read one part's relationships (`<part dir>/_rels/<file>.rels`) into `rId → package part`.
/// External targets and targets that leave the package are skipped, never resolved.
fn relationships(
    package: &Package,
    part: &str,
    deadline: Option<Instant>,
    cancel: &Cancel,
    budget: &mut usize,
) -> Result<HashMap<String, String>, Issue> {
    let Some(rels_part) = relationships_part(part) else {
        return Ok(HashMap::new());
    };
    let Some(bytes) = read_part(package, &rels_part, deadline, cancel, budget)? else {
        return Ok(HashMap::new());
    };
    let mut relationships = HashMap::new();
    let mut reader = XmlReader::from_reader(bytes.as_slice());
    reader.config_mut().trim_text(false);
    loop {
        check_text_budget(deadline, cancel)?;
        let event = reader.read_event().map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("a document relationship file could not be parsed: {error}"),
            )
        })?;
        match event {
            Event::Start(element) | Event::Empty(element) => {
                if local_name(element.name().as_ref()) != b"Relationship"
                    || relationships.len() >= MAX_RELATIONSHIPS
                {
                    continue;
                }
                let id = attr_local(&element, &reader, b"Id");
                let target = attr_local(&element, &reader, b"Target");
                let external = attr_local(&element, &reader, b"TargetMode")
                    .is_some_and(|mode| mode.eq_ignore_ascii_case("External"));
                if external {
                    continue;
                }
                if let (Some(id), Some(target)) = (id, target)
                    && let Some(part) = resolve_target(part, &target)
                {
                    relationships.insert(common::one_line(&id, MAX_SHEET_CHARS), part);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(relationships)
}

fn relationships_part(part: &str) -> Option<String> {
    let (directory, file) = part.rsplit_once('/')?;
    Some(format!("{directory}/_rels/{file}.rels"))
}

/// Resolve a relationship target against the part's directory. `.` and `..` are normalized;
/// a target that would leave the package root is refused.
fn resolve_target(part: &str, target: &str) -> Option<String> {
    let target = target.trim();
    if target.is_empty() || target.len() > MAX_RELATIONSHIP_TARGET_CHARS {
        return None;
    }
    if target.contains("://") || target.contains('\\') {
        return None;
    }
    let mut components: Vec<&str> = if target.starts_with('/') {
        Vec::new()
    } else {
        part.rsplit_once('/')?.0.split('/').collect()
    };
    for component in target.trim_start_matches('/').split('/') {
        match component {
            "" | "." => {}
            ".." => {
                components.pop()?;
            }
            other => components.push(other),
        }
    }
    (!components.is_empty()).then(|| components.join("/"))
}

/// Title and author from `docProps/core.xml`. Missing properties are normal; a malformed file is
/// a note, never a failed read.
fn core_metadata(
    package: &Package,
    deadline: Option<Instant>,
    cancel: &Cancel,
    budget: &mut usize,
) -> (Option<String>, Option<String>, Option<Issue>) {
    let bytes = match read_part(package, "docProps/core.xml", deadline, cancel, budget) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return (None, None, None),
        Err(issue) => return (None, None, Some(issue)),
    };
    let mut reader = XmlReader::from_reader(bytes.as_slice());
    reader.config_mut().trim_text(false);
    let mut title = None;
    let mut author = None;
    let mut capture: Option<(bool, String)> = None;
    loop {
        if let Err(issue) = check_text_budget(deadline, cancel) {
            return (None, None, Some(issue));
        }
        let event = match reader.read_event() {
            Ok(event) => event,
            Err(error) => {
                return (
                    None,
                    None,
                    Some(Issue::new(
                        IssueKind::Downgraded,
                        format!("the document properties could not be parsed: {error}"),
                    )),
                );
            }
        };
        match event {
            Event::Start(element) => match local_name(element.name().as_ref()) {
                b"title" => capture = Some((false, String::new())),
                b"creator" => capture = Some((true, String::new())),
                _ => {}
            },
            Event::End(element) => match local_name(element.name().as_ref()) {
                b"title" | b"creator" => {
                    if let Some((is_author, text)) = capture.take() {
                        let text = common::one_line(text.trim(), MAX_METADATA_CHARS);
                        if !text.is_empty() {
                            if is_author {
                                author = Some(text);
                            } else {
                                title = Some(text);
                            }
                        }
                    }
                }
                _ => {}
            },
            Event::Text(text) => {
                if let Some((_, value)) = capture.as_mut()
                    && let Some(text) = event_text(&text)
                    && value.chars().count() < MAX_METADATA_CHARS
                {
                    value.push_str(&text);
                }
            }
            Event::CData(text) => {
                if let Some((_, value)) = capture.as_mut()
                    && let Some(text) = event_cdata(&text)
                    && value.chars().count() < MAX_METADATA_CHARS
                {
                    value.push_str(&text);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    (title, author, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readers::ReaderApp;
    use contracts::Budget;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDoc {
        path: PathBuf,
    }

    impl Drop for TempDoc {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn scratch_dir() -> PathBuf {
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("document-reader-tests");
        std::fs::create_dir_all(&directory).expect("the test scratch directory");
        directory
    }

    fn temp_doc(name: &str, bytes: &[u8]) -> TempDoc {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = scratch_dir().join(format!(
            "tweakie-document-{}-{unique}-{name}",
            std::process::id()
        ));
        let mut file = std::fs::File::create(&path).expect("a temporary document");
        file.write_all(bytes).expect("the document is written");
        file.flush().expect("the document is flushed");
        TempDoc { path }
    }

    fn context_for(path: &Path) -> ReaderContext {
        ReaderContext {
            document_path: Some(path.to_string_lossy().into_owned()),
            ..ReaderContext::default()
        }
    }

    fn url_context(url: &str) -> ReaderContext {
        ReaderContext {
            url: Some(url.into()),
            ..ReaderContext::default()
        }
    }

    fn read(reader: &DocumentReader, context: &ReaderContext) -> String {
        reader
            .read(context, Budget::default(), &Cancel::default())
            .expect("the document is read")
            .render()
    }

    fn field<'a>(report: &'a str, name: &str) -> &'a str {
        report
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{name}: ")))
            .unwrap_or_else(|| panic!("no {name} line in\n{report}"))
    }

    fn content(report: &str) -> &str {
        report
            .split_once("\n---\n")
            .map(|(_, content)| content)
            .unwrap_or("")
    }

    /// A stored-entry ZIP package: enough for every OOXML fixture here.
    fn package(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central = Vec::new();
        for (name, data) in files {
            let offset = out.len() as u32;
            out.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04]);
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);

            central.extend_from_slice(&[0x50, 0x4b, 0x01, 0x02]);
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(data.len() as u32).to_le_bytes());
            central.extend_from_slice(&(name.len() as u16).to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u16.to_le_bytes());
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let directory_offset = out.len() as u32;
        out.extend_from_slice(&central);
        let directory_size = out.len() as u32 - directory_offset;
        out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&directory_size.to_le_bytes());
        out.extend_from_slice(&directory_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn core_xml(title: &str, creator: &str) -> Vec<u8> {
        format!(
            "<cp:coreProperties xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
             xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\">\
             <dc:title>{title}</dc:title><dc:creator>{creator}</dc:creator>\
             </cp:coreProperties>"
        )
        .into_bytes()
    }

    struct FixedProvider(Option<DocumentLiveState>);

    impl DocumentPositionProvider for FixedProvider {
        fn live_state(
            &self,
            _: &ReaderContext,
            _: DocumentFormat,
            _: Option<Instant>,
            _: &Cancel,
        ) -> Result<Option<DocumentLiveState>, Issue> {
            Ok(self.0.clone())
        }
    }

    struct ErrorProvider;

    impl DocumentPositionProvider for ErrorProvider {
        fn live_state(
            &self,
            _: &ReaderContext,
            _: DocumentFormat,
            _: Option<Instant>,
            _: &Cancel,
        ) -> Result<Option<DocumentLiveState>, Issue> {
            Err(Issue::new(IssueKind::Downgraded, "the viewer is busy"))
        }
    }

    struct LiveOnlyProvider(Option<DocumentLiveState>);

    impl DocumentPositionProvider for LiveOnlyProvider {
        fn live_format(&self, _: &ReaderContext) -> Option<DocumentFormat> {
            Some(DocumentFormat::Docx)
        }

        fn live_state(
            &self,
            _: &ReaderContext,
            _: DocumentFormat,
            _: Option<Instant>,
            _: &Cancel,
        ) -> Result<Option<DocumentLiveState>, Issue> {
            Ok(self.0.clone())
        }
    }

    fn live_only_context() -> ReaderContext {
        ReaderContext {
            app: Some(ReaderApp {
                id: Some("winword.exe".into()),
                ..ReaderApp::default()
            }),
            ..ReaderContext::default()
        }
    }

    #[test]
    fn an_unsaved_live_document_reports_an_unsaved_locator_and_no_path() {
        let provider = LiveOnlyProvider(Some(DocumentLiveState {
            position: DocumentPosition {
                page: Some(2),
                pages: Some(7),
                selection: Some("range 1..4".into()),
                source: Some("com".into()),
                ..DocumentPosition::default()
            },
            saved: Some(false),
            dirty_source: Some("office-com.Saved".into()),
            unsaved: true,
            display_name: Some("Document1".into()),
            ..DocumentLiveState::default()
        }));
        let reader = DocumentReader::with_position_provider(Arc::new(provider));
        let context = live_only_context();
        assert!(reader.applies(&context));
        let report = read(&reader, &context);
        assert_eq!(field(&report, "locator.type"), "unsaved");
        assert_eq!(field(&report, "locator.value"), "Document1");
        assert_eq!(field(&report, "locator.confidence"), "low");
        assert_eq!(field(&report, "position.page"), "2");
        assert_eq!(field(&report, "position.pages"), "7");
        assert_eq!(field(&report, "position.selection"), "range 1..4");
        assert_eq!(field(&report, "source.saved"), "false");
        assert_eq!(field(&report, "source.dirty_source"), "office-com.Saved");
        assert_eq!(field(&report, "content.origin"), "none");
        assert_eq!(field(&report, "content.chars"), "0");
        assert!(
            report.contains("the document has no saved file"),
            "{report}"
        );
    }

    #[test]
    fn a_live_only_read_without_a_live_document_is_unsupported() {
        let reader = DocumentReader::with_position_provider(Arc::new(LiveOnlyProvider(None)));
        let error = reader
            .read(&live_only_context(), Budget::default(), &Cancel::default())
            .expect_err("there is no document to report");
        assert_eq!(error.issue.kind, IssueKind::Unsupported);
    }

    #[test]
    fn a_live_only_document_with_a_readable_path_is_read_as_a_file() {
        let doc = temp_doc(
            "report.docx",
            &package(&[("word/document.xml", b"<w:document><w:body/></w:document>")]),
        );
        let provider = LiveOnlyProvider(Some(DocumentLiveState {
            path: Some(doc.path.clone()),
            position: DocumentPosition {
                page: Some(3),
                ..DocumentPosition::default()
            },
            display_name: Some("report.docx".into()),
            saved: Some(true),
            dirty_source: Some("office-com.Saved".into()),
            ..DocumentLiveState::default()
        }));
        let reader = DocumentReader::with_position_provider(Arc::new(provider));
        let report = read(&reader, &live_only_context());
        assert_eq!(field(&report, "locator.type"), "file");
        assert_eq!(
            field(&report, "locator.value"),
            doc.path.to_string_lossy().as_ref()
        );
        assert_eq!(field(&report, "position.format"), "docx");
        assert_eq!(field(&report, "position.page"), "3");
        assert_eq!(field(&report, "source.saved"), "true");
        assert_eq!(field(&report, "content.origin"), "file");
    }

    #[test]
    fn a_live_only_document_with_an_unparsed_extension_reports_metadata_only() {
        let doc = temp_doc("report.docm", b"not a parsed package");
        let provider = LiveOnlyProvider(Some(DocumentLiveState {
            path: Some(doc.path.clone()),
            position: DocumentPosition {
                page: Some(2),
                ..DocumentPosition::default()
            },
            display_name: Some("report.docm".into()),
            saved: Some(true),
            ..DocumentLiveState::default()
        }));
        let reader = DocumentReader::with_position_provider(Arc::new(provider));
        let report = read(&reader, &live_only_context());
        assert_eq!(field(&report, "locator.type"), "file");
        assert_eq!(field(&report, "position.format"), "docm");
        assert_eq!(field(&report, "position.page"), "2");
        assert_eq!(field(&report, "content.origin"), "none");
        assert!(report.contains("is not one the reader parses"), "{report}");
    }

    #[test]
    fn a_web_hosted_live_document_uses_a_url_locator_not_unsaved() {
        let provider = LiveOnlyProvider(Some(DocumentLiveState {
            url: Some("https://example.sharepoint.com/report.docx".into()),
            display_name: Some("report.docx".into()),
            saved: Some(true),
            dirty_source: Some("office-com.Saved".into()),
            ..DocumentLiveState::default()
        }));
        let reader = DocumentReader::with_position_provider(Arc::new(provider));
        let report = read(&reader, &live_only_context());
        assert_eq!(field(&report, "locator.type"), "url");
        assert_eq!(
            field(&report, "locator.value"),
            "https://example.sharepoint.com/report.docx"
        );
        assert_eq!(field(&report, "source.saved"), "true");
        assert!(
            !report.contains("the document has no saved file"),
            "{report}"
        );
    }

    #[test]
    fn a_web_hosted_unparsed_document_reports_its_real_extension() {
        let provider = LiveOnlyProvider(Some(DocumentLiveState {
            url: Some("https://example.sharepoint.com/sites/team/report.docm".into()),
            display_name: Some("report.docm".into()),
            saved: Some(true),
            position: DocumentPosition {
                page: Some(4),
                ..DocumentPosition::default()
            },
            ..DocumentLiveState::default()
        }));
        let reader = DocumentReader::with_position_provider(Arc::new(provider));
        let report = read(&reader, &live_only_context());
        assert_eq!(field(&report, "locator.type"), "url");
        assert_eq!(field(&report, "position.format"), "docm");
        assert_eq!(field(&report, "position.page"), "4");
        assert!(report.contains("is not one the reader parses"), "{report}");
    }

    #[test]
    fn a_live_url_names_its_own_parsed_format_over_the_app_format() {
        let provider = LiveOnlyProvider(Some(DocumentLiveState {
            url: Some("https://example.com/notes.txt".into()),
            display_name: Some("notes.txt".into()),
            ..DocumentLiveState::default()
        }));
        let reader = DocumentReader::with_position_provider(Arc::new(provider));
        let report = read(&reader, &live_only_context());
        assert_eq!(field(&report, "locator.type"), "url");
        assert_eq!(field(&report, "position.format"), "txt");
    }

    #[test]
    fn a_live_document_without_identity_is_not_called_unsaved() {
        let provider = LiveOnlyProvider(Some(DocumentLiveState {
            saved: Some(true),
            dirty_source: Some("office-com.Saved".into()),
            display_name: Some("notes.txt".into()),
            ..DocumentLiveState::default()
        }));
        let reader = DocumentReader::with_position_provider(Arc::new(provider));
        let report = read(&reader, &live_only_context());
        assert_eq!(field(&report, "locator.type"), "none");
        assert_eq!(field(&report, "source.saved"), "true");
        assert!(
            report.contains("did not report the document's location"),
            "{report}"
        );
        assert!(report.contains("no document content was read"), "{report}");
        assert!(!report.contains("the saved file was read"), "{report}");
        assert!(
            !report.contains("the document has no saved file"),
            "{report}"
        );
    }

    #[test]
    fn a_web_location_state_for_a_file_source_is_not_merged() {
        let doc = temp_doc("plain.txt", b"text");
        let provider = FixedProvider(Some(DocumentLiveState {
            url: Some("https://example.sharepoint.com/plain.txt".into()),
            display_name: Some("plain.txt".into()),
            ..DocumentLiveState::default()
        }));
        let reader = DocumentReader::with_position_provider(Arc::new(provider));
        let report = read(&reader, &context_for(&doc.path));
        assert!(
            report.contains("does not match the focused document"),
            "{report}"
        );
    }

    #[test]
    fn a_live_state_for_the_same_url_is_merged() {
        let url = "https://example.sharepoint.com/sites/team/report.docx";
        let provider = FixedProvider(Some(DocumentLiveState {
            url: Some(url.into()),
            saved: Some(false),
            position: DocumentPosition {
                page: Some(5),
                ..DocumentPosition::default()
            },
            ..DocumentLiveState::default()
        }));
        let reader = DocumentReader::with_position_provider(Arc::new(provider));
        let report = read(&reader, &url_context(url));
        assert_eq!(field(&report, "position.page"), "5");
        assert_eq!(field(&report, "source.saved"), "false");
        assert!(
            !report.contains("does not match the focused document"),
            "{report}"
        );
    }

    #[test]
    fn a_live_state_for_another_url_is_not_merged() {
        let provider = FixedProvider(Some(DocumentLiveState {
            url: Some("https://example.sharepoint.com/sites/team/other.docx".into()),
            saved: Some(false),
            position: DocumentPosition {
                page: Some(5),
                ..DocumentPosition::default()
            },
            ..DocumentLiveState::default()
        }));
        let reader = DocumentReader::with_position_provider(Arc::new(provider));
        let report = read(
            &reader,
            &url_context("https://example.sharepoint.com/sites/team/report.docx"),
        );
        assert!(
            report.contains("does not match the focused document"),
            "{report}"
        );
        assert_eq!(field(&report, "source.saved"), "unknown");
        assert!(
            report
                .lines()
                .all(|line| !line.starts_with("position.page: ")),
            "{report}"
        );
    }

    #[test]
    fn a_local_live_state_is_not_merged_into_a_url_source() {
        let provider = FixedProvider(Some(DocumentLiveState {
            path: Some(PathBuf::from(r"C:\docs\report.docx")),
            saved: Some(true),
            ..DocumentLiveState::default()
        }));
        let reader = DocumentReader::with_position_provider(Arc::new(provider));
        let report = read(
            &reader,
            &url_context("https://example.sharepoint.com/sites/team/report.docx"),
        );
        assert!(
            report.contains("does not match the focused document"),
            "{report}"
        );
        assert_eq!(field(&report, "source.saved"), "unknown");
    }

    #[test]
    fn an_unsaved_state_for_a_file_source_is_not_merged() {
        let doc = temp_doc("plain.txt", b"text");
        let provider = FixedProvider(Some(DocumentLiveState {
            saved: Some(false),
            unsaved: true,
            display_name: Some("Document1".into()),
            ..DocumentLiveState::default()
        }));
        let reader = DocumentReader::with_position_provider(Arc::new(provider));
        let report = read(&reader, &context_for(&doc.path));
        assert!(
            report.contains("does not match the focused document"),
            "{report}"
        );
        assert_eq!(field(&report, "source.saved"), "unknown");
    }

    #[test]
    fn a_text_document_reports_content_format_and_line_count() {
        let doc = temp_doc("notes.txt", b"one\ntwo\nthree");
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert_eq!(field(&report, "kind"), "document");
        assert_eq!(field(&report, "position.format"), "txt");
        assert_eq!(field(&report, "position.line_count"), "3");
        assert!(content(&report).contains("one\ntwo\nthree"), "{report}");
        assert_eq!(field(&report, "content.freshness"), "unknown");
        assert_eq!(field(&report, "source.saved"), "unknown");
        assert_eq!(field(&report, "content.origin"), "file");
        assert!(
            report.contains("the live document position is unknown"),
            "{report}"
        );
    }

    #[test]
    fn a_markdown_document_reports_its_heading_outline_and_title() {
        let doc = temp_doc(
            "guide.md",
            b"# One\r\n\r\nIntro\r\n\r\n## Two\r\n\r\nBody\r\n\r\nSetext\r\n=======\r\n",
        );
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert_eq!(field(&report, "position.format"), "markdown");
        assert_eq!(field(&report, "position.outline_entries"), "3");
        assert_eq!(field(&report, "position.outline.1"), "h1 One");
        assert_eq!(field(&report, "position.outline.2"), "h2 Two");
        assert_eq!(field(&report, "position.outline.3"), "h1 Setext");
        assert_eq!(field(&report, "position.title"), "One");
        assert_eq!(field(&report, "position.line_count"), "10");
    }

    #[test]
    fn an_outline_beyond_the_cap_is_marked() {
        let mut text = String::new();
        for index in 0..(DOCUMENT_OUTLINE_ENTRIES + 5) {
            text.push_str(&format!("# Heading {index}\n"));
        }
        let doc = temp_doc("many.md", text.as_bytes());
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert_eq!(
            field(&report, "position.outline_entries"),
            DOCUMENT_OUTLINE_ENTRIES.to_string()
        );
        assert_eq!(field(&report, "position.outline_truncated"), "true");
        assert!(report.contains("the outline was cut"), "{report}");
    }

    #[test]
    fn a_non_utf8_text_file_is_decoded_as_windows_1252() {
        let doc = temp_doc("latin.txt", &[b'c', b'a', b'f', 0xE9]);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert_eq!(field(&report, "position.encoding"), "windows-1252");
        assert!(content(&report).contains("café"), "{report}");
    }

    #[test]
    fn a_utf8_bom_is_stripped_and_reported() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice("héllo".as_bytes());
        let doc = temp_doc("bom.txt", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert_eq!(field(&report, "position.encoding"), "utf-8");
        assert!(content(&report).starts_with("héllo"), "{report}");
    }

    #[test]
    fn applies_is_syntactic_for_local_and_remote_documents() {
        let reader = DocumentReader::new();
        let mut context = ReaderContext {
            document_path: Some("C:/docs/report.DOCX".into()),
            ..ReaderContext::default()
        };
        assert!(reader.applies(&context));
        context.document_path = Some("   ".into());
        context.url = Some("file:///C:/docs/notes.md".into());
        assert!(reader.applies(&context));
        context.url = Some("https://host/paper.xlsx".into());
        assert!(reader.applies(&context));
        context.url = Some("https://host/paper.csv".into());
        assert!(!reader.applies(&context));
        context.url = None;
        assert!(!reader.applies(&context));
    }

    #[test]
    fn a_remote_document_url_is_a_locator_and_is_not_downloaded() {
        let context = ReaderContext {
            url: Some("https://host/paper.docx".into()),
            ..ReaderContext::default()
        };
        let report = read(&DocumentReader::new(), &context);
        assert_eq!(field(&report, "locator.type"), "url");
        assert_eq!(field(&report, "locator.value"), "https://host/paper.docx");
        assert_eq!(field(&report, "content.origin"), "file-locator");
        assert!(report.contains("does not download"), "{report}");
    }

    #[test]
    fn a_file_only_read_keeps_the_position_unknown_with_an_issue() {
        let doc = temp_doc("plain.txt", b"text");
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert_eq!(field(&report, "position.format"), "txt");
        assert!(!report.contains("position.page"), "{report}");
        assert!(
            report.contains("the live document position is unknown"),
            "{report}"
        );
        assert_eq!(field(&report, "content.position_alignment"), "unknown");
    }

    #[test]
    fn a_live_position_is_merged_and_saved_content_is_cross_source() {
        let doc = temp_doc("plain.txt", b"text");
        let provider = FixedProvider(Some(DocumentLiveState {
            position: DocumentPosition {
                page: Some(3),
                source: Some("com".into()),
                ..DocumentPosition::default()
            },
            saved: Some(true),
            dirty_source: Some("office-com.Saved".into()),
            ..DocumentLiveState::default()
        }));
        let reader = DocumentReader::with_position_provider(Arc::new(provider));
        let report = read(&reader, &context_for(&doc.path));
        assert_eq!(field(&report, "position.page"), "3");
        assert_eq!(field(&report, "position.position_source"), "com");
        assert_eq!(field(&report, "content.freshness"), "saved");
        assert_eq!(field(&report, "source.saved"), "true");
        assert_eq!(field(&report, "source.dirty_source"), "office-com.Saved");
        assert_eq!(field(&report, "content.origin"), "file");
        assert_eq!(field(&report, "content.position_alignment"), "cross-source");
        assert!(!report.contains("content.freshness: live"), "{report}");
        assert!(
            !report.contains("the live document position is unknown"),
            "{report}"
        );
    }

    #[test]
    fn unsaved_changes_make_file_content_stale_not_live() {
        let doc = temp_doc("plain.txt", b"text");
        let provider = FixedProvider(Some(DocumentLiveState {
            position: DocumentPosition {
                line: Some(4),
                column: Some(2),
                line_text: Some("the caret line".into()),
                source: Some("uia".into()),
                ..DocumentPosition::default()
            },
            saved: Some(false),
            dirty_source: Some("title-marker".into()),
            ..DocumentLiveState::default()
        }));
        let reader = DocumentReader::with_position_provider(Arc::new(provider));
        let report = read(&reader, &context_for(&doc.path));
        assert_eq!(field(&report, "position.line"), "4");
        assert_eq!(field(&report, "position.column"), "2");
        assert_eq!(field(&report, "position.line_text"), "the caret line");
        assert_eq!(field(&report, "position.position_source"), "uia");
        assert_eq!(field(&report, "content.freshness"), "stale");
        assert_eq!(field(&report, "source.saved"), "false");
        assert!(!report.contains("content.freshness: live"), "{report}");
    }

    #[test]
    fn a_provider_error_is_a_note_and_the_file_is_still_read() {
        let doc = temp_doc("plain.txt", b"text");
        let reader = DocumentReader::with_position_provider(Arc::new(ErrorProvider));
        let report = read(&reader, &context_for(&doc.path));
        assert!(report.contains("the viewer is busy"), "{report}");
        assert!(content(&report).contains("text"), "{report}");
    }

    #[test]
    fn a_docx_reports_headings_paragraphs_and_properties() {
        let document = br#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Title</w:t></w:r></w:p><w:p><w:r><w:t>First </w:t></w:r><w:r><w:t>paragraph</w:t></w:r></w:p><w:p><w:pPr><w:outlineLvl w:val="1"/></w:pPr><w:r><w:t>Sub</w:t></w:r></w:p></w:body></w:document>"#;
        let bytes = package(&[
            ("word/document.xml", document),
            ("docProps/core.xml", &core_xml("Report", "Tweakie tests")),
        ]);
        let doc = temp_doc("report.docx", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert_eq!(field(&report, "position.format"), "docx");
        assert_eq!(field(&report, "position.title"), "Report");
        assert_eq!(field(&report, "position.author"), "Tweakie tests");
        assert_eq!(field(&report, "position.paragraphs"), "3");
        assert_eq!(field(&report, "position.outline_entries"), "2");
        assert_eq!(field(&report, "position.outline.1"), "h1 Title");
        assert_eq!(field(&report, "position.outline.2"), "h2 Sub");
        assert!(content(&report).contains("First paragraph"), "{report}");
        assert_eq!(field(&report, "content.origin"), "file");
    }

    #[test]
    fn a_docx_that_is_not_a_zip_is_a_failure_with_the_locator() {
        let doc = temp_doc("broken.docx", b"not a package");
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert_eq!(field(&report, "locator.type"), "file");
        assert_eq!(field(&report, "content.origin"), "file-locator");
        assert!(report.contains("ZIP package"), "{report}");
    }

    #[test]
    fn a_docx_without_its_document_part_is_a_failure() {
        let bytes = package(&[("word/styles.xml", b"<styles/>")]);
        let doc = temp_doc("empty.docx", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert!(report.contains("no word/document.xml"), "{report}");
        assert_eq!(field(&report, "content.origin"), "file-locator");
    }

    #[test]
    fn a_macro_enabled_part_is_noted_and_never_run() {
        let bytes = package(&[
            ("word/document.xml", b"<w:document><w:body/></w:document>"),
            ("word/vbaProject.bin", b"macro bytes"),
        ]);
        let doc = temp_doc("macro.docx", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert!(report.contains("contains macros"), "{report}");
        assert!(report.contains("they were not run"), "{report}");
    }

    #[test]
    fn a_long_docx_text_is_truncated_explicitly() {
        let paragraph = "a".repeat(DOCUMENT_CONTENT_CHARS + 1024);
        let xml = format!(
            "<w:document><w:body><w:p><w:r><w:t>{paragraph}</w:t></w:r></w:p></w:body></w:document>"
        );
        let bytes = package(&[("word/document.xml", xml.as_bytes())]);
        let doc = temp_doc("long.docx", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert_eq!(field(&report, "content.truncated"), "true");
        assert_eq!(
            field(&report, "content.included_chars"),
            DOCUMENT_CONTENT_CHARS.to_string()
        );
    }

    #[test]
    fn an_xlsx_reports_sheets_dimensions_and_a_bounded_preview() {
        let workbook = br#"<workbook xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Data" sheetId="1" r:id="rId1"/><sheet name="Other" sheetId="2" state="hidden" r:id="rId2"/></sheets></workbook>"#;
        let rels = br#"<Relationships><Relationship Id="rId1" Type="worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="worksheet" Target="worksheets/sheet2.xml"/></Relationships>"#;
        let sheet1 = br#"<worksheet><dimension ref="A1:C2"/><sheetData><row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="inlineStr"><is><t>Count</t></is></c><c r="C1"><v>7</v></c></row><row r="2"><c r="A2" t="s"><v>1</v></c><c r="B2"><v>2</v></c></row></sheetData></worksheet>"#;
        let sheet2 = br#"<worksheet><dimension ref="A1"/><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Elsewhere</t></is></c></row></sheetData></worksheet>"#;
        let shared = br#"<sst><si><t>Name</t></si><si><t>Alpha</t></si></sst>"#;
        let bytes = package(&[
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", rels),
            ("xl/sharedStrings.xml", shared),
            ("xl/worksheets/sheet1.xml", sheet1),
            ("xl/worksheets/sheet2.xml", sheet2),
            (
                "docProps/core.xml",
                &core_xml("Sheet report", "Tweakie tests"),
            ),
        ]);
        let doc = temp_doc("report.xlsx", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert_eq!(field(&report, "position.format"), "xlsx");
        assert_eq!(field(&report, "position.title"), "Sheet report");
        assert_eq!(field(&report, "position.sheet_count"), "2");
        assert_eq!(field(&report, "position.sheet.1.name"), "Data");
        assert_eq!(field(&report, "position.sheet.1.dimension"), "A1:C2");
        assert_eq!(field(&report, "position.sheet.2.name"), "Other");
        assert_eq!(field(&report, "position.sheet.2.hidden"), "true");
        let body = content(&report);
        assert!(body.contains("== Data (A1:C2) =="), "{report}");
        assert!(body.contains("1 | Name | Count | 7"), "{report}");
        assert!(body.contains("2 | Alpha | 2"), "{report}");
        assert!(body.contains("== Other"), "{report}");
    }

    #[test]
    fn an_xlsx_preview_is_bounded_by_rows_and_columns() {
        let workbook = br#"<workbook><sheets><sheet name="Wide" r:id="rId1"/></sheets></workbook>"#;
        let rels = br#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/></Relationships>"#;
        let sheet = br#"<worksheet><dimension ref="A1:J30"/><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>near</t></is></c><c r="J1" t="inlineStr"><is><t>far column</t></is></c></row><row r="30"><c r="A30" t="inlineStr"><is><t>far row</t></is></c></row></sheetData></worksheet>"#;
        let bytes = package(&[
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", rels),
            ("xl/worksheets/sheet1.xml", sheet),
        ]);
        let doc = temp_doc("wide.xlsx", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert_eq!(field(&report, "position.sheet.1.preview_truncated"), "true");
        let body = content(&report);
        assert!(body.contains("near"), "{report}");
        assert!(!body.contains("far column"), "{report}");
        assert!(!body.contains("far row"), "{report}");
    }

    #[test]
    fn an_xlsx_formula_shows_its_cached_value_with_a_note() {
        let workbook = br#"<workbook><sheets><sheet name="Calc" r:id="rId1"/></sheets></workbook>"#;
        let rels = br#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/></Relationships>"#;
        let sheet = br#"<worksheet><sheetData><row r="1"><c r="A1"><f>1+2</f><v>3</v></c></row></sheetData></worksheet>"#;
        let bytes = package(&[
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", rels),
            ("xl/worksheets/sheet1.xml", sheet),
        ]);
        let doc = temp_doc("calc.xlsx", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert!(content(&report).contains("1 | 3"), "{report}");
        assert!(report.contains("only cached values are shown"), "{report}");
    }

    #[test]
    fn a_workbook_without_its_workbook_part_is_a_failure() {
        let doc = temp_doc("empty.xlsx", &package(&[("xl/styles.xml", b"<style/>")]));
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert!(report.contains("no xl/workbook.xml"), "{report}");
    }

    #[test]
    fn a_pptx_reports_slide_text_and_speaker_notes() {
        let presentation = br#"<p:presentation xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><p:sldIdLst><p:sldId id="256" r:id="rId1"/><p:sldId id="257" r:id="rId2"/></p:sldIdLst></p:presentation>"#;
        let rels = br#"<Relationships><Relationship Id="rId1" Target="slides/slide1.xml"/><Relationship Id="rId2" Target="slides/slide2.xml"/></Relationships>"#;
        let slide1 = br#"<p:sld><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Hello</a:t></a:r></a:p><a:p><a:r><a:t>world</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
        let slide2 = br#"<p:sld><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Second</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
        let slide1_rels = br#"<Relationships><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide" Target="../notesSlides/notesSlide1.xml"/></Relationships>"#;
        let notes1 = br#"<p:notes><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Speaker note</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:notes>"#;
        let bytes = package(&[
            ("ppt/presentation.xml", presentation),
            ("ppt/_rels/presentation.xml.rels", rels),
            ("ppt/slides/slide1.xml", slide1),
            ("ppt/slides/slide2.xml", slide2),
            ("ppt/slides/_rels/slide1.xml.rels", slide1_rels),
            ("ppt/notesSlides/notesSlide1.xml", notes1),
        ]);
        let doc = temp_doc("talk.pptx", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert_eq!(field(&report, "position.format"), "pptx");
        assert_eq!(field(&report, "position.slide_count"), "2");
        assert_eq!(field(&report, "position.slides_read"), "2");
        let body = content(&report);
        assert!(body.contains("== Slide 1 =="), "{report}");
        assert!(body.contains("Hello\nworld"), "{report}");
        assert!(body.contains("[Notes]"), "{report}");
        assert!(body.contains("Speaker note"), "{report}");
        assert!(body.contains("== Slide 2 =="), "{report}");
        assert!(body.contains("Second"), "{report}");
    }

    #[test]
    fn an_xlsx_uses_the_workbook_relationship_target_as_the_sheet_part() {
        let workbook = br#"<workbook><sheets><sheet name="Data" r:id="rId1"/></sheets></workbook>"#;
        let rels = br#"<Relationships><Relationship Id="rId1" Target="worksheets/data1.xml"/></Relationships>"#;
        let sheet = br#"<worksheet><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>from relationship</t></is></c></row></sheetData></worksheet>"#;
        let bytes = package(&[
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", rels),
            ("xl/worksheets/data1.xml", sheet),
        ]);
        let doc = temp_doc("renamed.xlsx", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert!(content(&report).contains("from relationship"), "{report}");
        assert!(!report.contains("missing or outside xl/"), "{report}");
    }

    #[test]
    fn a_pptx_slide_order_comes_from_the_presentation_relationships() {
        let presentation = br#"<p:presentation xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><p:sldIdLst><p:sldId id="257" r:id="rId2"/><p:sldId id="256" r:id="rId1"/></p:sldIdLst></p:presentation>"#;
        let rels = br#"<Relationships><Relationship Id="rId1" Target="slides/slide1.xml"/><Relationship Id="rId2" Target="slides/slide2.xml"/></Relationships>"#;
        let slide1 = br#"<p:sld><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>One</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
        let slide2 = br#"<p:sld><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Two</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
        let bytes = package(&[
            ("ppt/presentation.xml", presentation),
            ("ppt/_rels/presentation.xml.rels", rels),
            ("ppt/slides/slide1.xml", slide1),
            ("ppt/slides/slide2.xml", slide2),
        ]);
        let doc = temp_doc("reordered.pptx", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        let body = content(&report);
        let first = body.find("== Slide 1 ==").expect("slide one");
        let second = body.find("== Slide 2 ==").expect("slide two");
        assert!(body[first..second].contains("Two"), "{report}");
        assert!(body[second..].contains("One"), "{report}");
    }

    #[test]
    fn a_docx_outline_level_nine_is_body_text_not_a_heading() {
        let document = br#"<w:document><w:body><w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Head</w:t></w:r></w:p><w:p><w:pPr><w:outlineLvl w:val="9"/></w:pPr><w:r><w:t>Body</w:t></w:r></w:p></w:body></w:document>"#;
        let bytes = package(&[("word/document.xml", document)]);
        let doc = temp_doc("levels.docx", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert_eq!(field(&report, "position.outline_entries"), "1");
        assert_eq!(field(&report, "position.outline.1"), "h1 Head");
        assert!(content(&report).contains("Body"), "{report}");
    }

    #[test]
    fn a_markdown_outline_skips_fences_and_hashtags() {
        let text = "# Real\n#tag\n```sh\n# comment\n```\n## Closing ###\n### C#\n";
        let doc = temp_doc("notes.md", text.as_bytes());
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert_eq!(field(&report, "position.title"), "Real");
        assert_eq!(field(&report, "position.outline_entries"), "3");
        assert_eq!(field(&report, "position.outline.1"), "h1 Real");
        assert_eq!(field(&report, "position.outline.2"), "h2 Closing");
        assert_eq!(field(&report, "position.outline.3"), "h3 C#");
    }

    #[test]
    fn a_malformed_notes_part_keeps_the_slide_text() {
        let presentation = br#"<p:presentation xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><p:sldIdLst><p:sldId id="256" r:id="rId1"/></p:sldIdLst></p:presentation>"#;
        let rels = br#"<Relationships><Relationship Id="rId1" Target="slides/slide1.xml"/></Relationships>"#;
        let slide = br#"<p:sld><p:cSld><p:spTree><p:sp><p:txBody><a:p><a:r><a:t>Body text</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#;
        let slide_rels = br#"<Relationships><Relationship Id="rId1" Target="../notesSlides/notesSlide1.xml"/></Relationships>"#;
        let notes = br#"<p:notes><p:cSld><a:p><a:t>broken</bad>"#;
        let bytes = package(&[
            ("ppt/presentation.xml", presentation),
            ("ppt/_rels/presentation.xml.rels", rels),
            ("ppt/slides/slide1.xml", slide),
            ("ppt/slides/_rels/slide1.xml.rels", slide_rels),
            ("ppt/notesSlides/notesSlide1.xml", notes),
        ]);
        let doc = temp_doc("broken-notes.pptx", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert!(content(&report).contains("Body text"), "{report}");
        assert!(
            report.contains("speaker-note parts that could not be read"),
            "{report}"
        );
        assert_eq!(field(&report, "content.origin"), "file");
    }

    #[test]
    fn a_malformed_shared_strings_part_keeps_the_sheet_preview() {
        let workbook = br#"<workbook><sheets><sheet name="Data" r:id="rId1"/></sheets></workbook>"#;
        let rels = br#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/></Relationships>"#;
        let sheet = br#"<worksheet><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>Inline</t></is></c></row></sheetData></worksheet>"#;
        let shared = br#"<sst><si><t>x</t></bad></sst>"#;
        let bytes = package(&[
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", rels),
            ("xl/sharedStrings.xml", shared),
            ("xl/worksheets/sheet1.xml", sheet),
        ]);
        let doc = temp_doc("broken-strings.xlsx", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert!(content(&report).contains("Inline"), "{report}");
        assert!(
            report.contains("shared strings could not be parsed"),
            "{report}"
        );
        assert_eq!(field(&report, "content.origin"), "file");
    }

    #[test]
    fn drawing_text_counts_what_it_keeps_instead_of_rescanning() {
        let long = "x".repeat(MAX_COUNTED_CONTENT_CHARS + 32);
        let mut text = DrawingText::default();
        text.push_str(&long);
        assert_eq!(text.chars, MAX_COUNTED_CONTENT_CHARS);
        assert_eq!(text.finish().chars().count(), MAX_COUNTED_CONTENT_CHARS);
    }

    #[test]
    fn a_presentation_without_slides_is_a_failure() {
        let bytes = package(&[("ppt/presentation.xml", b"<p:presentation/>")]);
        let doc = temp_doc("empty.pptx", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert!(report.contains("lists no slides"), "{report}");
    }

    #[test]
    fn an_encrypted_document_part_is_refused() {
        let mut bytes = package(&[("word/document.xml", b"<w:document/>")]);
        for signature in [[0x50, 0x4b, 0x03, 0x04], [0x50, 0x4b, 0x01, 0x02]] {
            if let Some(at) = bytes.windows(4).position(|window| window == signature) {
                let flags = at + if signature[3] == 0x04 { 6 } else { 8 };
                bytes[flags] |= 1;
            }
        }
        let doc = temp_doc("secret.docx", &bytes);
        let report = read(&DocumentReader::new(), &context_for(&doc.path));
        assert!(report.contains("encrypted"), "{report}");
        assert_eq!(field(&report, "content.origin"), "file-locator");
    }

    #[test]
    fn a_directory_named_like_a_document_is_not_opened() {
        let directory = scratch_dir().join(format!("folder-{}.txt", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let report = read(&DocumentReader::new(), &context_for(&directory));
        assert!(report.contains("not a regular file"), "{report}");
        let _ = std::fs::remove_dir(&directory);
    }

    #[test]
    fn a_cancelled_read_does_not_return_evidence() {
        let doc = temp_doc("cancel.txt", b"text");
        let cancel = Cancel::default();
        cancel.cancel();
        let failure = DocumentReader::new()
            .read(&context_for(&doc.path), Budget::default(), &cancel)
            .expect_err("a cancelled read has no report");
        assert_eq!(failure.issue.kind, IssueKind::Cancelled);
    }
}
