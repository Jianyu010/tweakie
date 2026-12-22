//! The bounded `content.read` channel for Word (part of #205).
//!
//! One read returns at most [`MAX_CONTENT_NODE_CHARS`] characters from one target — the
//! selection, its paragraph, or the current page — and a cursor when the target continues. The
//! read never starts Word, activates it, moves the selection or writes, and it never returns a
//! whole document: a long page is paged by cursor, one bounded chunk per call. Recognized
//! secrets are masked with the shared [`common::redact`] rule before the text leaves this crate;
//! the version hash covers the raw text so a later edit compares against what Word holds.
//!
//! The cursor is an absolute Word position; the ref names the document, target and chunk start,
//! so a ref from another document is refused rather than guessed at.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use common::redact;
use common::tokens::{window_around, window_forward};
use contracts::{Issue, IssueKind, TextBudget};
use sha1::{Digest, Sha1};

use super::super::live::{document_identity, fresh_guards, run_bounded};
use super::super::office::{OfficeApp, office_app};
use super::super::wps::{WpsApp, wps_app, wps_document_matches};
use super::{WORD_LIVE_TIMEOUT, WordDocument, document_id_of, edit};
use crate::readers::ReaderContext;

#[cfg(test)]
#[path = "content_tests.rs"]
mod tests;

#[cfg(windows)]
use super::content_com::ComBackend;

/// The Word-compatible automation server a content read attaches to. WPS Writer exposes the
/// same object model but no UI Automation document, so it reuses this reader unchanged apart
/// from the attach call; its refs use a `wps:` prefix and it never edits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WordChannel {
    Word,
    WpsWriter,
}

impl WordChannel {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Word => "Word",
            Self::WpsWriter => "WPS Writer",
        }
    }

    const fn ref_prefix(self) -> &'static str {
        match self {
            Self::Word => "word",
            Self::WpsWriter => "wps",
        }
    }

    const fn worker(self) -> &'static str {
        match self {
            Self::Word => "tweakie-word-content",
            Self::WpsWriter => "tweakie-wps-content",
        }
    }

    /// Whether the captured app belongs to this channel's server.
    pub(crate) fn matches(self, context: &ReaderContext) -> bool {
        match self {
            Self::Word => office_app(context) == Some(OfficeApp::Word),
            Self::WpsWriter => matches!(wps_app(context), Some(WpsApp::Writer)),
        }
    }
}

#[cfg(not(windows))]
pub(crate) struct ComBackend {
    channel: WordChannel,
}

#[cfg(not(windows))]
impl ComBackend {
    pub(crate) const fn new(channel: WordChannel) -> Self {
        Self { channel }
    }
}

#[cfg(not(windows))]
impl WordContentBackend for ComBackend {
    fn read(
        &self,
        _: WordTarget,
        _: Option<u32>,
        _: Option<Instant>,
        _: &common::Cancel,
    ) -> Result<Option<WordContentSnapshot>, Issue> {
        Err(Issue::new(
            IssueKind::Unsupported,
            format!(
                "{} content reads use COM on Windows; macOS needs a separate \
                 AppleScript/accessibility adapter",
                self.channel.label()
            ),
        ))
    }
}

/// The most characters one `content.read` node carries. A longer target continues at a cursor.
pub const MAX_CONTENT_NODE_CHARS: usize = 1_500;

/// How many Word position units one fetch may cover. Word counts UTF-16 units, so this holds
/// room for [`MAX_CONTENT_NODE_CHARS`] BMP characters before the character cut applies.
#[cfg(any(windows, test))]
pub(super) const CHUNK_UNITS: u32 = MAX_CONTENT_NODE_CHARS as u32 * 2;

/// How far before a slice's start the backend reads to tell whether the slice begins inside a
/// private-key block. The body is never returned to the model; it exists only for the guard.
#[cfg(any(windows, test))]
pub(super) const LOOKBACK_UNITS: u32 = 8_192;

/// What a read targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WordTarget {
    Selection,
    Paragraph,
    Page,
    /// The paragraph the selection touches and its two neighbours: the bounded window the
    /// proactive packet reads. Internal to a caller that passes the target directly; it is not
    /// parsed from a tool argument, a ref or a cursor, so a model cannot steer the window.
    ParagraphWindow,
    /// The document's main body story, independent of the live caret or selection. Internal to
    /// an apply's relocation scan; never parsed from a tool argument, a ref or a cursor.
    Body,
}

impl WordTarget {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Selection => "selection",
            Self::Paragraph => "paragraph",
            Self::Page => "page",
            Self::ParagraphWindow => "window",
            Self::Body => "body",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "selection" => Some(Self::Selection),
            "paragraph" => Some(Self::Paragraph),
            "page" => Some(Self::Page),
            // Not parseable targets: the window and the body are only ever requested directly.
            _ => None,
        }
    }

    pub const fn kind(self) -> contracts::ContentKind {
        match self {
            Self::Selection | Self::Body => contracts::ContentKind::TextRange,
            Self::Paragraph | Self::ParagraphWindow => contracts::ContentKind::Paragraph,
            Self::Page => contracts::ContentKind::Page,
        }
    }
}

/// The raw read from the platform: one target's bounds and the fetched chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordContentSnapshot {
    pub full_name: String,
    pub path_hint: String,
    pub name: String,
    pub saved: Option<bool>,
    /// The target's bounds.
    pub start: u32,
    pub end: u32,
    /// Where the fetched chunk starts; the text begins here.
    pub from: u32,
    pub text: String,
    /// The text just before `from` in the same story, at most [`LOOKBACK_UNITS`]. Only the
    /// private-key guard reads it; it never reaches the model.
    pub before: String,
    /// Whether `before` starts at the story's beginning, so nothing precedes it.
    pub before_story_start: bool,
    pub story: i32,
    pub protected: bool,
    pub read_only: bool,
    /// The selection or caret start in document units for a window target, where the caller can
    /// centre a narrower body window on it instead of guessing the slice midpoint.
    pub anchor: Option<u32>,
}

/// One bounded slice of a target, ready to become a content node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordContentSlice {
    pub document: WordDocument,
    pub target: WordTarget,
    /// The target's whole bounds.
    pub start: u32,
    pub end: u32,
    /// The slice's bounds.
    pub chunk_start: u32,
    pub chunk_end: u32,
    /// The slice's text with recognized secrets masked.
    pub text: String,
    pub redacted: bool,
    /// `sha1:` of the raw slice text and bounds; never of the masked text.
    pub hash: String,
    /// Whether the target may be edited through this read: the selection is in the body text
    /// and the document is neither protected nor read-only.
    pub editable: bool,
    /// Why an edit was refused, so an apply can report the real obstacle instead of blaming the
    /// story. Both are false when `editable` holds.
    pub protected: bool,
    pub read_only: bool,
    /// Where the next slice starts, when the target continues.
    pub next: Option<u32>,
    /// The selection or caret start as a character offset into `text`, when the backend reports
    /// it inside this slice.
    pub anchor: Option<u32>,
}

/// What one read found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WordContentRead {
    Slice(WordContentSlice),
    /// The selection is empty; there is nothing to read.
    Empty,
    NoDocument,
    NotWord,
}

/// One proactive body read: the selection and the body window, each carrying raw document
/// bounds and text cut from the masked node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordBody {
    pub document: WordDocument,
    pub selection: Option<WordContentSlice>,
    pub body: Option<WordContentSlice>,
    /// The body window's raw document range covers the whole selection's raw range.
    pub selection_in_body: bool,
}

/// What one proactive body read found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WordBodyRead {
    Read(Box<WordBody>),
    /// No document or nothing readable.
    Empty,
    NotWord,
}

