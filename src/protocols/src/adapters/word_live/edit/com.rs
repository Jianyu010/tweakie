//! The Windows COM binding for the Word live edit channel.
//!
//! `GetActiveObject` attaches only to an already-running Word: there is no `CoCreateInstance`
//! path, so a closed Word is never started. The only write is `Range.Text` on a detached range
//! obtained from `Document.Range(start, end)`, wrapped in one `UndoRecord` so a single
//! `Document.Undo` takes it back. Open, Save, Close and Activate are never called, and the
//! live selection is read to prove the user has not moved it, never to move it.

#[cfg(not(windows))]
#[path = "unsupported.rs"]
mod unsupported;
#[cfg(not(windows))]
pub(crate) use unsupported::ComBackend;

#[cfg(windows)]
mod binding {
    use std::time::Instant;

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
        WordEditReason, WordEditReceipt, WordEditRefusal, WordUndo, WordUndoOutcome,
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
            let Some(application) = dispatch::attach_clsid(&WORD_CLSID, "Word")? else {
                return Ok(refused(WordEditReason::NoDocument));
            };
            check(deadline, cancel, "edit")?;
            let documents = application.object("Documents")?;
            if documents.integer("Count")? <= 0 {
                return Ok(refused(WordEditReason::NoDocument));
            }
            let document = active_document(&application)?;
            check(deadline, cancel, "edit")?;
            let id = document_identity(&document)?;
            let observed = observe(&document, &id, &edit)?;
            if let Some(reason) = gate(&edit, &observed) {
                return Ok(refused(reason));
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
            let document = active_document(&application)?;
            let id = document_identity(&document)?;
            let observed = observe(&document, &id, &edit)?;
            if let Some(reason) = gate(&edit, &observed) {
                return Ok(refused(reason));
            }
            // Ask to write as late as possible: only the foreground read and the range creation
            // remain between the granted permit and `Range.Text`.
            if !permit.begin() {
                return Err(Issue::new(
                    IssueKind::Cancelled,
                    "the Word edit was not started because its caller stopped waiting",
                ));
            }
            let focus_before = foreground();
            let target = document.call2_object("Range", edit.start as i32, edit.end as i32)?;
            target.put_text("Text", &edit.replacement)?;
            record.finish();

            // The write is done. Every observation below is best effort: an unreadable receipt
            // must not become an error the caller retries, because that would write twice.
            // The written range moves with its text: its `End` is the end of the replacement.
            let end_after = target
                .integer("End")
                .ok()
                .and_then(|value| u32::try_from(value).ok())
                .unwrap_or_else(|| edit.start.saturating_add(write_units(&edit.replacement)));
            let selection_after = selection_bounds(&document).ok();
            let hash = read_span(&document, edit.start, end_after)
                .ok()
                .map(|text| span_hash(&id, edit.start, end_after, text));
            Ok(WordEditOutcome::Applied(WordEditReceipt {
                document_id: id,
                start: edit.start,
                end: end_after,
                hash,
                effects: WordEditEffects {
                    focus_changed: focus_before != foreground(),
                    selection_known: selection_after.is_some(),
                    selection_start: selection_after.map_or(edit.start, |(start, _)| start),
                    selection_end: selection_after.map_or(edit.end, |(_, end)| end),
                },
            }))
        }

        fn undo(
            &self,
            undo: WordUndo,
            deadline: Option<Instant>,
            cancel: &Cancel,
            permit: WritePermit,
        ) -> Result<WordUndoOutcome, Issue> {
            let _session = Session::enter("Word")?;
            let Some(application) = dispatch::attach_clsid(&WORD_CLSID, "Word")? else {
                return Ok(WordUndoOutcome::Refused(WordEditRefusal::new(
                    WordEditReason::NoDocument,
                )));
            };
            check(deadline, cancel, "undo")?;
            let documents = application.object("Documents")?;
            if documents.integer("Count")? <= 0 {
                return Ok(WordUndoOutcome::Refused(WordEditRefusal::new(
                    WordEditReason::NoDocument,
                )));
            }
            let document = active_document(&application)?;
            check(deadline, cancel, "undo")?;
            let id = document_identity(&document)?;
            if id != undo.document_id {
                return Ok(WordUndoOutcome::Refused(WordEditRefusal::new(
                    WordEditReason::DocumentChanged,
                )));
            }
            // Only undo when the span still holds what the edit wrote; otherwise the next undo
            // step may belong to the user. Without that proof, never run the undo at all.
            let Some(applied_hash) = &undo.applied_hash else {
                return Ok(WordUndoOutcome::Refused(WordEditRefusal::new(
                    WordEditReason::UnverifiedUndo,
                )));
            };
            let text = read_span(&document, undo.start, undo.applied_end)?;
            if span_hash(&id, undo.start, undo.applied_end, text) != *applied_hash {
                return Ok(WordUndoOutcome::Refused(WordEditRefusal::new(
                    WordEditReason::TargetChanged,
                )));
            }
            check(deadline, cancel, "undo")?;
            if !permit.begin() {
                return Err(Issue::new(
                    IssueKind::Cancelled,
                    "the Word undo was not started because its caller stopped waiting",
                ));
            }
            let focus_before = foreground();
            document.call("Undo")?;
            // The undo has run. Reads below only report; a failure leaves `hash` empty and
            // `restored` false, which is an honest unverified outcome rather than an error that
            // invites a second undo.
            let hash = read_span(&document, undo.start, undo.end)
                .ok()
                .map(|text| span_hash(&id, undo.start, undo.end, text));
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
        let text = read_span(document, edit.start, edit.end)?;
        Ok(EditObservations {
            document_id: id.to_owned(),
            story,
            span_hash: span_hash(id, edit.start, edit.end, text),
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
    /// write. A failed `EndCustomRecord` leaves the record open, but the write is still one undo
    /// step; there is nothing to roll back.
    struct UndoRecordGuard {
        record: Option<Object>,
    }

    impl UndoRecordGuard {
        fn finish(&mut self) {
            if let Some(record) = self.record.take() {
                let _ = record.call("EndCustomRecord");
            }
        }
    }

    impl Drop for UndoRecordGuard {
        fn drop(&mut self) {
            self.finish();
        }
    }

    fn check(deadline: Option<Instant>, cancel: &Cancel, operation: &str) -> Result<(), Issue> {
        dispatch::check_op(deadline, cancel, "Word", operation)
    }
}

#[cfg(windows)]
pub(crate) use binding::ComBackend;
