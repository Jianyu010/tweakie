//! Word's live edit channel (part of #205).
//!
//! This is the one write path beside [`super::WordSelectionReader`]: an accepted replacement is
//! applied to the exact span a read hashed, then undone by one `Document.Undo`. The gate is
//! checked twice — once before the undo record starts and again after it starts — and the write
//! is refused, never half-applied, when the document changed, the span text changed, the Word
//! selection moved, or the user is composing with an input method. A refusal is an outcome, not
//! an error: the caller falls back to a read and a suggestion.
//!
//! The edit targets body text at the read selection's offsets. A selection in a header, footnote
//! or text box has story-relative offsets that do not address the same text through
//! `Document.Range`, so its hash check fails and the edit is refused rather than written
//! elsewhere.
//!
//! The COM binding is Windows-only. Other platforms report `Unsupported` for a recognized Word
//! app, the same convention as the read.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use common::Cancel;
use contracts::{Issue, IssueKind};

use super::super::live::{fresh_guards, run_bounded_op};
use super::super::office::{OfficeApp, office_app};
use super::{MAX_SELECTION_CHARS, WordSelection, selection_hash};
use crate::readers::ReaderContext;

mod com;

/// The longest a single live edit or undo may wait for Word. A write is abandoned exactly like a
/// read: the worker keeps the app's guard until it returns, so a wedged Word cannot grow a
/// thread per edit.
pub const WORD_WRITE_TIMEOUT: Duration = Duration::from_millis(2_000);

/// An accepted replacement for one read selection. The hash and the bounds are the target: the
/// editor applies only while `Document.Range(start, end)` still hashes to `expected_hash`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordEdit {
    /// The id the read reported, from Word's own document properties.
    pub document_id: String,
    /// Word's 0-based character position of the accepted span start.
    pub start: u32,
    /// Word's 0-based character position one past the accepted span end.
    pub end: u32,
    /// The read's [`super::WordSelection::hash`].
    pub expected_hash: String,
    /// The text that replaces the span, at most [`MAX_SELECTION_CHARS`] characters.
    pub replacement: String,
}

impl WordEdit {
    /// The edit for an accepted replacement of one read selection.
    pub fn from_selection(selection: &WordSelection, replacement: String) -> Self {
        Self {
            document_id: selection.document.id.clone(),
            start: selection.start,
            end: selection.end,
            expected_hash: selection.hash.clone(),
            replacement,
        }
    }
}

/// Why an edit was not applied. Every reason falls back to a read and a suggestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WordEditReason {
    /// The focused app is not Word; no COM call was made.
    NotWord,
    /// Word is not running or has no open document.
    NoDocument,
    /// The active Word document is not the one the selection was read from.
    DocumentChanged,
    /// The text at the accepted span changed since it was read.
    TargetChanged,
    /// The Word selection moved away from the accepted span.
    SelectionMoved,
    /// The user is composing text with an input method.
    ImeComposing,
}

impl WordEditReason {
    pub fn message(self) -> &'static str {
        match self {
            Self::NotWord => "the focused app is not Word",
            Self::NoDocument => "Word is not running or has no open document",
            Self::DocumentChanged => {
                "the active Word document changed since the selection was read"
            }
            Self::TargetChanged => "the text at the accepted span changed since it was read",
            Self::SelectionMoved => "the Word selection moved since it was read",
            Self::ImeComposing => "the user is composing text with an input method",
        }
    }
}

/// An edit refused by the gate. The reason says which re-check failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WordEditRefusal {
    pub reason: WordEditReason,
}

impl WordEditRefusal {
    pub(crate) fn new(reason: WordEditReason) -> Self {
        Self { reason }
    }

    pub fn message(&self) -> &'static str {
        self.reason.message()
    }
}

/// What the edit did to the app around it. A quiet COM write keeps the foreground app and leaves
/// the selection where Word put it; both are measured rather than assumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WordEditEffects {
    pub focus_changed: bool,
    /// The Word selection after the write.
    pub selection_start: u32,
    pub selection_end: u32,
}

