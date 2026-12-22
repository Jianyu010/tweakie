//! One workspace reader for `workspace.current` and `content.read` over the Office document
//! adapters (#532, #535).
//!
//! Word and Excel each own their live channels; this module picks the one that matches the
//! captured app and answers in the shared [`WorkspaceInfo`] or content shape, so the tool and
//! the live gate read through the same seam. A capture that neither channel claims (another
//! Office app or no Office app) is `NotWorkspace`; neither reader is touched, so it costs no COM
//! call.

use std::time::Instant;

use common::Cancel;
use contracts::{ContentTarget, EditOp, InsertPosition, Issue, IssueKind, WorkspaceInfo};

use super::office::{
    ExcelContentApply, ExcelContentEdit, ExcelContentRead, ExcelContentReader, ExcelEditor,
    ExcelTarget, ExcelWorkspaceRead, ExcelWorkspaceReader, OfficeApp, office_app,
};
use super::word_live::WordWorkspaceRead;
use super::word_live::WordWorkspaceReader;
use super::word_live::content::{
    WordContentApply, WordContentEdit, WordContentRead, WordContentReader, WordTarget,
};
use super::word_live::edit::WordEditor;
use super::wps::{WpsApp, wps_app};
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

/// What one content read found, kept in the channel that served it.
#[derive(Debug, Clone, PartialEq)]
pub enum OfficeContentRead {
    Word(WordContentRead),
    Excel(ExcelContentRead),
    /// WPS Writer through the Word-compatible read-only channel.
    Wps(WordContentRead),
    NotWorkspace,
}

/// One content edit for whichever channel the captured app uses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfficeContentEdit {
    pub reference: String,
    pub op: EditOp,
    pub value: String,
    /// Where an insert lands relative to the slice. Excel has no insert and refuses it, so the
    /// field is passed through only to the Word channel.
    pub position: InsertPosition,
    /// Whether the user's own action authorized this write. Excel may then bring its window
    /// forward to type the value; Word's write does not need the foreground.
    pub user_initiated: bool,
}

/// What one apply found, kept in the channel that served it.
#[derive(Debug, Clone, PartialEq)]
pub enum OfficeContentApply {
    Word(WordContentApply),
    Excel(ExcelContentApply),
    NotWorkspace,
}

/// Reads a bounded page through the Word or Excel content channel.
pub struct OfficeContentReader {
    word: WordContentReader,
    excel: ExcelContentReader,
    wps: WordContentReader,
}

