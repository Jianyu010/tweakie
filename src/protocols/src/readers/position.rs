//! The live-position seam between the document reader and the per-app adapters (#233–#236).
//!
//! The interface lives apart from the document-family reader so an adapter (Office COM, WPS or
//! Notepad UIA) implements it without importing the reader that consumes it. A provider is
//! read-only by contract: it may inspect an already-running app, but it must not open, focus,
//! save or change a document, and it must observe the caller's deadline and cancellation.

use std::path::{Path, PathBuf};
use std::time::Instant;

use common::Cancel;
use contracts::Issue;

use crate::readers::context::ReaderContext;

/// The document formats the reader parses and an adapter may describe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentFormat {
    Text,
    Markdown,
    Docx,
    Xlsx,
    Pptx,
}

impl DocumentFormat {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "txt",
            Self::Markdown => "markdown",
            Self::Docx => "docx",
            Self::Xlsx => "xlsx",
            Self::Pptx => "pptx",
        }
    }

    pub(crate) fn from_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
            "txt" | "text" => Some(Self::Text),
            "md" | "markdown" | "mdown" | "mkd" => Some(Self::Markdown),
            "docx" => Some(Self::Docx),
            "xlsx" => Some(Self::Xlsx),
            "pptx" => Some(Self::Pptx),
            _ => None,
        }
    }

    pub(crate) const fn is_package(self) -> bool {
        matches!(self, Self::Docx | Self::Xlsx | Self::Pptx)
    }
}

/// A position the running editor reports. Every field is optional because the channel differs
/// by app: Word knows a page, Excel a sheet and selection, PowerPoint a slide, Notepad a caret
/// line/column.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocumentPosition {
    pub page: Option<u32>,
    /// The document's page count, when the app reports one (Word).
    pub pages: Option<u32>,
    pub sheet: Option<String>,
    /// The workbook's sheet count (Excel).
    pub sheets: Option<u32>,
    pub slide: Option<u32>,
    /// The presentation's slide count (PowerPoint).
    pub slides: Option<u32>,
    /// The caret's 1-based line, when the channel reports one (Notepad UIA).
    pub line: Option<u32>,
    /// The caret's 1-based column in characters (Notepad UIA).
    pub column: Option<u32>,
    /// A bounded window of the caret's current line, never the whole document (Notepad UIA).
    /// The adapter caps it; an empty line reports no text.
    pub line_text: Option<String>,
    /// The app's selection as metadata, never document text: a character range, a cell range,
    /// a shape/slide count.
    pub selection: Option<String>,
    /// The used cell range an app reports for the active sheet (Excel), such as `$A$1:$C$10`.
    pub used_range: Option<String>,
    /// The live channel that supplied the position (`com`, `uia`, …), when the provider knows.
    pub source: Option<String>,
}

impl DocumentPosition {
    /// Whether the provider supplied any position at all.
    pub fn is_empty(&self) -> bool {
        self.page.is_none()
            && self.pages.is_none()
            && self.sheet.is_none()
            && self.sheets.is_none()
            && self.slide.is_none()
            && self.slides.is_none()
            && self.line.is_none()
            && self.column.is_none()
            && self.line_text.is_none()
            && self.selection.is_none()
            && self.used_range.is_none()
    }
}

/// What a live adapter can report about an open document. `saved` is the opener's own dirty
/// flag: `Some(true)` means the file matches the buffer, `Some(false)` means unsaved changes,
/// `None` means the adapter cannot tell. This reader never turns that into `live` content.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocumentLiveState {
    pub position: DocumentPosition,
    pub saved: Option<bool>,
    /// Where `saved` came from, such as `office-com.Saved`; recorded in the report's dirty source.
    pub dirty_source: Option<String>,
    /// The opener's rooted file name, when it reports one. `None` also covers a provider that
    /// cannot name the file; [`Self::unsaved`] distinguishes that from a document with no saved
    /// copy.
    pub path: Option<PathBuf>,
    /// A web location the opener reports instead of a local path, such as a SharePoint/OneDrive
    /// document opened online. Such a document can be saved; it is not [`Self::unsaved`], but
    /// the reader cannot read its bytes without downloading it.
    pub url: Option<String>,
    /// The opener says the document has never been saved. Its display name is then the only
    /// locator; the reader never fabricates a path. `false` with no `path` means the provider
    /// did not report identity, not that the document is unsaved.
    pub unsaved: bool,
    /// The opener's display name for the document. For an unsaved document this is what the
    /// locator carries instead of a path.
    pub display_name: Option<String>,
    /// Non-fatal findings for the report: several open documents, unreadable selection
    /// metadata, and similar degradations. They never replace the state that was read.
    pub notes: Vec<Issue>,
}

