//! Word's live edit channel (part of #205).
//!
//! This is the one write path beside [`super::WordSelectionReader`]: an accepted replacement is
//! applied to the exact span a read hashed. The gate is checked twice — once before the undo
//! record starts and again after it starts — and the write
//! is refused, never half-applied, when the document changed, the span text changed, a
//! selection edit's selection moved or left the body story, or the user is composing with an
//! input method. A refusal is an outcome, not an error: the caller falls back to a read and a
//! suggestion.
//!
//! The edit targets body text at the read selection's offsets. A selection in a header, footnote
//! or text box has story-relative offsets that do not address the same text through
//! `Document.Range`; its story type is checked and the edit is refused rather than written
//! elsewhere. A selection longer than the read cap is refused too, because the read only saw its
//! first [`MAX_SELECTION_CHARS`] characters while the write would replace the whole span.
//!
//! The worker asks for [`super::super::live::WritePermit`] as late as possible, immediately
//! before `Range.Text`, and the caller grants it only while it is still waiting. Once granted,
//! the caller waits for the result up to the settle cap; only a wedged app past that cap gets an
//! error, and it states that the write may still run rather than pretending it did not.
//!
//! Word cannot target an undo record: `Document.Undo` takes back the most recent action. A
//! programmatic undo separated from the write by any user action could therefore take back the
//! user's edit. The editor only offers one apply-then-undo round trip, performed back to back in
//! one worker session; undo later is the user's own Ctrl+Z.
//!
//! The COM binding is Windows-only. Other platforms report `Unsupported` for a recognized Word
//! app, the same convention as the read.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use common::Cancel;
use contracts::{Issue, IssueKind};

use super::super::live::{WritePermit, fresh_guards, run_bounded_write};
use super::super::office::{OfficeApp, office_app};
use super::{MAX_SELECTION_CHARS, WordSelection, selection_hash};
use crate::readers::ReaderContext;

mod com;

/// The longest a single live edit or undo may wait for Word before its worker asks to write.
/// Once the write has begun the caller waits longer (see
/// [`super::super::live::WRITE_SETTLE_TIMEOUT`]) rather than abandon text that can still land.
pub const WORD_WRITE_TIMEOUT: Duration = Duration::from_millis(2_000);

/// Word's `wdMainTextStory`: the story whose offsets `Document.Range` addresses.
pub(crate) const BODY_STORY: i32 = 1;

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
    /// The read's hash for the span `check_start..check_end`.
    pub expected_hash: String,
    /// The span the gate hashes before writing. It equals `start..end` for a replacement; an
    /// insert writes an empty span, so it verifies the slice beside it instead of hashing
    /// nothing and matching after the target moved.
    pub check_start: u32,
    pub check_end: u32,
    /// The text that replaces the span, at most [`MAX_SELECTION_CHARS`] characters.
    pub replacement: String,
    /// The read hit its character cap. The hash covers only the visible prefix while `end`
    /// still names the full span, so replacing it would discard text the caller never saw.
    pub truncated: bool,
    /// Whether the live Word selection must still sit on `start..end`. A selection edit requires
    /// it; a bounded content slice addresses its target by offsets and does not.
    pub require_selection: bool,
    /// Whether the target continues past `end`, mirroring the bounded read's hash convention.
    /// A selection edit hashes its whole span, so this is false.
    pub continues: bool,
}

impl WordEdit {
    /// The edit for an accepted replacement of one read selection.
    pub fn from_selection(selection: &WordSelection, replacement: String) -> Self {
        Self {
            document_id: selection.document.id.clone(),
            start: selection.start,
            end: selection.end,
            expected_hash: selection.hash.clone(),
            check_start: selection.start,
            check_end: selection.end,
            replacement,
            truncated: selection.truncated,
            require_selection: true,
            continues: false,
        }
    }

