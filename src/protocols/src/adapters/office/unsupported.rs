//! The non-Windows Office binding. macOS Office needs an AppleScript/accessibility adapter,
//! which is a separate surface from #234; until one exists a recognized Office app reports
//! `Unsupported` instead of pretending the COM channel is available.

use std::path::Path;
use std::time::Instant;

use common::Cancel;
use contracts::{Issue, IssueKind};

use super::super::content::{ExcelContentBackend, ExcelContentSnapshot, ExcelTarget};
use super::super::{OfficeApp, OfficeBackend, OfficeSnapshot};

pub(crate) struct ComBackend;

impl ExcelContentBackend for ComBackend {
    fn read(
        &self,
        _: ExcelTarget,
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
