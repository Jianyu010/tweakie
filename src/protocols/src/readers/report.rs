//! The shared boundary for the multimedia readers (issue #205 option A): a reader returns one
//! [`Evidence`] item whose text is a stable metadata block plus a bounded content window.
//!
//! There is deliberately no new `contracts` type. The block is the cross-component surface:
//! one line per metadata field, a `---` delimiter, then the content. Every metadata value is
//! sanitized through [`common::one_line`], so a window title, URL or accessibility name can
//! neither forge a second field line nor close a model-call fence. The content window itself is
//! untrusted text and stays multiline; `Evidence.trust` carries the fencing decision.
//!
//! The model-visible fields are the high-signal ones only (#589):
//!
//! ```text
//! schema: tweakie.multimedia-reader/0.2
//! locator.type: file
//! locator.value: file:///tmp/paper.pdf
//! position.page: 3
//! attention.selection: ...
//! content.freshness: saved
//! content.chars: 182341
//! content.truncated: true
//! content.anchor: page:3
//! ---
//! <bounded page text>
//! ```
//!
//! `locator.*` is present only when the reader named a locator (a `none` locator is omitted)
//! and `locator.value` only when it is non-empty. `position.*` and `attention.*` lines appear
//! only when the reader has such a field. `content.chars` and `content.truncated` appear only
//! when the body is truncated; when the whole body fits, its length is what the model sees.
//! `content.anchor` appears only when the slice used an anchor other than the head. The schema
//! line stays as the parser/subscriber version marker.
//!
//! The report struct still records the machine-side fields (`kind`, `app_id`,
//! `locator.confidence`, `source.saved`/`source.dirty_source`, `handle.live.*`,
//! `content.origin`, `content.position_alignment`, the included length and token count): the
//! freshness rules and registry keep using them, but they are not repeated to the model.
//! `provenance.source` still repeats the locator for consumers that rank evidence before
//! reading the block; `provenance.tool` names the reader (`pdf_reader`, ...), and the evidence
//! is always `Tier::Text`, `Trust::Untrusted`, `CaptureMethod::Adapter`.

use std::fmt::Write as _;
use std::time::{Duration, SystemTime};

use common::one_line;
use common::tokens::{window_around, window_backward, window_forward};
use contracts::{
    BodyAnchor, Budget, CaptureMethod, Confidence, Evidence, EvidenceContent, EvidenceHandle,
    Issue, IssueKind, Provenance, ReaderPart, Redaction, RedactionStatus, TextBudget, Tier, Trust,
};
use serde::{Deserialize, Serialize};

use super::context::ReaderContext;
use super::freshness::{LiveHandle, dirty_marker, freshness_for};

/// The stale note a file result carries when the opener reports unsaved changes. The message is
/// fixed so the renderer can add it once even when a reader also supplied a note (#226).
pub const STALE_NOTE: &str =
    "the opener reports unsaved changes; the file content may be older than the screen";

/// The block's schema version. A consumer that parses the block may reject a different version.
pub const READER_BLOCK_SCHEMA: &str = "tweakie.multimedia-reader/0.2";

/// The helper's hard ceiling on one inline content window. Readers pass their own, smaller cap
/// (PDF page 16 KiB, web body 64 KiB, transcript 8 KiB); this stops a bug from producing an
/// unbounded evidence item anyway.
pub const MAX_INLINE_CONTENT_CHARS: usize = 64 * 1024;

/// Locators are handoff values: a long URL or path is truncated rather than dropped silently.
const MAX_LOCATOR_CHARS: usize = 2_048;
/// One metadata value; selection, title and note text are bounded here too.
const MAX_METADATA_CHARS: usize = 400;
const MAX_FIELD_NAME_CHARS: usize = 48;
/// The separator the live web reader puts before the text currently in the viewport.
const VIEWPORT_MARKER: &str = "\n--- viewport ---\n";

/// What kind of long content the reader read. This is also the manifest's content key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReaderKind {
    Pdf,
    #[serde(rename = "webpage")]
    WebPage,
    Video,
    Audio,
    Document,
    /// Generic accessibility-tree text for an app without a dedicated adapter (#240).
    ScreenText,
}

impl ReaderKind {
    /// The value of the block's `kind:` line and the manifest key.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::WebPage => "webpage",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Document => "document",
            Self::ScreenText => "screen-text",
        }
    }

    /// The `ToolManifest`/`Provenance.tool` name of the reader that owns this kind.
    pub const fn tool(self) -> &'static str {
        match self {
            Self::Pdf => "pdf_reader",
            Self::WebPage => "webpage_reader",
            Self::Video => "video_watcher",
            Self::Audio => "audio_analyzer",
            Self::Document => "document_reader",
            Self::ScreenText => "screen_text_reader",
        }
    }

    /// The kind whose reader uses `tool`, for joining a registry catalog to the manifest.
    pub fn from_tool_name(tool: &str) -> Option<Self> {
        [
            Self::Pdf,
            Self::WebPage,
            Self::Video,
            Self::Audio,
            Self::Document,
            Self::ScreenText,
        ]
        .into_iter()
        .find(|kind| kind.tool() == tool)
    }
}

/// How the locator names the content for the agent. `Unsaved` is a display name, never a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LocatorKind {
    Url,
    File,
    Unsaved,
    None,
}

impl LocatorKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Url => "url",
            Self::File => "file",
            Self::Unsaved => "unsaved",
            Self::None => "none",
        }
    }
}

/// A handoff to the agent: a URL, a file path, an unsaved document's display name, or nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct ReaderLocator {
    pub kind: LocatorKind,
    pub value: String,
    pub confidence: Confidence,
}

impl ReaderLocator {
    pub fn new(kind: LocatorKind, value: impl Into<String>, confidence: Confidence) -> Self {
        Self {
            kind,
            value: value.into(),
            confidence,
        }
    }

    pub fn url(value: impl Into<String>) -> Self {
        Self::new(LocatorKind::Url, value, Confidence::High)
    }

    pub fn file(value: impl Into<String>) -> Self {
        Self::new(LocatorKind::File, value, Confidence::High)
    }

    /// An app-created document with no path. `name` is a display name, not a locator the agent
    /// can open, so its confidence is `Low`.
    pub fn unsaved(name: impl Into<String>) -> Self {
        Self::new(LocatorKind::Unsaved, name, Confidence::Low)
    }

    pub fn none() -> Self {
        Self::new(LocatorKind::None, String::new(), Confidence::Low)
    }

    pub fn with_confidence(mut self, confidence: Confidence) -> Self {
        self.confidence = confidence;
        self
    }
}

/// Whether the inline content is what the user sees or a file snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Freshness {
    /// Read from the running app (COM/AX/UIA/DOM) and aligned with what the user sees.
    Live,
    /// The opener says the document has no unsaved changes; the file matches it.
    Saved,
    /// The opener reports unsaved changes; file content may be older than the screen.
    Stale,
    /// No reliable dirty-state evidence. This is the default: a path is not proof of freshness.
    Unknown,
}

impl Freshness {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Saved => "saved",
            Self::Stale => "stale",
            Self::Unknown => "unknown",
        }
    }
}

/// Where the content window came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ContentOrigin {
    AppLive,
    File,
    FileLocator,
    None,
}

impl ContentOrigin {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AppLive => "app-live",
            Self::File => "file",
            Self::FileLocator => "file-locator",
            Self::None => "none",
        }
    }
}

/// Whether the position and the content were read from the same source. A page number from a
/// live app plus text from the saved file is `CrossSource`, not proof they describe the same
/// bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PositionAlignment {
    SameSource,
    CrossSource,
    Unknown,
}

impl PositionAlignment {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SameSource => "same-source",
            Self::CrossSource => "cross-source",
            Self::Unknown => "unknown",
        }
    }
}

/// One `position.*` or `attention.*` line. Names are sanitized on render; readers normally pass
/// a fixed ASCII name such as `page` or `selection`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderField {
    pub name: String,
    pub value: String,
}

impl ReaderField {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

/// Everything a reader knows before it becomes `Evidence`.
#[derive(Debug, Clone, PartialEq)]
pub struct ReaderReport {
    kind: ReaderKind,
    /// The focused app's stable id, when the registry knows it. It lets a subscriber deny the
    /// app without parsing the content, which is the only place the identity appears.
    app_id: Option<String>,
    locator: ReaderLocator,
    position: Vec<ReaderField>,
    attention: Vec<ReaderField>,
    freshness: Freshness,
    origin: ContentOrigin,
    alignment: PositionAlignment,
    /// The opener's unsaved-changes flag: `Some(true)` saved, `Some(false)` dirty, `None` unknown.
    saved: Option<bool>,
    /// How the dirty state was learned (`title-marker`, an opener's `Saved` field, ...), or
    /// `None` when it is unknown.
    dirty_source: Option<String>,
    /// The process/window a live result came from; emitted so a later expand can revalidate it.
    live: Option<LiveHandle>,
    content: String,
    content_total_chars: usize,
    content_included_chars: usize,
    content_truncated: bool,
    /// The window is the content's end rather than its start. Only such a window may be sliced
    /// by [`BodyAnchor::Tail`]; a head-prefixed read (a page that only reads forward, for
    /// example) must not claim the newest text it does not have.
    content_from_end: bool,
    /// The anchor the last `slice_body` actually used, recorded so the rendered block can carry
    /// it to the payload assembler (spec §2.3). `None` when the report was never sliced: the
    /// body then starts at the head by definition.
    body_anchor: Option<BodyAnchor>,
    confidence: Confidence,
    issues: Vec<Issue>,
    redaction: RedactionStatus,
}

impl ReaderReport {
    pub fn new(kind: ReaderKind, locator: ReaderLocator) -> Self {
        Self {
            kind,
            app_id: None,
            locator,
            position: Vec::new(),
            attention: Vec::new(),
            freshness: Freshness::Unknown,
            origin: ContentOrigin::None,
            alignment: PositionAlignment::Unknown,
            saved: None,
            dirty_source: None,
            live: None,
            content: String::new(),
            content_total_chars: 0,
            content_included_chars: 0,
            content_truncated: false,
            content_from_end: false,
            body_anchor: None,
            confidence: Confidence::High,
            issues: Vec::new(),
            redaction: RedactionStatus::None,
        }
    }

