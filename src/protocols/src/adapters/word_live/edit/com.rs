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
            if id != edit.document_id {
                return Ok(refused(WordEditReason::DocumentChanged));
            }
            let window = document.object("ActiveWindow")?;
            let (selection_start, selection_end) = selection_bounds(&document)?;
            let composing = ime_composing(&window);
            let text = read_span(&document, edit.start, edit.end)?;
            check(deadline, cancel, "edit")?;
            let observed = EditObservations {
                document_id: id.clone(),
                span_hash: span_hash(&id, edit.start, edit.end, text),
                selection_start,
                selection_end,
                composing,
            };
            if let Some(reason) = gate(&edit, &observed) {
                return Ok(refused(reason));
            }

            // One custom record groups the write. The gate is checked again after the record
            // starts, so an edit that landed between the first check and the record cannot be
            // overwritten.
            let undo_record = application.object("UndoRecord")?;
            undo_record.call_text("StartCustomRecord", "Tweakie edit")?;
            let mut record = UndoRecordGuard {
                record: Some(undo_record),
            };
            check(deadline, cancel, "edit")?;
            let text = read_span(&document, edit.start, edit.end)?;
            if span_hash(&id, edit.start, edit.end, text) != edit.expected_hash {
                return Ok(refused(WordEditReason::TargetChanged));
            }
            let focus_before = foreground();
            let target = document.call2_object("Range", edit.start as i32, edit.end as i32)?;
            target.put_text("Text", &edit.replacement)?;
            record.finish();
            let selection_after = selection_bounds(&document)?;
            // The written range moves with its text: its `End` is the end of the replacement.
            let end_after = u32::try_from(target.integer("End")?).unwrap_or(edit.end);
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
                    selection_start: selection_after.0,
                    selection_end: selection_after.1,
                },
            }))
        }

        fn undo(
            &self,
            undo: WordUndo,
            deadline: Option<Instant>,
            cancel: &Cancel,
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
            // step may belong to the user.
            let mut pre_state_verified = false;
            if let Some(applied_hash) = &undo.applied_hash {
                let text = read_span(&document, undo.start, undo.applied_end)?;
                if span_hash(&id, undo.start, undo.applied_end, text) != *applied_hash {
                    return Ok(WordUndoOutcome::Refused(WordEditRefusal::new(
                        WordEditReason::TargetChanged,
                    )));
                }
                pre_state_verified = true;
            }
            let focus_before = foreground();
            document.call("Undo")?;
            check(deadline, cancel, "undo")?;
            let text = read_span(&document, undo.start, undo.end)?;
            let hash = span_hash(&id, undo.start, undo.end, text);
            let selection = selection_bounds(&document)?;
            Ok(WordUndoOutcome::Undone(WordUndoReceipt {
                restored: hash == undo.expected_hash,
                pre_state_verified,
                hash,
                effects: WordEditEffects {
                    focus_changed: focus_before != foreground(),
                    selection_start: selection.0,
                    selection_end: selection.1,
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
        let range = window.object("Selection")?.object("Range")?;
        let start = u32::try_from(range.integer("Start")?).unwrap_or(0);
        let end = u32::try_from(range.integer("End")?).unwrap_or(0);
        Ok((start, end))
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