/// One bounded edit: the slice a read named, the op, the value and the insert position.
/// `Insert` lands before the slice's own text unless `position` asks for its end, so the model
/// chooses the side instead of the adapter guessing (#546). The ref alone names the read; the
/// reader locates that read's slice text again and never trusts a model-echoed version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordContentEdit {
    pub reference: String,
    pub op: contracts::EditOp,
    pub value: String,
    pub position: contracts::InsertPosition,
}

/// One applied content edit. `hash` and `next` come from a fresh read of the same ref after the
/// write; `None` when that read failed, so no new version can be claimed. `verified` says the
/// editor's read-back proved the raw replacement; `undo_record_closed` says Word accepted the
/// end of the edit's one undo record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordContentApplied {
    pub document_id: String,
    pub target: WordTarget,
    pub chunk_start: u32,
    pub chunk_end: u32,
    pub hash: Option<String>,
    pub next: Option<u32>,
    pub verified: bool,
    pub undo_record_closed: bool,
    pub effects: edit::WordEditEffects,
}

/// What one bounded edit attempt found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WordContentApply {
    Applied(WordContentApplied),
    /// The gate refused before writing; the reason says which fact changed.
    NotDone(edit::WordEditReason),
    /// The slice text the read handed out is no longer in the target; carries the target's
    /// current text (masked and bounded) so the caller can read or plan again.
    TargetChanged {
        current: String,
    },
    NotWord,
    NoDocument,
}

/// The platform read behind [`WordContentReader`]. Implemented for COM on Windows.
pub trait WordContentBackend: Send + Sync {
    fn read(
        &self,
        target: WordTarget,
        from: Option<u32>,
        deadline: Option<Instant>,
        cancel: &common::Cancel,
    ) -> Result<Option<WordContentSnapshot>, Issue>;
}

/// What a read handed out for one slice: the hash it returned, the raw (unmasked) slice text,
/// and whether the target continued past it. Kept in process memory only, so an apply can find
/// the text again without trusting an offset or a version the model echoed.
#[derive(Clone)]
struct IssuedSlice {
    hash: String,
    raw: String,
    continues: bool,
    /// The story the read was issued in; only body slices may be edited.
    story: i32,
}

/// One relocation scan's assembled text: the absolute position it starts at, the text, and the
/// story lookback of its first chunk, so the caller can apply the private-key guard before the
/// text leaves the module.
struct ScannedText {
    base: u32,
    text: String,
    before: String,
    before_story_start: bool,
}

/// One issued position: document digest, target and chunk start, with the target's bounds at
/// issue and, for a position returned as a node, the read receipt an apply checks against.
#[derive(Clone)]
struct IssuedPosition {
    digest: String,
    target: WordTarget,
    start: u32,
    bounds: (u32, u32),
    slice: Option<IssuedSlice>,
}

pub struct WordContentReader {
    backend: Arc<dyn WordContentBackend>,
    channel: WordChannel,
    busy: Arc<AtomicBool>,
    /// The ref and cursor positions this reader handed out, so a caller-supplied ref or cursor
    /// cannot point anywhere else — an arbitrary offset could start inside a private-key body
    /// where the markers no longer identify it. The target's bounds are kept with each
    /// position: a follow-up read must land in the same target, not a moved selection or a new
    /// page where the position happens to clamp.
    issued: Mutex<Vec<IssuedPosition>>,
}

/// How many issued positions a reader remembers; enough for a long session, bounded so a model
/// cannot grow it without limit.
const MAX_ISSUED_POSITIONS: usize = 256;

/// How far an apply searches a target for the slice text a read handed out.
const SEARCH_CAP_UNITS: u32 = 256 * 1024;

/// Longest slice a read issues, in UTF-16 units: at most [`MAX_CONTENT_NODE_CHARS`]
/// characters, each at most two units. The backward window overlaps the forward one by this
/// much, so the search cap allows it past the 256 K bound.
const MAX_SLICE_UNITS: u32 = MAX_CONTENT_NODE_CHARS as u32 * 2;

/// How far before the recorded offset an apply searches the body for a shifted slice.
const RELOCATE_BACK_UNITS: u32 = SEARCH_CAP_UNITS;

/// How many times a relocation scan restarts when the live target moves under it.
const SCAN_RESTARTS: usize = 2;

/// The refusal a follow-up read gets when the ref's target bounds changed.
const REF_TARGET_MOVED: &str = "the ref's target moved since that read; read again without a ref";

/// Where a bounded read starts: a target, a ref or a cursor, exactly as the caller asked.
#[derive(Clone, Copy)]
struct ReadFrom<'a> {
    target: Option<WordTarget>,
    reference: Option<&'a str>,
    cursor: Option<&'a str>,
}

impl WordContentReader {
    pub fn new() -> Self {
        Self::for_channel(WordChannel::Word)
    }

    /// The read-only WPS Writer channel: the same bounded reads through `KWPS.Application`.
    pub fn wps_writer() -> Self {
        Self::for_channel(WordChannel::WpsWriter)
    }

