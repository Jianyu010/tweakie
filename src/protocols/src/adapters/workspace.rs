//! One workspace reader for `workspace.current` over the Office document adapters (#532).
//!
//! Word and Excel each own their live metadata channel; this module picks the one that matches
//! the captured app and answers in the shared [`WorkspaceInfo`] shape, so the tool and the live
//! gate read through the same seam. A capture that neither channel claims (another Office app
//! or no Office app) is `NotWorkspace`; neither reader is touched, so it costs no COM call.

use std::time::Instant;

use common::Cancel;
use contracts::{Issue, WorkspaceInfo};

use super::office::{ExcelWorkspaceRead, ExcelWorkspaceReader, OfficeApp, office_app};
use super::word_live::{WordWorkspaceRead, WordWorkspaceReader};
use crate::readers::ReaderContext;

/// What one workspace read found. An absent workspace or document is an ordinary answer; only
/// an unreadable app is an error. The metadata block is boxed so the common no-document answers
/// stay small.
#[derive(Debug, Clone, PartialEq)]
pub enum OfficeWorkspaceRead {
    /// An open document and the channel's non-fatal notes; a partial read carries both.
    Document {
        workspace: Box<WorkspaceInfo>,
        issues: Vec<Issue>,
    },
    NoDocument,
    NotWorkspace,
}

/// Reads the captured app's workspace metadata through the Word or Excel adapter.
pub struct OfficeWorkspaceReader {
    word: WordWorkspaceReader,
    excel: ExcelWorkspaceReader,
}

