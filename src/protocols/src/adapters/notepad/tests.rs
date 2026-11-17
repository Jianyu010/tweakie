use super::*;
use driver::Platform;

#[derive(Default)]
struct FakeBackend {
    caret: Option<TextCaret>,
    error: Option<Issue>,
    requests: std::sync::Mutex<Vec<CaretRequest>>,
    calls: std::sync::atomic::AtomicUsize,
}

impl NotepadBackend for FakeBackend {
    fn caret(&self, request: &CaretRequest) -> Result<Option<TextCaret>, Issue> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.requests.lock().unwrap().push(*request);
        match (&self.error, &self.caret) {
            (Some(error), _) => Err(error.clone()),
            (None, Some(caret)) => Ok(Some(caret.clone())),
            (None, None) => Ok(None),
        }
    }
}

fn fake(caret: Option<TextCaret>, error: Option<Issue>) -> Arc<FakeBackend> {
    Arc::new(FakeBackend {
        caret,
        error,
        ..FakeBackend::default()
    })
}

fn context(id: &str) -> ReaderContext {
    ReaderContext {
        app: Some(crate::readers::ReaderApp {
            id: Some(id.into()),
            pid: Some(42),
            ..crate::readers::ReaderApp::default()
        }),
        platform: Platform::Windows,
        ..ReaderContext::default()
    }
}

fn state(provider: &NotepadPositionProvider, context: &ReaderContext) -> DocumentLiveState {
    provider
        .live_state(context, DocumentFormat::Text, None, &Cancel::default())
        .expect("the fake backend reads")
        .expect("a live state")
}

fn caret() -> TextCaret {
    TextCaret {
        line: Some(4),
        column: Some(7),
        line_text: Some("the current line".into()),
        truncated: false,
        unread: Vec::new(),
    }
}

#[test]
fn a_caret_yields_line_column_and_line_text() {
    let provider = NotepadPositionProvider::with_backend(fake(Some(caret()), None));
    let state = state(&provider, &context(r"C:\Windows\notepad.exe"));
    assert_eq!(state.position.line, Some(4));
    assert_eq!(state.position.column, Some(7));
    assert_eq!(
        state.position.line_text.as_deref(),
        Some("the current line")
    );
    assert_eq!(state.position.source.as_deref(), Some("uia"));
    assert!(!state.position.is_empty());
    assert!(state.notes.is_empty(), "{:?}", state.notes);
}

#[test]
fn the_backend_is_asked_for_the_context_pid_and_the_published_cap() {
    let backend = fake(Some(caret()), None);
    let provider = NotepadPositionProvider::with_backend(backend.clone());
    state(&provider, &context("notepad.exe"));
    let requests = backend.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].expected_pid, Some(42));
    assert_eq!(requests[0].max_line_chars, NOTEPAD_LINE_TEXT_CHARS as u32);
}

#[test]
fn a_truncated_line_is_a_downgraded_note() {
    let provider = NotepadPositionProvider::with_backend(fake(
        Some(TextCaret {
            line_text: Some("x".repeat(NOTEPAD_LINE_TEXT_CHARS)),
            truncated: true,
            ..caret()
        }),
        None,
    ));
    let state = state(&provider, &context("notepad.exe"));
    assert_eq!(
        state
            .position
            .line_text
            .as_deref()
            .map(|text| text.chars().count()),
        Some(NOTEPAD_LINE_TEXT_CHARS)
    );
    assert!(
        state.notes.iter().any(|note| {
            note.kind == IssueKind::Downgraded && note.message.contains("longer than 300")
        }),
        "{:?}",
        state.notes
    );
}

#[test]
fn a_backend_text_longer_than_the_cap_is_clipped_with_a_note() {
    let provider = NotepadPositionProvider::with_backend(fake(
        Some(TextCaret {
            line_text: Some("中".repeat(NOTEPAD_LINE_TEXT_CHARS + 20)),
            truncated: false,
            ..caret()
        }),
        None,
    ));
    let state = state(&provider, &context("notepad.exe"));
    assert_eq!(
        state
            .position
            .line_text
            .as_deref()
            .map(|text| text.chars().count()),
        Some(NOTEPAD_LINE_TEXT_CHARS)
    );
    assert!(
        state
            .notes
            .iter()
            .any(|note| note.message.contains("longer than 300")),
        "{:?}",
        state.notes
    );
}

#[test]
fn a_blank_line_has_no_line_text() {
    let provider = NotepadPositionProvider::with_backend(fake(
        Some(TextCaret {
            line_text: None,
            ..caret()
        }),
        None,
    ));
    let state = state(&provider, &context("notepad.exe"));
    assert_eq!(state.position.line_text, None);
    assert_eq!(state.position.line, Some(4));
    assert!(state.notes.is_empty(), "{:?}", state.notes);
}

#[test]
fn a_partial_caret_explains_each_missing_field() {
    let provider = NotepadPositionProvider::with_backend(fake(
        Some(TextCaret {
            line: None,
            column: None,
            line_text: None,
            truncated: false,
            unread: Vec::new(),
        }),
        None,
    ));
    let state = state(&provider, &context("notepad.exe"));
    assert!(state.position.is_empty());
    assert!(
        state
            .notes
            .iter()
            .any(|note| note.message.contains("line number"))
    );
    assert!(
        state
            .notes
            .iter()
            .any(|note| note.message.contains("column"))
    );
    // No field was reported as a provider failure, so the notes attribute the gaps to the read
    // bound.
    assert!(
        state
            .notes
            .iter()
            .all(|note| note.message.contains("exceeds"))
    );
}

