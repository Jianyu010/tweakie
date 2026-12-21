//! The Windows COM binding for the bounded content read.
//!
//! Every call attaches to a running Word with `GetActiveObject`, resolves a detached range for
//! the target and reads at most one chunk from it. The selection target is the selection's own
//! range; the paragraph target is the paragraph's range; the page target is the `\page` bookmark
//! Word keeps for the selection's page. None of them moves the selection, activates a window or
//! writes.

use std::time::Instant;

use common::Cancel;
use contracts::{Issue, IssueKind};

use super::super::dispatch::{self, Object, Session};
use super::super::wps::WpsApp;
use super::com::WORD_CLSID;
use super::content::{
    CHUNK_UNITS, LOOKBACK_UNITS, MAX_CONTENT_NODE_CHARS, WordChannel, WordContentBackend,
    WordContentSnapshot, WordTarget,
};

pub(crate) struct ComBackend {
    channel: WordChannel,
}

impl ComBackend {
    pub(crate) const fn new(channel: WordChannel) -> Self {
        Self { channel }
    }
}

impl WordContentBackend for ComBackend {
    fn read(
        &self,
        target: WordTarget,
        from: Option<u32>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<WordContentSnapshot>, Issue> {
        let label = self.channel.label();
        let _session = Session::enter(label)?;
        let application = match self.channel {
            WordChannel::Word => dispatch::attach_clsid(&WORD_CLSID, label)?,
            WordChannel::WpsWriter => dispatch::attach_progid(WpsApp::Writer.progid(), label)?,
        };
        let Some(application) = application else {
            return Ok(None);
        };
        check(deadline, cancel, label)?;
        let documents = application.object("Documents")?;
        if documents.integer("Count")? <= 0 {
            return Ok(None);
        }
        let document = application.object("ActiveDocument").map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!(
                    "{label} has a document open but its active document could not be read: {}",
                    error.message
                ),
            )
        })?;
        check(deadline, cancel, label)?;
        let full_name = document.text_or_empty("FullName")?;
        let name = document.text("Name")?;
        if full_name.trim().is_empty() && name.trim().is_empty() {
            return Err(Issue::new(
                IssueKind::Failed,
                format!("{label} has a document open but reported no identity for it"),
            ));
        }
        let path_hint = document.text_or_empty("Path")?;
        let saved = document.boolean("Saved").ok();
        // An unreadable protection or read-only state is reported as restricted, so a read never
        // claims an edit capability the document may not have.
        let protected = document.integer("ProtectionType").ok() != Some(-1);
        let read_only = document.boolean("ReadOnly").unwrap_or(true);
        let window = document.object("ActiveWindow")?;
        let selection = window.object("Selection")?;
        let base = selection.object("Range")?;
        let selection_start = u32::try_from(base.integer("Start")?).unwrap_or(0);
        let anchor = (target == WordTarget::ParagraphWindow).then_some(selection_start);
        let range = match target {
            WordTarget::Selection => base,
            WordTarget::Paragraph => paragraph_range(&base)?,
            WordTarget::ParagraphWindow => paragraph_window(&document, &base)?,
            WordTarget::Page => page_range(&document, label)?,
            WordTarget::Body => document.object("Content")?,
        };
        // The edit gate follows the selection, but the lookback must read the story of the range
        // actually read: a page target lives in the body even when the caret sits in a header.
        let story = selection.integer("StoryType").unwrap_or(0);
        let read_story = range.integer("StoryType").unwrap_or(story);
        let start = u32::try_from(range.integer("Start")?).unwrap_or(0);
        let end = u32::try_from(range.integer("End")?).unwrap_or(0);
        let from = from.unwrap_or(start).clamp(start, end);
        let chunk_end = from.saturating_add(CHUNK_UNITS).min(end);
        let text = if from < chunk_end {
            let sub_range = range.object("Duplicate")?;
            choose(&sub_range, from, chunk_end)?;
            sub_range.text_or_empty("Text")?
        } else {
            String::new()
        };
        let lookback = lookback(&document, read_story, from, label)?;
        check(deadline, cancel, label)?;
        Ok(Some(WordContentSnapshot {
            full_name,
            path_hint,
            name,
            saved,
            start,
            end,
            from,
            text,
            before: lookback.text,
            before_story_start: lookback.reached_story_start,
            story,
            protected,
            read_only,
            anchor,
        }))
    }
}