    /// The workspace id the reader's versions carry: Word or WPS Writer.
    pub fn workspace_id(&self) -> &'static str {
        match self.channel {
            WordChannel::Word => super::WORD_WORKSPACE_ID,
            WordChannel::WpsWriter => super::WPS_WORKSPACE_ID,
        }
    }

    fn for_channel(channel: WordChannel) -> Self {
        Self {
            backend: Arc::new(ComBackend::new(channel)),
            channel,
            busy: fresh_guards::<1>().into_iter().next().expect("one guard"),
            issued: Mutex::new(Vec::new()),
        }
    }

    #[cfg(test)]
    fn with_backend(backend: Arc<dyn WordContentBackend>) -> Self {
        Self {
            backend,
            channel: WordChannel::Word,
            busy: Arc::new(AtomicBool::new(false)),
            issued: Mutex::new(Vec::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_channel(channel: WordChannel, backend: Arc<dyn WordContentBackend>) -> Self {
        Self {
            backend,
            channel,
            busy: Arc::new(AtomicBool::new(false)),
            issued: Mutex::new(Vec::new()),
        }
    }

    fn remember(
        &self,
        digest: &str,
        target: WordTarget,
        start: u32,
        bounds: (u32, u32),
        slice: Option<IssuedSlice>,
    ) {
        let mut issued = self
            .issued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = issued
            .iter_mut()
            .find(|p| p.digest == digest && p.target == target && p.start == start)
        {
            existing.bounds = bounds;
            if slice.is_some() {
                existing.slice = slice;
            }
            return;
        }
        if issued.len() == MAX_ISSUED_POSITIONS {
            issued.remove(0);
        }
        issued.push(IssuedPosition {
            digest: digest.to_owned(),
            target,
            start,
            bounds,
            slice,
        });
    }

    /// Records a position a write is about to lay down so the post-write read accepts its ref.
    fn ensure_issued(&self, digest: &str, target: WordTarget, start: u32) {
        let mut issued = self
            .issued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if issued
            .iter()
            .any(|p| p.digest == digest && p.target == target && p.start == start)
        {
            return;
        }
        if issued.len() == MAX_ISSUED_POSITIONS {
            issued.remove(0);
        }
        issued.push(IssuedPosition {
            digest: digest.to_owned(),
            target,
            start,
            bounds: (0, 0),
            slice: None,
        });
    }

    fn was_issued(&self, digest: &str, target: WordTarget, start: u32) -> bool {
        let issued = self
            .issued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        issued
            .iter()
            .any(|p| p.digest == digest && p.target == target && p.start == start)
    }

    /// Whether the position was issued for this document's current target bounds. A selection
    /// that moved or a new page re-derives different bounds, so a stale follow-up is refused
    /// rather than clamped into a different chunk.
    fn was_issued_in(
        &self,
        digest: &str,
        target: WordTarget,
        start: u32,
        bounds: (u32, u32),
    ) -> bool {
        let issued = self
            .issued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        issued.iter().any(|p| {
            p.digest == digest && p.target == target && p.start == start && p.bounds == bounds
        })
    }

    fn was_issued_for_any_document(&self, target: WordTarget, start: u32) -> bool {
        let issued = self
            .issued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        issued
            .iter()
            .any(|p| p.target == target && p.start == start)
    }

    /// The read receipt for a position a node was returned at.
    fn issued_slice(&self, digest: &str, target: WordTarget, start: u32) -> Option<IssuedSlice> {
        let issued = self
            .issued
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        issued
            .iter()
            .find(|p| p.digest == digest && p.target == target && p.start == start)
            .and_then(|p| p.slice.clone())
    }

    /// Reads one bounded slice. `target` chooses the part when neither a ref nor a cursor names
    /// one (the selection by default); `reference` and `cursor` are the opaque values an earlier
    /// read returned. A malformed value, or a target that contradicts the ref or cursor, is
    /// refused instead of guessed at.
    pub fn read(
        &self,
        context: &ReaderContext,
        target: Option<WordTarget>,
        reference: Option<&str>,
        cursor: Option<&str>,
        deadline: Option<Instant>,
        cancel: &common::Cancel,
    ) -> Result<WordContentRead, Issue> {
        self.read_inner(
            context,
            ReadFrom {
                target,
                reference,
                cursor,
            },
            deadline,
            cancel,
            false,
            true,
        )
    }

    /// [`Self::read`] for an internal validation read (building a proposal diff): it must not
    /// refresh the slice text or hash an earlier model-facing read issued.
    #[allow(clippy::too_many_arguments)]
    pub fn read_validation(
        &self,
        context: &ReaderContext,
        target: Option<WordTarget>,
        reference: Option<&str>,
        cursor: Option<&str>,
        deadline: Option<Instant>,
        cancel: &common::Cancel,
    ) -> Result<WordContentRead, Issue> {
        self.read_inner(
            context,
            ReadFrom {
                target,
                reference,
                cursor,
            },
            deadline,
            cancel,
            false,
            false,
        )
    }

    /// [`Self::read`] with the post-write exception: the tool's own apply changes the target's
    /// length, so its verification read meets bounds that no longer match those issued while
    /// still reading from the position it wrote. Any other caller gets the moved-target refusal.
    #[allow(clippy::too_many_arguments)]
    fn read_inner(
        &self,
        context: &ReaderContext,
        from: ReadFrom<'_>,
        deadline: Option<Instant>,
        cancel: &common::Cancel,
        after_write: bool,
        remember: bool,
    ) -> Result<WordContentRead, Issue> {
        let ReadFrom {
            target,
            reference,
            cursor,
        } = from;
        if !self.channel.matches(context) {
            return Ok(WordContentRead::NotWord);
        }
        let mut selected = target.unwrap_or(WordTarget::Selection);
        let mut from = None;
        let mut reference_digest = None;
        let mut reference_start = None;
        let mut cursor_position = None;
        if let Some(reference) = reference {
            let (digest, parsed, start) =
                parse_word_ref(reference, self.channel).ok_or_else(|| {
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
            // A start the reader never issued is refused before any live read, so a well-formed
            // ref cannot steer Word to an arbitrary offset.
            if !self.was_issued_for_any_document(parsed, start) {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the ref was not one content.read returned; read again without a ref",
                ));
            }
            reference_digest = Some(digest);
            reference_start = Some(start);
            selected = parsed;
            from = Some(start);
        }
        if let Some(cursor) = cursor {
            let (parsed, position) = parse_word_cursor(cursor).ok_or_else(|| {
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
            // A position no read handed out could start anywhere, including inside a
            // private-key body where no marker identifies it, so it is refused.
            if !self.was_issued_for_any_document(parsed, position) {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the cursor was not one content.read returned; read again without it",
                ));
            }
            cursor_position = Some(position);
            selected = parsed;
            from = Some(position);
        }
        let target = selected;
        let snapshot = self.fetch_checked(context, target, from, deadline, cancel)?;
        let Some(snapshot) = snapshot else {
            return Ok(WordContentRead::NoDocument);
        };
        let identity = document_identity(&snapshot.full_name, &snapshot.path_hint, &snapshot.name);
        let document = WordDocument {
            id: document_id_of(&snapshot.full_name, &snapshot.path_hint, &snapshot.name),
            display_name: identity.display_name,
            saved: snapshot.saved,
        };
        let current_digest = document_digest(&document.id);
        if let Some(digest) = reference_digest.as_deref()
            && digest != current_digest
        {
            return Err(Issue::new(
                IssueKind::Failed,
                "the ref was read from another document; read this document again",
            ));
        }
        // A ref or cursor the reader did not hand out carries an unverified offset; only a
        // position this reader issued may be read, so an arbitrary start inside a private-key
        // body cannot bypass the marker-based guard.
        let bounds = (snapshot.start, snapshot.end);
        if let Some((digest, start)) = reference_digest.as_deref().zip(reference_start) {
            if !self.was_issued(digest, target, start) {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the ref was not one content.read returned; read again without a ref",
                ));
            }
            if !after_write && !self.was_issued_in(digest, target, start, bounds) {
                return Err(Issue::new(IssueKind::Failed, REF_TARGET_MOVED));
            }
        }
        if let Some(position) = cursor_position {
            if !self.was_issued(&current_digest, target, position) {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the cursor was not one content.read returned for this document; read again \
                     without it",
                ));
            }
            if !self.was_issued_in(&current_digest, target, position, bounds) {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the cursor's target moved since that read; read again without it",
                ));
            }
        }
        let Some((snapshot, raw_slice)) = prepare_raw(snapshot, target, self.channel.label())?
        else {
            return Ok(WordContentRead::Empty);
        };
        let RawSlice {
            raw,
            chunk_end,
            next,
        } = raw_slice;
        let (text, redacted) = redact::redact_secrets(&raw);
        let anchor = snapshot
            .anchor
            .and_then(|anchor| anchor.checked_sub(snapshot.from))
            .and_then(|offset| char_offset_of_utf16(&raw, offset))
            .map(|offset| {
                redact::masked_offset(&raw, text.chars().count(), offset as usize) as u32
            });
        let hash =
            super::selection_hash(&document.id, &raw, snapshot.from, chunk_end, next.is_some());
        // WPS Writer is a read-only channel: its results never carry an edit capability.
        let editable = self.channel == WordChannel::Word
            && snapshot.story == edit::BODY_STORY
            && !snapshot.protected
            && !snapshot.read_only;
        let protected = snapshot.protected;
        let read_only = snapshot.read_only;
        let bounds = (snapshot.start, snapshot.end);
        let continues = next.is_some();
        if remember {
            self.remember(
                &current_digest,
                target,
                snapshot.from,
                bounds,
                Some(IssuedSlice {
                    hash: hash.clone(),
                    raw,
                    continues,
                    story: snapshot.story,
                }),
            );
            if let Some(next) = next {
                self.remember(&current_digest, target, next, bounds, None);
            }
        }
        Ok(WordContentRead::Slice(WordContentSlice {
            document,
            target,
            start: snapshot.start,
            end: snapshot.end,
            chunk_start: snapshot.from,
            chunk_end,
            text,
            redacted,
            hash,
            editable,
            protected,
            read_only,
            next,
            anchor,
        }))
    }

    /// Where an apply will write, decided by the read-only [`Self::locate`] pass.
    fn read_target(
        &self,
        target: WordTarget,
        from: Option<u32>,
        deadline: Option<Instant>,
        cancel: &common::Cancel,
    ) -> Result<Option<WordContentSnapshot>, Issue> {
        self.fetch(target, from, deadline, cancel)
    }

    fn fetch(
        &self,
        target: WordTarget,
        from: Option<u32>,
        deadline: Option<Instant>,
        cancel: &common::Cancel,
    ) -> Result<Option<WordContentSnapshot>, Issue> {
        let backend = Arc::clone(&self.backend);
        run_bounded(
            Arc::clone(&self.busy),
            self.channel.label(),
            WORD_LIVE_TIMEOUT,
            deadline,
            cancel,
            self.channel.worker(),
            move |limit, worker_cancel| backend.read(target, from, limit, &worker_cancel),
        )
    }

    /// Refuses a WPS Writer snapshot that belongs to another document than the captured window
    /// names: one `wps.exe` runs every module, so the Writer automation server can hold a
    /// different document than the focused one.
    fn fetch_checked(
        &self,
        context: &ReaderContext,
        target: WordTarget,
        from: Option<u32>,
        deadline: Option<Instant>,
        cancel: &common::Cancel,
    ) -> Result<Option<WordContentSnapshot>, Issue> {
        let snapshot = self.fetch(target, from, deadline, cancel)?;
        if self.channel == WordChannel::WpsWriter
            && let Some(snapshot) = &snapshot
            && !wps_document_matches(
                context,
                &snapshot.full_name,
                &snapshot.path_hint,
                &snapshot.name,
            )
        {
            return Err(Issue::new(
                IssueKind::Downgraded,
                "the focused WPS window names a different document than the active WPS Writer \
                 document; its text was not read",
            ));
        }
        Ok(snapshot)
    }

    /// Reads the selection and a body window for the proactive look. The body window is cut on
    /// the raw document around the caret within `budget`, or from the document head when the
    /// selection is withheld, and its text comes from the fully masked node so a secret split
    /// at the window edge is never returned in clear. Raw document bounds travel with both
    /// slices, so the caller compares ranges without mapping through masking.
    pub fn read_body(
        &self,
        context: &ReaderContext,
        body_tokens: TextBudget,
        include_selection: bool,
        deadline: Option<Instant>,
        cancel: &common::Cancel,
    ) -> Result<WordBodyRead, Issue> {
        if !self.channel.matches(context) {
            return Ok(WordBodyRead::NotWord);
        }
        let selection = if include_selection {
            match self.read(
                context,
                Some(WordTarget::Selection),
                None,
                None,
                deadline,
                cancel,
            ) {
                Ok(WordContentRead::Slice(slice)) if !slice.text.trim().is_empty() => Some(slice),
                _ => None,
            }
        } else {
            None
        };
        let window_target = if include_selection {
            WordTarget::ParagraphWindow
        } else {
            WordTarget::Body
        };
        let window = match self.fetch_checked(context, window_target, None, deadline, cancel) {
            Ok(Some(snapshot)) => {
                let identity =
                    document_identity(&snapshot.full_name, &snapshot.path_hint, &snapshot.name);
                let document = WordDocument {
                    id: document_id_of(&snapshot.full_name, &snapshot.path_hint, &snapshot.name),
                    display_name: identity.display_name,
                    saved: snapshot.saved,
                };
                match prepare_raw(snapshot, window_target, self.channel.label()) {
                    Ok(Some((snapshot, raw_slice))) => Some((document, snapshot, raw_slice)),
                    _ => None,
                }
            }
            // An error before any usable selection is reported, not flattened into an empty body.
            Err(issue) if selection.is_none() => return Err(issue),
            _ => None,
        };
        let (document, body) = match window {
            Some((document, snapshot, raw_slice)) => {
                let RawSlice { raw, .. } = raw_slice;
                let chars: Vec<char> = raw.chars().collect();
                let anchor = if include_selection {
                    snapshot
                        .anchor
                        .and_then(|anchor| anchor.checked_sub(snapshot.from))
                        .and_then(|offset| char_offset_of_utf16(&raw, offset))
                        .map_or(0, |offset| offset as usize)
                        .min(chars.len())
                } else {
                    0
                };
                let (start, end) = if include_selection {
                    window_around(&chars, anchor, body_tokens.tokens())
                } else {
                    window_forward(&chars, 0, body_tokens.tokens())
                };
                let raw_window: String = chars[start..end].iter().collect();
                let (masked_full, _) = redact::redact_secrets(&raw);
                let masked_chars: Vec<char> = masked_full.chars().collect();
                let masked_start = redact::masked_offset(&raw, masked_chars.len(), start);
                let masked_end =
                    redact::masked_offset(&raw, masked_chars.len(), end).max(masked_start);
                let text: String = masked_chars[masked_start..masked_end].iter().collect();
                let redacted = text != raw_window;
                let truncated = start > 0 || end < chars.len();
                let chunk_start = snapshot.from + utf16_units(&chars[..start]);
                let chunk_end = snapshot.from + utf16_units(&chars[..end]);
                let body_anchor = include_selection.then(|| {
                    let at = redact::masked_offset(&raw, masked_chars.len(), anchor);
                    at.saturating_sub(masked_start).min(text.chars().count()) as u32
                });
                let body = (!text.trim().is_empty()).then(|| {
                    let editable = self.channel == WordChannel::Word
                        && snapshot.story == edit::BODY_STORY
                        && !snapshot.protected
                        && !snapshot.read_only;
                    WordContentSlice {
                        document: document.clone(),
                        target: window_target,
                        start: snapshot.start,
                        end: snapshot.end,
                        chunk_start,
                        chunk_end,
                        text,
                        redacted,
                        hash: super::selection_hash(
                            &document.id,
                            &raw_window,
                            chunk_start,
                            chunk_end,
                            truncated,
                        ),
                        editable,
                        protected: snapshot.protected,
                        read_only: snapshot.read_only,
                        next: None,
                        anchor: body_anchor,
                    }
                });
                (document, body)
            }
            None => {
                let Some(selection) = selection.as_ref() else {
                    return Ok(WordBodyRead::Empty);
                };
                (selection.document.clone(), None)
            }
        };
        let selection_in_body = match (&selection, &body) {
            (Some(selection), Some(body)) if selection.next.is_none() => {
                selection.chunk_start >= body.chunk_start && selection.chunk_end <= body.chunk_end
            }
            _ => false,
        };
        Ok(WordBodyRead::Read(Box::new(WordBody {
            document,
            selection,
            body,
            selection_in_body,
        })))
    }

    /// The raw slice text a read takes from `snapshot` at its own start, cut exactly like the
    /// read cuts a node.
    fn snapshot_slice_text(snapshot: &WordContentSnapshot) -> String {
        let fetched_units = snapshot.text.encode_utf16().count() as u32;
        let has_more = snapshot.from.saturating_add(fetched_units) < snapshot.end;
        let mut raw = snapshot.text.clone();
        if has_more && raw.ends_with('\u{FFFD}') {
            raw.pop();
        }
        if raw.chars().count() > MAX_CONTENT_NODE_CHARS {
            raw = cut_at_node_bound(&raw);
        }
        raw
    }

    /// The target's current text from `start` up to `end` (or the target's end), bounded by
    /// [`SEARCH_CAP_UNITS`], read in backend-sized chunks and trimmed to `end`. Returns the
    /// absolute position the assembled text starts at and the text: a backend clamps a start
    /// outside the live target bounds to them, and a target that moves mid-scan restarts the
    /// scan from the requested window start (or the target's new start when that moved right of
    /// it), so chunks from two target states are never concatenated and every offset in the text
    /// names an absolute position. The text stays inside this module for searching, so the
    /// model-facing private-key rule is not applied here; the one text that leaves it is redacted
    /// by the caller.
    fn target_text(
        &self,
        target: WordTarget,
        start: u32,
        end: u32,
        deadline: Option<Instant>,
        cancel: &common::Cancel,
    ) -> Result<Option<ScannedText>, Issue> {
        let mut start = start;
        for _ in 0..=SCAN_RESTARTS {
            let mut cap = start.saturating_add(SEARCH_CAP_UNITS);
            let mut text = String::new();
            let mut base = start;
            let mut from = start;
            let mut before: Option<(String, bool)> = None;
            let mut bounds: Option<(u32, u32)> = None;
            let mut restarted = false;
            while from < end && from < cap {
                let Some(snapshot) = self.read_target(target, Some(from), deadline, cancel)? else {
                    return Ok(None);
                };
                if text.is_empty() {
                    base = snapshot.from;
                    // The slice allowance past the search cap covers a backward window's
                    // overlap with the forward window.
                    cap = base
                        .saturating_add(SEARCH_CAP_UNITS)
                        .saturating_add(MAX_SLICE_UNITS);
                    before = Some((snapshot.before.clone(), snapshot.before_story_start));
                    bounds = Some((snapshot.start, snapshot.end));
                } else if snapshot.from != from || bounds != Some((snapshot.start, snapshot.end)) {
                    // The live target moved while it was scanned; restart at the requested
                    // window start, or the target's new start when the target moved right past
                    // it, so a body scan never falls back to the body's start.
                    start = start.max(snapshot.start);
                    restarted = true;
                    break;
                }
                let fetched = snapshot.text.encode_utf16().count() as u32;
                let has_more = snapshot.from.saturating_add(fetched) < snapshot.end;
                let mut chunk = snapshot.text;
                // A fetch bound can split a surrogate pair; drop the replacement character and
                // resume at its position, as the bounded read does.
                if has_more && chunk.ends_with('\u{FFFD}') {
                    chunk.pop();
                }
                let allowed = end.saturating_sub(snapshot.from);
                let mut window_end = false;
                if chunk.encode_utf16().count() as u32 > allowed {
                    let mut used = 0u32;
                    let mut cut = chunk.len();
                    for (at, ch) in chunk.char_indices() {
                        let units = ch.len_utf16() as u32;
                        if used + units > allowed {
                            cut = at;
                            break;
                        }
                        used += units;
                    }
                    chunk.truncate(cut);
                    window_end = true;
                }
                let retained = chunk.encode_utf16().count() as u32;
                if retained == 0 {
                    if window_end {
                        break;
                    }
                    if snapshot.from < snapshot.end && allowed > 0 {
                        return Err(Issue::new(
                            IssueKind::Failed,
                            format!(
                                "{} returned no text at the requested position; the read made \
                                 no progress",
                                self.channel.label()
                            ),
                        ));
                    }
                    break;
                }
                text.push_str(&chunk);
                from = snapshot.from.saturating_add(retained);
                if window_end || from >= snapshot.end || from >= end {
                    break;
                }
            }
            if restarted {
                continue;
            }
            let (before, before_story_start) = before.unwrap_or_default();
            return Ok(Some(ScannedText {
                base,
                text,
                before,
                before_story_start,
            }));
        }
        Err(Issue::new(
            IssueKind::Failed,
            format!(
                "the {} target moved while it was being read; read it again",
                self.channel.label()
            ),
        ))
    }

    /// Finds where the edit `edit.reference` names would land, without writing. The read the ref
    /// was issued from is the authority: its slice text is located again in the live target —
    /// at the recorded offset while the same text still sits there, otherwise at the unique (or
    /// nearest) place that text now appears. Only when the text itself is gone is the edit
    /// refused, carrying the target's current text so the caller can read or plan again.
    fn locate(
        &self,
        context: &ReaderContext,
        edit: &WordContentEdit,
        deadline: Option<Instant>,
        cancel: &common::Cancel,
    ) -> Result<Located, Issue> {
        if self.channel != WordChannel::Word {
            return Ok(Located::Refused(WordContentApply::NotDone(
                edit::WordEditReason::ReadOnly,
            )));
        }
        if !self.channel.matches(context) {
            return Ok(Located::Refused(WordContentApply::NotWord));
        }
        let (digest, target, recorded_start) = parse_word_ref(&edit.reference, self.channel)
            .ok_or_else(|| {
                Issue::new(
                    IssueKind::Failed,
                    "the ref was not one content.read returned; read again without a ref",
                )
            })?;
        let Some(receipt) = self.issued_slice(&digest, target, recorded_start) else {
            return Err(Issue::new(
                IssueKind::Failed,
                "the ref was not one content.read returned; read again without a ref",
            ));
        };
        // A zero-length slice's hash covers only its offset, so it cannot tell which target sits
        // there now; refuse rather than write into a target the read never named.
        if receipt.raw.is_empty() {
            return Ok(Located::Refused(WordContentApply::NotDone(
                edit::WordEditReason::EmptyTarget,
            )));
        }
        let Some(first) = self.read_target(target, Some(recorded_start), deadline, cancel)? else {
            return Ok(Located::Refused(WordContentApply::NoDocument));
        };
        let document_id = document_id_of(&first.full_name, &first.path_hint, &first.name);
        if digest != document_digest(&document_id) {
            return Err(Issue::new(
                IssueKind::Failed,
                "the ref was read from another document; read this document again",
            ));
        }
        if first.protected || first.read_only {
            return Ok(Located::Refused(WordContentApply::NotDone(
                edit::WordEditReason::ReadOnly,
            )));
        }
        // The story is judged where the slice was issued: a live selection that moved into a
        // header or text box does not stop a body slice from being relocated in the body.
        if receipt.story != edit::BODY_STORY {
            return Ok(Located::Refused(WordContentApply::NotDone(
                edit::WordEditReason::NotBodyText,
            )));
        }
        let units = receipt.raw.encode_utf16().count() as u32;
        // Fast path: the slice text is still at the offset the read recorded.
        let candidate = Self::snapshot_slice_text(&first);
        if first.from == recorded_start
            && (candidate == receipt.raw || candidate.starts_with(&receipt.raw))
        {
            let end = recorded_start.saturating_add(units);
            return Ok(Located::Ready(LocatedSlice {
                document_id,
                target,
                start: recorded_start,
                end,
                raw: receipt.raw,
                hash: receipt.hash,
                continues: receipt.continues,
            }));
        }
        // Relocate by text. The body around the recorded offset is anchored to the document, so
        // a moved caret, collapsed selection or moved paragraph still finds the slice the read
        // named; the live target and a bounded window before the recorded offset are searched
        // too, and the occurrence nearest the recorded offset wins. Every scan returns the
        // absolute position its text starts at, so a clamped or moved target cannot shift an
        // offset.
        let mut matches: Vec<u32> = Vec::new();
        let mut current: Option<ScannedText> = None;
        // Only a live target in the body story shares the body's offsets; a caret moved into a
        // header or text box has its own coordinate space and is judged by its issued story.
        if first.story == edit::BODY_STORY
            && first.end > first.start
            && let Some(scan) = self.target_text(target, first.start, u32::MAX, deadline, cancel)?
        {
            matches.extend(
                utf16_find_all(&scan.text, &receipt.raw)
                    .into_iter()
                    .map(|offset| scan.base.saturating_add(offset)),
            );
        }
        if let Some(scan) =
            self.target_text(WordTarget::Body, recorded_start, u32::MAX, deadline, cancel)?
        {
            matches.extend(
                utf16_find_all(&scan.text, &receipt.raw)
                    .into_iter()
                    .map(|offset| scan.base.saturating_add(offset)),
            );
            current = Some(scan);
        }
        let back = recorded_start.saturating_sub(RELOCATE_BACK_UNITS);
        // Overlap the forward window by the slice length so a relocated occurrence straddling
        // the recorded offset is still found.
        let back_end = recorded_start.saturating_add(units);
        if back < recorded_start
            && let Some(scan) =
                self.target_text(WordTarget::Body, back, back_end, deadline, cancel)?
        {
            matches.extend(
                utf16_find_all(&scan.text, &receipt.raw)
                    .into_iter()
                    .map(|offset| scan.base.saturating_add(offset)),
            );
        }
        let Some(start) = pick_match(&matches, recorded_start, 0) else {
            let Some(current) = current else {
                return Ok(Located::Refused(WordContentApply::NoDocument));
            };
            // The window can start inside an open private key whose BEGIN lies before it, where
            // masking cannot see the marker; refuse rather than echo key material.
            if begins_inside_private_key(&current.before, &current.text, current.before_story_start)
            {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "the node bound falls inside a private key or its header; read a target \
                     that does not contain it",
                ));
            }
            let (mut text, _) = redact::redact_secrets(&current.text);
            if text.chars().count() > MAX_CONTENT_NODE_CHARS {
                text = cut_at_node_bound(&text);
            }
            return Ok(Located::Refused(WordContentApply::TargetChanged {
                current: text,
            }));
        };
        let end = start.saturating_add(units);
        let hash = super::selection_hash(&document_id, &receipt.raw, start, end, receipt.continues);
        Ok(Located::Ready(LocatedSlice {
            document_id,
            target,
            start,
            end,
            raw: receipt.raw,
            hash,
            continues: receipt.continues,
        }))
    }

    /// Pre-flight for a write the caller will authorize first: `Ok(None)` when the edit would
    /// write, `Ok(Some(outcome))` with the refusal otherwise. A doomed apply returns before
    /// Guard offers a card or spends an authorization.
    pub fn check(
        &self,
        context: &ReaderContext,
        edit: &WordContentEdit,
        deadline: Option<Instant>,
        cancel: &common::Cancel,
    ) -> Result<Option<WordContentApply>, Issue> {
        Ok(match self.locate(context, edit, deadline, cancel)? {
            Located::Ready(_) => None,
            Located::Refused(outcome) => Some(outcome),
        })
    }

    /// Applies an edit to the slice `edit.reference` names. The read the ref was issued from is
    /// located again in the live target by its text ([`Self::locate`]); a target whose text
    /// changed is a refusal, not an overwrite. The write goes through [`edit::WordEditor`],
    /// which uses a detached `Range` — not the live selection — and wraps the span in one undo
    /// record. After the write the located start is read again, so the caller gets the new
    /// version; that read is best effort, because the write already happened.
    pub fn apply(
        &self,
        context: &ReaderContext,
        editor: &edit::WordEditor,
        edit: &WordContentEdit,
        deadline: Option<Instant>,
        cancel: &common::Cancel,
    ) -> Result<WordContentApply, Issue> {
        match self.locate(context, edit, deadline, cancel)? {
            Located::Refused(outcome) => Ok(outcome),
            Located::Ready(plan) => {
                self.write_located(context, editor, edit, plan, deadline, cancel)
            }
        }
    }

    fn write_located(
        &self,
        context: &ReaderContext,
        editor: &edit::WordEditor,
        edit: &WordContentEdit,
        plan: LocatedSlice,
        deadline: Option<Instant>,
        cancel: &common::Cancel,
    ) -> Result<WordContentApply, Issue> {
        // A replace writes the located slice; an insert writes an empty span at the side the
        // request named. Either way the gate hashes the slice: an empty-span hash would match
        // wherever that offset lands.
        let (start, end) = match edit.op {
            contracts::EditOp::Replace => (plan.start, plan.end),
            contracts::EditOp::Insert => match edit.position {
                contracts::InsertPosition::Before => (plan.start, plan.start),
                contracts::InsertPosition::After => (plan.end, plan.end),
            },
        };
        let mut word_edit = edit::WordEdit::for_slice(
            plan.document_id.clone(),
            start,
            end,
            plan.hash.clone(),
            plan.continues,
            edit.value.clone(),
        );
        word_edit.check_start = plan.start;
        word_edit.check_end = plan.end;
        let outcome = editor.apply(context, &word_edit, deadline, cancel)?;
        let receipt = match outcome {
            edit::WordEditOutcome::Refused(refusal) => {
                return Ok(WordContentApply::NotDone(refusal.reason));
            }
            edit::WordEditOutcome::Applied(receipt) => receipt,
        };
        // Read again from the located start so the new version names where the write landed.
        // A position the read never issued is recorded first, so the post-write read accepts
        // its ref without re-checking target bounds the write may have changed.
        self.ensure_issued(&document_digest(&plan.document_id), plan.target, plan.start);
        let new_ref = content_ref(self.channel, &plan.document_id, plan.target, plan.start);
        let (hash, next, chunk_start, chunk_end) = match self.read_inner(
            context,
            ReadFrom {
                target: None,
                reference: Some(&new_ref),
                cursor: None,
            },
            deadline,
            cancel,
            true,
            true,
        ) {
            Ok(WordContentRead::Slice(slice)) => (
                Some(slice.hash),
                slice.next,
                slice.chunk_start,
                slice.chunk_end,
            ),
            // The fallback still names the position the reader issued; an insert-after write
            // starts at the slice's end, which no read issued (#546 review F2).
            _ => (None, None, plan.start, receipt.end),
        };
        Ok(WordContentApply::Applied(WordContentApplied {
            document_id: receipt.document_id,
            target: plan.target,
            chunk_start,
            chunk_end,
            hash,
            next,
            verified: receipt.replacement_verified,
            undo_record_closed: receipt.undo_record_closed,
            effects: receipt.effects,
        }))
    }
}