impl OfficeWorkspaceReader {
    pub fn new() -> Self {
        Self {
            word: WordWorkspaceReader::new(),
            excel: ExcelWorkspaceReader::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_readers(word: WordWorkspaceReader, excel: ExcelWorkspaceReader) -> Self {
        Self { word, excel }
    }

    /// Reads the open document's metadata. The captured app decides the channel: Word, Excel, or
    /// neither, which costs no COM call.
    pub fn read(
        &self,
        context: &ReaderContext,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<OfficeWorkspaceRead, Issue> {
        match office_app(context) {
            Some(OfficeApp::Word) => match self.word.read(context, deadline, cancel)? {
                WordWorkspaceRead::Document(workspace) => Ok(OfficeWorkspaceRead::Document {
                    workspace: Box::new(workspace.into()),
                    issues: Vec::new(),
                }),
                WordWorkspaceRead::NoDocument => Ok(OfficeWorkspaceRead::NoDocument),
                WordWorkspaceRead::NotWord => Ok(OfficeWorkspaceRead::NotWorkspace),
            },
            Some(OfficeApp::Excel) => match self.excel.read(context, deadline, cancel)? {
                ExcelWorkspaceRead::Workbook { workspace, issues } => {
                    Ok(OfficeWorkspaceRead::Document { workspace, issues })
                }
                ExcelWorkspaceRead::NoDocument => Ok(OfficeWorkspaceRead::NoDocument),
                ExcelWorkspaceRead::NotExcel => Ok(OfficeWorkspaceRead::NotWorkspace),
            },
            Some(OfficeApp::PowerPoint) | None => Ok(OfficeWorkspaceRead::NotWorkspace),
        }
    }
}

impl Default for OfficeWorkspaceReader {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use contracts::{IssueKind, WorkspaceId};

    use super::*;
    use crate::adapters::office::{OfficeBackend, OfficeSnapshot};
    use crate::adapters::word_live::{WordWorkspaceBackend, WordWorkspaceSnapshot};
    use crate::readers::ReaderApp;

    struct FakeWordWorkspace {
        snapshot: Option<WordWorkspaceSnapshot>,
        fail: bool,
        calls: AtomicUsize,
    }

    impl FakeWordWorkspace {
        fn new(snapshot: Option<WordWorkspaceSnapshot>, fail: bool) -> Arc<Self> {
            Arc::new(Self {
                snapshot,
                fail,
                calls: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl WordWorkspaceBackend for FakeWordWorkspace {
        fn read(
            &self,
            _: Option<Instant>,
            _: &Cancel,
        ) -> Result<Option<WordWorkspaceSnapshot>, Issue> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err(Issue::new(IssueKind::Failed, "Word is busy"));
            }
            Ok(self.snapshot.clone())
        }
    }

    struct FakeExcel {
        snapshot: Option<OfficeSnapshot>,
        fail: bool,
        calls: AtomicUsize,
    }

    impl FakeExcel {
        fn new(snapshot: Option<OfficeSnapshot>, fail: bool) -> Arc<Self> {
            Arc::new(Self {
                snapshot,
                fail,
                calls: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl OfficeBackend for FakeExcel {
        fn snapshot(
            &self,
            _: OfficeApp,
            _: Option<&Path>,
            _: Option<Instant>,
            _: &Cancel,
        ) -> Result<Option<OfficeSnapshot>, Issue> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err(Issue::new(IssueKind::Failed, "Excel is busy"));
            }
            Ok(self.snapshot.clone())
        }
    }

    fn word_snapshot() -> WordWorkspaceSnapshot {
        WordWorkspaceSnapshot {
            full_name: r"C:\docs\report.docx".into(),
            path_hint: r"C:\docs".into(),
            name: "report.docx".into(),
            saved: Some(true),
            start: 120,
            end: 125,
            story: 1,
            protected: false,
            read_only: false,
        }
    }

    fn excel_snapshot() -> OfficeSnapshot {
        OfficeSnapshot {
            full_name: r"C:\docs\book.xlsx".into(),
            name: "book.xlsx".into(),
            saved: Some(true),
            sheet: Some("Sheet1".into()),
            sheets: Some(2),
            selection_address: Some("$B$2:$D$8".into()),
            used_range: Some("$A$1:$F$120".into()),
            read_only: Some(false),
            ..OfficeSnapshot::default()
        }
    }

    fn context(id: &str) -> ReaderContext {
        ReaderContext {
            app: Some(ReaderApp {
                id: Some(id.into()),
                ..ReaderApp::default()
            }),
            ..ReaderContext::default()
        }
    }

    fn workspace_reader(
        word: Option<WordWorkspaceSnapshot>,
        excel: Option<OfficeSnapshot>,
    ) -> (
        OfficeWorkspaceReader,
        Arc<FakeWordWorkspace>,
        Arc<FakeExcel>,
    ) {
        let word_backend = FakeWordWorkspace::new(word, false);
        let excel_backend = FakeExcel::new(excel, false);
        let reader = OfficeWorkspaceReader::with_readers(
            WordWorkspaceReader::with_backend(word_backend.clone()),
            ExcelWorkspaceReader::with_backend(excel_backend.clone()),
        );
        (reader, word_backend, excel_backend)
    }

    fn read(reader: &OfficeWorkspaceReader, id: &str) -> Result<OfficeWorkspaceRead, Issue> {
        reader.read(&context(id), None, &Cancel::default())
    }

    #[test]
    fn a_word_capture_answers_from_the_word_channel_only() {
        let (reader, word, excel) = workspace_reader(Some(word_snapshot()), Some(excel_snapshot()));
        let OfficeWorkspaceRead::Document {
            workspace: info, ..
        } = read(&reader, "winword.exe").unwrap()
        else {
            panic!("an open Word document answers a workspace");
        };
        assert_eq!(info.workspace_id, WorkspaceId("word".into()));
        assert_eq!(word.calls(), 1);
        assert_eq!(excel.calls(), 0);
    }

    #[test]
    fn an_excel_capture_answers_from_the_excel_channel_only() {
        let (reader, word, excel) = workspace_reader(Some(word_snapshot()), Some(excel_snapshot()));
        let OfficeWorkspaceRead::Document {
            workspace: info, ..
        } = read(&reader, "excel.exe").unwrap()
        else {
            panic!("an open workbook answers a workspace");
        };
        assert_eq!(info.workspace_id, WorkspaceId("excel".into()));
        assert_eq!(info.location.as_deref(), Some("Sheet1"));
        assert_eq!(info.selection_address.as_deref(), Some("$B$2:$D$8"));
        assert_eq!(word.calls(), 0);
        assert_eq!(excel.calls(), 1);
    }

    #[test]
    fn an_excel_channel_note_reaches_the_dispatched_answer() {
        let note = Issue::new(IssueKind::Downgraded, "the selection was not read");
        let mut snapshot = excel_snapshot();
        snapshot.notes = vec![note.clone()];
        let (reader, _, _) = workspace_reader(Some(word_snapshot()), Some(snapshot));
        let OfficeWorkspaceRead::Document { issues, .. } = read(&reader, "excel.exe").unwrap()
        else {
            panic!("an open workbook answers a workspace");
        };
        assert_eq!(issues, vec![note]);
    }

    #[test]
    fn no_open_document_answers_from_the_selected_channel_only() {
        let (reader, word, excel) = workspace_reader(None, Some(excel_snapshot()));
        assert_eq!(
            read(&reader, "winword.exe").unwrap(),
            OfficeWorkspaceRead::NoDocument
        );
        assert_eq!(word.calls(), 1);
        assert_eq!(excel.calls(), 0);

        let (reader, word, excel) = workspace_reader(Some(word_snapshot()), None);
        assert_eq!(
            read(&reader, "excel.exe").unwrap(),
            OfficeWorkspaceRead::NoDocument
        );
        assert_eq!(word.calls(), 0);
        assert_eq!(excel.calls(), 1);
    }

    #[test]
    fn an_app_without_a_workspace_channel_costs_no_read() {
        let (reader, word, excel) = workspace_reader(Some(word_snapshot()), Some(excel_snapshot()));
        for app in ["powerpnt.exe", "notepad.exe", "wps.exe"] {
            assert_eq!(
                read(&reader, app).unwrap(),
                OfficeWorkspaceRead::NotWorkspace
            );
        }
        assert_eq!(word.calls(), 0);
        assert_eq!(excel.calls(), 0);
    }

    #[test]
    fn an_unreadable_channel_error_reaches_the_caller() {
        let word_backend = FakeWordWorkspace::new(Some(word_snapshot()), true);
        let reader = OfficeWorkspaceReader::with_readers(
            WordWorkspaceReader::with_backend(word_backend),
            ExcelWorkspaceReader::with_backend(FakeExcel::new(None, false)),
        );
        let issue = read(&reader, "winword.exe").unwrap_err();
        assert_eq!(issue.kind, IssueKind::Failed);
        assert!(issue.message.contains("busy"));
    }
}
