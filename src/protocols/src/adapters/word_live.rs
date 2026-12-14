//! Word's live selection read and edit channel (part of #205).
//!
//! [`WordSelectionReader`] reads the one thing the metadata-only Office position adapter
//! deliberately does not: the selection's text. It attaches to an already-running Word through
//! the ROT and reads `ActiveDocument` identity and `Selection.Range`'s `Start`, `End` and `Text`.
//! The read never starts Word, activates it, moves the selection or writes. [`edit::WordEditor`]
//! is the one write channel beside it: it applies an accepted replacement to the hashed span and
//! undoes it, behind the read → hash → proposal → apply gate in [`edit`]. Neither starts Word,
//! activates it, opens, saves or closes a document.
//!
//! The read is observation only: no Guard, no write tool. [`WordSelectionReader::read`]
//! distinguishes a non-empty selection, an empty/collapsed selection, Word with no open document,
//! and a focused app that is not Word. The read runs on a bounded STA worker like the other live
//! adapters: a wedged Word is abandoned after [`WORD_LIVE_TIMEOUT`] and cannot grow a worker per
//! read. The COM binding reads the selection through the resolved document's own active window,
//! and a selection longer than the UTF-16 read bound around [`MAX_SELECTION_CHARS`] is fetched as
//! a bounded subrange of the selection's own range (not the document body), so a whole-document
//! selection is never marshaled across processes.
//!
//! The COM binding is Windows-only. Other platforms report `Unsupported` for a recognized Word
//! app, the same convention as the Office position adapter.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use common::Cancel;
use contracts::{
    ContentAction, ContentKind, ContentSource, DocumentId, Issue, WorkspaceId, WorkspaceInfo,
    WorkspaceSelection,
};
use sha1::{Digest, Sha1};

use super::live::{document_identity, fresh_guards, run_bounded};
use super::office::{OfficeApp, office_app};
use crate::readers::ReaderContext;

mod com;
pub mod content;
#[cfg(windows)]
mod content_com;
pub mod edit;

/// The longest a single live read may wait for Word, even without a caller deadline.
pub const WORD_LIVE_TIMEOUT: Duration = Duration::from_millis(2_000);

/// The most selection characters kept. A longer selection is fetched as a bounded subrange of at
/// most [`READ_BOUND_UNITS`] position units, cut to this length and reported as truncated: a later
/// edit targets a user-chosen span, not a whole-document `Ctrl+A`, so neither memory nor the
/// cross-process marshal grows with the selection.
pub const MAX_SELECTION_CHARS: usize = 16 * 1024;

/// The read bound in Word's position units (UTF-16 code units): room for [`MAX_SELECTION_CHARS`]
/// whole characters even when every one is a surrogate pair, plus the units that show the
/// selection continues. Bounding in units rather than characters means a cut never splits a
/// surrogate pair.
#[cfg_attr(not(windows), allow(dead_code))]
const READ_BOUND_UNITS: u32 = MAX_SELECTION_CHARS as u32 * 2 + 2;

/// The document id for Word's own identity properties: the rooted `FullName` when saved, the web
/// location for an online document, else the display name. Never derived from a window title.
pub(crate) fn document_id_of(full_name: &str, path_hint: &str, name: &str) -> String {
    let identity = document_identity(full_name, path_hint, name);
    identity
        .path
        .as_ref()
        .map(|path| path.to_string_lossy().into_owned())
        .or_else(|| identity.url.clone())
        .or_else(|| identity.display_name.clone())
        .unwrap_or_else(|| name.to_owned())
}

/// Cut a fetched text to [`MAX_SELECTION_CHARS`], reporting whether anything was cut. Word's
/// positions count UTF-16 units and the read bound holds more units than the character cap even
/// for surrogate pairs, so a text cut here is always a whole character and `true` means the
/// selection continued past the retained text.
fn bounded_text(text: String) -> (String, bool) {
    let mut text = text;
    let truncated = text.chars().count() > MAX_SELECTION_CHARS;
    if truncated {
        text = text.chars().take(MAX_SELECTION_CHARS).collect();
    }
    (text, truncated)
}