/// Where an apply will write, decided by the read-only locate pass.
struct LocatedSlice {
    document_id: String,
    target: WordTarget,
    /// The slice's start and end in the live target.
    start: u32,
    end: u32,
    #[allow(dead_code)]
    raw: String,
    /// The span hash the editor's gate recomputes at `start..end`.
    hash: String,
    /// Whether the target continued past the slice when it was read.
    continues: bool,
}

/// The result of locating an edit's slice.
enum Located {
    Ready(LocatedSlice),
    Refused(WordContentApply),
}

/// Every UTF-16 offset in `haystack` where `needle` starts, overlapping occurrences included.
/// Word positions count UTF-16 units, so the offsets are counted the same way.
fn utf16_find_all(haystack: &str, needle: &str) -> Vec<u32> {
    if needle.is_empty() {
        return Vec::new();
    }
    let mut found = Vec::new();
    let mut matches = kmp_matches(haystack, needle).into_iter().peekable();
    let mut units = 0u32;
    for (at, ch) in haystack.char_indices() {
        while matches.peek() == Some(&at) {
            found.push(units);
            matches.next();
        }
        units += ch.len_utf16() as u32;
    }
    found
}

/// Byte offsets of every occurrence of `needle` in `haystack`, overlapping ones included, in
/// linear time. Both are valid UTF-8, so every byte match starts and ends on a char boundary.
fn kmp_matches(haystack: &str, needle: &str) -> Vec<usize> {
    let hay = haystack.as_bytes();
    let pat = needle.as_bytes();
    let mut prefix = vec![0usize; pat.len()];
    let mut j = 0;
    for i in 1..pat.len() {
        while j > 0 && pat[i] != pat[j] {
            j = prefix[j - 1];
        }
        if pat[i] == pat[j] {
            j += 1;
        }
        prefix[i] = j;
    }
    let mut hits = Vec::new();
    let mut j = 0;
    for (i, &byte) in hay.iter().enumerate() {
        while j > 0 && byte != pat[j] {
            j = prefix[j - 1];
        }
        if byte == pat[j] {
            j += 1;
        }
        if j == pat.len() {
            hits.push(i + 1 - pat.len());
            j = prefix[j - 1];
        }
    }
    hits
}

