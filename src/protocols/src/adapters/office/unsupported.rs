//! The non-Windows Office binding. macOS Office needs an AppleScript/accessibility adapter,
//! which is a separate surface from #234; until one exists a recognized Office app reports
//! `Unsupported` instead of pretending the COM channel is available.

use std::path::Path;
use std::time::Instant;

use common::Cancel;
use contracts::{Issue, IssueKind};

use crate::adapters::live::WritePermit;

use super::super::content::{ExcelContentBackend, ExcelContentSnapshot, ExcelTarget};
use super::super::excel_edit::{
    ExcelEdit, ExcelEditBackend, ExcelEditOutcome, ExcelFillRoundTrip, ExcelRangeFill,
    ExcelRangeFillOutcome, ExcelRegionFill, ExcelRoundTrip,
};
use super::super::{OfficeApp, OfficeBackend, OfficeSnapshot};

pub(crate) struct ComBackend;

impl ExcelContentBackend for ComBackend {
    fn read(
        &self,
        _: ExcelTarget,
        _: Option<(u32, u32, u32, u32)>,
        _: Option<(u32, u32)>,
        _: Option<Instant>,
        _: &Cancel,
    ) -> Result<Option<ExcelContentSnapshot>, Issue> {
        Err(Issue::new(
            IssueKind::Unsupported,
            "Excel content reads use COM on Windows; macOS needs a separate \
             AppleScript/accessibility adapter",
        ))
    }
}

impl ExcelEditBackend for ComBackend {
    fn apply(
        &self,
        _: ExcelEdit,
        _: Option<Instant>,
        _: &Cancel,
        _: WritePermit,
    ) -> Result<ExcelEditOutcome, Issue> {
        Err(edit_unsupported())
    }

    fn apply_and_undo(
        &self,
        _: ExcelEdit,
        _: Option<Instant>,
        _: &Cancel,
        _: WritePermit,
    ) -> Result<ExcelRoundTrip, Issue> {
        Err(edit_unsupported())
    }

    fn fill_and_undo(
        &self,
        _: ExcelRegionFill,
        _: Option<Instant>,
        _: &Cancel,
        _: WritePermit,
    ) -> Result<ExcelFillRoundTrip, Issue> {
        Err(edit_unsupported())
    }

    fn fill_range(
        &self,
        _: ExcelRangeFill,
        _: Option<Instant>,
        _: &Cancel,
        _: WritePermit,
    ) -> Result<ExcelRangeFillOutcome, Issue> {
        Err(edit_unsupported())
    }
}

/// Excel cell edits are typed through COM and native input on Windows only.
fn edit_unsupported() -> Issue {
    Issue::new(
        IssueKind::Unsupported,
        "Excel cell edits use COM on Windows; macOS needs a separate AppleScript/accessibility \
         adapter",
    )
}

impl OfficeBackend for ComBackend {
    fn snapshot(
        &self,
        app: OfficeApp,
        _: Option<&Path>,
        _: Option<Instant>,
        _: &Cancel,
    ) -> Result<Option<OfficeSnapshot>, Issue> {
        Err(Issue::new(
            IssueKind::Unsupported,
            format!(
                "{} live positions use COM on Windows; macOS needs a separate \
                 AppleScript/accessibility adapter",
                app.label()
            ),
        ))
    }
}
