//! The non-Windows Word live-edit binding. macOS Word needs a separate
//! AppleScript/accessibility adapter; until one exists a recognized Word app reports
//! `Unsupported` instead of pretending a write channel exists.

use std::time::Instant;

use common::Cancel;
use contracts::{Issue, IssueKind};

use super::super::{WordEdit, WordEditBackend, WordEditOutcome, WordUndo, WordUndoOutcome};
use crate::adapters::live::WritePermit;

pub(crate) struct ComBackend;

impl WordEditBackend for ComBackend {
    fn apply(
        &self,
        _: WordEdit,
        _: Option<Instant>,
        _: &Cancel,
        _: WritePermit,
    ) -> Result<WordEditOutcome, Issue> {
        Err(Issue::new(
            IssueKind::Unsupported,
            "Word edits use COM on Windows; macOS needs a separate \
             AppleScript/accessibility adapter",
        ))
    }

    fn undo(
        &self,
        _: WordUndo,
        _: Option<Instant>,
        _: &Cancel,
        _: WritePermit,
    ) -> Result<WordUndoOutcome, Issue> {
        Err(Issue::new(
            IssueKind::Unsupported,
            "Word edits use COM on Windows; macOS needs a separate \
             AppleScript/accessibility adapter",
        ))
    }
}