/// One applied edit. `end` is the span end after the replacement, and `hash` is the hash of what
/// is now at that span (`None` when Word could not be read back).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordEditReceipt {
    pub document_id: String,
    pub start: u32,
    pub end: u32,
    pub hash: Option<String>,
    pub effects: WordEditEffects,
}

/// What one edit attempt found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WordEditOutcome {
    Applied(WordEditReceipt),
    Refused(WordEditRefusal),
}

/// The request to undo an applied edit and prove the span came back. `applied_hash` is the
/// post-edit hash: when it is known, the undo refuses to run if the span changed again, so a
/// later user edit is never the one the undo takes back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordUndo {
    pub document_id: String,
    pub start: u32,
    pub end: u32,
    pub applied_end: u32,
    pub expected_hash: String,
    pub applied_hash: Option<String>,
}

impl WordUndo {
    /// The undo for `edit` whose receipt is `receipt`: one `Document.Undo` must restore the
    /// read span's `expected_hash`.
    pub fn for_edit(edit: &WordEdit, receipt: &WordEditReceipt) -> Self {
        Self {
            document_id: edit.document_id.clone(),
            start: edit.start,
            end: edit.end,
            applied_end: receipt.end,
            expected_hash: edit.expected_hash.clone(),
            applied_hash: receipt.hash.clone(),
        }
    }
}

/// What one undo found. `restored` says the read span's hash came back after exactly one undo;
/// `pre_state_verified` says the post-edit span still matched before the undo ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordUndoReceipt {
    pub restored: bool,
    pub pre_state_verified: bool,
    pub hash: String,
    pub effects: WordEditEffects,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WordUndoOutcome {
    Undone(WordUndoReceipt),
    Refused(WordEditRefusal),
}

/// What the COM layer observed immediately before an edit.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EditObservations {
    pub document_id: String,
    /// The hash of the accepted span now.
    pub span_hash: String,
    pub selection_start: u32,
    pub selection_end: u32,
    pub composing: bool,
}

/// The first reason `edit` must not be applied, or `None` to apply. Composing is checked before
/// the hash because a composition string is not committed text yet: the hash can still match
/// while the user is mid-word. The document identity comes first, so a moved span in another
/// document is reported as the document change it is.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn gate(edit: &WordEdit, observed: &EditObservations) -> Option<WordEditReason> {
    if observed.document_id != edit.document_id {
        return Some(WordEditReason::DocumentChanged);
    }
    if observed.composing {
        return Some(WordEditReason::ImeComposing);
    }
    if observed.span_hash != edit.expected_hash {
        return Some(WordEditReason::TargetChanged);
    }
    if (observed.selection_start, observed.selection_end) != (edit.start, edit.end) {
        return Some(WordEditReason::SelectionMoved);
    }
    None
}

/// The hash of a span read from Word at `start..end`. The text is cut with the read's own cap, so
/// a re-read of the same span hashes identically to the read it was accepted from.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn span_hash(document_id: &str, start: u32, end: u32, text: String) -> String {
    let (text, truncated) = super::bounded_text(text);
    selection_hash(document_id, &text, start, end, truncated)
}