/// The open document a selection read belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordDocument {
    /// The document's id for this read: its rooted `FullName` when saved, its web location for
    /// an online document, else its display name (an unsaved document).
    pub id: String,
    /// Word's display name for the document, such as `Report.docx` or `Document1`.
    pub display_name: Option<String>,
    /// Word's own `Saved` flag; `None` when it could not be read.
    pub saved: Option<bool>,
}

/// A non-empty live selection in Word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordSelection {
    pub document: WordDocument,
    /// Word's 0-based character position of the selection start.
    pub start: u32,
    /// Word's 0-based character position one past the selection end.
    pub end: u32,
    /// The selection's text, at most [`MAX_SELECTION_CHARS`] characters. Never the whole
    /// document; a content-wide read is a separate channel.
    pub text: String,
    /// `sha1:<lowercase hex>` of the document id, the range bounds, the truncation flag and
    /// `text`; see [`selection_hash`]. The same selection read twice hashes the same, an edit
    /// past the cap that shifts the range changes it, and the same offsets in another document
    /// do not collide.
    pub hash: String,
    /// Whether the fetched text was longer than [`MAX_SELECTION_CHARS`] and was cut to it. The
    /// read bound always holds more than the cap once a selection passes it, so this flag is the
    /// same whether the text was cut from a whole read or from a selection longer than the bound;
    /// a cut never splits a surrogate pair.
    pub truncated: bool,
}

impl WordSelection {
    /// The number of characters the selection covers according to Word's positions, which can
    /// be larger than the retained `text` when it was truncated.
    pub fn range_chars(&self) -> u32 {
        self.end.saturating_sub(self.start)
    }
}

/// The workspace id Word documents are read under; the document id names the file.
pub const WORD_WORKSPACE_ID: &str = "word";

/// The workspace id WPS Writer documents are read under. WPS is a read-only channel, so its
/// workspace never offers `Replace` or `Insert`.
pub const WPS_WORKSPACE_ID: &str = "wps";

/// The selection's bounds and caret, without its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WordCaret {
    pub start: u32,
    pub end: u32,
    pub caret: u32,
}

/// One open Word document's metadata: what `workspace.current` returns. No selection text is
/// read, and the selection is never moved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordWorkspace {
    pub document: WordDocument,
    pub selection: WordCaret,
    /// Word's protection type is not "no protection".
    pub protected: bool,
    pub read_only: bool,
    /// The selection sits in the main text story, where `Document.Range` addresses the same
    /// text the selection does.
    pub body_story: bool,
}

impl WordWorkspace {
    /// Protected and read-only documents offer no write capability. An unreadable state is
    /// reported as secure, so the conservative answer is the one the model receives.
    pub fn secure(&self) -> bool {
        self.protected || self.read_only
    }
}

impl From<WordWorkspace> for WorkspaceInfo {
    fn from(workspace: WordWorkspace) -> Self {
        let secure = workspace.secure();
        let mut actions = vec![ContentAction::Read];
        if workspace.body_story && !secure {
            actions.push(ContentAction::Replace);
            actions.push(ContentAction::Insert);
        }
        Self {
            workspace_id: WorkspaceId(WORD_WORKSPACE_ID.into()),
            document_id: DocumentId(workspace.document.id.clone()),
            kind: ContentKind::Document,
            // Only a label that adds information: an unsaved document's id is its display name.
            label: workspace
                .document
                .display_name
                .clone()
                .filter(|name| name != &workspace.document.id),
            dirty: workspace.document.saved.map(|saved| !saved),
            secure,
            selection: Some(WorkspaceSelection {
                start: workspace.selection.start,
                end: workspace.selection.end,
                caret: workspace.selection.caret,
            }),
            location: None,
            selection_address: None,
            used_region: None,
            actions,
            source: ContentSource::Com,
        }
    }
}

/// What one metadata read found: the same three cases as a selection read, with no text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WordWorkspaceRead {
    Document(WordWorkspace),
    NoDocument,
    NotWord,
}

/// What one live read found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WordLiveRead {
    /// Word has a document open and a non-empty selection.
    Selected(WordSelection),
    /// Word has a document open but the selection is collapsed or carries no text.
    EmptySelection(WordDocument),
    /// Word is not running or has no open document.
    NoDocument,
    /// The focused app is not Word; no COM call was made.
    NotWord,
}