#[test]
fn a_provider_failure_is_not_explained_as_a_size_limit() {
    let provider = NotepadPositionProvider::with_backend(fake(
        Some(TextCaret {
            unread: vec![CaretField::Line, CaretField::Column, CaretField::LineText],
            ..TextCaret::default()
        }),
        None,
    ));
    let state = state(&provider, &context("notepad.exe"));
    assert!(state.position.is_empty());
    for field in ["line number", "column", "line text"] {
        assert!(
            state.notes.iter().any(|note| {
                note.kind == IssueKind::Downgraded
                    && note.message.contains(field)
                    && note.message.contains("could not be read")
            }),
            "{field}: {:?}",
            state.notes
        );
    }
    assert!(
        !state
            .notes
            .iter()
            .any(|note| note.message.contains("exceeds"))
    );
}

#[test]
fn no_active_caret_is_unsupported_not_a_silent_empty_position() {
    let provider = NotepadPositionProvider::with_backend(fake(None, None));
    let state = state(&provider, &context("notepad.exe"));
    assert!(state.position.is_empty());
    assert_eq!(state.notes.len(), 1);
    assert_eq!(state.notes[0].kind, IssueKind::Unsupported);
    assert!(state.notes[0].message.contains("no active"));
}

#[test]
fn a_context_without_a_pid_runs_no_unbound_read() {
    let backend = fake(Some(caret()), None);
    let provider = NotepadPositionProvider::with_backend(backend.clone());
    let mut context = context("notepad.exe");
    context.app.as_mut().unwrap().pid = None;
    let state = state(&provider, &context);
    assert!(state.position.is_empty());
    assert_eq!(state.notes.len(), 1);
    assert_eq!(state.notes[0].kind, IssueKind::Unsupported);
    assert!(
        state.notes[0]
            .message
            .contains("process could not be identified")
    );
    assert_eq!(backend.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn a_backend_error_is_an_issue() {
    let provider = NotepadPositionProvider::with_backend(fake(
        None,
        Some(Issue::new(
            IssueKind::Failed,
            "the accessibility tree is busy",
        )),
    ));
    let issue = provider
        .live_state(
            &context("notepad.exe"),
            DocumentFormat::Text,
            None,
            &Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Failed);
    assert!(issue.message.contains("busy"));
}

#[test]
fn another_editor_is_not_claimed() {
    let backend = fake(Some(caret()), None);
    let provider = NotepadPositionProvider::with_backend(backend.clone());
    assert_eq!(
        provider.live_state(
            &context("notepad++.exe"),
            DocumentFormat::Text,
            None,
            &Cancel::default()
        ),
        Ok(None)
    );
    assert_eq!(
        provider.live_state(
            &context("chrome.exe"),
            DocumentFormat::Text,
            None,
            &Cancel::default()
        ),
        Ok(None)
    );
    assert_eq!(backend.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn only_plain_text_formats_are_claimed() {
    let provider = NotepadPositionProvider::with_backend(fake(Some(caret()), None));
    for format in [DocumentFormat::Text, DocumentFormat::Markdown] {
        assert!(
            provider
                .live_state(&context("notepad.exe"), format, None, &Cancel::default())
                .unwrap()
                .is_some()
        );
    }
    for format in [
        DocumentFormat::Docx,
        DocumentFormat::Xlsx,
        DocumentFormat::Pptx,
    ] {
        assert_eq!(
            provider.live_state(&context("notepad.exe"), format, None, &Cancel::default()),
            Ok(None)
        );
    }
}

#[test]
fn the_live_format_recognizes_notepad_executable_name_and_package() {
    let provider = NotepadPositionProvider::with_backend(fake(Some(caret()), None));
    assert_eq!(
        provider.live_format(&context(r"C:\Windows\System32\Notepad.exe")),
        Some(DocumentFormat::Text)
    );
    assert_eq!(
        provider.live_format(&context("Microsoft.WindowsNotepad_8wekyb3d8bbwe!App")),
        Some(DocumentFormat::Text)
    );
    let mut named = context("unreadable-id");
    named.app.as_mut().unwrap().name = Some("Notepad".into());
    assert_eq!(provider.live_format(&named), Some(DocumentFormat::Text));
    assert_eq!(provider.live_format(&context("chrome.exe")), None);
}

#[test]
fn a_spent_deadline_does_not_call_the_backend() {
    let backend = fake(Some(caret()), None);
    let provider = NotepadPositionProvider::with_backend(backend.clone());
    let issue = provider
        .live_state(
            &context("notepad.exe"),
            DocumentFormat::Text,
            Some(Instant::now()),
            &Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::OverBudget);
    assert_eq!(backend.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[test]
fn a_cancelled_read_does_not_call_the_backend() {
    let backend = fake(Some(caret()), None);
    let provider = NotepadPositionProvider::with_backend(backend.clone());
    let cancel = Cancel::default();
    cancel.cancel();
    let issue = provider
        .live_state(&context("notepad.exe"), DocumentFormat::Text, None, &cancel)
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Cancelled);
    assert_eq!(backend.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}