/// The platform write behind [`WordEditor`]. A refusal is a normal answer; an [`Issue`] is a COM
/// failure. COM objects never cross the worker boundary.
pub(crate) trait WordEditBackend: Send + Sync {
    fn apply(
        &self,
        edit: WordEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<WordEditOutcome, Issue>;

    fn undo(
        &self,
        undo: WordUndo,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<WordUndoOutcome, Issue>;
}

/// The only live Word write channel. Both calls run on a bounded STA worker; a wedged Word is
/// abandoned after [`WORD_WRITE_TIMEOUT`] and gates the next call until its worker returns.
pub struct WordEditor {
    backend: Arc<dyn WordEditBackend>,
    busy: Arc<AtomicBool>,
}

impl WordEditor {
    pub fn new() -> Self {
        Self {
            backend: Arc::new(com::ComBackend),
            busy: fresh_guards::<1>().into_iter().next().expect("one guard"),
        }
    }

    #[cfg(test)]
    fn with_backend(backend: Arc<dyn WordEditBackend>) -> Self {
        Self {
            backend,
            busy: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Applies an accepted edit, or refuses it when the target no longer matches. The
    /// replacement is bounded so one edit cannot marshal an unbounded text into Word.
    pub fn apply(
        &self,
        context: &ReaderContext,
        edit: &WordEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<WordEditOutcome, Issue> {
        if office_app(context) != Some(OfficeApp::Word) {
            return Ok(WordEditOutcome::Refused(WordEditRefusal::new(
                WordEditReason::NotWord,
            )));
        }
        if edit.replacement.chars().count() > MAX_SELECTION_CHARS {
            return Err(Issue::new(
                IssueKind::OverBudget,
                format!(
                    "the replacement is longer than {MAX_SELECTION_CHARS} characters; it was \
                     not applied"
                ),
            ));
        }
        let backend = Arc::clone(&self.backend);
        let edit = edit.clone();
        run_bounded_op(
            Arc::clone(&self.busy),
            "Word",
            "edit",
            WORD_WRITE_TIMEOUT,
            deadline,
            cancel,
            "tweakie-word-edit",
            move |limit, worker_cancel| backend.apply(edit, limit, &worker_cancel),
        )
    }

    /// Undoes the applied edit and verifies the span's original hash came back. The caller is
    /// responsible for having applied `undo`'s edit; a stale request is refused.
    pub fn undo(
        &self,
        context: &ReaderContext,
        undo: &WordUndo,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<WordUndoOutcome, Issue> {
        if office_app(context) != Some(OfficeApp::Word) {
            return Ok(WordUndoOutcome::Refused(WordEditRefusal::new(
                WordEditReason::NotWord,
            )));
        }
        let backend = Arc::clone(&self.backend);
        let undo = undo.clone();
        run_bounded_op(
            Arc::clone(&self.busy),
            "Word",
            "undo",
            WORD_WRITE_TIMEOUT,
            deadline,
            cancel,
            "tweakie-word-undo",
            move |limit, worker_cancel| backend.undo(undo, limit, &worker_cancel),
        )
    }
}

impl Default for WordEditor {
    fn default() -> Self {
        Self::new()
    }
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
        /// The next apply answer.
        apply: Mutex<Option<WordEditOutcome>>,
        /// The next undo answer.
        undo: Mutex<Option<WordUndoOutcome>>,
        calls: AtomicUsize,
        delay: Duration,
    }

    impl FakeBackend {
        fn with_apply(outcome: WordEditOutcome) -> Arc<Self> {
            Arc::new(Self {
                apply: Mutex::new(Some(outcome)),
                ..Self::default()
            })
        }
    }

    impl WordEditBackend for FakeBackend {
        fn apply(
            &self,
            _: WordEdit,
            deadline: Option<Instant>,
            cancel: &Cancel,
        ) -> Result<WordEditOutcome, Issue> {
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
            Ok(self
                .apply
                .lock()
                .unwrap()
                .take()
                .unwrap_or(WordEditOutcome::Refused(WordEditRefusal::new(
                    WordEditReason::TargetChanged,
                ))))
        }

        fn undo(
            &self,
            _: WordUndo,
            _: Option<Instant>,
            _: &Cancel,
        ) -> Result<WordUndoOutcome, Issue> {
            Ok(self
                .undo
                .lock()
                .unwrap()
                .take()
                .unwrap_or(WordUndoOutcome::Refused(WordEditRefusal::new(
                    WordEditReason::TargetChanged,
                ))))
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

    fn selection() -> WordSelection {
        let text = "hello".to_string();
        WordSelection {
            document: super::super::WordDocument {
                id: r"C:\Users\example\Report.docx".into(),
                display_name: Some("Report.docx".into()),
                saved: Some(false),
            },
            start: 120,
            end: 125,
            hash: selection_hash(r"C:\Users\example\Report.docx", &text, 120, 125, false),
            text,
            truncated: false,
        }
    }

    fn edit() -> WordEdit {
        WordEdit::from_selection(&selection(), "Tweakie gate".into())
    }

    fn observations() -> EditObservations {
        let edit = edit();
        EditObservations {
            document_id: edit.document_id.clone(),
            span_hash: edit.expected_hash.clone(),
            selection_start: edit.start,
            selection_end: edit.end,
            composing: false,
        }
    }

    #[test]
    fn the_edit_carries_the_read_target() {
        let edit = edit();
        assert_eq!(edit.document_id, r"C:\Users\example\Report.docx");
        assert_eq!((edit.start, edit.end), (120, 125));
        assert_eq!(edit.expected_hash, selection().hash);
        assert_eq!(edit.replacement, "Tweakie gate");
    }

    #[test]
    fn an_unchanged_target_passes_the_gate() {
        assert_eq!(gate(&edit(), &observations()), None);
    }

    #[test]
    fn a_changed_document_is_reported_before_a_changed_span() {
        let observed = EditObservations {
            document_id: r"C:\Users\example\Other.docx".into(),
            span_hash: "sha1:other".into(),
            ..observations()
        };
        assert_eq!(
            gate(&edit(), &observed),
            Some(WordEditReason::DocumentChanged)
        );
    }

    #[test]
    fn composing_text_refuses_before_the_hash_is_trusted() {
        let observed = EditObservations {
            composing: true,
            ..observations()
        };
        assert_eq!(gate(&edit(), &observed), Some(WordEditReason::ImeComposing));
    }

    #[test]
    fn a_changed_span_refuses() {
        let observed = EditObservations {
            span_hash: "sha1:changed".into(),
            ..observations()
        };
        assert_eq!(
            gate(&edit(), &observed),
            Some(WordEditReason::TargetChanged)
        );
    }

    #[test]
    fn a_moved_selection_refuses_even_when_the_text_is_unchanged() {
        let observed = EditObservations {
            selection_start: 121,
            selection_end: 126,
            ..observations()
        };
        assert_eq!(
            gate(&edit(), &observed),
            Some(WordEditReason::SelectionMoved)
        );
    }

    #[test]
    fn a_non_word_app_is_refused_without_a_worker() {
        let backend = FakeBackend::with_apply(WordEditOutcome::Applied(WordEditReceipt {
            document_id: String::new(),
            start: 0,
            end: 0,
            hash: None,
            effects: WordEditEffects {
                focus_changed: false,
                selection_start: 0,
                selection_end: 0,
            },
        }));
        let editor = WordEditor::with_backend(backend.clone());
        let outcome = editor
            .apply(&ReaderContext::default(), &edit(), None, &Cancel::default())
            .expect("not word is not an issue");
        assert_eq!(
            outcome,
            WordEditOutcome::Refused(WordEditRefusal::new(WordEditReason::NotWord))
        );
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_applied_edit_returns_its_receipt() {
        let receipt = WordEditReceipt {
            document_id: r"C:\Users\example\Report.docx".into(),
            start: 120,
            end: 132,
            hash: Some("sha1:applied".into()),
            effects: WordEditEffects {
                focus_changed: false,
                selection_start: 132,
                selection_end: 132,
            },
        };
        let editor = WordEditor::with_backend(FakeBackend::with_apply(WordEditOutcome::Applied(
            receipt.clone(),
        )));
        let outcome = editor
            .apply(&word_context(), &edit(), None, &Cancel::default())
            .expect("the fake backend applies");
        assert_eq!(outcome, WordEditOutcome::Applied(receipt.clone()));
        assert_eq!(
            WordUndo::for_edit(&edit(), &receipt),
            WordUndo {
                document_id: r"C:\Users\example\Report.docx".into(),
                start: 120,
                end: 125,
                applied_end: 132,
                expected_hash: edit().expected_hash,
                applied_hash: Some("sha1:applied".into()),
            }
        );
    }

    #[test]
    fn a_refusal_is_an_outcome_not_an_error() {
        let editor = WordEditor::with_backend(FakeBackend::with_apply(WordEditOutcome::Refused(
            WordEditRefusal::new(WordEditReason::SelectionMoved),
        )));
        let outcome = editor
            .apply(&word_context(), &edit(), None, &Cancel::default())
            .expect("a refusal is not an issue");
        let WordEditOutcome::Refused(refusal) = outcome else {
            panic!("a refusal");
        };
        assert_eq!(refusal.reason, WordEditReason::SelectionMoved);
        assert!(refusal.message().contains("selection moved"));
    }

    #[test]
    fn an_oversized_replacement_is_refused_before_the_worker() {
        let backend = FakeBackend::with_apply(WordEditOutcome::Refused(WordEditRefusal::new(
            WordEditReason::TargetChanged,
        )));
        let editor = WordEditor::with_backend(backend.clone());
        let mut edit = edit();
        edit.replacement = "x".repeat(MAX_SELECTION_CHARS + 1);
        let issue = editor
            .apply(&word_context(), &edit, None, &Cancel::default())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::OverBudget);
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn cancellation_before_the_worker_returns_cancelled() {
        let backend = FakeBackend::with_apply(WordEditOutcome::Refused(WordEditRefusal::new(
            WordEditReason::TargetChanged,
        )));
        let editor = WordEditor::with_backend(backend.clone());
        let cancel = Cancel::default();
        cancel.cancel();
        let issue = editor
            .apply(&word_context(), &edit(), None, &cancel)
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Cancelled);
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_hung_worker_is_abandoned_and_the_next_edit_is_not_stacked() {
        let backend = Arc::new(FakeBackend {
            apply: Mutex::new(Some(WordEditOutcome::Applied(WordEditReceipt {
                document_id: r"C:\Users\example\Report.docx".into(),
                start: 120,
                end: 132,
                hash: None,
                effects: WordEditEffects {
                    focus_changed: false,
                    selection_start: 132,
                    selection_end: 132,
                },
            }))),
            delay: Duration::from_millis(150),
            ..FakeBackend::default()
        });
        let editor = WordEditor::with_backend(backend.clone());
        let deadline = Instant::now() + Duration::from_millis(30);
        let issue = editor
            .apply(&word_context(), &edit(), Some(deadline), &Cancel::default())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::OverBudget);
        assert!(issue.message.contains("edit was abandoned"));

        let issue = editor
            .apply(&word_context(), &edit(), None, &Cancel::default())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Downgraded);

        std::thread::sleep(Duration::from_millis(250));
        assert!(matches!(
            editor
                .apply(&word_context(), &edit(), None, &Cancel::default())
                .unwrap(),
            WordEditOutcome::Applied(_)
        ));
    }

    #[test]
    fn the_span_hash_matches_the_read_hash_for_the_same_span() {
        let read_hash = selection_hash(r"C:\Users\example\Report.docx", "hello", 120, 125, false);
        assert_eq!(
            span_hash(r"C:\Users\example\Report.docx", 120, 125, "hello".into()),
            read_hash
        );
        assert_ne!(
            span_hash(r"C:\Users\example\Report.docx", 120, 125, "hello!".into()),
            read_hash
        );
    }

    #[test]
    fn the_span_hash_cuts_a_long_text_like_the_read() {
        let long = "x".repeat(MAX_SELECTION_CHARS + 4);
        assert_eq!(
            span_hash("Report.docx", 0, long.len() as u32, long),
            selection_hash(
                "Report.docx",
                &"x".repeat(MAX_SELECTION_CHARS),
                0,
                (MAX_SELECTION_CHARS + 4) as u32,
                true
            )
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn a_recognized_word_app_reports_the_write_channel_unsupported() {
        let editor = WordEditor::new();
        let issue = editor
            .apply(&word_context(), &edit(), None, &Cancel::default())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Unsupported);
        assert!(issue.message.contains("COM on Windows"));
        let undo = WordUndo::for_edit(
            &edit(),
            &WordEditReceipt {
                document_id: edit().document_id,
                start: 120,
                end: 132,
                hash: None,
                effects: WordEditEffects {
                    focus_changed: false,
                    selection_start: 132,
                    selection_end: 132,
                },
            },
        );
        let issue = editor
            .undo(&word_context(), &undo, None, &Cancel::default())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Unsupported);
    }
}