/// The selection's content hash: lowercase hex SHA-1 of the document id, the range bounds, the
/// truncation flag and the exact text read. Deterministic, so repeated reads of the same
/// selection compare equal without keeping a history of text. The document id is part of the
/// input because the same text at the same offsets in another document is a different selection.
/// The bounds are part of the input because a retained text may be a prefix of a longer
/// selection: an edit past the cap that moves the range still changes the hash, and `truncated`
/// marks the case a hash alone cannot fully describe. A caller must compare the bounds and flag
/// too before treating two hashes as the same selection. Each variable-length field is
/// length-prefixed so an id or a text that contains separators can never absorb the next field:
/// the encoding is injective.
pub fn selection_hash(document: &str, text: &str, start: u32, end: u32, truncated: bool) -> String {
    let mut hasher = Sha1::new();
    hasher.update((document.len() as u64).to_le_bytes());
    hasher.update(document.as_bytes());
    hasher.update(start.to_le_bytes());
    hasher.update(end.to_le_bytes());
    hasher.update([u8::from(truncated)]);
    hasher.update((text.len() as u64).to_le_bytes());
    hasher.update(text.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(5 + digest.len() * 2);
    hex.push_str("sha1:");
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// The plain-data result of one COM read. COM objects never leave the worker thread.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WordSnapshot {
    pub full_name: String,
    /// Word's `Path` property, used to rebuild a file name when `FullName` is a bare name.
    pub path_hint: String,
    pub name: String,
    pub saved: Option<bool>,
    pub start: u32,
    pub end: u32,
    pub text: String,
}

/// The platform read behind [`WordSelectionReader`]. `Ok(None)` is Word with no open document.
pub(crate) trait WordSelectionBackend: Send + Sync {
    fn read(
        &self,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<WordSnapshot>, Issue>;
}

/// A read-only Word live-selection reader.
pub struct WordSelectionReader {
    backend: Arc<dyn WordSelectionBackend>,
    /// One in-flight guard: a wedged worker stays set until it returns, so a slow Word cannot
    /// grow a thread per read.
    busy: Arc<AtomicBool>,
}

impl WordSelectionReader {
    pub fn new() -> Self {
        Self {
            backend: Arc::new(com::ComBackend),
            busy: fresh_guards::<1>().into_iter().next().expect("one guard"),
        }
    }

    #[cfg(test)]
    fn with_backend(backend: Arc<dyn WordSelectionBackend>) -> Self {
        Self {
            backend,
            busy: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Reads the current Word selection. A non-Word app costs no COM call; a Word read observes
    /// the caller's deadline and cancellation.
    pub fn read(
        &self,
        context: &ReaderContext,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<WordLiveRead, Issue> {
        if office_app(context) != Some(OfficeApp::Word) {
            return Ok(WordLiveRead::NotWord);
        }
        let backend = Arc::clone(&self.backend);
        let snapshot = run_bounded(
            Arc::clone(&self.busy),
            "Word",
            WORD_LIVE_TIMEOUT,
            deadline,
            cancel,
            "tweakie-word-live",
            move |limit, worker_cancel| backend.read(limit, &worker_cancel),
        )?;
        Ok(match snapshot {
            Some(snapshot) => into_read(snapshot),
            None => WordLiveRead::NoDocument,
        })
    }
}

impl Default for WordSelectionReader {
    fn default() -> Self {
        Self::new()
    }
}

/// The plain-data result of one metadata read. No `Text` field exists, so a binding cannot
/// return the selection's text through this path.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WordWorkspaceSnapshot {
    pub full_name: String,
    pub path_hint: String,
    pub name: String,
    pub saved: Option<bool>,
    pub start: u32,
    pub end: u32,
    pub story: i32,
    pub protected: bool,
    pub read_only: bool,
}

/// The platform read behind [`WordWorkspaceReader`]. `Ok(None)` is Word with no open document.
pub(crate) trait WordWorkspaceBackend: Send + Sync {
    fn read(
        &self,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<WordWorkspaceSnapshot>, Issue>;
}

/// A read-only Word workspace reader: identity, dirty/secure state and selection/caret
/// metadata. It reads no body text and never moves the selection.
pub struct WordWorkspaceReader {
    backend: Arc<dyn WordWorkspaceBackend>,
    busy: Arc<AtomicBool>,
}

impl WordWorkspaceReader {
    pub fn new() -> Self {
        Self {
            backend: Arc::new(com::ComBackend),
            busy: fresh_guards::<1>().into_iter().next().expect("one guard"),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_backend(backend: Arc<dyn WordWorkspaceBackend>) -> Self {
        Self {
            backend,
            busy: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Reads the open Word document's metadata. A non-Word app costs no COM call.
    pub fn read(
        &self,
        context: &ReaderContext,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<WordWorkspaceRead, Issue> {
        if office_app(context) != Some(OfficeApp::Word) {
            return Ok(WordWorkspaceRead::NotWord);
        }
        let backend = Arc::clone(&self.backend);
        let snapshot = run_bounded(
            Arc::clone(&self.busy),
            "Word",
            WORD_LIVE_TIMEOUT,
            deadline,
            cancel,
            "tweakie-word-workspace",
            move |limit, worker_cancel| backend.read(limit, &worker_cancel),
        )?;
        Ok(match snapshot {
            Some(snapshot) => WordWorkspaceRead::Document(into_workspace(snapshot)),
            None => WordWorkspaceRead::NoDocument,
        })
    }
}

impl Default for WordWorkspaceReader {
    fn default() -> Self {
        Self::new()
    }
}

fn into_workspace(snapshot: WordWorkspaceSnapshot) -> WordWorkspace {
    let identity = document_identity(&snapshot.full_name, &snapshot.path_hint, &snapshot.name);
    let document = WordDocument {
        id: document_id_of(&snapshot.full_name, &snapshot.path_hint, &snapshot.name),
        display_name: identity.display_name,
        saved: snapshot.saved,
    };
    WordWorkspace {
        selection: WordCaret {
            start: snapshot.start,
            end: snapshot.end,
            // Word's range is normalized, so the active end of a backward selection is not
            // exposed; the caret is reported at the selection end.
            caret: snapshot.end,
        },
        body_story: snapshot.story == edit::BODY_STORY,
        protected: snapshot.protected,
        read_only: snapshot.read_only,
        document,
    }
}

/// Map one raw COM read to the public outcome. The document id is derived from Word's own
/// properties, never from a title; a never-saved document keeps its display name.
fn into_read(snapshot: WordSnapshot) -> WordLiveRead {
    let identity = document_identity(&snapshot.full_name, &snapshot.path_hint, &snapshot.name);
    let id = document_id_of(&snapshot.full_name, &snapshot.path_hint, &snapshot.name);
    let document = WordDocument {
        id,
        display_name: identity.display_name,
        saved: snapshot.saved,
    };
    if snapshot.text.is_empty() || snapshot.end <= snapshot.start {
        return WordLiveRead::EmptySelection(document);
    }
    let (text, truncated) = bounded_text(snapshot.text);
    WordLiveRead::Selected(WordSelection {
        hash: selection_hash(&document.id, &text, snapshot.start, snapshot.end, truncated),
        document,
        start: snapshot.start,
        end: snapshot.end,
        text,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::readers::ReaderApp;
    use contracts::IssueKind;

    #[derive(Default)]
    struct FakeBackend {
        snapshot: Mutex<Option<WordSnapshot>>,
        calls: AtomicUsize,
        delay: Duration,
    }

    impl FakeBackend {
        fn with(snapshot: WordSnapshot) -> Arc<Self> {
            Arc::new(Self {
                snapshot: Mutex::new(Some(snapshot)),
                ..Self::default()
            })
        }

        fn empty() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl WordSelectionBackend for FakeBackend {
        fn read(
            &self,
            deadline: Option<Instant>,
            cancel: &Cancel,
        ) -> Result<Option<WordSnapshot>, Issue> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            if cancel.is_cancelled() {
                return Err(Issue::new(IssueKind::Cancelled, "cancelled in the worker"));
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(Issue::new(IssueKind::OverBudget, "deadline in the worker"));
            }
            Ok(self.snapshot.lock().unwrap().clone())
        }
    }

    fn word_context() -> ReaderContext {
        ReaderContext {
            app: Some(ReaderApp {
                id: Some("WINWORD.EXE".into()),
                ..ReaderApp::default()
            }),
            ..ReaderContext::default()
        }
    }

    fn saved_snapshot(text: &str) -> WordSnapshot {
        WordSnapshot {
            full_name: r"C:\Users\example\Report.docx".into(),
            path_hint: r"C:\Users\example".into(),
            name: "Report.docx".into(),
            saved: Some(false),
            start: 120,
            end: 120 + u32::try_from(text.chars().count()).unwrap(),
            text: text.into(),
        }
    }

    fn read(reader: &WordSelectionReader) -> WordLiveRead {
        reader
            .read(&word_context(), None, &Cancel::default())
            .expect("the fake backend reads")
    }

    #[test]
    fn a_non_word_app_is_not_read() {
        let backend = FakeBackend::with(saved_snapshot("hello"));
        let reader = WordSelectionReader::with_backend(backend.clone());
        let context = ReaderContext {
            app: Some(ReaderApp {
                id: Some("notepad.exe".into()),
                ..ReaderApp::default()
            }),
            ..ReaderContext::default()
        };
        let outcome = reader
            .read(&context, None, &Cancel::default())
            .expect("not word is not an issue");
        assert_eq!(outcome, WordLiveRead::NotWord);
        assert_eq!(backend.calls(), 0);
    }

    #[test]
    fn word_without_an_open_document_is_no_document() {
        let reader = WordSelectionReader::with_backend(FakeBackend::empty());
        assert_eq!(read(&reader), WordLiveRead::NoDocument);
    }

    #[test]
    fn a_selection_carries_its_document_id_text_and_hash() {
        let reader = WordSelectionReader::with_backend(FakeBackend::with(saved_snapshot("hello")));
        let WordLiveRead::Selected(selection) = read(&reader) else {
            panic!("a non-empty selection");
        };
        assert_eq!(
            selection.document.id,
            r"C:\Users\example\Report.docx".to_string()
        );
        assert_eq!(
            selection.document.display_name.as_deref(),
            Some("Report.docx")
        );
        assert_eq!(selection.document.saved, Some(false));
        assert_eq!((selection.start, selection.end), (120, 125));
        assert_eq!(selection.text, "hello");
        assert_eq!(
            selection.hash,
            selection_hash(r"C:\Users\example\Report.docx", "hello", 120, 125, false)
        );
        assert!(!selection.truncated);
        assert_eq!(selection.range_chars(), 5);
    }

    #[test]
    fn the_same_selection_reads_the_same_hash_and_a_changed_one_does_not() {
        let backend = FakeBackend::with(saved_snapshot("hello"));
        let reader = WordSelectionReader::with_backend(backend.clone());
        let WordLiveRead::Selected(first) = read(&reader) else {
            panic!("a selection");
        };
        let WordLiveRead::Selected(second) = read(&reader) else {
            panic!("a selection");
        };
        assert_eq!(first.hash, second.hash);
        *backend.snapshot.lock().unwrap() = Some(saved_snapshot("hello!"));
        let WordLiveRead::Selected(changed) = read(&reader) else {
            panic!("a selection");
        };
        assert_ne!(first.hash, changed.hash);
    }

    #[test]
    fn an_unsaved_document_is_identified_by_its_display_name() {
        let reader = WordSelectionReader::with_backend(FakeBackend::with(WordSnapshot {
            full_name: "Document1".into(),
            name: "Document1".into(),
            saved: Some(false),
            start: 0,
            end: 4,
            text: "draft".into(),
            ..WordSnapshot::default()
        }));
        let WordLiveRead::Selected(selection) = read(&reader) else {
            panic!("a selection");
        };
        assert_eq!(selection.document.id, "Document1");
        assert_eq!(
            selection.document.display_name.as_deref(),
            Some("Document1")
        );
        assert_eq!(selection.document.saved, Some(false));
    }

    #[test]
    fn an_empty_selection_is_distinct_from_no_document() {
        let reader = WordSelectionReader::with_backend(FakeBackend::with(WordSnapshot {
            full_name: r"C:\Users\example\Report.docx".into(),
            name: "Report.docx".into(),
            saved: Some(true),
            start: 40,
            end: 40,
            text: String::new(),
            ..WordSnapshot::default()
        }));
        match read(&reader) {
            WordLiveRead::EmptySelection(document) => {
                assert_eq!(document.id, r"C:\Users\example\Report.docx".to_string());
                assert_eq!(document.display_name.as_deref(), Some("Report.docx"));
            }
            other => panic!("an empty selection, not {other:?}"),
        }
    }

    #[test]
    fn a_long_selection_is_cut_and_flagged() {
        let long = "x".repeat(MAX_SELECTION_CHARS + 7);
        let reader = WordSelectionReader::with_backend(FakeBackend::with(saved_snapshot(&long)));
        let WordLiveRead::Selected(selection) = read(&reader) else {
            panic!("a selection");
        };
        assert!(selection.truncated);
        assert_eq!(selection.text.chars().count(), MAX_SELECTION_CHARS);
        assert_eq!(
            selection.hash,
            selection_hash(
                r"C:\Users\example\Report.docx",
                &"x".repeat(MAX_SELECTION_CHARS),
                120,
                120 + MAX_SELECTION_CHARS as u32 + 7,
                true
            )
        );
        assert_eq!(selection.range_chars(), MAX_SELECTION_CHARS as u32 + 7);
    }

    #[test]
    fn a_selection_read_whole_is_not_flagged_truncated() {
        // Word positions count UTF-16 units: the trailing emoji makes the text exactly the
        // character cap, and nothing was cut.
        let text = format!("{}😀", "x".repeat(MAX_SELECTION_CHARS - 1));
        let reader = WordSelectionReader::with_backend(FakeBackend::with(WordSnapshot {
            full_name: r"C:\Users\example\Report.docx".into(),
            path_hint: r"C:\Users\example".into(),
            name: "Report.docx".into(),
            saved: Some(true),
            start: 10,
            end: 10 + MAX_SELECTION_CHARS as u32 + 1,
            text: text.clone(),
        }));
        let WordLiveRead::Selected(selection) = read(&reader) else {
            panic!("a selection");
        };
        assert!(!selection.truncated);
        assert_eq!(selection.text, text);
        assert_eq!(
            selection.hash,
            selection_hash(
                r"C:\Users\example\Report.docx",
                &text,
                10,
                10 + MAX_SELECTION_CHARS as u32 + 1,
                false
            )
        );
    }

    #[test]
    fn an_emoji_heavy_selection_under_the_cap_is_read_whole() {
        // Every character is a surrogate pair, so the text spans twice the cap in units but
        // exactly the cap in characters: the whole selection fits and nothing is cut.
        let text = "😀".repeat(MAX_SELECTION_CHARS);
        let end = 10 + 2 * MAX_SELECTION_CHARS as u32;
        let reader = WordSelectionReader::with_backend(FakeBackend::with(WordSnapshot {
            full_name: r"C:\Users\example\Report.docx".into(),
            path_hint: r"C:\Users\example".into(),
            name: "Report.docx".into(),
            saved: Some(true),
            start: 10,
            end,
            text: text.clone(),
        }));
        let WordLiveRead::Selected(selection) = read(&reader) else {
            panic!("a selection");
        };
        assert!(!selection.truncated);
        assert_eq!(selection.text, text);
    }

    #[test]
    fn a_selection_past_the_read_bound_is_cut_at_a_whole_character() {
        // The bound fetched MAX+1 whole emoji; the selection continues past it. The cut keeps
        // MAX whole characters, never half a surrogate pair.
        let fetched = "😀".repeat(MAX_SELECTION_CHARS + 1);
        let reader = WordSelectionReader::with_backend(FakeBackend::with(WordSnapshot {
            full_name: r"C:\Users\example\Report.docx".into(),
            path_hint: r"C:\Users\example".into(),
            name: "Report.docx".into(),
            saved: Some(true),
            start: 10,
            end: 10 + READ_BOUND_UNITS + 1,
            text: fetched,
        }));
        let WordLiveRead::Selected(selection) = read(&reader) else {
            panic!("a selection");
        };
        assert!(selection.truncated);
        assert_eq!(selection.text, "😀".repeat(MAX_SELECTION_CHARS));
    }

    #[test]
    fn backend_failures_are_issues_not_panics() {
        struct Failing;
        impl WordSelectionBackend for Failing {
            fn read(&self, _: Option<Instant>, _: &Cancel) -> Result<Option<WordSnapshot>, Issue> {
                Err(Issue::new(IssueKind::Failed, "Word is busy"))
            }
        }
        let reader = WordSelectionReader::with_backend(Arc::new(Failing));
        let issue = reader
            .read(&word_context(), None, &Cancel::default())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Failed);
        assert!(issue.message.contains("busy"));
    }

    #[test]
    fn cancellation_before_the_worker_returns_cancelled() {
        let backend = FakeBackend::with(saved_snapshot("hello"));
        let reader = WordSelectionReader::with_backend(backend.clone());
        let cancel = Cancel::default();
        cancel.cancel();
        let issue = reader.read(&word_context(), None, &cancel).unwrap_err();
        assert_eq!(issue.kind, IssueKind::Cancelled);
        assert_eq!(backend.calls(), 0);
    }

    #[test]
    fn a_hung_worker_is_abandoned_and_the_next_read_is_not_stacked() {
        let backend = Arc::new(FakeBackend {
            snapshot: Mutex::new(Some(saved_snapshot("hello"))),
            delay: Duration::from_millis(150),
            ..FakeBackend::default()
        });
        let reader = WordSelectionReader::with_backend(backend.clone());
        let deadline = Instant::now() + Duration::from_millis(30);
        let issue = reader
            .read(&word_context(), Some(deadline), &Cancel::default())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::OverBudget);

        let issue = reader
            .read(&word_context(), None, &Cancel::default())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Downgraded);
        assert_eq!(backend.calls(), 1);

        std::thread::sleep(Duration::from_millis(250));
        assert!(matches!(read(&reader), WordLiveRead::Selected(_)));
        assert_eq!(backend.calls(), 2);
    }

    #[test]
    fn the_hash_is_stable_and_names_its_algorithm() {
        assert_eq!(
            selection_hash("Report.docx", "abc", 0, 3, false),
            "sha1:8e09daafeebcd6a0032411b16be6941d2a03b3fe"
        );
        assert_eq!(
            selection_hash("Report.docx", "", 0, 0, false),
            selection_hash("Report.docx", "", 0, 0, false)
        );
    }

    #[test]
    fn the_hash_includes_the_range_so_a_tail_shift_is_detected() {
        // The same retained prefix at a shifted range is not the same selection: an edit past
        // the read cap moves `end`, and the hash must change with it.
        assert_ne!(
            selection_hash("Report.docx", "prefix", 10, 16, false),
            selection_hash("Report.docx", "prefix", 10, 17, true)
        );
        assert_ne!(
            selection_hash("Report.docx", "prefix", 10, 16, false),
            selection_hash("Report.docx", "prefix", 11, 17, false)
        );
    }

    #[test]
    fn the_hash_includes_the_document_so_another_document_does_not_collide() {
        // The same text at the same offsets in two documents is a different selection.
        assert_ne!(
            selection_hash("First.docx", "same", 40, 44, false),
            selection_hash("Second.docx", "same", 40, 44, false)
        );
    }

    #[test]
    fn the_hash_encoding_keeps_separator_characters_inside_their_field() {
        // Without length prefixes these two would produce the same material: document "A" with
        // text "3:4:false:x" at 1..2, and document "A:1:2:false" with text "x" at 3..4.
        assert_ne!(
            selection_hash("A", "3:4:false:x", 1, 2, false),
            selection_hash("A:1:2:false", "x", 3, 4, false)
        );
    }

    #[derive(Default)]
    struct FakeWorkspaceBackend {
        snapshot: Mutex<Option<WordWorkspaceSnapshot>>,
        calls: AtomicUsize,
    }

    impl FakeWorkspaceBackend {
        fn with(snapshot: WordWorkspaceSnapshot) -> Arc<Self> {
            Arc::new(Self {
                snapshot: Mutex::new(Some(snapshot)),
                ..Self::default()
            })
        }
    }

    impl WordWorkspaceBackend for FakeWorkspaceBackend {
        fn read(
            &self,
            _: Option<Instant>,
            _: &Cancel,
        ) -> Result<Option<WordWorkspaceSnapshot>, Issue> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.snapshot.lock().unwrap().clone())
        }
    }

    fn workspace_snapshot() -> WordWorkspaceSnapshot {
        WordWorkspaceSnapshot {
            full_name: r"C:\Users\example\Report.docx".into(),
            path_hint: r"C:\Users\example".into(),
            name: "Report.docx".into(),
            saved: Some(false),
            start: 120,
            end: 125,
            story: edit::BODY_STORY,
            protected: false,
            read_only: false,
        }
    }

    fn workspace_read(reader: &WordWorkspaceReader) -> WordWorkspace {
        let WordWorkspaceRead::Document(workspace) = reader
            .read(&word_context(), None, &Cancel::default())
            .expect("the fake backend reads")
        else {
            panic!("a document");
        };
        workspace
    }

    #[test]
    fn workspace_metadata_carries_identity_state_and_capabilities() {
        let reader =
            WordWorkspaceReader::with_backend(FakeWorkspaceBackend::with(workspace_snapshot()));
        let workspace = workspace_read(&reader);
        assert_eq!(workspace.document.id, r"C:\Users\example\Report.docx");
        assert_eq!(workspace.document.saved, Some(false));
        assert_eq!(
            workspace.selection,
            WordCaret {
                start: 120,
                end: 125,
                caret: 125,
            }
        );
        let info = WorkspaceInfo::from(workspace);
        assert_eq!(info.workspace_id.0, WORD_WORKSPACE_ID);
        assert_eq!(info.document_id.0, r"C:\Users\example\Report.docx");
        assert_eq!(info.label.as_deref(), Some("Report.docx"));
        assert_eq!(info.dirty, Some(true));
        assert!(!info.secure);
        assert_eq!(
            info.actions,
            vec![
                ContentAction::Read,
                ContentAction::Replace,
                ContentAction::Insert
            ]
        );
    }

    #[test]
    fn an_unsaved_document_sends_no_label_that_repeats_its_id() {
        let reader =
            WordWorkspaceReader::with_backend(FakeWorkspaceBackend::with(WordWorkspaceSnapshot {
                full_name: "Document1".into(),
                path_hint: String::new(),
                name: "Document1".into(),
                ..workspace_snapshot()
            }));
        let info = WorkspaceInfo::from(workspace_read(&reader));
        assert_eq!(info.document_id.0, "Document1");
        assert_eq!(info.label, None);
    }

    #[test]
    fn a_protected_or_non_body_workspace_offers_only_read() {
        let reader =
            WordWorkspaceReader::with_backend(FakeWorkspaceBackend::with(WordWorkspaceSnapshot {
                protected: true,
                ..workspace_snapshot()
            }));
        let info = WorkspaceInfo::from(workspace_read(&reader));
        assert!(info.secure);
        assert_eq!(info.actions, vec![ContentAction::Read]);

        let reader =
            WordWorkspaceReader::with_backend(FakeWorkspaceBackend::with(WordWorkspaceSnapshot {
                story: 6,
                ..workspace_snapshot()
            }));
        let info = WorkspaceInfo::from(workspace_read(&reader));
        assert!(!info.secure);
        assert_eq!(info.actions, vec![ContentAction::Read]);
    }

    #[test]
    fn an_unreadable_dirty_flag_stays_unknown() {
        let reader =
            WordWorkspaceReader::with_backend(FakeWorkspaceBackend::with(WordWorkspaceSnapshot {
                saved: None,
                ..workspace_snapshot()
            }));
        let info = WorkspaceInfo::from(workspace_read(&reader));
        assert_eq!(info.dirty, None);
    }

    #[test]
    fn no_document_and_not_word_are_distinct_and_a_non_word_app_costs_no_read() {
        let backend = Arc::new(FakeWorkspaceBackend::default());
        let reader = WordWorkspaceReader::with_backend(backend.clone());
        assert_eq!(
            reader
                .read(&word_context(), None, &Cancel::default())
                .unwrap(),
            WordWorkspaceRead::NoDocument
        );
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            reader
                .read(&ReaderContext::default(), None, &Cancel::default())
                .unwrap(),
            WordWorkspaceRead::NotWord
        );
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
    }

    #[cfg(not(windows))]
    #[test]
    fn a_recognized_word_app_reports_the_channel_unsupported() {
        let reader = WordSelectionReader::new();
        let issue = reader
            .read(&word_context(), None, &Cancel::default())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Unsupported);
        assert!(issue.message.contains("COM on Windows"));

        let issue = WordWorkspaceReader::new()
            .read(&word_context(), None, &Cancel::default())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Unsupported);
        assert!(issue.message.contains("workspace metadata"));
    }
}
