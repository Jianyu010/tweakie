//! The non-Windows Word live-selection binding. macOS Word needs a separate
//! AppleScript/accessibility adapter; until one exists a recognized Word app reports
//! `Unsupported` instead of pretending a channel exists.

use std::time::Instant;

use common::Cancel;
use contracts::{Issue, IssueKind};

use super::super::{
    WordSelectionBackend, WordSnapshot, WordWorkspaceBackend, WordWorkspaceSnapshot,
};

pub(crate) struct ComBackend;

impl WordSelectionBackend for ComBackend {
    fn read(&self, _: Option<Instant>, _: &Cancel) -> Result<Option<WordSnapshot>, Issue> {
        Err(Issue::new(
            IssueKind::Unsupported,
            "Word live selection reads use COM on Windows; macOS needs a separate \
             AppleScript/accessibility adapter",
        ))
    }
}

impl WordWorkspaceBackend for ComBackend {
    fn read(&self, _: Option<Instant>, _: &Cancel) -> Result<Option<WordWorkspaceSnapshot>, Issue> {
        Err(Issue::new(
            IssueKind::Unsupported,
            "Word workspace metadata uses COM on Windows; macOS needs a separate \
             AppleScript/accessibility adapter",
        ))
    }
}
