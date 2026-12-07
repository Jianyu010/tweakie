//! The Windows COM binding for the Word live-selection read.
//!
//! `GetActiveObject` attaches only to an already-running Word: there is no `CoCreateInstance`
//! path, so a closed Word is never started. Every call reads a property or calls a method on a
//! detached `Range` copy; `DISPATCH_PROPERTYPUT` is never used and Open/Save/Close/Activate are
//! never called, so the selection is not moved and the document is not changed.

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
    use windows::core::GUID;

    use crate::adapters::dispatch::{self, Session};

    use super::super::{READ_BOUND_UNITS, WordSelectionBackend, WordSnapshot};

    /// The Word application's CLSID.
    const WORD_CLSID: GUID = GUID::from_u128(0x000209FF_0000_0000_C000_000000000046);

    pub(crate) struct ComBackend;

    impl WordSelectionBackend for ComBackend {
        fn read(
            &self,
            deadline: Option<Instant>,
            cancel: &Cancel,
        ) -> Result<Option<WordSnapshot>, Issue> {
            let _session = Session::enter("Word")?;
            let Some(application) = dispatch::attach_clsid(&WORD_CLSID, "Word")? else {
                return Ok(None);
            };
            check(deadline, cancel)?;
            let documents = application.object("Documents")?;
            if documents.integer("Count")? <= 0 {
                return Ok(None);
            }
            // `Documents.Count` already said a document exists, so a failure here is a read
            // failure (Word busy, RPC failure), not the normal "no document" answer. Only the
            // count decides `Ok(None)`.
            let document = application.object("ActiveDocument").map_err(|error| {
                Issue::new(
                    IssueKind::Failed,
                    format!(
                        "Word has a document open but its active document could not be read: {}",
                        error.message
                    ),
                )
            })?;
            check(deadline, cancel)?;
            // Identity property reads are not defaulted: an empty identity after a successful
            // read is reported, so a saved document is never misidentified as an unsaved one.
            let full_name = document.text_or_empty("FullName")?;
            let path_hint = document.text_or_empty("Path")?;
            let name = document.text("Name")?;
            if full_name.trim().is_empty() && name.trim().is_empty() {
                return Err(Issue::new(
                    IssueKind::Failed,
                    "Word has a document open but reported no identity for it",
                ));
            }
            // `Saved` is a hint; an unreadable flag stays unknown rather than failing the read.
            let saved = document.boolean("Saved").ok();
            // Read through the resolved document's own active window, never
            // `Application.Selection`: the pair stays one document even if another window
            // becomes active mid-read. Reading it never activates or moves anything.
            let window = document.object("ActiveWindow")?;
            let selection = window.object("Selection")?;
            let range = selection.object("Range")?;
            let start = range.integer("Start")?;
            let end = range.integer("End")?;
            check(deadline, cancel)?;
            // A selection longer than the read bound is fetched as a bounded subrange instead of
            // marshaling the whole range across processes. The bound counts UTF-16 position
            // units and holds more than the character cap even when every character is a
            // surrogate pair, so a cut never lands inside one. `End` still reports the full
            // length to the caller. The subrange is a detached copy of the selection's own range
            // moved with `SetRange`: the offsets are relative to the selection's story, and
            // `Document.Range` would address the main text story instead (a header or text box
            // selection would read body text).
            let text = if end.saturating_sub(start) > READ_BOUND_UNITS as i32 {
                let bound_end = start.saturating_add(READ_BOUND_UNITS as i32).min(end);
                let sub_range = range.object("Duplicate")?;
                sub_range.call2("SetRange", start, bound_end)?;
                sub_range.text_or_empty("Text")?
            } else {
                range.text_or_empty("Text")?
            };
            Ok(Some(WordSnapshot {
                full_name,
                path_hint,
                name,
                saved,
                start: u32::try_from(start).unwrap_or(0),
                end: u32::try_from(end).unwrap_or(0),
                text,
            }))
        }
    }

    fn check(deadline: Option<Instant>, cancel: &Cancel) -> Result<(), Issue> {
        dispatch::check(deadline, cancel, "Word")
    }
}

#[cfg(windows)]
pub(crate) use binding::ComBackend;