    /// The edit for one bounded content slice. `expected_hash` is the hash that read returned
    /// for the checked span, which starts as `start..end`; `continues` repeats whether the
    /// target ran past `end` when it did, so a re-read of the same text hashes identically.
    pub fn for_slice(
        document_id: String,
        start: u32,
        end: u32,
        expected_hash: String,
        continues: bool,
        replacement: String,
    ) -> Self {
        Self {
            document_id,
            start,
            end,
            expected_hash,
            check_start: start,
            check_end: end,
            replacement,
            truncated: false,
            require_selection: false,
            continues,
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
    /// The selection is outside the main body text (a header, footnote or text box).
    NotBodyText,
    /// The document is protected or read-only, so no edit can land.
    ReadOnly,
    /// The target is empty (a bare caret), so there is no slice to edit.
    EmptyTarget,
    /// The read was cut at its character cap, so the write would replace text it never saw.
    TruncatedSelection,
    /// The text at the accepted span changed since it was read.
    TargetChanged,
    /// The Word selection moved away from the accepted span.
    SelectionMoved,
    /// The user is composing text with an input method.
    ImeComposing,
    /// An undo was asked for without a verified post-edit hash, so it could take back a user's
    /// later edit instead of this one.
    UnverifiedUndo,
}

impl WordEditReason {
    pub fn message(self) -> &'static str {
        match self {
            Self::NotWord => "the focused app is not Word",
            Self::NoDocument => "Word is not running or has no open document",
            Self::DocumentChanged => {
                "the active Word document changed since the selection was read"
            }
            Self::NotBodyText => {
                "the Word selection is not in the document body; only body text can be edited"
            }
            Self::ReadOnly => {
                "the Word document or its selection is protected or read-only; nothing was written"
            }
            Self::EmptyTarget => "the target is empty; select or read the text to edit first",
            Self::TruncatedSelection => {
                "the selection was longer than the read cap and was not fully read; it was not \
                 edited"
            }
            Self::TargetChanged => "the text at the accepted span changed since it was read",
            Self::SelectionMoved => "the Word selection moved since it was read",
            Self::ImeComposing => "the user is composing text with an input method",
            Self::UnverifiedUndo => {
                "the applied text could not be verified after the edit, so it was not undone"
            }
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
    /// Whether Word reported its selection after the write. When it did not, the bounds repeat
    /// the pre-call selection and mean nothing observed.
    pub selection_known: bool,
    /// The Word selection after the write.
    pub selection_start: u32,
    pub selection_end: u32,
}

/// One applied edit. `end` is the span end after the replacement, and `hash` is the hash of what
/// is now at that span (`None` when Word could not be read back). `replacement_verified` says
/// that read-back hashed to the replacement itself, so the intended text — not merely the
/// pre-undo state — was proven to be there. `undo_record_closed` says Word accepted the end of
/// the edit's one undo record; when it did not, the write may not be a single undo step and the
/// round trip leaves it in place instead of calling `Document.Undo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordEditReceipt {
    pub document_id: String,
    pub start: u32,
    pub end: u32,
    pub hash: Option<String>,
    pub replacement_verified: bool,
    pub undo_record_closed: bool,
    pub effects: WordEditEffects,
}

/// What one edit attempt found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WordEditOutcome {
    Applied(WordEditReceipt),
    Refused(WordEditRefusal),
}

/// The immediate undo of an applied edit. `applied_hash` is the post-edit hash: the undo refuses
/// to run if the span changed after the write. Word has no per-record undo, so this request is
/// only used inside one round trip, before control returns to the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordUndo {
    pub document_id: String,
    pub start: u32,
    pub end: u32,
    pub applied_end: u32,
    pub expected_hash: String,
    pub applied_hash: Option<String>,
    /// Whether the edit's target continues past `end`, so both hashes repeat the read's
    /// truncation flag exactly as the apply did.
    pub continues: bool,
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
            continues: edit.continues,
        }
    }
}

/// What one undo found. `restored` says the read span's hash came back after exactly one undo;
/// `pre_state_verified` says the post-edit span still matched before the undo ran. `hash` is
/// `None` when the span could not be read back, so restore cannot be claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordUndoReceipt {
    pub restored: bool,
    pub pre_state_verified: bool,
    pub hash: Option<String>,
    pub effects: WordEditEffects,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WordUndoOutcome {
    Undone(WordUndoReceipt),
    Refused(WordEditRefusal),
}