/// The occurrence closest to the offset the read recorded; the earliest wins a tie. `matches`
/// are offsets inside a target that starts at `target_start`.
fn pick_match(matches: &[u32], recorded_start: u32, target_start: u32) -> Option<u32> {
    matches.iter().copied().min_by_key(|&offset| {
        let absolute = target_start.saturating_add(offset);
        (absolute.abs_diff(recorded_start), absolute)
    })
}

impl Default for WordContentReader {
    fn default() -> Self {
        Self::new()
    }
}

const PEM_BEGIN: &str = "-----BEGIN ";
const PEM_END: &str = "-----END ";
const PEM_LABEL_LEN: usize = 40;

/// The node cut, pulled back so it never ends inside a PEM beginning marker or header line.
/// Otherwise the next slice would start mid-marker, carry no `-----BEGIN ` of its own, and the
/// private-key guard would never see it.
fn cut_at_node_bound(text: &str) -> String {
    let mut head: String = text.chars().take(MAX_CONTENT_NODE_CHARS).collect();
    // Ends inside the `-----BEGIN ` literal itself.
    if let Some(len) = (1..PEM_BEGIN.len())
        .rev()
        .find(|&len| head.ends_with(&PEM_BEGIN[..len]))
    {
        head.truncate(head.len() - len);
    }
    // Ends inside a header line, before its closing dashes.
    if let Some(begin) = head.rfind(PEM_BEGIN)
        && head[begin + PEM_BEGIN.len()..]
            .find("-----")
            .is_none_or(|at| at > PEM_LABEL_LEN)
    {
        head.truncate(begin);
    }
    head
}

