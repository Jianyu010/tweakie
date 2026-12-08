//! The Windows COM binding for the Word live edit channel.
//!
//! `GetActiveObject` attaches only to an already-running Word: there is no `CoCreateInstance`
//! path, so a closed Word is never started. The only write is `Range.Text` on a detached range
//! obtained from `Document.Range(start, end)`, wrapped in one `UndoRecord`; the round trip then
//! takes that record back with one immediate `Document.Undo`, because Word cannot target a
//! record once any other action is newer. Open, Save, Close and Activate are never called, and
//! the live selection is read to prove the user has not moved it, never to move it.

#[cfg(not(windows))]
#[path = "unsupported.rs"]
mod unsupported;
#[cfg(not(windows))]
pub(crate) use unsupported::ComBackend;

#[cfg(windows)]
mod binding {
    use std::time::{Duration, Instant};

    use common::Cancel;
    use contracts::{Issue, IssueKind};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::Ime::{
        GCS_COMPSTR, ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GUITHREADINFO, GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId,
    };
    use windows::core::GUID;

    use crate::adapters::dispatch::{self, Object, Session};
    use crate::adapters::live::WritePermit;

    use super::super::super::{READ_BOUND_UNITS, document_id_of};
    use super::super::{
        EditObservations, WordEdit, WordEditBackend, WordEditEffects, WordEditOutcome,
        WordEditReason, WordEditReceipt, WordEditRefusal, WordRoundTrip, WordUndo, WordUndoOutcome,
        WordUndoReceipt, gate, span_hash,
    };

    /// The Word application's CLSID.
    const WORD_CLSID: GUID = GUID::from_u128(0x000209FF_0000_0000_C000_000000000046);

    pub(crate) struct ComBackend;

    impl WordEditBackend for ComBackend {
        fn apply(
            &self,
            edit: WordEdit,
            deadline: Option<Instant>,
            cancel: &Cancel,
            permit: WritePermit,
        ) -> Result<WordEditOutcome, Issue> {
            let _session = Session::enter("Word")?;
            let Some(application) = attached(deadline, cancel, "edit")? else {
                return Ok(refused(WordEditReason::NoDocument));
            };
            apply_inner(&application, edit, deadline, cancel, permit)
        }

        fn apply_and_undo(
            &self,
            edit: WordEdit,
            deadline: Option<Instant>,
            cancel: &Cancel,
            permit: WritePermit,
        ) -> Result<WordRoundTrip, Issue> {
            let _session = Session::enter("Word")?;
            let Some(application) = attached(deadline, cancel, "edit")? else {
                return Ok(WordRoundTrip {
                    edit: refused(WordEditReason::NoDocument),
                    undo: None,
                    undo_issue: None,
                    edit_time: Duration::ZERO,
                    undo_time: Duration::ZERO,
                });
            };
            let started = Instant::now();
            let edit_outcome = apply_inner(&application, edit.clone(), deadline, cancel, permit)?;
            let edit_time = started.elapsed();
            let (undo, undo_issue, undo_time) = match &edit_outcome {
                WordEditOutcome::Refused(_) => (None, None, Duration::ZERO),
                WordEditOutcome::Applied(receipt) => match &receipt.hash {
                    // Without a read-back of the replacement itself nothing proves the undo's
                    // target; the write stays, and the caller sees an applied edit that was not
                    // undone. A read-back that is not the replacement may be the user's own
                    // typing, in which case `Document.Undo` would take back the user's action.
                    Some(_) if receipt.replacement_verified && receipt.undo_record_closed => {
                        let undo = WordUndo::for_edit(&edit, receipt);
                        let started = Instant::now();
                        match undo_inner(&application, undo) {
                            Ok(outcome) => (Some(outcome), None, started.elapsed()),
                            Err(issue) => (None, Some(issue), started.elapsed()),
                        }
                    }
                    // The record did not close, so the write is not one undo step; an undo now
                    // could take back a user action that joined the open record.
                    Some(_) if receipt.replacement_verified => (
                        None,
                        Some(Issue::new(
                            IssueKind::Failed,
                            "the Word edit's undo record did not close, so the edit was not undone",
                        )),
                        Duration::ZERO,
                    ),
                    _ => (None, None, Duration::ZERO),
                },
            };
            Ok(WordRoundTrip {
                edit: edit_outcome,
                undo,
                undo_issue,
                edit_time,
                undo_time,
            })
        }
    }