/// One apply followed immediately by one undo, in the same worker and COM session.
///
/// The two steps are timed where they run. `undo` is `None` when the edit was refused or when
/// its post-edit hash could not be read (nothing could then prove the undo's target).
/// `undo_issue` reports a failure after the edit was applied; the edit receipt still stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WordRoundTrip {
    pub edit: WordEditOutcome,
    pub undo: Option<WordUndoOutcome>,
    pub undo_issue: Option<Issue>,
    pub edit_time: Duration,
    pub undo_time: Duration,
}

/// What the COM layer observed immediately before an edit.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EditObservations {
    pub document_id: String,
    /// The selection's Word story type; only [`BODY_STORY`] is addressable by span offsets.
    pub story: i32,
    /// The hash of the accepted span now.
    pub span_hash: String,
    pub selection_start: u32,
    pub selection_end: u32,
    pub composing: bool,
}

/// The first reason `edit` must not be applied, or `None` to apply. Composing is checked before
/// the hash because a composition string is not committed text yet: the hash can still match
/// while the user is mid-word. The document identity comes first, then the story for a
/// selection edit: a header selection's offsets can hash the same characters while addressing a
/// different range.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn gate(edit: &WordEdit, observed: &EditObservations) -> Option<WordEditReason> {
    if observed.document_id != edit.document_id {
        return Some(WordEditReason::DocumentChanged);
    }
    // A selection edit is addressed by the selection itself, so a selection outside the body
    // story would write elsewhere; a range edit addresses body offsets through
    // `Document.Range`, where the live selection's story is irrelevant.
    if edit.require_selection && observed.story != BODY_STORY {
        return Some(WordEditReason::NotBodyText);
    }
    if observed.composing {
        return Some(WordEditReason::ImeComposing);
    }
    if observed.span_hash != edit.expected_hash {
        return Some(WordEditReason::TargetChanged);
    }
    // A range edit from a bounded read addresses its target by offsets; only a selection edit
    // claims the live selection, so only it is refused when the user moved away.
    if edit.require_selection
        && (observed.selection_start, observed.selection_end) != (edit.start, edit.end)
    {
        return Some(WordEditReason::SelectionMoved);
    }
    None
}

/// The hash of a span read from Word at `start..end`. The text is cut with the read's own cap, so
/// a re-read of the same span hashes identically to the read it was accepted from. `continues`
/// repeats the bounded read's truncation flag for a slice whose target runs past `end`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn span_hash(
    document_id: &str,
    start: u32,
    end: u32,
    text: String,
    continues: bool,
) -> String {
    let (text, cut) = super::bounded_text(text);
    selection_hash(document_id, &text, start, end, cut || continues)
}

/// The platform write behind [`WordEditor`]. A refusal is a normal answer; an [`Issue`] is a COM
/// failure. COM objects never cross the worker boundary.
pub(crate) trait WordEditBackend: Send + Sync {
    fn apply(
        &self,
        edit: WordEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
        permit: WritePermit,
    ) -> Result<WordEditOutcome, Issue>;

    fn apply_and_undo(
        &self,
        edit: WordEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
        permit: WritePermit,
    ) -> Result<WordRoundTrip, Issue>;
}