    /// Record the focused app whose content this report contains. The registry sets it before
    /// minting evidence, so the item names the app it came from.
    pub fn app_id(mut self, id: impl Into<String>) -> Self {
        self.app_id = Some(id.into());
        self
    }

    pub fn position(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.position.push(ReaderField::new(name, value));
        self
    }

    pub fn attention(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.attention.push(ReaderField::new(name, value));
        self
    }

    pub fn freshness(mut self, freshness: Freshness) -> Self {
        self.freshness = freshness;
        self
    }

    pub fn origin(mut self, origin: ContentOrigin) -> Self {
        self.origin = origin;
        self
    }

    pub fn position_alignment(mut self, alignment: PositionAlignment) -> Self {
        self.alignment = alignment;
        self
    }

    /// Record what the opener says about unsaved changes, and how that was learned (for example
    /// `office-com.Saved` or `title-marker`). The rendered freshness is derived from this and
    /// the content origin, so a file result cannot claim to be live (#226).
    pub fn source_state(mut self, saved: Option<bool>, dirty_source: impl Into<String>) -> Self {
        self.saved = saved;
        self.dirty_source = Some(dirty_source.into());
        self
    }

    /// Apply the window-title heuristic when the opener has no better dirty state: a common
    /// unsaved marker makes a file-backed result `Stale` and adds [`STALE_NOTE`]. A clean title
    /// changes nothing, because an absent marker is not proof that the file matches. The heuristic
    /// applies only when the report has a document a marker could be about (a file or an unsaved
    /// document): audio/video titles routinely contain `•`, and a browser title for a URL or live
    /// page has no saved copy to be stale. A marker on an unsaved document is kept even though
    /// its live content stays `Live`.
    pub fn source_title(mut self, title: Option<&str>) -> Self {
        if self.saved.is_none() && title.and_then(dirty_marker).is_some() {
            self.saved = Some(false);
            self.dirty_source = Some("title-marker".into());
        }
        self
    }

    /// Attach the process/window a live result came from. Callers validate it with
    /// [`LiveHandle::validate`] before treating a cached result as current.
    pub fn live(mut self, handle: LiveHandle) -> Self {
        self.live = Some(handle);
        self
    }

    /// Attach the context's sampled handle when this report is app-live and the reader did not
    /// supply one. File-backed results never get a live handle, so a saved file cannot be
    /// mistaken for a live session by a later expand (#226).
    pub fn live_from_context(mut self, context: &ReaderContext) -> Self {
        if self.origin == ContentOrigin::AppLive && self.live.is_none() {
            self.live = context.live.clone();
        }
        self
    }

    /// Set the inline window and the reader's cap for this kind. The helper applies the smaller
    /// of `max_chars` and [`MAX_INLINE_CONTENT_CHARS`] and truncates eagerly, so the report never
    /// retains the full document even briefly; `content.chars` still reports the full length.
    pub fn content_window(mut self, text: impl Into<String>, max_chars: usize) -> Self {
        let text = text.into();
        let window = bound_content(&text, max_chars);
        self.content = window.text;
        self.content_total_chars = window.total_chars;
        self.content_included_chars = window.included_chars;
        self.content_truncated = window.truncated;
        self
    }

    /// Mark the window as partial even when `content_window` itself did not truncate it, for a
    /// producer whose own renderer already stopped early (the accessibility tree's character,
    /// node or time cap). It can only turn truncation on, never off (#240 review).
    pub fn content_already_truncated(mut self, truncated: bool) -> Self {
        self.content_truncated |= truncated;
        self
    }

    /// Record that the window is the content's end, not its start, so the screen-text reader may
    /// slice and report [`BodyAnchor::Tail`]. A producer that only reads forward leaves this
    /// false; a window whose end is not the document's end must never claim the tail.
    pub fn content_from_end(mut self, from_end: bool) -> Self {
        self.content_from_end = from_end;
        self
    }

    pub fn issue(mut self, issue: Issue) -> Self {
        self.issues.push(issue);
        self
    }

    pub fn confidence(mut self, confidence: Confidence) -> Self {
        self.confidence = confidence;
        self
    }

    pub fn redaction(mut self, redaction: RedactionStatus) -> Self {
        self.redaction = redaction;
        self
    }

    /// The bounded inline window exactly as `render` appends it after its separator.
    ///
    /// This is the window, not the full document: `content_window` already applied the reader's
    /// cap and the report keeps the original and kept lengths internally, while the rendered
    /// block reports them only when the body is truncated (#589). A caller that needs only the
    /// body does not have to split the rendered metadata block.
    pub fn content(&self) -> &str {
        &self.content
    }

    /// The anchor this report most plausibly means (spec §2.4): selection, then viewport, then
    /// page, then line, then timecode, else the head. Each anchor is gated by its reader kind, so
    /// a PDF is never sliced by a `line` key and a web page is never sliced by a `page` key.
    /// Screen text is read top to bottom and its newest part is at the end, so it prefers the
    /// tail when its window came from the end; a head-prefixed screen-text window cannot reach
    /// the newest text and stays at the head.
    ///
    /// A web page whose ratio is missing or not finite (a page that cannot scroll reports NaN)
    /// still has a viewport when the live marker is present; it is offered as
    /// [`BodyAnchor::Viewport`] with a zero ratio, which `slice_body` ignores in favour of the
    /// marker.
    pub fn preferred_anchor(&self) -> BodyAnchor {
        if self
            .attention_value("selection")
            .is_some_and(|text| !text.trim().is_empty())
        {
            return BodyAnchor::Selection;
        }
        match self.kind {
            ReaderKind::WebPage => {
                if let Some(pct) = self.position_f64("viewport_scroll_pct")
                    && pct.is_finite()
                {
                    return BodyAnchor::Viewport {
                        scroll_pct: pct.clamp(0.0, 1.0),
                    };
                }
                if self.content.contains(VIEWPORT_MARKER) {
                    return BodyAnchor::Viewport { scroll_pct: 0.0 };
                }
            }
            ReaderKind::Pdf => {
                if let Some(page) = self.position_u64("page").filter(|page| *page > 0)
                    && let Ok(page) = u32::try_from(page)
                {
                    return BodyAnchor::Page { page };
                }
            }
            ReaderKind::Document => {
                if let Some(line) = self.position_u64("line").filter(|line| *line > 0) {
                    return BodyAnchor::Line { line };
                }
            }
            ReaderKind::Video | ReaderKind::Audio => {
                if let Some(anchor_s) = self.timecode() {
                    return BodyAnchor::Timecode { anchor_s };
                }
            }
            ReaderKind::ScreenText if self.content_from_end => return BodyAnchor::Tail,
            ReaderKind::ScreenText => {}
        }
        BodyAnchor::Head
    }

    /// Slice the kept window around `anchor`, returning the body and the anchor actually used.
    ///
    /// `budget` is an estimated-token budget, spent with the shared `common::tokens` basis:
    /// forward from the anchor for head, page, line and timecode; backwards from the document
    /// end for the screen-text tail; with half the budget before and after a selection.
    ///
    /// `content_total_chars` stays the original document length; only `content_included_chars`
    /// and `content_truncated` change, exactly as `bound_content` would have set them (spec
    /// §2.4.1③). A missing, unlocatable or out-of-window anchor falls back to
    /// [`BodyAnchor::Head`] and records a `Downgraded` issue, so the summary can show why the
    /// body starts at the top. A zero budget clears the body and its accounting rather than
    /// leaving the previous window in place.
    ///
    /// This consumes the window once: call it before `into_evidence` and do not slice again, or
    /// offsets would be relative to the already-sliced text.
    pub fn slice_body(&mut self, anchor: BodyAnchor, budget: TextBudget) -> (String, BodyAnchor) {
        let body: Vec<char> = self.content.chars().collect();
        let len = body.len();
        let (at, used) = match self.locate_anchor(anchor, &body, budget) {
            Some(located) => located,
            None => {
                if anchor != BodyAnchor::Head {
                    self.issues.push(Issue::new(
                        IssueKind::Downgraded,
                        "the requested body anchor is not in this reader report; the body starts \
                         at the head",
                    ));
                }
                (0, BodyAnchor::Head)
            }
        };
        let (start, end) = match used {
            BodyAnchor::Selection => window_around(&body, at, budget.tokens()),
            BodyAnchor::Tail => window_backward(&body, at, budget.tokens()),
            _ => window_forward(&body, at, budget.tokens()),
        };
        let text: String = body[start..end].iter().collect();
        self.content = text.clone();
        self.content_included_chars = end.saturating_sub(start);
        self.content_truncated |= start > 0 || end < len;
        self.body_anchor = Some(used);
        (text, used)
    }