    /// Attach to a running Word with an open document, or `None` when there is nothing to act
    /// on. Never starts Word.
    fn attached(
        deadline: Option<Instant>,
        cancel: &Cancel,
        operation: &str,
    ) -> Result<Option<Object>, Issue> {
        let Some(application) = dispatch::attach_clsid(&WORD_CLSID, "Word")? else {
            return Ok(None);
        };
        check(deadline, cancel, operation)?;
        let documents = application.object("Documents")?;
        if documents.integer("Count")? <= 0 {
            return Ok(None);
        }
        Ok(Some(application))
    }

    /// The write half, from the active document onward. Ends the custom record on every path.
    fn apply_inner(
        application: &Object,
        edit: WordEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
        permit: WritePermit,
    ) -> Result<WordEditOutcome, Issue> {
        let document = active_document(application)?;
        check(deadline, cancel, "edit")?;
        let id = document_identity(&document)?;
        let observed = observe(&document, &id, &edit)?;
        if let Some(reason) = gate(&edit, &observed) {
            return Ok(refused(reason));
        }
        // Ask for the permit while no undo record is open: the handshake can wait for the
        // caller, and anything typed during an open record would join the edit's undo group.
        if !permit.begin() {
            return Err(Issue::new(
                IssueKind::Cancelled,
                "the Word edit was not started because its caller stopped waiting",
            ));
        }
        // One custom record groups the write. The active document and the full gate are
        // re-read after the record starts, so a document switch, a moved selection, a new
        // composition or a changed span between the first check and the record is refused
        // instead of overwritten.
        let undo_record = application.object("UndoRecord")?;
        undo_record.call_text("StartCustomRecord", "Tweakie edit")?;
        let mut record = UndoRecordGuard {
            record: Some(undo_record),
        };
        let document = active_document(application)?;
        let id = document_identity(&document)?;
        let observed = observe(&document, &id, &edit)?;
        if let Some(reason) = gate(&edit, &observed) {
            return Ok(refused(reason));
        }
        let focus_before = foreground();
        let target = document.call2_object("Range", edit.start as i32, edit.end as i32)?;
        target.put_text("Text", &edit.replacement)?;
        let undo_record_closed = record.finish();

        // The write is done. Every observation below is best effort: an unreadable receipt
        // must not become an error the caller retries, because that would write twice.
        // The written range moves with its text: its `End` is the end of the replacement.
        let end_after = target
            .integer("End")
            .ok()
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or_else(|| edit.start.saturating_add(write_units(&edit.replacement)));
        let selection_after = selection_bounds(&document).ok();
        let expected_written = span_hash(
            &id,
            edit.start,
            end_after,
            edit.replacement.clone(),
            edit.continues,
        );
        let hash = read_span(&document, edit.start, end_after)
            .ok()
            .map(|text| span_hash(&id, edit.start, end_after, text, edit.continues));
        // The read-back must hash to the replacement itself, not merely to whatever landed:
        // otherwise a wrong range or a Word normalisation would still look reversible.
        let replacement_verified = hash.as_deref() == Some(expected_written.as_str());
        Ok(WordEditOutcome::Applied(WordEditReceipt {
            document_id: id,
            start: edit.start,
            end: end_after,
            hash,
            replacement_verified,
            undo_record_closed,
            effects: WordEditEffects {
                focus_changed: focus_before != foreground(),
                selection_known: selection_after.is_some(),
                selection_start: selection_after.map_or(edit.start, |(start, _)| start),
                selection_end: selection_after.map_or(edit.end, |(_, end)| end),
            },
        }))
    }