/// A read-only live-position channel for an open document. Implementations are the Office COM
/// (#234), WPS (#235) and Notepad UIA (#236) adapters. They must not open, focus, save or
/// change a document, and must observe the caller's deadline and cancellation.
/// Several live channels behind one seam. Each provider claims the apps it recognizes; the set
/// asks them in order and returns the first state. A provider error is kept while later
/// providers still get their chance, so an unrelated adapter cannot turn another app's failure
/// into a successful empty read.
pub struct LivePositionProviders {
    providers: Vec<std::sync::Arc<dyn DocumentPositionProvider>>,
}

impl LivePositionProviders {
    pub fn new(providers: Vec<std::sync::Arc<dyn DocumentPositionProvider>>) -> Self {
        Self { providers }
    }
}

impl DocumentPositionProvider for LivePositionProviders {
    fn live_format(&self, context: &ReaderContext) -> Option<DocumentFormat> {
        self.providers
            .iter()
            .find_map(|provider| provider.live_format(context))
    }

    fn live_state(
        &self,
        context: &ReaderContext,
        format: DocumentFormat,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<DocumentLiveState>, Issue> {
        let mut first_error = None;
        for provider in &self.providers {
            match provider.live_state(context, format, deadline, cancel) {
                Ok(Some(state)) => return Ok(Some(state)),
                Ok(None) => {}
                Err(error)
                    if cancel.is_cancelled() || error.kind == contracts::IssueKind::OverBudget =>
                {
                    return Err(error);
                }
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(None),
        }
    }
}

pub trait DocumentPositionProvider: Send + Sync {
    /// The format of a live document the context cannot name, such as an unsaved one. This is a
    /// cheap check of the focused app, never a live call: the reader uses it only to decide
    /// whether asking [`Self::live_state`] is worthwhile.
    fn live_format(&self, _context: &ReaderContext) -> Option<DocumentFormat> {
        None
    }

    fn live_state(
        &self,
        context: &ReaderContext,
        format: DocumentFormat,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<DocumentLiveState>, Issue>;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use contracts::IssueKind;

    use super::*;

    struct Fixed {
        format: Option<DocumentFormat>,
        state: Option<DocumentLiveState>,
        error: Option<Issue>,
    }

    impl DocumentPositionProvider for Fixed {
        fn live_format(&self, _: &ReaderContext) -> Option<DocumentFormat> {
            self.format
        }

        fn live_state(
            &self,
            _: &ReaderContext,
            _: DocumentFormat,
            _: Option<Instant>,
            _: &Cancel,
        ) -> Result<Option<DocumentLiveState>, Issue> {
            match (&self.error, self.state.clone()) {
                (Some(error), _) => Err(error.clone()),
                (None, state) => Ok(state),
            }
        }
    }

    fn live(page: u32) -> DocumentLiveState {
        DocumentLiveState {
            position: DocumentPosition {
                page: Some(page),
                ..DocumentPosition::default()
            },
            ..DocumentLiveState::default()
        }
    }

    #[test]
    fn the_first_provider_with_a_state_wins() {
        let set = LivePositionProviders::new(vec![
            Arc::new(Fixed {
                format: None,
                state: None,
                error: None,
            }),
            Arc::new(Fixed {
                format: Some(DocumentFormat::Docx),
                state: Some(live(4)),
                error: None,
            }),
        ]);
        let context = ReaderContext::default();
        assert_eq!(set.live_format(&context), Some(DocumentFormat::Docx));
        assert_eq!(
            set.live_state(&context, DocumentFormat::Docx, None, &Cancel::default())
                .unwrap()
                .unwrap()
                .position
                .page,
            Some(4)
        );
    }

    #[test]
    fn one_provider_error_does_not_hide_another_apps_state() {
        let set = LivePositionProviders::new(vec![
            Arc::new(Fixed {
                format: Some(DocumentFormat::Docx),
                state: None,
                error: Some(Issue::new(IssueKind::Failed, "Office failed")),
            }),
            Arc::new(Fixed {
                format: Some(DocumentFormat::Xlsx),
                state: Some(live(2)),
                error: None,
            }),
        ]);
        let state = set
            .live_state(
                &ReaderContext::default(),
                DocumentFormat::Xlsx,
                None,
                &Cancel::default(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(state.position.page, Some(2));
    }

    #[test]
    fn the_first_error_is_reported_when_no_provider_has_a_state() {
        let set = LivePositionProviders::new(vec![Arc::new(Fixed {
            format: Some(DocumentFormat::Docx),
            state: None,
            error: Some(Issue::new(IssueKind::Failed, "the app is busy")),
        })]);
        let issue = set
            .live_state(
                &ReaderContext::default(),
                DocumentFormat::Docx,
                None,
                &Cancel::default(),
            )
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Failed);
        assert!(issue.message.contains("busy"));
    }

    #[test]
    fn a_selection_alone_is_a_position() {
        let position = DocumentPosition {
            selection: Some("range 4..12".into()),
            ..DocumentPosition::default()
        };
        assert!(!position.is_empty());
    }

    #[test]
    fn a_source_without_a_position_is_empty() {
        let position = DocumentPosition {
            source: Some("com".into()),
            ..DocumentPosition::default()
        };
        assert!(position.is_empty());
    }
}