/// The character offset in `text` for a UTF-16 `offset`; `None` past the end or inside a
/// surrogate pair.
fn char_offset_of_utf16(text: &str, offset: u32) -> Option<u32> {
    let mut units = 0u32;
    for (index, ch) in text.chars().enumerate() {
        if units == offset {
            return u32::try_from(index).ok();
        }
        if units > offset {
            return None;
        }
        units += ch.len_utf16() as u32;
    }
    if units == offset {
        u32::try_from(text.chars().count()).ok()
    } else {
        None
    }
}

/// The raw slice cut from one fetched snapshot.
struct RawSlice {
    raw: String,
    chunk_end: u32,
    next: Option<u32>,
}

/// Applies the selection-empty check, node bound, surrogate cut and private-key guard to a
/// fetched snapshot, returning it without its text and the raw slice metadata.
fn prepare_raw(
    mut snapshot: WordContentSnapshot,
    target: WordTarget,
    label: &str,
) -> Result<Option<(WordContentSnapshot, RawSlice)>, Issue> {
    if target == WordTarget::Selection && snapshot.start >= snapshot.end {
        return Ok(None);
    }
    let fetched_units = snapshot.text.encode_utf16().count() as u32;
    let has_more = snapshot.from.saturating_add(fetched_units) < snapshot.end;
    let mut raw = std::mem::take(&mut snapshot.text);
    // A fetch bound can split a surrogate pair; the replacement character is not document
    // text, so drop it and resume at its position.
    if has_more && raw.ends_with('\u{FFFD}') {
        raw.pop();
    }
    if raw.chars().count() > MAX_CONTENT_NODE_CHARS {
        raw = cut_at_node_bound(&raw);
    }
    // A target or node whose bounds end inside a private-key block cannot be masked, because
    // masking needs both markers in one string, so the read refuses rather than returning the
    // body in clear text. This holds whether or not the node was cut. A node that begins
    // inside a block leaks the same way; the backend's lookback tells whether the block is
    // still open at the slice start.
    if ends_inside_private_key(&raw)
        || begins_inside_private_key(&snapshot.before, &raw, snapshot.before_story_start)
    {
        return Err(Issue::new(
            IssueKind::Failed,
            "the node bound falls inside a private key or its header; read a target that \
             does not contain it",
        ));
    }
    let retained_units = raw.encode_utf16().count() as u32;
    // An empty fetch for a span that is not empty cannot advance a cursor; retrying it would
    // loop forever, so the read reports that it made no progress instead.
    if retained_units == 0 && snapshot.from < snapshot.end {
        return Err(Issue::new(
            IssueKind::Failed,
            format!(
                "{label} returned no text at the requested position; the read made no progress"
            ),
        ));
    }
    let chunk_end = snapshot
        .from
        .saturating_add(retained_units)
        .min(snapshot.end);
    let next = (chunk_end > snapshot.from && chunk_end < snapshot.end).then_some(chunk_end);
    Ok(Some((
        snapshot,
        RawSlice {
            raw,
            chunk_end,
            next,
        },
    )))
}