    /// Where the anchor puts the slice, and what anchor was actually usable. `None` means the
    /// anchor is absent, malformed, or belongs to another reader kind.
    fn locate_anchor(
        &self,
        anchor: BodyAnchor,
        body: &[char],
        budget: TextBudget,
    ) -> Option<(usize, BodyAnchor)> {
        let len = body.len();
        match anchor {
            BodyAnchor::Selection => {
                let selection = self.attention_value("selection")?.trim();
                if selection.is_empty() {
                    return None;
                }
                // Search the visible section when the live reader marked one: the prefix before
                // the marker is earlier page text, and a short selection ("the") would otherwise
                // centre the slice on an unrelated occurrence there.
                let visible = match self.content.find(VIEWPORT_MARKER) {
                    Some(marker) => marker + VIEWPORT_MARKER.len(),
                    None => 0,
                };
                let visible_text = &self.content[visible..];
                let mut local = visible_text.match_indices(selection);
                let first = local.next();
                // A selection that repeats has no positional evidence to pick one occurrence;
                // the line arm avoids the same ambiguity by counting newlines. Silently slicing
                // the first one would report `Selection` for text the user did not select.
                if first.is_some() && local.next().is_some() {
                    return None;
                }
                let at = match first {
                    Some((byte, _)) => self.content[..visible + byte].chars().count(),
                    None => {
                        // A selection only in the prefix is still part of the report and may be
                        // exactly what the user highlighted; take it when the whole content
                        // holds it once, or degrade when even that is ambiguous.
                        let mut all = self.content.match_indices(selection);
                        let (byte, _) = all.next()?;
                        if all.next().is_some() {
                            return None;
                        }
                        self.content[..byte].chars().count()
                    }
                };
                // `slice_body` spends half the token budget before the selection and the rest
                // after it, so a selection near the end still gets a full window.
                Some((at, BodyAnchor::Selection))
            }
            BodyAnchor::Viewport { scroll_pct } => {
                if self.kind != ReaderKind::WebPage || !scroll_pct.is_finite() {
                    return None;
                }
                let pct = scroll_pct.clamp(0.0, 1.0);
                // The live page reader appends the actual viewport text; prefer it to a ratio.
                let start = match self.content.find(VIEWPORT_MARKER) {
                    Some(marker) => self.content[..marker + VIEWPORT_MARKER.len()]
                        .chars()
                        .count(),
                    None => {
                        // The ratio is a fraction of the whole document, but only the kept
                        // window is here. A target beyond it cannot be sliced honestly: report
                        // the downgrade instead of showing the wrong part of the prefix.
                        let total = self.content_total_chars.max(len);
                        let target = (pct * total as f64).round() as usize;
                        // A truncated window is the first len-1 characters plus the ellipsis at
                        // len-1, so a target on that last slot is past the retained text.
                        if total > len && target >= len.saturating_sub(1) {
                            return None;
                        }
                        // Keep a full window at the tail: a bottom-of-page ratio would
                        // otherwise land on the last few characters, or past the end. Backward
                        // from the end spends the budget by script, so the same window moving
                        // forward from there ends exactly at the end.
                        target.min(window_backward(body, len, budget.tokens()).0)
                    }
                };
                Some((start, BodyAnchor::Viewport { scroll_pct: pct }))
            }
            BodyAnchor::Page { page } => {
                if self.kind != ReaderKind::Pdf || page == 0 {
                    return None;
                }
                let reported = self.position_u64("page")?;
                if u32::try_from(reported).ok()? != page {
                    return None;
                }
                // PDF content is already exactly the current page; do not re-window by a ratio.
                Some((0, BodyAnchor::Page { page }))
            }
            BodyAnchor::Line { line } => {
                if self.kind != ReaderKind::Document || line == 0 {
                    return None;
                }
                // The report names the line its position refers to; slicing a different line
                // and reporting the requested number would misplace the body.
                if self.position_u64("line")? != line {
                    return None;
                }
                // The content starts at the document head, so its newlines carry the same
                // 1-based numbering. Count to the line instead of searching for `line_text`,
                // which can occur earlier in the document.
                let mut number = 1;
                for (index, c) in self.content.chars().enumerate() {
                    if number == line {
                        return Some((index, BodyAnchor::Line { line }));
                    }
                    if c == '\n' {
                        number += 1;
                    }
                }
                None
            }
            BodyAnchor::Timecode { anchor_s } => {
                if !matches!(self.kind, ReaderKind::Video | ReaderKind::Audio) {
                    return None;
                }
                let reported = self.timecode()?;
                // NaN compares false against any bound, so reject non-finite anchors explicitly.
                if !anchor_s.is_finite() || (reported - anchor_s).abs() > 0.5 {
                    return None;
                }
                // The caption/transcript window is already centered on the moment.
                Some((0, BodyAnchor::Timecode { anchor_s: reported }))
            }
            // Screen text runs top to bottom, so the newest part of a chat, log or editor is the
            // tail; keep a full window there and leave the earlier text behind. Only a window
            // that really ends with the document may use it, or a long document would report the
            // end of a head prefix as its newest text.
            BodyAnchor::Tail => {
                if self.kind != ReaderKind::ScreenText || !self.content_from_end {
                    return None;
                }
                Some((len, BodyAnchor::Tail))
            }
            BodyAnchor::Head => Some((0, BodyAnchor::Head)),
        }
    }

    fn position_value(&self, name: &str) -> Option<&str> {
        self.position
            .iter()
            .find(|field| field.name == name)
            .map(|field| field.value.as_str())
    }

    fn attention_value(&self, name: &str) -> Option<&str> {
        self.attention
            .iter()
            .find(|field| field.name == name)
            .map(|field| field.value.as_str())
    }

    fn position_f64(&self, name: &str) -> Option<f64> {
        self.position_value(name)?.trim().parse().ok()
    }

    fn position_u64(&self, name: &str) -> Option<u64> {
        self.position_value(name)?.trim().parse().ok()
    }

    /// The trusted playback moment the caption/transcript window was centered on.
    fn timecode(&self) -> Option<f64> {
        // Each lookup is validated before the next is tried: a caption field holding a sentinel
        // (-1, NaN) must not hide a usable transcript anchor behind it.
        ["caption.anchor_s", "transcript.anchor_s"]
            .into_iter()
            .find_map(|name| {
                self.position_f64(name)
                    .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
            })
    }

    /// Render the stable metadata block and bounded content window.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "schema: {READER_BLOCK_SCHEMA}");
        if self.locator.kind != LocatorKind::None {
            let _ = writeln!(out, "locator.type: {}", self.locator.kind.as_str());
            let value = metadata(&self.locator.value, MAX_LOCATOR_CHARS);
            if !value.is_empty() {
                let _ = writeln!(out, "locator.value: {value}");
            }
        }
        write_fields(&mut out, "position", &self.position);
        write_fields(&mut out, "attention", &self.attention);
        let _ = writeln!(
            out,
            "content.freshness: {}",
            self.resolved_freshness().as_str()
        );
        // Length and truncation are only exceptions worth telling: an untruncated body is its
        // own length, and the parser falls back to the body's char count.
        if self.content_truncated {
            let _ = writeln!(out, "content.chars: {}", self.content_total_chars);
            let _ = writeln!(out, "content.truncated: true");
        }
        // The anchor the slice used, not the one it asked for: a payload assembler that only
        // sees this block must be able to report where the body starts (spec §2.4). The head is
        // the default and needs no line.
        if let Some(anchor) = self
            .body_anchor
            .filter(|anchor| *anchor != BodyAnchor::Head)
        {
            let _ = writeln!(out, "content.anchor: {}", anchor_label(anchor));
        }
        for (index, issue) in self.resolved_issues().iter().enumerate() {
            let _ = writeln!(
                out,
                "issue.{index}.{}: {}",
                issue_kind_name(issue.kind),
                metadata(&issue.message, MAX_METADATA_CHARS)
            );
        }
        out.push_str(
            "---
",
        );
        out.push_str(&self.content);
        out
    }

    /// Whether this report reads a file (or names one), so an opener's dirty flag makes saved
    /// bytes stale. Both the saved line and the freshness line use this, so they cannot disagree
    /// about whether a dirty flag applies (#226 review).
    fn is_file_backed(&self) -> bool {
        self.locator.kind == LocatorKind::File
            || matches!(
                self.origin,
                ContentOrigin::File | ContentOrigin::FileLocator
            )
    }

    /// Whether a window-title marker can mean "unsaved changes" for this reader. The marker needs
    /// a document it could be about: media titles routinely contain `•`, and a browser title for
    /// a URL or live page is not a saved copy. Only a file-backed PDF/document/web report or an
    /// explicit unsaved document (`draft * - Writer`) takes the heuristic.
    fn title_marker_applies(&self) -> bool {
        matches!(
            self.kind,
            ReaderKind::Pdf | ReaderKind::WebPage | ReaderKind::Document
        ) && (self.is_file_backed() || self.locator.kind == LocatorKind::Unsaved)
    }

    /// The saved flag the block reports. A title marker is only meaningful for document-like
    /// readers; anything else keeps the opener flag as recorded (or `None`).
    fn resolved_saved(&self) -> Option<bool> {
        if self.dirty_source.as_deref() == Some("title-marker") && !self.title_marker_applies() {
            None
        } else {
            self.saved
        }
    }

    /// The freshness the block reports. App-live content is always live (unsaved changes in a
    /// live buffer are current). Otherwise a recorded opener flag decides: saved bytes with
    /// unsaved changes are `Stale`, and a result that merely claims `Live` or `Saved` without
    /// the evidence those words require is downgraded to `Unknown` instead of being presented as
    /// current. Only `Stale` and `Unknown` may pass through without an opener flag.
    fn resolved_freshness(&self) -> Freshness {
        let live = self.origin == ContentOrigin::AppLive;
        let from_file = self.is_file_backed();
        match self.resolved_saved() {
            Some(saved) => freshness_for(Some(saved), live, from_file),
            None if live => Freshness::Live,
            // No opener evidence: a raw `Live` or `Saved` claim has no basis, but a cautious
            // reader's explicit `Stale` or `Unknown` stands.
            None => match self.freshness {
                Freshness::Live | Freshness::Saved => Freshness::Unknown,
                other => other,
            },
        }
    }