struct Lookback {
    text: String,
    reached_story_start: bool,
}

/// The story text just before `from`, up to [`LOOKBACK_UNITS`], so the guard can tell whether a
/// slice starts inside a private-key block. The guard cannot run without it, so an unreadable
/// story refuses the read instead of returning unguarded text.
fn lookback(document: &Object, story: i32, from: u32, label: &str) -> Result<Lookback, Issue> {
    let stories = document.object("StoryRanges")?;
    let story_range = stories.call_object("Item", story).map_err(|error| {
        Issue::new(
            IssueKind::Unsupported,
            format!(
                "{label} could not expose the story before the target ({}); the private-key \
                 guard cannot run",
                error.message
            ),
        )
    })?;
    let story_start = story_range
        .integer("Start")
        .ok()
        .and_then(|start| u32::try_from(start).ok())
        .unwrap_or(0);
    let lo = from.saturating_sub(LOOKBACK_UNITS).max(story_start);
    if lo >= from {
        return Ok(Lookback {
            text: String::new(),
            reached_story_start: true,
        });
    }
    let range = story_range.object("Duplicate")?;
    choose(&range, lo, from)?;
    Ok(Lookback {
        text: range.text_or_empty("Text")?,
        reached_story_start: lo == story_start,
    })
}

/// `Range.Paragraphs.Item(1).Range`: the first paragraph the selection touches.
fn paragraph_range(range: &Object) -> Result<Object, Issue> {
    let paragraphs = range.object("Paragraphs")?;
    let paragraph = paragraphs.call_object("Item", 1)?;
    paragraph.object("Range")
}

/// The touched paragraph and its neighbours as one detached range, started at most half a node
/// before the selection so the read keeps the caret inside its bounded slice. `Range.Previous`/
/// `Next` with `wdParagraph` (4) return the neighbouring paragraph, or a collapsed range at the
/// story's edge, which extends nothing.
fn paragraph_window(_document: &Object, selection: &Object) -> Result<Object, Issue> {
    let anchor = u32::try_from(selection.integer("Start")?).unwrap_or(0);
    let current = paragraph_range(selection)?;
    let start = current.integer("Start")?;
    let end = current.integer("End")?;
    let previous = current.call2_object("Previous", WDPARAGRAPH, 1)?;
    let next = current.call2_object("Next", WDPARAGRAPH, 1)?;
    let lo = u32::try_from(previous.integer("Start")?.min(start)).unwrap_or(0);
    let hi = u32::try_from(next.integer("End")?.max(end)).unwrap_or(0);
    let before = (MAX_CONTENT_NODE_CHARS / 2) as u32;
    let lo = lo.max(anchor.saturating_sub(before));
    // Duplicate the touched paragraph so `SetRange` stays in the selection's story: offsets on
    // `Document.Range` are body-story positions, where a header or footnote selection would
    // select unrelated body text.
    let window = current.object("Duplicate")?;
    choose(&window, lo, hi)?;
    Ok(window)
}

/// Word's `wdParagraph` unit.
const WDPARAGRAPH: i32 = 4;

/// `ActiveDocument.Bookmarks.Item("\page").Range`: the page containing the selection.
fn page_range(document: &Object, label: &str) -> Result<Object, Issue> {
    let bookmarks = document.object("Bookmarks")?;
    let page = bookmarks
        .call_text_object("Item", "\\page")
        .map_err(|error| {
            Issue::new(
                IssueKind::Unsupported,
                format!(
                    "{label} could not expose the current page ({}); read the paragraph or \
                     selection",
                    error.message
                ),
            )
        })?;
    page.object("Range")
}

fn choose(range: &Object, from: u32, to: u32) -> Result<(), Issue> {
    let first = i32::try_from(from).unwrap_or(i32::MAX);
    let second = i32::try_from(to).unwrap_or(i32::MAX);
    if first >= second {
        return Err(Issue::new(
            IssueKind::OverBudget,
            "the read bound is larger than a Word position supports",
        ));
    }
    range.call2("SetRange", first, second)
}

fn check(deadline: Option<Instant>, cancel: &Cancel, label: &str) -> Result<(), Issue> {
    dispatch::check(deadline, cancel, label)
}