/// The UTF-16 units `chars` occupy, matching Word's document coordinates.
fn utf16_units(chars: &[char]) -> u32 {
    chars
        .iter()
        .map(|ch| ch.len_utf16() as u32)
        .fold(0, u32::saturating_add)
}

/// Whether the slice begins inside a private-key block: the lookback shows the block still open
/// at the slice start, the slice carries an END with no BEGIN of its own, or the lookback window
/// is nothing but key body and did not reach the story start — a key longer than the window would
/// otherwise hide its BEGIN beyond it.
fn begins_inside_private_key(before: &str, text: &str, reached_story_start: bool) -> bool {
    // The window itself can start inside the header, before any complete marker; an END later in
    // the window would otherwise make it look closed while the slice still begins in the key. A
    // window that reaches the story start cannot be cut inside a header: its first line is the
    // document's own text, so a dash rule or a label-like line there is not a header fragment.
    if !reached_story_start
        && starts_inside_key_header(before)
        && private_key_state(before).is_none()
    {
        return true;
    }
    if has_private_marker(text, PEM_END) && !has_private_marker(text, PEM_BEGIN) {
        return true;
    }
    if let Some(start) = cut_header_start(before) {
        // The slice completes a header the window cut: judge the joined text, so a private-key
        // header that only finishes in the slice is seen.
        let mut joined = before[start..].to_owned();
        joined.extend(text.chars().take(PEM_LABEL_LEN * 2));
        if ends_inside_private_key(&joined) {
            return true;
        }
    }
    match private_key_state(before) {
        Some(open) => open,
        None => !reached_story_start && looks_like_key_body(before),
    }
}

const PRIVATE_LABEL: &str = "PRIVATE KEY-----";

/// Whether the window begins in the middle of a private-key header: its first line starts with
/// the label or a suffix of it, and what follows is key body. Requiring body evidence keeps a
/// prose line that merely mentions the literal from refusing the read.
fn starts_inside_key_header(window: &str) -> bool {
    let first_end = window.find(['\r', '\n', '\u{b}']).unwrap_or(window.len());
    let first = &window[..first_end];
    let Some(after_label) = private_header_fragment_end(first) else {
        return false;
    };
    let mut body = String::from(&first[after_label..]);
    body.push_str(&window[first_end..]);
    body.trim().is_empty() || looks_like_key_body(&body)
}

/// How many characters of the first line the visible part of the header label takes: a complete
/// label with no marker before it, or a suffix of the label cut by the window start.
fn private_header_fragment_end(first: &str) -> Option<usize> {
    if let Some(at) = first.find(PRIVATE_LABEL) {
        let head = &first[..at];
        return (!head.contains(PEM_BEGIN) && !head.contains(PEM_END))
            .then_some(at + PRIVATE_LABEL.len());
    }
    // A window can begin on the last 1–4 dashes of the label, leaving only dashes on its first
    // line. That is indistinguishable from a horizontal rule, so the caller still requires body
    // evidence before refusing.
    if (1..5).contains(&first.len()) && first.bytes().all(|byte| byte == b'-') {
        return Some(first.len());
    }
    (0..=PRIVATE_LABEL.len() - 5)
        .find(|&start| first.starts_with(&PRIVATE_LABEL[start..]))
        .map(|start| PRIVATE_LABEL.len() - start)
}