    /// The undo half, run immediately after an applied edit in the same worker. No deadline or
    /// cancellation check: the write has been granted and the caller is waiting for this result,
    /// and Word cannot take back a specific record, so stopping halfway would leave the edit in
    /// place with no proof.
    fn undo_inner(application: &Object, undo: WordUndo) -> Result<WordUndoOutcome, Issue> {
        let document = active_document(application)?;
        let id = document_identity(&document)?;
        if id != undo.document_id {
            return Ok(WordUndoOutcome::Refused(WordEditRefusal::new(
                WordEditReason::DocumentChanged,
            )));
        }
        // Only undo when the span still holds what the edit wrote; otherwise the undo step
        // may belong to someone else. Without that proof, never run the undo at all. This
        // proves the target, not that the edit is still Word's newest action: a user edit
        // outside the span between the read-back and this call is indistinguishable, because
        // Word offers no per-record undo. That residual window is accepted, not closed.
        let Some(applied_hash) = &undo.applied_hash else {
            return Ok(WordUndoOutcome::Refused(WordEditRefusal::new(
                WordEditReason::UnverifiedUndo,
            )));
        };
        let text = read_span(&document, undo.start, undo.applied_end)?;
        if span_hash(&id, undo.start, undo.applied_end, text, undo.continues) != *applied_hash {
            return Ok(WordUndoOutcome::Refused(WordEditRefusal::new(
                WordEditReason::TargetChanged,
            )));
        }
        let focus_before = foreground();
        document.call("Undo")?;
        // The undo has run. Reads below only report; a failure leaves `hash` empty and
        // `restored` false, which is an honest unverified outcome rather than an error that
        // invites a second undo.
        let hash = read_span(&document, undo.start, undo.end)
            .ok()
            .map(|text| span_hash(&id, undo.start, undo.end, text, undo.continues));
        let restored = hash.as_deref() == Some(undo.expected_hash.as_str());
        let selection = selection_bounds(&document).ok();
        Ok(WordUndoOutcome::Undone(WordUndoReceipt {
            restored,
            pre_state_verified: true,
            hash,
            effects: WordEditEffects {
                focus_changed: focus_before != foreground(),
                selection_known: selection.is_some(),
                selection_start: selection.map_or(undo.start, |(start, _)| start),
                selection_end: selection.map_or(undo.end, |(_, end)| end),
            },
        }))
    }

    fn refused(reason: WordEditReason) -> WordEditOutcome {
        WordEditOutcome::Refused(WordEditRefusal::new(reason))
    }