impl OfficeContentReader {
    pub fn new() -> Self {
        Self {
            word: WordContentReader::new(),
            excel: ExcelContentReader::new(),
            wps: WordContentReader::wps_writer(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_readers(word: WordContentReader, excel: ExcelContentReader) -> Self {
        Self {
            word,
            excel,
            wps: WordContentReader::wps_writer(),
        }
    }

    /// Whether this reader serves the captured app, so its answer is authoritative and the
    /// generic live-text channel must not run behind it. Word, Excel and WPS Writer.
    pub fn applies(context: &ReaderContext) -> bool {
        matches!(
            office_app(context),
            Some(OfficeApp::Word | OfficeApp::Excel)
        ) || matches!(wps_app(context), Some(WpsApp::Writer))
    }

    /// Whether `content.edit` may write through this app. Only Word and Excel; WPS Writer and
    /// the generic live-text channel are read-only.
    pub fn writable(context: &ReaderContext) -> bool {
        matches!(
            office_app(context),
            Some(OfficeApp::Word | OfficeApp::Excel)
        )
    }

    /// Whether the channel types into its window and so needs it in the foreground at write
    /// time. Excel types cell values; Word writes through a detached `Range` and does not.
    pub fn needs_foreground(context: &ReaderContext) -> bool {
        matches!(office_app(context), Some(OfficeApp::Excel))
    }

    fn word_edit(edit: &OfficeContentEdit) -> WordContentEdit {
        WordContentEdit {
            reference: edit.reference.clone(),
            op: edit.op,
            value: edit.value.clone(),
            position: edit.position,
        }
    }

    fn excel_edit(edit: &OfficeContentEdit) -> ExcelContentEdit {
        ExcelContentEdit {
            reference: edit.reference.clone(),
            op: edit.op,
            value: edit.value.clone(),
            user_initiated: edit.user_initiated,
        }
    }

    fn word_target(target: Option<ContentTarget>) -> Result<Option<WordTarget>, Issue> {
        match target {
            Some(ContentTarget::Selection) => Ok(Some(WordTarget::Selection)),
            Some(ContentTarget::Paragraph) => Ok(Some(WordTarget::Paragraph)),
            Some(ContentTarget::Page) => Ok(Some(WordTarget::Page)),
            Some(ContentTarget::Region) => Err(Issue::new(
                IssueKind::Unsupported,
                "this channel has no used-region target; read the selection, its paragraph or \
                 the page",
            )),
            Some(ContentTarget::Range) => Err(Issue::new(
                IssueKind::Unsupported,
                "this channel has no range target; read the selection, its paragraph or the page",
            )),
            None => Ok(None),
        }
    }

    /// Reads one bounded page from the captured app's channel. A target the channel does not
    /// serve is refused with its reason; a capture with no content channel costs no COM call.
    /// `range` names a rectangle in A1 notation with the range target.
    #[allow(clippy::too_many_arguments)]
    pub fn read(
        &self,
        context: &ReaderContext,
        target: Option<ContentTarget>,
        range: Option<&str>,
        reference: Option<&str>,
        cursor: Option<&str>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<OfficeContentRead, Issue> {
        self.read_with(
            context, target, range, reference, cursor, deadline, cancel, true,
        )
    }

    /// [`Self::read`] for an internal validation read (building a proposal diff): it must not
    /// refresh the refs or hashes a model-facing read issued.
    #[allow(clippy::too_many_arguments)]
    pub fn read_validation(
        &self,
        context: &ReaderContext,
        target: Option<ContentTarget>,
        range: Option<&str>,
        reference: Option<&str>,
        cursor: Option<&str>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<OfficeContentRead, Issue> {
        self.read_with(
            context, target, range, reference, cursor, deadline, cancel, false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn read_with(
        &self,
        context: &ReaderContext,
        target: Option<ContentTarget>,
        range: Option<&str>,
        reference: Option<&str>,
        cursor: Option<&str>,
        deadline: Option<Instant>,
        cancel: &Cancel,
        remember: bool,
    ) -> Result<OfficeContentRead, Issue> {
        match office_app(context) {
            Some(OfficeApp::Word) => {
                let target = Self::word_target(target)?;
                let read = if remember {
                    self.word
                        .read(context, target, reference, cursor, deadline, cancel)
                } else {
                    self.word
                        .read_validation(context, target, reference, cursor, deadline, cancel)
                };
                read.map(OfficeContentRead::Word)
            }
            Some(OfficeApp::Excel) => {
                let target = match target {
                    Some(ContentTarget::Selection) => Some(ExcelTarget::Selection),
                    Some(ContentTarget::Region) => Some(ExcelTarget::Region),
                    Some(ContentTarget::Range) => Some(ExcelTarget::Range),
                    Some(ContentTarget::Paragraph | ContentTarget::Page) => {
                        return Err(Issue::new(
                            IssueKind::Unsupported,
                            "Excel reads the selection, the used region or a range such as \
                             C1:D5; read one of them",
                        ));
                    }
                    None => None,
                };
                let read = if remember {
                    self.excel
                        .read(context, target, range, reference, cursor, deadline, cancel)
                } else {
                    self.excel.read_validation(
                        context, target, range, reference, cursor, deadline, cancel,
                    )
                };
                read.map(OfficeContentRead::Excel)
            }
            Some(OfficeApp::PowerPoint) => Ok(OfficeContentRead::NotWorkspace),
            None if matches!(wps_app(context), Some(WpsApp::Writer)) => {
                let target = Self::word_target(target)?;
                let read = if remember {
                    self.wps
                        .read(context, target, reference, cursor, deadline, cancel)
                } else {
                    self.wps
                        .read_validation(context, target, reference, cursor, deadline, cancel)
                };
                read.map(OfficeContentRead::Wps)
            }
            None => Ok(OfficeContentRead::NotWorkspace),
        }
    }
}

impl OfficeContentReader {
    /// Read-only pre-flight for an apply: `Ok(None)` when the edit would write,
    /// `Ok(Some(outcome))` with the refusal otherwise. A doomed edit returns before Guard
    /// offers a card or spends an authorization.
    pub fn check(
        &self,
        context: &ReaderContext,
        edit: &OfficeContentEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<OfficeContentApply>, Issue> {
        match office_app(context) {
            Some(OfficeApp::Word) => self
                .word
                .check(context, &Self::word_edit(edit), deadline, cancel)
                .map(|found| found.map(OfficeContentApply::Word)),
            Some(OfficeApp::Excel) => self
                .excel
                .check(context, &Self::excel_edit(edit), deadline, cancel)
                .map(|found| found.map(OfficeContentApply::Excel)),
            Some(OfficeApp::PowerPoint) | None => Ok(Some(OfficeContentApply::NotWorkspace)),
        }
    }

    /// Applies one edit through the captured app's channel. The shared edit shape keeps the
    /// caller from choosing a channel; the context does, exactly as the read does.
    pub fn apply(
        &self,
        context: &ReaderContext,
        word_editor: &WordEditor,
        excel_editor: &ExcelEditor,
        edit: &OfficeContentEdit,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<OfficeContentApply, Issue> {
        match office_app(context) {
            Some(OfficeApp::Word) => self
                .word
                .apply(
                    context,
                    word_editor,
                    &Self::word_edit(edit),
                    deadline,
                    cancel,
                )
                .map(OfficeContentApply::Word),
            Some(OfficeApp::Excel) => self
                .excel
                .apply(
                    context,
                    excel_editor,
                    &Self::excel_edit(edit),
                    deadline,
                    cancel,
                )
                .map(OfficeContentApply::Excel),
            // WPS Writer and every other app are read-only through this channel; the caller
            // refuses before Guard, so this is only a second line.
            Some(OfficeApp::PowerPoint) | None => Ok(OfficeContentApply::NotWorkspace),
        }
    }
}

impl Default for OfficeContentReader {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use contracts::{ContentTarget, IssueKind, WorkspaceId};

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

    fn content_reader() -> OfficeContentReader {
        OfficeContentReader::with_readers(WordContentReader::new(), ExcelContentReader::new())
    }

    fn content_read(
        reader: &OfficeContentReader,
        id: &str,
        target: Option<ContentTarget>,
    ) -> Result<OfficeContentRead, Issue> {
        reader.read(
            &context(id),
            target,
            None,
            None,
            None,
            None,
            &Cancel::default(),
        )
    }

    #[test]
    fn a_word_capture_refuses_the_used_region() {
        let issue = content_read(
            &content_reader(),
            "winword.exe",
            Some(ContentTarget::Region),
        )
        .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Unsupported);
        assert!(issue.message.contains("used-region"));
    }

    #[test]
    fn an_excel_capture_refuses_word_only_targets() {
        for target in [ContentTarget::Paragraph, ContentTarget::Page] {
            let issue = content_read(&content_reader(), "excel.exe", Some(target)).unwrap_err();
            assert_eq!(issue.kind, IssueKind::Unsupported);
            assert!(issue.message.contains("used region"));
        }
    }

    #[test]
    fn an_excel_range_target_needs_a_range_and_a_word_capture_refuses_one() {
        let issue =
            content_read(&content_reader(), "excel.exe", Some(ContentTarget::Range)).unwrap_err();
        assert_eq!(issue.kind, IssueKind::Failed);
        assert!(issue.message.contains("needs a range"));
        let issue =
            content_read(&content_reader(), "winword.exe", Some(ContentTarget::Range)).unwrap_err();
        assert_eq!(issue.kind, IssueKind::Unsupported);
        assert!(issue.message.contains("range"));
    }

    #[test]
    fn an_app_without_a_content_channel_costs_no_read() {
        for app in ["powerpnt.exe", "notepad.exe"] {
            assert_eq!(
                content_read(&content_reader(), app, None).unwrap(),
                OfficeContentRead::NotWorkspace
            );
        }
    }

    #[test]
    fn only_word_excel_and_wps_writer_are_office_channels() {
        for (app, applies, writable) in [
            ("winword.exe", true, true),
            ("excel.exe", true, true),
            ("wps.exe", true, false),
            ("wpp.exe", false, false),
            ("notepad.exe", false, false),
        ] {
            assert_eq!(
                OfficeContentReader::applies(&context(app)),
                applies,
                "{app} applies"
            );
            assert_eq!(
                OfficeContentReader::writable(&context(app)),
                writable,
                "{app} writable"
            );
        }
    }

    #[test]
    fn a_wps_writer_target_maps_like_word_and_refuses_the_used_region() {
        // The WPS branch shares Word's target mapping. A refused target is answered before any
        // COM call, so no backend is needed here.
        assert!(
            OfficeContentReader::word_target(Some(ContentTarget::Page)).is_ok(),
            "the page target is supported"
        );
        assert!(
            OfficeContentReader::word_target(Some(ContentTarget::Paragraph)).is_ok(),
            "the paragraph target is supported"
        );
        let issue = OfficeContentReader::word_target(Some(ContentTarget::Region)).unwrap_err();
        assert_eq!(issue.kind, IssueKind::Unsupported);
        assert!(issue.message.contains("used-region"));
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
