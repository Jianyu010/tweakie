//! The Windows COM binding for the Word live-selection read (W0.0).
//!
//! `GetActiveObject` attaches only to an already-running Word: there is no `CoCreateInstance`
//! path, so a closed Word is never started. Every call is a property get; `DISPATCH_PROPERTYPUT`
//! is never used and Open/Save/Close/Activate are never called, so the selection is not moved
//! and the document is not changed.

#[cfg(not(windows))]
#[path = "unsupported.rs"]
mod unsupported;
#[cfg(not(windows))]
pub(crate) use unsupported::ComBackend;

#[cfg(windows)]
mod binding {
    use std::time::Instant;

    use common::Cancel;
    use contracts::Issue;
    use windows::core::GUID;

    use crate::adapters::dispatch::{self, Session};

    use super::super::{WordSelectionBackend, WordSnapshot};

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
            // A running Word with a document but no active one has no selection to read.
            let Ok(document) = application.object("ActiveDocument") else {
                return Ok(None);
            };
            check(deadline, cancel)?;
            let full_name = document.text("FullName").unwrap_or_default();
            let path_hint = document.text("Path").unwrap_or_default();
            let name = document.text("Name").unwrap_or_default();
            if full_name.trim().is_empty() && name.trim().is_empty() {
                return Ok(None);
            }
            let saved = document.boolean("Saved").ok();
            // `Application.Selection` belongs to the active document's window, the document read
            // above. Reading it never activates or moves anything.
            let selection = application.object("Selection")?;
            let range = selection.object("Range")?;
            let start = range.integer("Start")?;
            let end = range.integer("End")?;
            check(deadline, cancel)?;
            let text = range.text_or_empty("Text")?;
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