/// The only live Word write channel. Each call runs on a bounded STA worker; a worker that has
/// not asked to write is abandoned after [`WORD_WRITE_TIMEOUT`] and gates the next call until it
/// returns. A worker that has asked is answered and waited for, so a reported failure never
/// overlaps a write that may still land.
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
    pub(crate) fn with_backend(backend: Arc<dyn WordEditBackend>) -> Self {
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
        if edit.truncated {
            return Ok(WordEditOutcome::Refused(WordEditRefusal::new(
                WordEditReason::TruncatedSelection,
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
        run_bounded_write(
            Arc::clone(&self.busy),
            "Word",
            "edit",
            WORD_WRITE_TIMEOUT,
            deadline,
            cancel,
            "tweakie-word-edit",
            move |limit, worker_cancel, permit| backend.apply(edit, limit, &worker_cancel, permit),
        )
    }

    /// Applies an accepted edit and immediately undoes it, proving the span came back, in one
    /// worker and COM session. Word cannot target an undo record, so this back-to-back pair is
    /// the only safe programmatic undo: a later `Document.Undo` could take back a user action.
    pub fn apply_and_undo(
        &self,
        context: &ReaderContext,
        edit: &WordEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<WordRoundTrip, Issue> {
        if office_app(context) != Some(OfficeApp::Word) {
            return Ok(WordRoundTrip {
                edit: WordEditOutcome::Refused(WordEditRefusal::new(WordEditReason::NotWord)),
                undo: None,
                undo_issue: None,
                edit_time: Duration::ZERO,
                undo_time: Duration::ZERO,
            });
        }
        if edit.truncated {
            return Ok(WordRoundTrip {
                edit: WordEditOutcome::Refused(WordEditRefusal::new(
                    WordEditReason::TruncatedSelection,
                )),
                undo: None,
                undo_issue: None,
                edit_time: Duration::ZERO,
                undo_time: Duration::ZERO,
            });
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
        run_bounded_write(
            Arc::clone(&self.busy),
            "Word",
            "edit",
            WORD_WRITE_TIMEOUT,
            deadline,
            cancel,
            "tweakie-word-edit",
            move |limit, worker_cancel, permit| {
                backend.apply_and_undo(edit, limit, &worker_cancel, permit)
            },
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
        /// Work before the worker asks to write.
        delay: Duration,
        /// Work after the worker is allowed to write.
        post_permit_delay: Duration,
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
            _: Option<Instant>,
            _: &Cancel,
            permit: WritePermit,
        ) -> Result<WordEditOutcome, Issue> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            if !permit.begin() {
                return Err(Issue::new(
                    IssueKind::Cancelled,
                    "the caller stopped waiting",
                ));
            }
            if !self.post_permit_delay.is_zero() {
                std::thread::sleep(self.post_permit_delay);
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

        fn apply_and_undo(
            &self,
            edit: WordEdit,
            deadline: Option<Instant>,
            cancel: &Cancel,
            permit: WritePermit,
        ) -> Result<WordRoundTrip, Issue> {
            let edit = self.apply(edit.clone(), deadline, cancel, permit)?;
            let mut undo = None;
            if let WordEditOutcome::Applied(receipt) = &edit
                && receipt.hash.is_some()
                && receipt.replacement_verified
                && receipt.undo_record_closed
            {
                undo = Some(
                    self.undo
                        .lock()
                        .unwrap()
                        .take()
                        .unwrap_or(WordUndoOutcome::Refused(WordEditRefusal::new(
                            WordEditReason::TargetChanged,
                        ))),
                );
            }
            Ok(WordRoundTrip {
                edit,
                undo,
                undo_issue: None,
                edit_time: Duration::ZERO,
                undo_time: Duration::ZERO,
            })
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
            story: BODY_STORY,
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
    fn an_insert_gates_on_the_slice_beside_it() {
        let selection = selection();
        let mut insert = WordEdit::for_slice(
            selection.document.id.clone(),
            selection.start,
            selection.start,
            selection.hash.clone(),
            false,
            "Tweakie ".into(),
        );
        insert.check_end = selection.end;
        let unchanged = EditObservations {
            selection_start: 0,
            selection_end: 0,
            ..observations()
        };
        assert_eq!(gate(&insert, &unchanged), None);
        // The slice text changed while the insertion point still exists. An empty-span hash
        // would match at that offset again; the slice hash does not.
        let changed = EditObservations {
            span_hash: "sha1:other".into(),
            ..unchanged
        };
        assert_eq!(gate(&insert, &changed), Some(WordEditReason::TargetChanged));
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
    fn a_selection_outside_the_body_story_refuses() {
        let observed = EditObservations {
            story: 6,
            ..observations()
        };
        assert_eq!(gate(&edit(), &observed), Some(WordEditReason::NotBodyText));
    }

    #[test]
    fn a_range_edit_is_not_refused_by_the_live_selections_story() {
        let selection = selection();
        let mut range = WordEdit::for_slice(
            selection.document.id.clone(),
            120,
            125,
            selection.hash.clone(),
            false,
            "Tweakie".into(),
        );
        range.check_end = 125;
        let observed = EditObservations {
            story: 6,
            span_hash: range.expected_hash.clone(),
            selection_start: 0,
            selection_end: 0,
            ..observations()
        };
        assert_eq!(gate(&range, &observed), None);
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
            replacement_verified: true,
            undo_record_closed: true,
            effects: WordEditEffects {
                focus_changed: false,
                selection_known: true,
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
            replacement_verified: true,
            undo_record_closed: true,
            effects: WordEditEffects {
                focus_changed: false,
                selection_known: true,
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
                continues: false,
            }
        );
    }

    #[test]
    fn an_undo_repeats_the_edits_truncation_flag() {
        let selection = selection();
        let mut edit = WordEdit::for_slice(
            selection.document.id.clone(),
            120,
            125,
            selection.hash.clone(),
            true,
            "Tweakie".into(),
        );
        edit.check_end = 125;
        let receipt = WordEditReceipt {
            document_id: edit.document_id.clone(),
            start: 120,
            end: 127,
            hash: None,
            replacement_verified: true,
            undo_record_closed: true,
            effects: WordEditEffects {
                focus_changed: false,
                selection_known: false,
                selection_start: 120,
                selection_end: 125,
            },
        };
        assert!(WordUndo::for_edit(&edit, &receipt).continues);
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
    fn a_worker_that_never_asked_to_write_is_abandoned_and_not_stacked() {
        let backend = Arc::new(FakeBackend {
            apply: Mutex::new(Some(WordEditOutcome::Applied(WordEditReceipt {
                document_id: r"C:\Users\example\Report.docx".into(),
                start: 120,
                end: 132,
                hash: None,
                replacement_verified: true,
                undo_record_closed: true,
                effects: WordEditEffects {
                    focus_changed: false,
                    selection_known: true,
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
        assert!(issue.message.contains("was not started"));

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
    fn a_permitted_write_is_waited_out_past_the_deadline() {
        let backend = Arc::new(FakeBackend {
            apply: Mutex::new(Some(WordEditOutcome::Applied(WordEditReceipt {
                document_id: r"C:\Users\example\Report.docx".into(),
                start: 120,
                end: 132,
                hash: Some("sha1:applied".into()),
                replacement_verified: true,
                undo_record_closed: true,
                effects: WordEditEffects {
                    focus_changed: false,
                    selection_known: true,
                    selection_start: 132,
                    selection_end: 132,
                },
            }))),
            post_permit_delay: Duration::from_millis(150),
            ..FakeBackend::default()
        });
        let editor = WordEditor::with_backend(backend);
        let deadline = Instant::now() + Duration::from_millis(30);
        let outcome = editor
            .apply(&word_context(), &edit(), Some(deadline), &Cancel::default())
            .expect("a write that began is reported, not abandoned");
        assert!(matches!(outcome, WordEditOutcome::Applied(_)));
    }

    #[test]
    fn a_cancelled_apply_that_never_asked_to_write_never_starts_one() {
        let backend = Arc::new(FakeBackend {
            delay: Duration::from_millis(150),
            ..FakeBackend::default()
        });
        let editor = WordEditor::with_backend(backend);
        let cancel = Cancel::default();
        let worker_cancel = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            worker_cancel.cancel();
        });
        let issue = editor
            .apply(&word_context(), &edit(), None, &cancel)
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Cancelled);
        assert!(issue.message.contains("before it started"));
    }

    #[test]
    fn a_truncated_selection_is_refused_before_the_worker() {
        let backend = FakeBackend::with_apply(WordEditOutcome::Refused(WordEditRefusal::new(
            WordEditReason::TargetChanged,
        )));
        let editor = WordEditor::with_backend(backend.clone());
        let mut selection = selection();
        selection.truncated = true;
        let edit = WordEdit::from_selection(&selection, "x".into());
        assert!(edit.truncated);
        let outcome = editor
            .apply(&word_context(), &edit, None, &Cancel::default())
            .expect("a truncation refusal is an outcome");
        assert_eq!(
            outcome,
            WordEditOutcome::Refused(WordEditRefusal::new(WordEditReason::TruncatedSelection))
        );
        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_round_trip_returns_both_receipts() {
        let undo = WordUndoOutcome::Undone(WordUndoReceipt {
            restored: true,
            pre_state_verified: true,
            hash: Some(selection().hash),
            effects: WordEditEffects {
                focus_changed: false,
                selection_known: true,
                selection_start: 120,
                selection_end: 125,
            },
        });
        let backend = Arc::new(FakeBackend {
            apply: Mutex::new(Some(WordEditOutcome::Applied(WordEditReceipt {
                document_id: edit().document_id,
                start: 120,
                end: 132,
                hash: Some("sha1:applied".into()),
                replacement_verified: true,
                undo_record_closed: true,
                effects: WordEditEffects {
                    focus_changed: false,
                    selection_known: true,
                    selection_start: 132,
                    selection_end: 132,
                },
            }))),
            undo: Mutex::new(Some(undo.clone())),
            ..FakeBackend::default()
        });
        let editor = WordEditor::with_backend(backend);
        let trip = editor
            .apply_and_undo(&word_context(), &edit(), None, &Cancel::default())
            .expect("the fake round trip");
        assert!(matches!(trip.edit, WordEditOutcome::Applied(_)));
        assert_eq!(trip.undo, Some(undo));
        assert!(trip.undo_issue.is_none());
    }

    #[test]
    fn an_applied_edit_without_a_hash_is_not_undone() {
        let backend = Arc::new(FakeBackend {
            apply: Mutex::new(Some(WordEditOutcome::Applied(WordEditReceipt {
                document_id: edit().document_id,
                start: 120,
                end: 132,
                hash: None,
                replacement_verified: true,
                undo_record_closed: true,
                effects: WordEditEffects {
                    focus_changed: false,
                    selection_known: true,
                    selection_start: 132,
                    selection_end: 132,
                },
            }))),
            undo: Mutex::new(Some(WordUndoOutcome::Undone(WordUndoReceipt {
                restored: true,
                pre_state_verified: true,
                hash: Some(selection().hash),
                effects: WordEditEffects {
                    focus_changed: false,
                    selection_known: true,
                    selection_start: 120,
                    selection_end: 125,
                },
            }))),
            ..FakeBackend::default()
        });
        let editor = WordEditor::with_backend(backend);
        let trip = editor
            .apply_and_undo(&word_context(), &edit(), None, &Cancel::default())
            .expect("the fake round trip");
        assert!(matches!(trip.edit, WordEditOutcome::Applied(_)));
        assert!(trip.undo.is_none());
        assert!(trip.undo_issue.is_none());
    }

    #[test]
    fn a_read_back_that_is_not_the_replacement_is_not_undone() {
        let backend = Arc::new(FakeBackend {
            apply: Mutex::new(Some(WordEditOutcome::Applied(WordEditReceipt {
                document_id: edit().document_id,
                start: 120,
                end: 132,
                hash: Some("sha1:user-typed".into()),
                replacement_verified: false,
                undo_record_closed: true,
                effects: WordEditEffects {
                    focus_changed: false,
                    selection_known: true,
                    selection_start: 132,
                    selection_end: 132,
                },
            }))),
            undo: Mutex::new(Some(WordUndoOutcome::Undone(WordUndoReceipt {
                restored: true,
                pre_state_verified: true,
                hash: Some(selection().hash),
                effects: WordEditEffects {
                    focus_changed: false,
                    selection_known: true,
                    selection_start: 120,
                    selection_end: 125,
                },
            }))),
            ..FakeBackend::default()
        });
        let editor = WordEditor::with_backend(backend);
        let trip = editor
            .apply_and_undo(&word_context(), &edit(), None, &Cancel::default())
            .expect("the fake round trip");
        assert!(matches!(trip.edit, WordEditOutcome::Applied(_)));
        assert!(trip.undo.is_none());
    }

    #[test]
    fn an_undo_record_that_did_not_close_is_not_undone() {
        let backend = Arc::new(FakeBackend {
            apply: Mutex::new(Some(WordEditOutcome::Applied(WordEditReceipt {
                document_id: edit().document_id,
                start: 120,
                end: 132,
                hash: Some("sha1:applied".into()),
                replacement_verified: true,
                undo_record_closed: false,
                effects: WordEditEffects {
                    focus_changed: false,
                    selection_known: true,
                    selection_start: 132,
                    selection_end: 132,
                },
            }))),
            undo: Mutex::new(Some(WordUndoOutcome::Undone(WordUndoReceipt {
                restored: true,
                pre_state_verified: true,
                hash: Some(selection().hash),
                effects: WordEditEffects {
                    focus_changed: false,
                    selection_known: true,
                    selection_start: 120,
                    selection_end: 125,
                },
            }))),
            ..FakeBackend::default()
        });
        let editor = WordEditor::with_backend(backend);
        let trip = editor
            .apply_and_undo(&word_context(), &edit(), None, &Cancel::default())
            .expect("the fake round trip");
        assert!(matches!(trip.edit, WordEditOutcome::Applied(_)));
        assert!(trip.undo.is_none());
    }

    #[test]
    fn the_span_hash_matches_the_read_hash_for_the_same_span() {
        let read_hash = selection_hash(r"C:\Users\example\Report.docx", "hello", 120, 125, false);
        assert_eq!(
            span_hash(
                r"C:\Users\example\Report.docx",
                120,
                125,
                "hello".into(),
                false
            ),
            read_hash
        );
        assert_ne!(
            span_hash(
                r"C:\Users\example\Report.docx",
                120,
                125,
                "hello!".into(),
                false
            ),
            read_hash
        );
    }

    #[test]
    fn the_span_hash_cuts_a_long_text_like_the_read() {
        let long = "x".repeat(MAX_SELECTION_CHARS + 4);
        assert_eq!(
            span_hash("Report.docx", 0, long.len() as u32, long, false),
            selection_hash(
                "Report.docx",
                &"x".repeat(MAX_SELECTION_CHARS),
                0,
                (MAX_SELECTION_CHARS + 4) as u32,
                true
            )
        );
    }

    #[test]
    fn a_continuing_slice_hashes_like_the_bounded_read() {
        // A 1,500-character slice of a longer target carries the read's truncation flag, so the
        // editor's re-read must hash it the same way or every apply would look changed.
        let text = "hello".to_string();
        assert_eq!(
            span_hash("Report.docx", 120, 125, text.clone(), true),
            selection_hash("Report.docx", &text, 120, 125, true)
        );
        assert_ne!(
            span_hash("Report.docx", 120, 125, text, true),
            selection_hash("Report.docx", "hello", 120, 125, false)
        );
    }

    #[test]
    fn a_range_edit_does_not_require_the_live_selection() {
        let edit = WordEdit::for_slice(
            r"C:\Users\example\Report.docx".into(),
            120,
            125,
            selection_hash(r"C:\Users\example\Report.docx", "hello", 120, 125, false),
            false,
            "Tweakie gate".into(),
        );
        assert!(!edit.require_selection);
        let observed = EditObservations {
            selection_start: 5,
            selection_end: 9,
            ..observations()
        };
        assert_eq!(gate(&edit, &observed), None);
        // The span hash still binds the target.
        let observed = EditObservations {
            span_hash: "sha1:changed".into(),
            ..observations()
        };
        assert_eq!(gate(&edit, &observed), Some(WordEditReason::TargetChanged));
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
        let issue = editor
            .apply_and_undo(&word_context(), &edit(), None, &Cancel::default())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Unsupported);
    }
}