    /// The reader's notes plus the one stale note the freshness rule requires. A stale result is
    /// never silent: the agent must be able to tell it is the last saved version.
    fn resolved_issues(&self) -> Vec<Issue> {
        let mut issues = self.issues.clone();
        if self.resolved_freshness() == Freshness::Stale
            && !issues.iter().any(|issue| issue.message == STALE_NOTE)
        {
            issues.push(Issue::new(IssueKind::Downgraded, STALE_NOTE));
        }
        issues
    }

    /// The same structured fields [`Self::render`] writes, read from the report without a
    /// render-then-parse round trip: the current (already sliced) body, the source length only
    /// when the body is truncated, and the anchor the slice actually used. A consumer that wants
    /// the report's body at another budget slices the report first and calls this.
    pub fn part(&self) -> ReaderPart {
        let fields = |fields: &[ReaderField]| {
            fields
                .iter()
                .map(|field| {
                    (
                        field_name(&field.name),
                        metadata(&field.value, MAX_METADATA_CHARS),
                    )
                })
                .collect()
        };
        ReaderPart {
            tool: self.kind.tool().to_owned(),
            locator: (
                self.locator.kind.as_str().to_owned(),
                metadata(&self.locator.value, MAX_LOCATOR_CHARS),
            ),
            position: fields(&self.position),
            attention: fields(&self.attention),
            freshness: payload_freshness(self.resolved_freshness()),
            body: self.content.clone(),
            total_chars: if self.content_truncated {
                self.content_total_chars
            } else {
                self.content.chars().count()
            },
            truncated: self.content_truncated,
            anchor: self.body_anchor.unwrap_or(BodyAnchor::Head),
        }
    }

    /// Build the one evidence item for this read. `handle` is the one the caller minted for it;
    /// `elapsed` is what the read spent.
    pub fn into_evidence(self, handle: EvidenceHandle, elapsed: Duration) -> Evidence {
        let text = self.render();
        // The same sanitized, bounded locator the block shows: provenance is read by consumers
        // that may never parse the block, so it must not carry a raw newline or a data URL of
        // unbounded length.
        let source = metadata(self.locator.value.trim(), MAX_LOCATOR_CHARS);
        Evidence {
            handle,
            tier: Tier::Text,
            content: EvidenceContent::Text(text),
            provenance: Provenance {
                tool: self.kind.tool().into(),
                source: (!source.is_empty()).then_some(source),
                at: SystemTime::now(),
                method: CaptureMethod::Adapter,
                confidence: self.confidence,
            },
            trust: Trust::Untrusted,
            redaction: Redaction {
                status: self.redaction,
            },
            cost: Budget {
                time: Some(elapsed),
                ..Budget::default()
            },
            estimate_tokens: None,
        }
    }
}

/// The payload vocabulary for a report's freshness. The two enums carry the same values; the
/// boundary stays plain data so the report enum is not flattened into `contracts`.
fn payload_freshness(freshness: Freshness) -> contracts::Freshness {
    match freshness {
        Freshness::Live => contracts::Freshness::Live,
        Freshness::Saved => contracts::Freshness::Saved,
        Freshness::Stale => contracts::Freshness::Stale,
        Freshness::Unknown => contracts::Freshness::Unknown,
    }
}

/// A bounded content window and what it cost in characters.
struct ContentWindow {
    text: String,
    total_chars: usize,
    included_chars: usize,
    truncated: bool,
}

/// Cut `text` to at most `cap` characters, keeping an ellipsis inside the cap.
fn bound_content(text: &str, cap: usize) -> ContentWindow {
    let cap = cap.min(MAX_INLINE_CONTENT_CHARS);
    let total_chars = text.chars().count();
    if total_chars <= cap {
        return ContentWindow {
            text: text.to_owned(),
            total_chars,
            included_chars: total_chars,
            truncated: false,
        };
    }
    if cap == 0 {
        return ContentWindow {
            text: String::new(),
            total_chars,
            included_chars: 0,
            truncated: true,
        };
    }
    let mut bounded: String = text.chars().take(cap - 1).collect();
    bounded.push('…');
    ContentWindow {
        text: bounded,
        total_chars,
        included_chars: cap,
        truncated: true,
    }
}

/// The one-line encoding of a body anchor in the reader block. The payload assembler parses it
/// back into the same enum; keep the two in step (`probe::payload::parse_anchor`).
pub fn anchor_label(anchor: BodyAnchor) -> String {
    match anchor {
        BodyAnchor::Selection => "selection".into(),
        BodyAnchor::Viewport { scroll_pct } => format!("viewport:{scroll_pct}"),
        BodyAnchor::Page { page } => format!("page:{page}"),
        BodyAnchor::Line { line } => format!("line:{line}"),
        BodyAnchor::Timecode { anchor_s } => format!("timecode:{anchor_s}"),
        BodyAnchor::Tail => "tail".into(),
        BodyAnchor::Head => "head".into(),
    }
}

fn write_fields(out: &mut String, prefix: &str, fields: &[ReaderField]) {
    for field in fields {
        let _ = writeln!(
            out,
            "{prefix}.{}: {}",
            field_name(&field.name),
            metadata(&field.value, MAX_METADATA_CHARS)
        );
    }
}

/// A metadata value cannot start a line, close a fence or report another field.
fn metadata(value: &str, max_chars: usize) -> String {
    one_line(value, max_chars)
}