    fn active_document(application: &Object) -> Result<Object, Issue> {
        application.object("ActiveDocument").map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!(
                    "Word has a document open but its active document could not be read: {}",
                    error.message
                ),
            )
        })
    }

    /// The active document's id, from Word's identity properties, never from a title.
    fn document_identity(document: &Object) -> Result<String, Issue> {
        let full_name = document.text_or_empty("FullName")?;
        let path_hint = document.text_or_empty("Path")?;
        let name = document.text("Name")?;
        if full_name.trim().is_empty() && name.trim().is_empty() {
            return Err(Issue::new(
                IssueKind::Failed,
                "Word has a document open but reported no identity for it",
            ));
        }
        Ok(document_id_of(&full_name, &path_hint, &name))
    }

    fn selection_bounds(document: &Object) -> Result<(u32, u32), Issue> {
        let window = document.object("ActiveWindow")?;
        let (start, end, _) = selection_window(&window)?;
        Ok((start, end))
    }

    /// The selection's offsets and its story type, read together from the same selection.
    fn selection_window(window: &Object) -> Result<(u32, u32, i32), Issue> {
        let selection = window.object("Selection")?;
        let story = selection.integer("StoryType")?;
        let range = selection.object("Range")?;
        let start = u32::try_from(range.integer("Start")?).unwrap_or(0);
        let end = u32::try_from(range.integer("End")?).unwrap_or(0);
        Ok((start, end, story))
    }

    /// Everything the gate needs, read in one pass: identity, story, span hash, selection and
    /// composition state. Called again after the undo record opens so the second gate sees the
    /// same facts freshly.
    fn observe(document: &Object, id: &str, edit: &WordEdit) -> Result<EditObservations, Issue> {
        let window = document.object("ActiveWindow")?;
        let (selection_start, selection_end, story) = selection_window(&window)?;
        let composing = ime_composing(&window);
        // An insert writes an empty span, so it hashes the slice it sits beside; a replacement
        // hashes exactly what it overwrites.
        let text = read_span(document, edit.check_start, edit.check_end)?;
        Ok(EditObservations {
            document_id: id.to_owned(),
            story,
            span_hash: span_hash(id, edit.check_start, edit.check_end, text, edit.continues),
            selection_start,
            selection_end,
            composing,
        })
    }

    /// Word positions count UTF-16 units, the same as the fallback end of a write whose range
    /// cannot be read back.
    fn write_units(text: &str) -> u32 {
        text.encode_utf16().count() as u32
    }

    /// Read the span from its start, bounded like the read: a long span is fetched up to the
    /// read bound and cut to the character cap, so verifying it never marshals a whole-document
    /// selection.
    fn read_span(document: &Object, start: u32, end: u32) -> Result<String, Issue> {
        let bound_end = start.saturating_add(READ_BOUND_UNITS).min(end);
        let range = document.call2_object("Range", start as i32, bound_end as i32)?;
        range.text_or_empty("Text")
    }

    fn foreground() -> isize {
        // SAFETY: the call reads the thread's foreground window handle.
        unsafe { GetForegroundWindow().0 as isize }
    }

    /// Whether the user is composing with an input method in Word, checked on the window that
    /// holds Word's keyboard focus. An IME service that cannot report a context has no
    /// composition to commit.
    fn ime_composing(window: &Object) -> bool {
        let Ok(raw) = window.integer("Hwnd") else {
            return false;
        };
        if raw == 0 {
            return false;
        }
        let word = HWND(raw as isize as *mut core::ffi::c_void);
        // SAFETY: the handle came from Word's own `Hwnd` property.
        let thread = unsafe { GetWindowThreadProcessId(word, None) };
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..GUITHREADINFO::default()
        };
        // SAFETY: `info.cbSize` is set and the thread id is the one the window reported.
        let focus = if thread != 0
            && unsafe { GetGUIThreadInfo(thread, &mut info) }.is_ok()
            && !info.hwndFocus.0.is_null()
        {
            info.hwndFocus
        } else {
            word
        };
        composing_at(focus) || (focus != word && composing_at(word))
    }

    fn composing_at(hwnd: HWND) -> bool {
        // SAFETY: `hwnd` is a live window handle; the context is released before returning.
        let context = unsafe { ImmGetContext(hwnd) };
        if context.0.is_null() {
            return false;
        }
        // SAFETY: a null buffer asks only for the length of the composition string.
        let length = unsafe { ImmGetCompositionStringW(context, GCS_COMPSTR, None, 0) };
        // SAFETY: the context came from `ImmGetContext` and is released exactly once.
        unsafe {
            let _ = ImmReleaseContext(hwnd, context);
        }
        length > 0
    }

    /// Ends the custom record on every path, including a refusal after it started and a failed
    /// write. `finish` reports whether Word accepted the end: a record that stays open may not
    /// be one undo step, so the round trip must not call `Document.Undo` against it.
    struct UndoRecordGuard {
        record: Option<Object>,
    }

    impl UndoRecordGuard {
        fn finish(&mut self) -> bool {
            match self.record.take() {
                Some(record) => record.call("EndCustomRecord").is_ok(),
                None => true,
            }
        }
    }

    impl Drop for UndoRecordGuard {
        fn drop(&mut self) {
            let _ = self.finish();
        }
    }

    fn check(deadline: Option<Instant>, cancel: &Cancel, operation: &str) -> Result<(), Issue> {
        dispatch::check_op(deadline, cancel, "Word", operation)
    }
}

#[cfg(windows)]
pub(crate) use binding::ComBackend;
