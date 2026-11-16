//! The non-Windows WPS binding. macOS and Linux WPS are out of scope for #235; a recognized WPS
//! app reports `Unsupported` instead of pretending the COM channel is available.

use std::path::Path;
use std::time::Instant;

use common::Cancel;
use contracts::{Issue, IssueKind};

use super::super::{WpsApp, WpsBackend, WpsSnapshot};

pub(crate) struct ComBackend;

impl WpsBackend for ComBackend {
    fn snapshot(
        &self,
        app: WpsApp,
        _: Option<&Path>,
        _: Option<Instant>,
        _: &Cancel,
    ) -> Result<Option<WpsSnapshot>, Issue> {
        Err(Issue::new(
            IssueKind::Unsupported,
            format!(
                "{} live positions use COM on Windows; macOS and Linux WPS are not supported yet",
                app.label()
            ),
        ))
    }
}