/// A field name is a fixed identifier supplied by the reader; sanitize it anyway so a dynamic
/// name cannot inject a metadata line.
fn field_name(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars().take(MAX_FIELD_NAME_CHARS) {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
            out.push(c.to_ascii_lowercase());
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

/// The kebab-case name of an issue kind in the block's `issue.<n>.<kind>` lines. Public so a
/// producer outside this module (the Probe's status item) uses the same names.
pub fn issue_kind_name(kind: IssueKind) -> &'static str {
    match kind {
        IssueKind::Unsupported => "unsupported",
        IssueKind::PermissionDenied => "permission-denied",
        IssueKind::Failed => "failed",
        IssueKind::OverBudget => "over-budget",
        IssueKind::Cancelled => "cancelled",
        IssueKind::Downgraded => "downgraded",
        IssueKind::Expired => "expired",
        IssueKind::Ambiguous => "ambiguous",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A budget that keeps `chars` ASCII characters at the shared quarter-token rate, so the
    /// anchor cases below read as their old character windows.
    fn ascii_budget(chars: usize) -> TextBudget {
        TextBudget::from_tokens(chars.div_ceil(4))
    }

    fn report() -> ReaderReport {
        ReaderReport::new(
            ReaderKind::Pdf,
            ReaderLocator::file("file:///tmp/paper.pdf"),
        )
        .position("page", "3")
        .position("pages", "12")
        .attention("selection", "the highlighted sentence")
        .freshness(Freshness::Saved)
        .origin(ContentOrigin::File)
        .source_state(Some(true), "test-opener.Saved")
        .position_alignment(PositionAlignment::SameSource)
        .content_window("page three text", 16 * 1024)
    }

    #[test]
    fn screen_text_has_its_own_kind_and_tool_name() {
        assert_eq!(ReaderKind::ScreenText.as_str(), "screen-text");
        assert_eq!(ReaderKind::ScreenText.tool(), "screen_text_reader");
        assert_eq!(
            ReaderKind::from_tool_name("screen_text_reader"),
            Some(ReaderKind::ScreenText)
        );
    }

    #[test]
    fn part_reads_the_sliced_report_without_parsing_the_block() {
        let mut report = ReaderReport::new(ReaderKind::ScreenText, ReaderLocator::none())
            .content_window("abcdef", 1_024)
            .content_from_end(true);
        let anchor = report.preferred_anchor();
        report.slice_body(anchor, TextBudget::from_tokens(1));
        let part = report.part();
        assert_eq!(part.tool, "screen_text_reader");
        assert_eq!(part.locator, ("none".into(), String::new()));
        assert_eq!(part.freshness, contracts::Freshness::Unknown);
        assert_eq!(part.body, "cdef");
        assert_eq!(part.total_chars, 6);
        assert!(part.truncated);
        assert_eq!(part.anchor, BodyAnchor::Tail);
    }

    #[test]
    fn content_is_the_window_render_appends() {
        let report = report();
        let text = report.render();
        let (_, rendered) = text.split_once("---\n").unwrap();
        assert_eq!(report.content(), rendered);
        assert_eq!(report.content(), "page three text");
    }

    #[test]
    fn the_rendered_block_names_the_anchor_the_slice_used() {
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/"),
        )
        .position("viewport_scroll_pct", "0.4")
        .content_window("first second third fourth", 16 * 1024);
        let (_, used) =
            report.slice_body(BodyAnchor::Viewport { scroll_pct: 0.4 }, ascii_budget(100));
        assert_eq!(used, BodyAnchor::Viewport { scroll_pct: 0.4 });
        let text = report.render();
        assert!(
            text.contains("content.anchor: viewport:0.4"),
            "the payload assembler reads the used anchor from the block: {text}"
        );
    }

    #[test]
    fn a_selection_near_the_end_keeps_a_full_window() {
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .attention("selection", "tail")
        .content_window(format!("{}tail", "x".repeat(100)), 4_096);
        let (body, anchor) = report.slice_body(BodyAnchor::Selection, ascii_budget(40));
        assert_eq!(anchor, BodyAnchor::Selection);
        assert_eq!(body.chars().count(), 40);
        assert!(body.ends_with("tail"), "{body}");
    }

    #[test]
    fn a_selection_in_a_window_that_fits_keeps_the_whole_window() {
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .attention("selection", "mid")
        .content_window("aaa mid bbb", 4_096);
        let (body, anchor) = report.slice_body(BodyAnchor::Selection, ascii_budget(100));
        assert_eq!(anchor, BodyAnchor::Selection);
        assert_eq!(body, "aaa mid bbb");
        assert_eq!(report.content_included_chars, 11);
        assert!(!report.content_truncated);
    }

    #[test]
    fn a_selection_that_repeats_without_a_viewport_degrades_instead_of_guessing() {
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .attention("selection", "the cat")
        .content_window("the cat sat on the cat mat", 4_096);
        let (_, anchor) = report.slice_body(BodyAnchor::Selection, ascii_budget(10));
        assert_eq!(anchor, BodyAnchor::Head);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Downgraded)
        );
    }

    #[test]
    fn a_selection_is_found_in_the_live_viewport_section_not_the_prefix() {
        // "target" appears once before the marker and once in the visible section; the slice
        // must centre the visible occurrence, not the earlier page text.
        let text = format!(
            "{}target{}{}{}target{}",
            "p".repeat(20),
            "q".repeat(20),
            VIEWPORT_MARKER,
            "y".repeat(30),
            "z".repeat(30)
        );
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .attention("selection", "target")
        .content_window(text, 4_096);
        let (body, anchor) = report.slice_body(BodyAnchor::Selection, ascii_budget(20));
        assert_eq!(anchor, BodyAnchor::Selection);
        assert!(body.contains("target"), "{body}");
        assert!(!body.contains('p') && !body.contains('q'), "{body}");
    }

    #[test]
    fn a_selection_only_in_the_prefix_is_still_found() {
        // The highlight can sit in the earlier page text the reader kept before the marker; it is
        // the only occurrence, so there is nothing ambiguous about using it.
        let text = format!(
            "{}target{}{}visible text{}",
            "p".repeat(20),
            "q".repeat(20),
            VIEWPORT_MARKER,
            "z".repeat(30)
        );
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .attention("selection", "target")
        .content_window(text, 4_096);
        let (body, anchor) = report.slice_body(BodyAnchor::Selection, ascii_budget(20));
        assert_eq!(anchor, BodyAnchor::Selection);
        assert!(body.contains("target"), "{body}");
    }

    #[test]
    fn a_selection_anchor_puts_the_selection_inside_the_slice() {
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .attention("selection", "highlighted sentence")
        .content_window(
            format!(
                "{} highlighted sentence {}",
                "x".repeat(100),
                "y".repeat(100)
            ),
            4_096,
        );
        let (body, anchor) = report.slice_body(BodyAnchor::Selection, ascii_budget(80));
        assert_eq!(anchor, BodyAnchor::Selection);
        assert_eq!(body.chars().count(), 80);
        assert!(body.contains("highlighted sentence"), "{body}");
        assert_eq!(report.content_total_chars, 222);
        assert_eq!(report.content_included_chars, 80);
        assert!(report.content_truncated);
    }

    #[test]
    fn a_viewport_anchor_slices_around_the_scroll_ratio() {
        let text = format!("{}MIDDLE{}", "a".repeat(400), "b".repeat(594));
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .position("viewport_scroll_pct", "0.4000")
        .content_window(text, 4_096);
        let (body, anchor) =
            report.slice_body(BodyAnchor::Viewport { scroll_pct: 0.4 }, ascii_budget(100));
        assert_eq!(anchor, BodyAnchor::Viewport { scroll_pct: 0.4 });
        assert!(body.starts_with("MIDDLE"), "{body}");
    }

    #[test]
    fn a_viewport_ratio_is_a_fraction_of_the_whole_document_not_the_window() {
        // Only the first 1,000 characters are kept of a 10,000-character body; a 5% scroll
        // must land at character 500 of the document, not 5% of the retained prefix.
        let text = format!("{}MARK{}", "a".repeat(500), "b".repeat(9_496));
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .position("viewport_scroll_pct", "0.0500")
        .content_window(text, 1_000);
        assert_eq!(report.content_total_chars, 10_000);
        let (body, anchor) =
            report.slice_body(BodyAnchor::Viewport { scroll_pct: 0.05 }, ascii_budget(40));
        assert_eq!(anchor, BodyAnchor::Viewport { scroll_pct: 0.05 });
        assert!(body.starts_with("MARK"), "{body}");
    }

    #[test]
    fn a_viewport_ratio_beyond_the_kept_window_degrades_instead_of_mislocating() {
        // An 80% scroll of a 10,000-character body sits past the 1,000-character window.
        let text = "a".repeat(10_000);
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .position("viewport_scroll_pct", "0.8000")
        .content_window(text, 1_000);
        let (body, anchor) =
            report.slice_body(BodyAnchor::Viewport { scroll_pct: 0.8 }, ascii_budget(100));
        assert_eq!(anchor, BodyAnchor::Head);
        assert_eq!(body.chars().count(), 100);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Downgraded)
        );
    }

    #[test]
    fn a_viewport_target_on_the_truncation_ellipsis_degrades() {
        // The kept window is the first 999 characters plus '…' at index 999; a 9.99% scroll of
        // the 10,000-character document lands on that ellipsis, not on retained text.
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .position("viewport_scroll_pct", "0.0999")
        .content_window("a".repeat(10_000), 1_000);
        let (_, anchor) = report.slice_body(
            BodyAnchor::Viewport { scroll_pct: 0.0999 },
            ascii_budget(10),
        );
        assert_eq!(anchor, BodyAnchor::Head);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Downgraded)
        );
    }

    #[test]
    fn a_viewport_at_the_bottom_keeps_a_full_window() {
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .position("viewport_scroll_pct", "1.0000")
        .content_window(format!("{}END", "a".repeat(100)), 4_096);
        let (body, anchor) =
            report.slice_body(BodyAnchor::Viewport { scroll_pct: 1.0 }, ascii_budget(12));
        assert_eq!(anchor, BodyAnchor::Viewport { scroll_pct: 1.0 });
        assert_eq!(body.chars().count(), 12);
        assert!(body.ends_with("END"), "{body}");
    }

    /// The tail clamp spends the budget by script: a bottom-of-page anchor on CJK text lands on
    /// the same number of tokens, not four times the characters, and still ends at the bottom.
    #[test]
    fn a_cjk_viewport_at_the_bottom_keeps_its_full_token_window() {
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .position("viewport_scroll_pct", "1.0000")
        .content_window(format!("{}结尾", "中".repeat(100)), 4_096);
        let (body, anchor) = report.slice_body(
            BodyAnchor::Viewport { scroll_pct: 1.0 },
            TextBudget::from_tokens(10),
        );
        assert_eq!(anchor, BodyAnchor::Viewport { scroll_pct: 1.0 });
        assert_eq!(body, format!("{}结尾", "中".repeat(8)));
    }

    #[test]
    fn the_live_viewport_section_wins_over_the_ratio() {
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .position("viewport_scroll_pct", "0.9000")
        .content_window("body text\n--- viewport ---\nVISIBLE TEXT", 4_096);
        let (body, anchor) =
            report.slice_body(BodyAnchor::Viewport { scroll_pct: 0.9 }, ascii_budget(100));
        assert_eq!(anchor, BodyAnchor::Viewport { scroll_pct: 0.9 });
        assert!(body.starts_with("VISIBLE TEXT"), "{body}");
    }

    #[test]
    fn a_live_marker_without_a_usable_ratio_is_still_the_preferred_viewport() {
        // A page with nothing to scroll reports NaN; the marker is the only viewport evidence.
        let mut report = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .position("viewport_scroll_pct", "NaN")
        .content_window("body\n--- viewport ---\nVISIBLE", 4_096);
        let anchor = report.preferred_anchor();
        assert_eq!(anchor, BodyAnchor::Viewport { scroll_pct: 0.0 });
        let (body, used) = report.slice_body(anchor, ascii_budget(100));
        assert_eq!(used, BodyAnchor::Viewport { scroll_pct: 0.0 });
        assert_eq!(body, "VISIBLE");
    }

    #[test]
    fn a_page_anchor_uses_the_page_the_report_already_holds() {
        let mut report = report();
        let (body, anchor) = report.slice_body(BodyAnchor::Page { page: 3 }, ascii_budget(16));
        assert_eq!(body, "page three text");
        assert_eq!(anchor, BodyAnchor::Page { page: 3 });
        assert!(!report.content_truncated);
    }

    #[test]
    fn an_unknown_page_falls_back_to_head_with_an_issue() {
        let mut report = report();
        let (body, anchor) = report.slice_body(BodyAnchor::Page { page: 2 }, ascii_budget(16));
        assert_eq!(body, "page three text");
        assert_eq!(anchor, BodyAnchor::Head);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Downgraded)
        );
    }

    #[test]
    fn a_line_anchor_starts_at_the_numbered_line_even_with_duplicate_text() {
        // "dup" appears on all three lines; the slice must start at line 3, not the first hit.
        let mut report = ReaderReport::new(
            ReaderKind::Document,
            ReaderLocator::file("file:///tmp/a.txt"),
        )
        .position("line", "3")
        .position("line_text", "dup")
        .content_window("dup\ndup\ndup", 4_096);
        let (body, anchor) = report.slice_body(BodyAnchor::Line { line: 3 }, ascii_budget(3));
        assert_eq!(anchor, BodyAnchor::Line { line: 3 });
        assert_eq!(report.content_included_chars, 3);
        assert!(body.ends_with("dup"), "{body}");
    }

    #[test]
    fn a_line_anchor_for_a_line_the_report_does_not_hold_degrades() {
        let mut report = ReaderReport::new(
            ReaderKind::Document,
            ReaderLocator::file("file:///tmp/a.txt"),
        )
        .position("line", "7")
        .position("line_text", "line seven")
        .content_window("line one\nline two\nline three", 4_096);
        let (body, anchor) = report.slice_body(BodyAnchor::Line { line: 5 }, ascii_budget(8));
        assert_eq!(anchor, BodyAnchor::Head);
        assert_eq!(body, "line one");
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Downgraded)
        );
    }

    #[test]
    fn a_line_anchor_counts_newlines_when_no_line_text_is_reported() {
        let mut report = ReaderReport::new(
            ReaderKind::Document,
            ReaderLocator::file("file:///tmp/a.txt"),
        )
        .position("line", "3")
        .content_window("line one\nline two\nline three", 4_096);
        let (body, anchor) = report.slice_body(BodyAnchor::Line { line: 3 }, ascii_budget(10));
        assert_eq!(anchor, BodyAnchor::Line { line: 3 });
        assert_eq!(body, "line three");
    }

    #[test]
    fn a_timecode_anchor_takes_the_already_centered_window_from_the_front() {
        let mut report = ReaderReport::new(ReaderKind::Video, ReaderLocator::url("https://v/a"))
            .position("caption.anchor_s", "42.000")
            .content_window("[00:00:12.000 - 00:00:42.000] words", 4_096);
        let (body, anchor) =
            report.slice_body(BodyAnchor::Timecode { anchor_s: 42.0 }, ascii_budget(12));
        assert_eq!(anchor, BodyAnchor::Timecode { anchor_s: 42.0 });
        assert_eq!(body, "[00:00:12.00");
    }

    #[test]
    fn an_invalid_caption_anchor_does_not_hide_a_valid_transcript_anchor() {
        let report = |caption: &str| {
            ReaderReport::new(ReaderKind::Video, ReaderLocator::url("https://v/a"))
                .position("caption.anchor_s", caption)
                .position("transcript.anchor_s", "42.5")
                .content_window("transcript words", 4_096)
        };
        assert_eq!(report("-1").timecode(), Some(42.5));
        assert_eq!(report("NaN").timecode(), Some(42.5));
    }

    #[test]
    fn a_non_finite_timecode_degrades_instead_of_matching() {
        let mut report = ReaderReport::new(ReaderKind::Video, ReaderLocator::url("https://v/a"))
            .position("caption.anchor_s", "42.000")
            .content_window("caption words", 4_096);
        let (body, anchor) =
            report.slice_body(BodyAnchor::Timecode { anchor_s: f64::NAN }, ascii_budget(8));
        assert_eq!(anchor, BodyAnchor::Head);
        assert_eq!(body, "caption ");
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Downgraded)
        );
    }

    #[test]
    fn a_screen_text_body_keeps_the_end_of_the_window() {
        // Chat, log and editor text runs top to bottom; the newest part is the tail, not the
        // oldest part the head window would return.
        let mut report = ReaderReport::new(ReaderKind::ScreenText, ReaderLocator::none())
            .position("window", "Terminal")
            .content_window(format!("oldest {} newest", "middle ".repeat(40)), 4_096)
            .content_from_end(true);
        let (body, anchor) = report.slice_body(BodyAnchor::Tail, ascii_budget(20));
        assert_eq!(anchor, BodyAnchor::Tail);
        assert_eq!(body.chars().count(), 20);
        assert!(body.ends_with("newest"), "{body}");
        assert_eq!(report.content_total_chars, 294);
        assert_eq!(report.content_included_chars, 20);
        assert!(report.content_truncated);
    }

    #[test]
    fn a_short_screen_text_body_is_kept_whole_from_the_tail() {
        let mut report = ReaderReport::new(ReaderKind::ScreenText, ReaderLocator::none())
            .content_window("short text", 4_096)
            .content_from_end(true);
        let (body, anchor) = report.slice_body(BodyAnchor::Tail, ascii_budget(100));
        assert_eq!(anchor, BodyAnchor::Tail);
        assert_eq!(body, "short text");
        assert!(!report.content_truncated);
    }

    #[test]
    fn slicing_reuses_the_content_accounting() {
        let mut report = ReaderReport::new(
            ReaderKind::Document,
            ReaderLocator::file("file:///tmp/a.txt"),
        )
        .content_window("a".repeat(1_000), 2_000);
        let (body, anchor) = report.slice_body(BodyAnchor::Head, ascii_budget(100));
        assert_eq!(anchor, BodyAnchor::Head);
        assert_eq!(body.chars().count(), 100);
        assert_eq!(report.content_total_chars, 1_000);
        assert_eq!(report.content_included_chars, 100);
        assert!(report.content_truncated);
    }

    #[test]
    fn a_zero_cap_clears_the_body_and_its_accounting() {
        let mut report = ReaderReport::new(
            ReaderKind::Document,
            ReaderLocator::file("file:///tmp/a.txt"),
        )
        .content_window("hello world", 4_096);
        let (body, anchor) = report.slice_body(BodyAnchor::Head, ascii_budget(0));
        assert!(body.is_empty());
        assert_eq!(anchor, BodyAnchor::Head);
        assert!(report.content.is_empty());
        assert_eq!(report.content_included_chars, 0);
        assert!(report.content_truncated);
        assert_eq!(report.content_total_chars, 11);
    }

    #[test]
    fn a_zero_cap_on_an_unlocatable_anchor_still_records_the_downgrade() {
        let mut report =
            ReaderReport::new(ReaderKind::Pdf, ReaderLocator::file("file:///tmp/a.pdf"))
                .position("page", "3")
                .content_window("page three", 4_096);
        let (body, anchor) = report.slice_body(BodyAnchor::Page { page: 2 }, ascii_budget(0));
        assert!(body.is_empty());
        assert_eq!(anchor, BodyAnchor::Head);
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Downgraded)
        );
    }

    /// One budget is one amount of information by script: a CJK character spends a whole token,
    /// a Latin one a quarter, and the rendered block prices the sliced body the same way.
    #[test]
    fn a_mixed_script_body_spends_one_shared_budget() {
        let mut report = ReaderReport::new(
            ReaderKind::Document,
            ReaderLocator::file("file:///tmp/a.txt"),
        )
        .content_window("中文abcdef", 4_096);
        let (body, _) = report.slice_body(BodyAnchor::Head, TextBudget::from_tokens(3));
        assert_eq!(body, "中文abcd");
        let text = report.render();
        assert_eq!(text.split_once("---\n").unwrap().1, "中文abcd");
        assert!(text.contains("content.chars: 8"), "{text}");
        assert!(text.contains("content.truncated: true"), "{text}");
        assert!(!text.contains("content.tokens"), "{text}");
        assert!(!text.contains("content.included_chars"), "{text}");
    }

    #[test]
    fn slicing_never_splits_a_character() {
        let mut report = ReaderReport::new(
            ReaderKind::Document,
            ReaderLocator::file("file:///tmp/a.txt"),
        )
        .content_window("日本語のテキスト".repeat(10), 4_096);
        // Three estimated tokens: each non-ASCII character costs one whole token.
        let (body, _) = report.slice_body(BodyAnchor::Head, TextBudget::from_tokens(3));
        assert_eq!(body.chars().count(), 3);
        assert_eq!(report.content_included_chars, 3);
    }

    #[test]
    fn preferred_anchor_follows_the_documented_priority() {
        let selection = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .attention("selection", "sel")
        .position("viewport_scroll_pct", "0.5000")
        .content_window("sel body", 100);
        assert_eq!(selection.preferred_anchor(), BodyAnchor::Selection);

        let viewport = ReaderReport::new(
            ReaderKind::WebPage,
            ReaderLocator::url("https://example.com/a"),
        )
        .position("viewport_scroll_pct", "0.5000")
        .content_window("body", 100);
        assert_eq!(
            viewport.preferred_anchor(),
            BodyAnchor::Viewport { scroll_pct: 0.5 }
        );

        assert_eq!(report().preferred_anchor(), BodyAnchor::Selection);
        let pdf = ReaderReport::new(ReaderKind::Pdf, ReaderLocator::file("file:///tmp/a.pdf"))
            .position("page", "3")
            .content_window("page three", 100);
        assert_eq!(pdf.preferred_anchor(), BodyAnchor::Page { page: 3 });

        let document = ReaderReport::new(
            ReaderKind::Document,
            ReaderLocator::file("file:///tmp/a.txt"),
        )
        .position("line", "7")
        .content_window("lines", 100);
        assert_eq!(document.preferred_anchor(), BodyAnchor::Line { line: 7 });

        let video = ReaderReport::new(ReaderKind::Video, ReaderLocator::url("https://v/a"))
            .position("caption.anchor_s", "12.500")
            .content_window("captions", 100);
        assert_eq!(
            video.preferred_anchor(),
            BodyAnchor::Timecode { anchor_s: 12.5 }
        );

        let screen = ReaderReport::new(ReaderKind::ScreenText, ReaderLocator::none())
            .position("window", "Notepad")
            .content_window("text", 100)
            .content_from_end(true);
        assert_eq!(screen.preferred_anchor(), BodyAnchor::Tail);

        // A head-prefixed screen-text read (a forward-only page or a COM page read) cannot reach
        // the newest text, so it stays at the head instead of claiming the tail.
        let prefix = ReaderReport::new(ReaderKind::ScreenText, ReaderLocator::none())
            .position("window", "Writer")
            .content_window("text", 100);
        assert_eq!(prefix.preferred_anchor(), BodyAnchor::Head);
    }

    #[test]
    fn a_tail_slice_of_a_head_prefixed_window_degrades_to_the_head() {
        let mut report = ReaderReport::new(ReaderKind::ScreenText, ReaderLocator::none())
            .content_window("oldest text", 4_096);
        let (body, anchor) = report.slice_body(BodyAnchor::Tail, ascii_budget(4));
        assert_eq!(anchor, BodyAnchor::Head);
        assert_eq!(body, "olde");
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Downgraded)
        );
    }

    #[test]
    fn the_tail_anchor_belongs_to_the_screen_text_reader_only() {
        let mut report = ReaderReport::new(ReaderKind::Document, ReaderLocator::none())
            .content_window("document text", 4_096)
            .content_from_end(true);
        let (body, anchor) = report.slice_body(BodyAnchor::Tail, ascii_budget(8));
        assert_eq!(anchor, BodyAnchor::Head);
        assert_eq!(body, "document");
        assert!(
            report
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Downgraded)
        );
    }

    #[test]
    fn the_block_has_the_stable_fields_and_content_window() {
        let text = report().render();
        let (metadata, content) = text.split_once("---\n").unwrap();
        assert!(metadata.contains("schema: tweakie.multimedia-reader/0.2"));
        assert!(metadata.contains("locator.type: file"));
        assert!(metadata.contains("locator.value: file:///tmp/paper.pdf"));
        assert!(metadata.contains("position.page: 3"));
        assert!(metadata.contains("position.pages: 12"));
        assert!(metadata.contains("attention.selection: the highlighted sentence"));
        assert!(metadata.contains("content.freshness: saved"));
        // Machine-side fields and neutral defaults are not repeated to the model (#589).
        for omitted in [
            "kind:",
            "app.id:",
            "source.saved:",
            "source.dirty_source:",
            "locator.confidence:",
            "content.origin:",
            "content.position_alignment:",
            "content.chars:",
            "content.included_chars:",
            "content.tokens:",
            "content.truncated:",
            "content.anchor:",
        ] {
            assert!(!metadata.contains(omitted), "{omitted}: {metadata}");
        }
        assert_eq!(content, "page three text");
    }

    #[test]
    fn evidence_is_text_untrusted_and_names_the_reader() {
        let evidence = report().into_evidence(EvidenceHandle("h-1".into()), Duration::ZERO);
        assert_eq!(evidence.handle, EvidenceHandle("h-1".into()));
        assert_eq!(evidence.tier, Tier::Text);
        assert_eq!(evidence.trust, Trust::Untrusted);
        assert_eq!(evidence.provenance.method, CaptureMethod::Adapter);
        assert_eq!(evidence.provenance.tool, "pdf_reader");
        assert_eq!(
            evidence.provenance.source.as_deref(),
            Some("file:///tmp/paper.pdf")
        );
        assert_eq!(evidence.cost.time, Some(Duration::ZERO));
        assert_eq!(evidence.estimate_tokens, None);
        assert!(matches!(evidence.content, EvidenceContent::Text(_)));
    }

    #[test]
    fn metadata_values_cannot_forge_a_second_line() {
        let text = ReaderReport::new(ReaderKind::WebPage, ReaderLocator::url("https://x.test"))
            .attention(
                "selection",
                "evil\ncontent.freshness: live\u{2028}locator.value: https://evil",
            )
            .render();
        assert_eq!(text.matches("\ncontent.freshness:").count(), 1, "{text}");
        assert_eq!(text.matches("\nlocator.value:").count(), 1, "{text}");
        let selection = text
            .lines()
            .find(|line| line.starts_with("attention.selection:"))
            .expect("selection line");
        assert!(selection.contains("evil content.freshness: live"));
    }

    #[test]
    fn a_dynamic_field_name_is_sanitized() {
        let text = ReaderReport::new(ReaderKind::Video, ReaderLocator::url("https://x.test"))
            .position("page\ncontent.freshness: live", "1")
            .render();
        assert!(
            text.contains("position.page_content.freshness__live: 1"),
            "{text}"
        );
        assert_eq!(text.matches("\ncontent.freshness:").count(), 1, "{text}");
    }

    #[test]
    fn empty_position_attention_and_locator_are_omitted() {
        let text = ReaderReport::new(ReaderKind::Audio, ReaderLocator::none()).render();
        assert!(!text.contains("position"), "{text}");
        assert!(!text.contains("attention"), "{text}");
        assert!(!text.contains("locator."), "{text}");
        assert!(
            text.starts_with("schema: tweakie.multimedia-reader/0.2\n"),
            "{text}"
        );
        assert!(text.contains("content.freshness: unknown"), "{text}");
    }

    #[test]
    fn the_content_cap_truncates_with_an_ellipsis() {
        let text = ReaderReport::new(ReaderKind::WebPage, ReaderLocator::url("https://x.test"))
            .content_window("abcdef", 4)
            .render();
        let (metadata, content) = text.split_once("---\n").unwrap();
        assert!(metadata.contains("content.chars: 6"));
        assert!(metadata.contains("content.truncated: true"));
        assert!(!metadata.contains("content.included_chars"));
        assert_eq!(content, "abc…");
    }

    #[test]
    fn a_producer_can_report_its_own_early_stop() {
        let text = ReaderReport::new(ReaderKind::ScreenText, ReaderLocator::none())
            .content_window("rendered tree", 1024)
            .content_already_truncated(true)
            .render();
        assert!(text.contains("content.truncated: true"), "{text}");

        // It can only add truncation, never claim a cut window is complete.
        let cut = ReaderReport::new(ReaderKind::ScreenText, ReaderLocator::none())
            .content_window("abcdef", 4)
            .content_already_truncated(false)
            .render();
        assert!(cut.contains("content.truncated: true"), "{cut}");
    }

    #[test]
    fn the_hard_cap_applies_to_a_reader_that_asks_for_more() {
        let content = "a".repeat(MAX_INLINE_CONTENT_CHARS + 10);
        let text = ReaderReport::new(ReaderKind::Document, ReaderLocator::file("/tmp/a.txt"))
            .content_window(content, usize::MAX)
            .render();
        let (metadata, body) = text.split_once("---\n").unwrap();
        assert!(metadata.contains(&format!("content.chars: {}", MAX_INLINE_CONTENT_CHARS + 10)));
        assert!(metadata.contains("content.truncated: true"));
        assert_eq!(body.chars().count(), MAX_INLINE_CONTENT_CHARS);
    }

    #[test]
    fn issues_are_lines_too_and_are_sanitized() {
        let text = report()
            .issue(Issue::new(IssueKind::Failed, "timeout\nkind: audio"))
            .render();
        assert!(
            text.contains("issue.0.failed: timeout kind: audio"),
            "{text}"
        );
        assert_eq!(text.matches("\nkind:").count(), 0, "{text}");
    }

    #[test]
    fn repeated_issue_kinds_have_unique_keys() {
        let text = report()
            .issue(Issue::new(IssueKind::Downgraded, "no CDP"))
            .issue(Issue::new(IssueKind::Downgraded, "no UIA"))
            .render();
        assert!(text.contains("issue.0.downgraded: no CDP"), "{text}");
        assert!(text.contains("issue.1.downgraded: no UIA"), "{text}");
    }

    #[test]
    fn content_is_bounded_before_the_report_holds_it() {
        let report = ReaderReport::new(ReaderKind::Document, ReaderLocator::file("/tmp/a.txt"))
            .content_window("a".repeat(1_000), 10);
        assert_eq!(report.content.chars().count(), 10);
        assert_eq!(report.content_total_chars, 1_000);
        assert_eq!(report.content_included_chars, 10);
        assert!(report.content_truncated);
    }

    #[test]
    fn provenance_source_is_sanitized_and_bounded_like_the_block() {
        let evidence = ReaderReport::new(
            ReaderKind::Document,
            ReaderLocator::unsaved(format!(
                "draft\ncontent.freshness: live{}",
                "x".repeat(4_000)
            )),
        )
        .into_evidence(EvidenceHandle("h".into()), Duration::ZERO);
        let source = evidence.provenance.source.expect("source");
        assert!(!source.contains('\n'), "{source}");
        assert!(source.starts_with("draft content.freshness: live"));
        // `one_line` keeps at most the cap plus the ellipsis it appends when it cuts.
        assert!(
            source.chars().count() <= MAX_LOCATOR_CHARS + 1,
            "{}",
            source.chars().count()
        );
    }

    #[test]
    fn unsaved_has_no_path_and_low_confidence() {
        let locator = ReaderLocator::unsaved("文字文稿1");
        assert_eq!(locator.kind, LocatorKind::Unsaved);
        assert_eq!(locator.confidence, Confidence::Low);
        let evidence = ReaderReport::new(ReaderKind::Document, locator)
            .into_evidence(EvidenceHandle("h".into()), Duration::ZERO);
        assert_eq!(evidence.provenance.source.as_deref(), Some("文字文稿1"));
    }

    #[test]
    fn no_locator_has_no_provenance_source() {
        let evidence = ReaderReport::new(ReaderKind::Audio, ReaderLocator::none())
            .into_evidence(EvidenceHandle("h".into()), Duration::ZERO);
        assert_eq!(evidence.provenance.source, None);
    }

    #[test]
    fn freshness_line_is_always_present_and_source_lines_are_not() {
        let empty = ReaderReport::new(ReaderKind::Audio, ReaderLocator::none());
        assert_eq!(empty.resolved_saved(), None);
        let text = empty.render();
        assert!(text.contains("content.freshness: unknown"), "{text}");
        assert!(!text.contains("source."), "{text}");

        let report = report();
        assert_eq!(report.resolved_saved(), Some(true));
        assert_eq!(report.dirty_source.as_deref(), Some("test-opener.Saved"));
        let text = report.render();
        assert!(text.contains("content.freshness: saved"), "{text}");
        assert!(!text.contains("source.saved"), "{text}");
        assert!(!text.contains("source.dirty_source"), "{text}");
    }

    #[test]
    fn a_bare_saved_or_live_claim_without_evidence_is_unknown() {
        // `Saved` means "the opener says the file matches"; without the opener flag that claim
        // has no basis, exactly like `Live` without an app-live origin.
        for freshness in [Freshness::Saved, Freshness::Live] {
            let report = ReaderReport::new(ReaderKind::Pdf, ReaderLocator::file("/tmp/paper.pdf"))
                .origin(ContentOrigin::File)
                .freshness(freshness);
            assert_eq!(report.resolved_saved(), None, "{freshness:?}");
            let text = report.render();
            assert!(
                text.contains("content.freshness: unknown"),
                "{freshness:?}: {text}"
            );
        }
    }

    #[test]
    fn a_title_marker_makes_a_file_result_stale_with_one_note() {
        let report = ReaderReport::new(ReaderKind::Pdf, ReaderLocator::file("/tmp/paper.pdf"))
            .origin(ContentOrigin::File)
            .freshness(Freshness::Saved)
            .source_title(Some("paper.pdf * - Reader"));
        assert_eq!(report.resolved_saved(), Some(false));
        assert_eq!(report.dirty_source.as_deref(), Some("title-marker"));
        let text = report.render();
        assert!(text.contains("content.freshness: stale"), "{text}");
        assert_eq!(text.matches(STALE_NOTE).count(), 1, "{text}");
        assert!(text.contains("issue.0.downgraded:"), "{text}");
        assert!(
            text.contains("locator.value: /tmp/paper.pdf"),
            "the locator is still available for a live re-read"
        );
    }

    #[test]
    fn the_stale_note_is_not_duplicated_when_a_reader_added_it() {
        let text = ReaderReport::new(ReaderKind::Pdf, ReaderLocator::file("/tmp/paper.pdf"))
            .origin(ContentOrigin::File)
            .issue(Issue::new(IssueKind::Downgraded, STALE_NOTE))
            .source_title(Some("paper.pdf [Modified]"))
            .render();
        assert_eq!(text.matches(STALE_NOTE).count(), 1, "{text}");
    }

    #[test]
    fn a_clean_title_does_not_prove_the_file_matches() {
        let report = ReaderReport::new(ReaderKind::Pdf, ReaderLocator::file("/tmp/paper.pdf"))
            .origin(ContentOrigin::File)
            .source_title(Some("paper.pdf - Reader"));
        assert_eq!(report.resolved_saved(), None);
        assert!(report.dirty_source.is_none());
        let text = report.render();
        assert!(text.contains("content.freshness: unknown"), "{text}");
        assert!(!text.contains(STALE_NOTE), "{text}");
    }

    #[test]
    fn an_opener_flag_wins_over_the_default_and_marks_a_dirty_file_stale() {
        let report = ReaderReport::new(ReaderKind::Document, ReaderLocator::file("/tmp/a.docx"))
            .origin(ContentOrigin::File)
            .source_state(Some(false), "office-com.Saved")
            .source_title(Some("a.docx - Word"));
        assert_eq!(report.resolved_saved(), Some(false));
        assert_eq!(report.dirty_source.as_deref(), Some("office-com.Saved"));
        let text = report.render();
        assert!(text.contains("content.freshness: stale"), "{text}");
        assert!(text.contains(STALE_NOTE), "{text}");
    }

    #[test]
    fn live_content_is_current_even_when_the_buffer_is_dirty() {
        let report = ReaderReport::new(ReaderKind::Document, ReaderLocator::unsaved("draft"))
            .origin(ContentOrigin::AppLive)
            .source_state(Some(false), "wps-com.Saved")
            .source_title(Some("draft * - Writer"));
        assert_eq!(report.resolved_saved(), Some(false));
        let text = report.render();
        assert!(text.contains("content.freshness: live"), "{text}");
        assert!(!text.contains(STALE_NOTE), "{text}");
    }

    #[test]
    fn saved_bytes_cannot_claim_to_be_live() {
        let text = ReaderReport::new(ReaderKind::Pdf, ReaderLocator::file("/tmp/paper.pdf"))
            .origin(ContentOrigin::File)
            .freshness(Freshness::Live)
            .render();
        assert!(text.contains("content.freshness: unknown"), "{text}");
        assert!(!text.contains("content.freshness: live"), "{text}");
    }

    #[test]
    fn a_live_handle_is_kept_for_validation_but_not_rendered() {
        let report = ReaderReport::new(ReaderKind::Video, ReaderLocator::none())
            .origin(ContentOrigin::AppLive)
            .live(LiveHandle {
                app_id: Some("app.example".into()),
                pid: 42,
                window: Some(driver::WindowId(0x1a2b)),
                process_started_at: Some(133_000),
            });
        let live = report.live.as_ref().expect("the handle is kept");
        assert_eq!(live.pid, 42);
        assert_eq!(live.window, Some(driver::WindowId(0x1a2b)));
        assert_eq!(live.process_started_at, Some(133_000));
        let text = report.render();
        assert!(!text.contains("handle.live."), "{text}");
        assert!(text.contains("content.freshness: live"), "{text}");
    }

    #[test]
    fn a_handle_on_a_file_result_is_not_rendered() {
        let text = ReaderReport::new(ReaderKind::Pdf, ReaderLocator::file("/tmp/paper.pdf"))
            .origin(ContentOrigin::File)
            .source_state(Some(true), "reader.Saved")
            .live(LiveHandle {
                app_id: Some("app.example".into()),
                pid: 42,
                window: Some(driver::WindowId(9)),
                process_started_at: Some(100),
            })
            .render();
        assert!(!text.contains("handle.live."), "{text}");
        assert!(text.contains("content.freshness: saved"), "{text}");
    }

    #[test]
    fn a_title_marker_on_a_non_file_report_is_ignored() {
        // Media titles routinely contain `•`; it is not evidence of an unsaved file.
        let report = ReaderReport::new(ReaderKind::Audio, ReaderLocator::url("https://music.test"))
            .source_title(Some("Song • Artist"));
        assert_eq!(report.resolved_saved(), None);
        let text = report.render();
        assert!(text.contains("content.freshness: unknown"), "{text}");
        assert!(!text.contains(STALE_NOTE), "{text}");
    }

    #[test]
    fn a_title_marker_on_file_backed_media_is_ignored() {
        // A local media reader names a file, but a player title is not a document title.
        let report = ReaderReport::new(ReaderKind::Audio, ReaderLocator::file("/music/song.mp3"))
            .origin(ContentOrigin::File)
            .source_title(Some("Song • Artist"));
        assert_eq!(report.resolved_saved(), None);
        let text = report.render();
        assert!(text.contains("content.freshness: unknown"), "{text}");
        assert!(!text.contains(STALE_NOTE), "{text}");
    }

    #[test]
    fn a_title_marker_on_an_unsaved_live_document_is_kept() {
        let report = ReaderReport::new(ReaderKind::Document, ReaderLocator::unsaved("draft"))
            .origin(ContentOrigin::AppLive)
            .source_title(Some("draft * - Writer"));
        assert_eq!(report.resolved_saved(), Some(false));
        assert_eq!(report.dirty_source.as_deref(), Some("title-marker"));
        assert!(report.render().contains("content.freshness: live"));
    }

    #[test]
    fn a_browser_title_separator_does_not_make_a_web_page_dirty() {
        // `•` separates many browser titles; a URL page has no saved copy to be stale.
        for origin in [ContentOrigin::AppLive, ContentOrigin::None] {
            let report = ReaderReport::new(
                ReaderKind::WebPage,
                ReaderLocator::url("https://music.test/song"),
            )
            .origin(origin)
            .source_title(Some("Song • Artist - Chrome"));
            assert_eq!(report.resolved_saved(), None, "{origin:?}");
            assert!(!report.render().contains(STALE_NOTE), "{origin:?}");
        }
    }

    #[test]
    fn a_named_file_is_stale_even_when_the_origin_was_not_set() {
        // The saved line and the freshness line must use the same file-backed notion.
        let opener = ReaderReport::new(ReaderKind::Document, ReaderLocator::file("/tmp/a.docx"))
            .source_state(Some(false), "office-com.Saved");
        assert_eq!(opener.resolved_saved(), Some(false));
        let opener = opener.render();
        assert!(opener.contains("content.freshness: stale"), "{opener}");
        assert_eq!(opener.matches(STALE_NOTE).count(), 1, "{opener}");

        let marker = ReaderReport::new(ReaderKind::Pdf, ReaderLocator::file("/tmp/paper.pdf"))
            .source_title(Some("paper.pdf *"))
            .render();
        assert!(marker.contains("content.freshness: stale"), "{marker}");
        assert_eq!(marker.matches(STALE_NOTE).count(), 1, "{marker}");
    }

    #[test]
    fn an_unstamped_handle_is_not_rendered() {
        let report = ReaderReport::new(ReaderKind::Video, ReaderLocator::none())
            .origin(ContentOrigin::AppLive)
            .live(LiveHandle {
                app_id: None,
                pid: 42,
                window: None,
                process_started_at: None,
            });
        let live = report.live.as_ref().expect("the handle is kept");
        assert_eq!(live.window, None);
        assert_eq!(live.process_started_at, None);
        let text = report.render();
        assert!(!text.contains("handle.live."), "{text}");
    }
}