/// Where a PEM header that runs to the end of the window starts: the window ends inside the
/// `-----BEGIN ` literal or inside the header line, before its closing dashes.
fn cut_header_start(window: &str) -> Option<usize> {
    if let Some(len) = (1..PEM_BEGIN.len())
        .rev()
        .find(|&len| window.ends_with(&PEM_BEGIN[..len]))
    {
        return Some(window.len() - len);
    }
    let begin = window.rfind(PEM_BEGIN)?;
    window[begin + PEM_BEGIN.len()..]
        .find("-----")
        .is_none_or(|at| at > PEM_LABEL_LEN)
        .then_some(begin)
}

/// Whether the window is key body: every line is base64, blank or an encryption header, and at
/// least one line looks like wrapped key material (long, mixed-case base64). Blank windows and
/// numeric or single-case columns are not evidence of a key.
fn looks_like_key_body(window: &str) -> bool {
    let mut evidence = false;
    for line in window.split(['\r', '\n', '\u{b}']) {
        let line = line.trim();
        if line.is_empty() || line.starts_with("Proc-Type:") || line.starts_with("DEK-Info:") {
            continue;
        }
        if !line
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
        {
            return false;
        }
        let mixed_case = line.chars().any(|c| c.is_ascii_lowercase())
            && line.chars().any(|c| c.is_ascii_uppercase());
        evidence |= line.len() >= 16 && mixed_case;
    }
    evidence
}

/// Whether the last private-key marker in the text is a BEGIN (`Some(true)`, block still open) or
/// an END (`Some(false)`); `None` when the text holds no private-key marker.
fn private_key_state(text: &str) -> Option<bool> {
    let mut rest = text;
    let mut state = None;
    loop {
        let begin = rest.find(PEM_BEGIN);
        let end = rest.find(PEM_END);
        let (at, marker, is_begin) = match (begin, end) {
            (None, None) => break,
            (Some(begin), None) => (begin, PEM_BEGIN, true),
            (None, Some(end)) => (end, PEM_END, false),
            (Some(begin), Some(end)) if begin < end => (begin, PEM_BEGIN, true),
            (Some(_), Some(end)) => (end, PEM_END, false),
        };
        let label_at = at + marker.len();
        let Some(label_len) = rest[label_at..].find("-----") else {
            break;
        };
        if label_len <= PEM_LABEL_LEN
            && rest[label_at..label_at + label_len].contains("PRIVATE KEY")
        {
            state = Some(is_begin);
        }
        rest = &rest[label_at + label_len + "-----".len()..];
    }
    state
}

fn has_private_marker(text: &str, marker: &str) -> bool {
    let mut rest = text;
    while let Some(at) = rest.find(marker) {
        let label_at = at + marker.len();
        let Some(label_len) = rest[label_at..].find("-----") else {
            break;
        };
        if label_len <= PEM_LABEL_LEN
            && rest[label_at..label_at + label_len].contains("PRIVATE KEY")
        {
            return true;
        }
        rest = &rest[label_at + label_len + "-----".len()..];
    }
    false
}

/// Whether the text opens a PEM block it does not close. Only private-key labels count, so a
/// certificate, PGP or other PEM block reads normally; an unclosed header refuses because its
/// label cannot be told apart from a private key's.
fn ends_inside_private_key(text: &str) -> bool {
    let mut rest = text;
    while let Some(begin) = rest.find(PEM_BEGIN) {
        let label_at = begin + PEM_BEGIN.len();
        let Some(label_len) = rest[label_at..].find("-----") else {
            // The text ends inside a header still being written. Only a partial label that can
            // still become a private-key label counts, so a certificate or PGP header split
            // across a fetch boundary is not mistaken for a key.
            return is_private_label_prefix(&rest[label_at..]);
        };
        if label_len > PEM_LABEL_LEN {
            return true;
        }
        let label = &rest[label_at..label_at + label_len];
        let after = label_at + label_len + "-----".len();
        if !label.contains("PRIVATE KEY") {
            rest = &rest[after..];
            continue;
        }
        let Some(end_at) = rest[after..].find(PEM_END) else {
            return true;
        };
        let end_label_at = after + end_at + PEM_END.len();
        let Some(end_label_len) = rest[end_label_at..].find("-----") else {
            return true;
        };
        if !rest[end_label_at..end_label_at + end_label_len].contains("PRIVATE KEY") {
            return true;
        }
        rest = &rest[end_label_at + end_label_len + "-----".len()..];
    }
    false
}

/// Whether a PEM header label cut before its closing dashes can still become a private-key
/// label.
fn is_private_label_prefix(partial: &str) -> bool {
    const PRIVATE_LABELS: [&str; 8] = [
        "PRIVATE KEY-----",
        "RSA PRIVATE KEY-----",
        "EC PRIVATE KEY-----",
        "DSA PRIVATE KEY-----",
        "OPENSSH PRIVATE KEY-----",
        "ENCRYPTED PRIVATE KEY-----",
        "PRIVATE KEY BLOCK-----",
        "PGP PRIVATE KEY BLOCK-----",
    ];
    let partial = partial.trim_end_matches(['\r', '\n', '\u{b}']);
    if partial.contains(['\r', '\n', '\u{b}']) {
        return false;
    }
    PRIVATE_LABELS
        .iter()
        .any(|label| label.starts_with(partial))
}

/// The ref a read returns for one slice. Opaque to the model; parsed only here. The channel
/// prefix keeps a Word ref from being replayed against WPS Writer and the reverse.
pub fn content_ref(
    channel: WordChannel,
    document_id: &str,
    target: WordTarget,
    start: u32,
) -> String {
    format!(
        "{}:{}:{}:{start}",
        channel.ref_prefix(),
        document_digest(document_id),
        target.as_str()
    )
}

/// The Word channel's ref.
pub fn word_ref(document_id: &str, target: WordTarget, start: u32) -> String {
    content_ref(WordChannel::Word, document_id, target, start)
}

/// The WPS Writer channel's ref.
pub fn wps_ref(document_id: &str, target: WordTarget, start: u32) -> String {
    content_ref(WordChannel::WpsWriter, document_id, target, start)
}

/// The cursor that continues a target after a truncated slice.
pub fn word_cursor(target: WordTarget, next: u32) -> String {
    format!("{}:{next}", target.as_str())
}

fn parse_word_ref(reference: &str, channel: WordChannel) -> Option<(String, WordTarget, u32)> {
    let mut parts = reference.splitn(4, ':');
    if parts.next()? != channel.ref_prefix() {
        return None;
    }
    let digest = parts.next()?.to_owned();
    if digest.len() != 40 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let target = WordTarget::parse(parts.next()?)?;
    let start = parts.next()?.parse().ok()?;
    Some((digest, target, start))
}

fn parse_word_cursor(cursor: &str) -> Option<(WordTarget, u32)> {
    let mut parts = cursor.splitn(2, ':');
    let target = WordTarget::parse(parts.next()?)?;
    let position = parts.next()?.parse().ok()?;
    Some((target, position))
}

/// A digest of the document id for a ref, so the id itself never travels in the ref.
fn document_digest(document_id: &str) -> String {
    let mut hasher = Sha1::new();
    hasher.update(document_id.as_bytes());
    format!("{:x}", hasher.finalize())
}
