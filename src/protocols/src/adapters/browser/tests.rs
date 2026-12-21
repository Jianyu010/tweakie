use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::Cancel;
use contracts::{ContentKind, ContentSource, IssueKind};
use driver::{DocumentText, DocumentTextMode, DocumentTextRequest};

use super::*;
use crate::readers::{LiveHandle, ReaderApp};

struct FakeBackend {
    text: Mutex<DocumentText>,
    calls: AtomicUsize,
}

impl FakeBackend {
    fn new(text: DocumentText) -> Arc<Self> {
        Arc::new(Self {
            text: Mutex::new(text),
            calls: AtomicUsize::new(0),
        })
    }

    fn set(&self, text: DocumentText) {
        *self.text.lock().unwrap() = text;
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl DocumentTextBackend for FakeBackend {
    fn read(&self, _request: &DocumentTextRequest) -> Result<Option<DocumentText>, Issue> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(Some(self.text.lock().unwrap().clone()))
    }
}

fn text(selection: Option<&str>, document: &str) -> DocumentText {
    DocumentText {
        mode: DocumentTextMode::Text,
        selection: selection.map(str::to_owned),
        selection_truncated: false,
        document: Some(document.to_owned()),
        document_truncated: false,
        document_from_end: false,
    }
}

fn chrome() -> ReaderContext {
    ReaderContext {
        app: Some(ReaderApp {
            id: Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe".into()),
            name: Some("Google Chrome".into()),
            pid: Some(41),
            window_title: Some("Notes - Google Chrome".into()),
        }),
        url: Some("https://docs.example.com/team/private?token=abc#part".into()),
        live: Some(LiveHandle {
            app_id: Some("chrome.exe".into()),
            pid: 41,
            window: Some(driver::WindowId(9)),
            process_started_at: Some(7),
        }),
        platform: Platform::Windows,
        ..ReaderContext::default()
    }
}

fn edge() -> ReaderContext {
    ReaderContext {
        app: Some(ReaderApp {
            id: Some(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe".into()),
            name: Some("Microsoft Edge".into()),
            pid: Some(42),
            window_title: None,
        }),
        live: Some(LiveHandle {
            app_id: Some("msedge.exe".into()),
            pid: 42,
            window: None,
            process_started_at: None,
        }),
        platform: Platform::Windows,
        ..ReaderContext::default()
    }
}

fn reader(text: DocumentText) -> (LiveTextContentReader, Arc<FakeBackend>) {
    let backend = FakeBackend::new(text);
    (
        LiveTextContentReader::with_backend(Arc::clone(&backend) as Arc<dyn DocumentTextBackend>),
        backend,
    )
}

fn slice(read: LiveTextRead) -> LiveTextSlice {
    match read {
        LiveTextRead::Slice(slice) => *slice,
        other => panic!("expected a slice, got {other:?}"),
    }
}

#[test]
fn chrome_and_edge_keep_the_web_channel_and_other_apps_use_live() {
    assert_eq!(
        LiveTextContentReader::channel(&chrome()),
        Some(LiveTextChannel::Web)
    );
    assert_eq!(
        LiveTextContentReader::channel(&edge()),
        Some(LiveTextChannel::Web)
    );
    let mut notepad = chrome();
    notepad.app.as_mut().unwrap().id = Some("notepad.exe".into());
    notepad.app.as_mut().unwrap().name = Some("Notepad".into());
    assert_eq!(
        LiveTextContentReader::channel(&notepad),
        Some(LiveTextChannel::Generic)
    );
    let mut lookalike = chrome();
    lookalike.app.as_mut().unwrap().id = Some("chrome-helper.exe".into());
    lookalike.app.as_mut().unwrap().name = Some("chrome helper".into());
    assert_eq!(
        LiveTextContentReader::channel(&lookalike),
        Some(LiveTextChannel::Generic)
    );
    let mut unbound = chrome();
    unbound.live = None;
    assert_eq!(LiveTextContentReader::channel(&unbound), None);
}

#[test]
fn a_generic_app_reads_the_same_body_under_the_live_identity() {
    let (reader, _) = reader(text(Some("selected"), "A document body"));
    let mut context = chrome();
    context.app.as_mut().unwrap().id = Some("notepad.exe".into());
    context.app.as_mut().unwrap().name = Some("Notepad".into());
    let slice = slice(
        reader
            .read(&context, None, None, None, None, &Cancel::default())
            .unwrap(),
    );
    assert_eq!(slice.channel, LiveTextChannel::Generic);
    assert_eq!(
        slice.document.id,
        live_text_document_id(&context, LiveTextChannel::Generic).unwrap()
    );
    assert!(slice.document.id.starts_with("live:"));
    assert!(
        live_text_ref(
            slice.channel,
            &slice.fingerprint,
            slice.target,
            slice.chunk_start
        )
        .starts_with("live:")
    );
    assert!(
        !live_text_ref(
            slice.channel,
            &slice.fingerprint,
            slice.target,
            slice.chunk_start
        )
        .starts_with("web:")
    );
}

#[test]
fn a_web_ref_is_refused_by_the_live_channel() {
    let (reader, _) = reader(text(Some("selected"), "A document body"));
    let mut context = chrome();
    context.app.as_mut().unwrap().id = Some("notepad.exe".into());
    let web_ref = live_text_ref(
        LiveTextChannel::Web,
        &"a".repeat(40),
        LiveTextTarget::Page,
        0,
    );
    let issue = reader
        .read(
            &context,
            None,
            Some(&web_ref),
            None,
            None,
            &Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Failed);
    assert!(issue.message.contains("not one content.read returned"));
}

#[test]
fn a_selection_read_returns_redacted_text_and_a_version() {
    let (reader, _) = reader(text(Some("reach me at sk-1234567890abcdef"), "Page body"));
    let read = reader
        .read(&chrome(), None, None, None, None, &Cancel::default())
        .unwrap();
    let slice = slice(read);
    assert_eq!(slice.target, LiveTextTarget::Selection);
    assert_eq!(slice.document.id, browser_document_id(&chrome()).unwrap());
    assert!(slice.text.contains("[redacted token]"));
    assert!(!slice.text.contains("sk-1234567890abcdef"));
    assert!(slice.redacted);
    assert_eq!(slice.chunk_start, 0);
    assert_eq!(slice.chunk_end, slice.total_chars);
    assert!(slice.hash.starts_with("sha1:"));
    assert!(slice.next.is_none());
    assert!(!slice.truncated);
}

#[test]
fn an_empty_selection_is_an_empty_answer() {
    let (reader, _) = reader(text(Some("   "), "Page body"));
    assert_eq!(
        reader
            .read(&chrome(), None, None, None, None, &Cancel::default())
            .unwrap(),
        LiveTextRead::Empty
    );
}

#[test]
fn a_page_read_pages_by_cursor_and_refuses_unissued_positions() {
    let body: String = (0..4_000)
        .map(|index| char::from(b'a' + (index % 26) as u8))
        .collect();
    let (reader, _) = reader(text(None, &body));
    let first = slice(
        reader
            .read(
                &chrome(),
                Some(LiveTextTarget::Page),
                None,
                None,
                None,
                &Cancel::default(),
            )
            .unwrap(),
    );
    assert_eq!(first.total_chars as usize, body.len());
    assert_eq!(first.chunk_start, 0);
    assert_eq!(first.chunk_end as usize, MAX_LIVE_TEXT_NODE_CHARS);
    assert_eq!(first.next, Some(MAX_LIVE_TEXT_NODE_CHARS as u32));
    assert_eq!(first.text, &body[..MAX_LIVE_TEXT_NODE_CHARS]);

    let cursor = live_text_cursor(
        &first.fingerprint,
        LiveTextTarget::Page,
        first.next.unwrap(),
    );
    let second = slice(
        reader
            .read(
                &chrome(),
                Some(LiveTextTarget::Page),
                None,
                Some(&cursor),
                None,
                &Cancel::default(),
            )
            .unwrap(),
    );
    assert_eq!(second.chunk_start as usize, MAX_LIVE_TEXT_NODE_CHARS);
    assert_eq!(second.chunk_end as usize, MAX_LIVE_TEXT_NODE_CHARS * 2);

    let unissued = live_text_cursor(&page_fingerprint(&body, false), LiveTextTarget::Page, 1);
    let issue = reader
        .read(
            &chrome(),
            Some(LiveTextTarget::Page),
            None,
            Some(&unissued),
            None,
            &Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Failed);
}

#[test]
fn a_ref_is_refused_after_the_page_changes() {
    let (reader, backend) = reader(text(None, "one page"));
    let first = slice(
        reader
            .read(
                &chrome(),
                Some(LiveTextTarget::Page),
                None,
                None,
                None,
                &Cancel::default(),
            )
            .unwrap(),
    );
    let fingerprint = page_fingerprint("one page", false);
    let reference = live_text_ref(LiveTextChannel::Web, &fingerprint, LiveTextTarget::Page, 0);
    assert_eq!(reference.len(), "web:".len() + 40 + ":page:0".len());

    backend.set(text(None, "another page entirely"));
    let issue = reader
        .read(
            &chrome(),
            Some(LiveTextTarget::Page),
            Some(&reference),
            None,
            None,
            &Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Failed);
    assert!(issue.message.contains("changed"));
    assert_eq!(first.chunk_start, 0);
}

#[test]
fn a_selection_ref_is_refused_after_the_selection_changes() {
    let (reader, backend) = reader(text(Some("first selection"), "same page"));
    let first = slice(
        reader
            .read(
                &chrome(),
                Some(LiveTextTarget::Selection),
                None,
                None,
                None,
                &Cancel::default(),
            )
            .unwrap(),
    );
    let reference = live_text_ref(
        LiveTextChannel::Web,
        &first.fingerprint,
        LiveTextTarget::Selection,
        0,
    );

    backend.set(text(Some("second selection"), "same page"));
    let issue = reader
        .read(
            &chrome(),
            Some(LiveTextTarget::Selection),
            Some(&reference),
            None,
            None,
            &Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Failed);
    assert!(issue.message.contains("changed"));
}

#[test]
fn a_selection_ref_is_refused_when_the_selection_grows_past_the_bound() {
    let body: String = "s".repeat(MAX_LIVE_TEXT_NODE_CHARS);
    let (reader, backend) = reader(text(Some(&body), "same page"));
    let first = slice(
        reader
            .read(
                &chrome(),
                Some(LiveTextTarget::Selection),
                None,
                None,
                None,
                &Cancel::default(),
            )
            .unwrap(),
    );
    let reference = live_text_ref(
        LiveTextChannel::Web,
        &first.fingerprint,
        LiveTextTarget::Selection,
        0,
    );

    // The same bounded prefix now stands for a longer selection: the truncation flag alone must
    // invalidate the ref, or the stale one would be read at an unchanged offset.
    let mut grown = text(Some(&body), "same page");
    grown.selection_truncated = true;
    backend.set(grown);
    let issue = reader
        .read(
            &chrome(),
            Some(LiveTextTarget::Selection),
            Some(&reference),
            None,
            None,
            &Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Failed);
    assert!(issue.message.contains("changed"));
}

#[test]
fn a_cursor_is_refused_after_the_page_changes() {
    let page_a: String = "a".repeat(4_000);
    let page_b: String = "b".repeat(4_000);
    let (reader, backend) = reader(text(None, &page_a));
    let first = slice(
        reader
            .read(
                &chrome(),
                Some(LiveTextTarget::Page),
                None,
                None,
                None,
                &Cancel::default(),
            )
            .unwrap(),
    );
    let cursor = live_text_cursor(
        &first.fingerprint,
        LiveTextTarget::Page,
        first.next.unwrap(),
    );

    // Read the new page fresh, which also issues the same offset on it; the cursor from the old
    // page must still be refused instead of returning the new page at that offset.
    backend.set(text(None, &page_b));
    let fresh = slice(
        reader
            .read(
                &chrome(),
                Some(LiveTextTarget::Page),
                None,
                None,
                None,
                &Cancel::default(),
            )
            .unwrap(),
    );
    assert_ne!(fresh.fingerprint, first.fingerprint);
    let issue = reader
        .read(
            &chrome(),
            Some(LiveTextTarget::Page),
            None,
            Some(&cursor),
            None,
            &Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Failed);
    assert!(issue.message.contains("cursor's target changed"));
}

#[test]
fn a_slice_past_the_platform_bound_is_marked_truncated() {
    let body: String = (0..MAX_LIVE_TEXT_DOCUMENT_CHARS).map(|_| 'x').collect();
    let mut truncated = text(None, &body);
    truncated.document_truncated = true;
    let (reader, _) = reader(truncated);
    let mut position = 0u32;
    let mut fingerprint = String::new();
    let last = loop {
        let cursor =
            (position > 0).then(|| live_text_cursor(&fingerprint, LiveTextTarget::Page, position));
        let slice = slice(
            reader
                .read(
                    &chrome(),
                    Some(LiveTextTarget::Page),
                    None,
                    cursor.as_deref(),
                    None,
                    &Cancel::default(),
                )
                .unwrap(),
        );
        fingerprint = slice.fingerprint.clone();
        match slice.next {
            Some(next) => position = next,
            None => break slice,
        }
    };
    assert!(last.truncated);
    assert!(last.text.ends_with("[truncated at 65536 characters]"));
}

#[test]
fn a_selection_past_the_platform_bound_is_marked_truncated() {
    let body: String = (0..MAX_LIVE_TEXT_DOCUMENT_CHARS).map(|_| 's').collect();
    let mut truncated = text(Some(&body), "page");
    truncated.selection_truncated = true;
    let (reader, _) = reader(truncated);
    let mut position = 0u32;
    let mut fingerprint = String::new();
    let last = loop {
        let cursor = (position > 0)
            .then(|| live_text_cursor(&fingerprint, LiveTextTarget::Selection, position));
        let slice = slice(
            reader
                .read(
                    &chrome(),
                    Some(LiveTextTarget::Selection),
                    None,
                    cursor.as_deref(),
                    None,
                    &Cancel::default(),
                )
                .unwrap(),
        );
        fingerprint = slice.fingerprint.clone();
        match slice.next {
            Some(next) => position = next,
            None => break slice,
        }
    };
    assert!(last.truncated);
    assert!(last.text.ends_with("[truncated at 65536 characters]"));
}

#[test]
fn an_absent_text_pattern_is_unsupported() {
    let (reader, backend) = reader(text(None, "body"));
    backend.set(DocumentText {
        mode: DocumentTextMode::NoPattern,
        selection: None,
        selection_truncated: false,
        document: None,
        document_truncated: false,
        document_from_end: false,
    });
    let issue = reader
        .read(&chrome(), None, None, None, None, &Cancel::default())
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Unsupported);
}

#[test]
fn a_password_field_is_refused() {
    let (reader, backend) = reader(text(None, "body"));
    backend.set(DocumentText {
        mode: DocumentTextMode::Password,
        selection: None,
        selection_truncated: false,
        document: None,
        document_truncated: false,
        document_from_end: false,
    });
    let issue = reader
        .read(&chrome(), None, None, None, None, &Cancel::default())
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Unsupported);
    assert!(issue.message.contains("password"));
}

#[test]
fn a_read_without_a_live_binding_answers_not_live_before_any_platform_call() {
    let (reader, backend) = reader(text(None, "body"));
    let mut context = chrome();
    context.live = None;
    assert_eq!(
        reader
            .read(&context, None, None, None, None, &Cancel::default())
            .unwrap(),
        LiveTextRead::NotLive
    );
    assert_eq!(backend.calls(), 0);
}

#[test]
fn a_non_browser_capture_is_read_through_the_generic_channel() {
    let (reader, _) = reader(text(None, "body"));
    let mut context = chrome();
    context.app.as_mut().unwrap().id = Some("notepad.exe".into());
    let slice = slice(
        reader
            .read(
                &context,
                Some(LiveTextTarget::Page),
                None,
                None,
                None,
                &Cancel::default(),
            )
            .unwrap(),
    );
    assert_eq!(slice.channel, LiveTextChannel::Generic);
    assert_eq!(slice.text, "body");
}

#[test]
fn the_workspace_answer_carries_an_identity_and_a_sanitized_location() {
    let read = BrowserWorkspaceReader::new().read(&chrome());
    let BrowserWorkspaceRead::Workspace(workspace) = read else {
        panic!("expected a workspace");
    };
    assert_eq!(workspace.workspace_id.0, BROWSER_WORKSPACE_ID);
    assert_eq!(
        workspace.document_id.0,
        browser_document_id(&chrome()).unwrap()
    );
    assert_eq!(workspace.kind, ContentKind::Document);
    assert_eq!(workspace.source, ContentSource::Uia);
    assert_eq!(workspace.actions, vec![contracts::ContentAction::Read]);
    assert!(!workspace.secure);
    assert_eq!(workspace.label.as_deref(), Some("Notes - Google Chrome"));
    assert_eq!(
        workspace.location.as_deref(),
        Some("https://docs.example.com")
    );
}

#[test]
fn a_non_windows_platform_does_not_claim_a_browser_workspace() {
    let mut context = chrome();
    context.platform = Platform::MacOs;
    assert_eq!(
        BrowserWorkspaceReader::new().read(&context),
        BrowserWorkspaceRead::NotBrowser
    );
}

#[test]
fn a_non_browser_workspace_answer_is_not_browser() {
    let mut context = chrome();
    context.app.as_mut().unwrap().id = Some("explorer.exe".into());
    assert_eq!(
        BrowserWorkspaceReader::new().read(&context),
        BrowserWorkspaceRead::NotBrowser
    );
}

#[test]
fn a_url_location_keeps_only_the_origin() {
    assert_eq!(
        url_origin("https://Example.COM/a/b?q=1#f").as_deref(),
        Some("https://example.com")
    );
    assert_eq!(url_origin("file:///C:/secret.html"), None);
    assert_eq!(url_origin("https://user:pw@example.com/"), None);
    assert_eq!(url_origin("not a url"), None);
}

#[test]
fn a_label_is_flattened_bounded_and_redacted() {
    let mut context = chrome();
    context.app.as_mut().unwrap().window_title = Some("A\nB\tsk-1234567890abcdef   end".into());
    let label = context_label(&context).unwrap();
    assert!(label.starts_with("A B"));
    assert!(!label.contains('\n'));
    assert!(!label.contains('\t'));
    assert!(!label.contains("sk-1234567890abcdef"));
}

#[test]
fn a_platform_that_cannot_read_is_reported_as_unsupported() {
    struct NoBackend;
    impl DocumentTextBackend for NoBackend {
        fn read(&self, _: &DocumentTextRequest) -> Result<Option<DocumentText>, Issue> {
            Err(Issue::new(
                IssueKind::Unsupported,
                "browser text reads are not available on this platform",
            ))
        }
    }
    let reader = LiveTextContentReader::with_backend(Arc::new(NoBackend));
    let issue = reader
        .read(&chrome(), None, None, None, None, &Cancel::default())
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Unsupported);
}

fn body_read(read: Result<Option<Box<LiveTextBodyRead>>, Issue>) -> LiveTextBodyRead {
    *read.expect("the read succeeds").expect("a live read")
}

#[test]
fn a_body_read_centres_the_window_on_a_unique_selection_anchor() {
    let document = format!("{}anchor word{}", "a".repeat(500), "b".repeat(500));
    let (reader, _) = reader(text(Some("anchor word"), &document));
    let found = body_read(reader.read_body(
        &chrome(),
        TextBudget::from_tokens(50),
        true,
        None,
        &Cancel::default(),
    ));
    let selection = found.selection.expect("selection");
    assert_eq!(selection.text, "anchor word");
    assert_eq!(selection.chunk_start, 500);
    assert_eq!(selection.chunk_end, 511);
    assert!(!selection.truncated);
    assert!(selection.hash.starts_with("sha1:"));
    let body = found.body.expect("body");
    // 50 tokens is 200 ASCII characters: half before the anchor, the rest after it.
    assert_eq!(body.chunk_start, 400);
    assert_eq!(body.chunk_end, 600);
    assert_eq!(body.text, document[400..600]);
    assert!(body.text.contains("anchor word"));
    assert!(body.truncated);
    assert!(body.hash.starts_with("sha1:"));
    assert!(found.selection_in_body);
}

#[test]
fn a_body_read_without_a_unique_selection_starts_at_the_head() {
    let document = "some repeated word here and repeated word again and more";
    let (repeated_reader, _) = reader(text(Some("repeated"), document));
    let found = body_read(repeated_reader.read_body(
        &chrome(),
        TextBudget::from_tokens(10),
        true,
        None,
        &Cancel::default(),
    ));
    let selection = found.selection.expect("selection still travels");
    assert_eq!(selection.text, "repeated");
    assert_eq!(selection.chunk_start, 0);
    let body = found.body.expect("body");
    assert_eq!(body.chunk_start, 0);
    assert_eq!(body.chunk_end, 40);
    assert_eq!(body.text, &document[..40]);
    assert!(body.truncated);
    // The selection text occurs in the head, but the selection has no one range.
    assert!(!found.selection_in_body);

    let (empty_reader, _) = reader(text(None, document));
    let found = body_read(empty_reader.read_body(
        &chrome(),
        TextBudget::from_tokens(10),
        true,
        None,
        &Cancel::default(),
    ));
    assert!(found.selection.is_none());
    let body = found.body.expect("body");
    assert_eq!(body.chunk_start, 0);
    assert_eq!(body.text, &document[..40]);
    assert!(!found.selection_in_body);
}

#[test]
fn a_body_read_without_selection_omits_it_and_reads_from_the_head() {
    let document = format!("{}SELECTED", "a".repeat(200));
    let (reader, _) = reader(text(Some("SELECTED"), &document));
    let found = body_read(reader.read_body(
        &chrome(),
        TextBudget::from_tokens(10),
        false,
        None,
        &Cancel::default(),
    ));
    assert!(found.selection.is_none());
    let body = found.body.expect("body");
    assert_eq!(body.chunk_start, 0);
    assert_eq!(body.text, "a".repeat(40));
    assert!(body.truncated);
    assert!(!found.selection_in_body);
}

#[test]
fn a_body_read_caps_one_slice_to_one_node_and_keeps_the_anchor() {
    let document = format!("{}UNIQUE{}", "a".repeat(5_000), "b".repeat(5_000));
    let (reader, _) = reader(text(Some("UNIQUE"), &document));
    let found = body_read(reader.read_body(
        &chrome(),
        TextBudget::from_tokens(2_000),
        true,
        None,
        &Cancel::default(),
    ));
    let body = found.body.expect("body");
    assert_eq!(
        body.chunk_end - body.chunk_start,
        MAX_LIVE_TEXT_NODE_CHARS as u32
    );
    assert!(body.text.contains("UNIQUE"));
    assert!(body.truncated);
    assert!(found.selection_in_body);
}

#[test]
fn a_body_read_never_leaks_a_secret_split_at_the_window_edge() {
    let document = format!(
        "{} password=hunter2 {}ANCHOR{}",
        "x".repeat(200),
        "y".repeat(200),
        "z".repeat(400)
    );
    let (reader, _) = reader(text(Some("ANCHOR"), &document));
    let found = body_read(reader.read_body(
        &chrome(),
        TextBudget::from_tokens(106),
        true,
        None,
        &Cancel::default(),
    ));
    let body = found.body.expect("body");
    assert!(
        body.chunk_start > 201 && body.chunk_start < 217,
        "the window starts inside the assignment: {}",
        body.chunk_start
    );
    assert!(body.redacted);
    assert!(!body.text.contains("hunter2"));
    assert!(body.text.contains("[redacted]"));
}

#[test]
fn a_body_read_does_not_mark_a_truncated_selection_as_in_body() {
    let document = "x".repeat(MAX_LIVE_TEXT_SELECTION_CHARS + 500);
    let (reader, _) = reader(text(Some(&document), &document));
    let found = body_read(reader.read_body(
        &chrome(),
        TextBudget::from_tokens(2_000),
        true,
        None,
        &Cancel::default(),
    ));
    assert!(found.selection.as_ref().expect("selection").truncated);
    assert!(!found.selection_in_body);
}

#[test]
fn a_body_read_keeps_a_selection_past_the_body_node_limit() {
    let selection = "s".repeat(2_500);
    let document = format!("{selection}TAIL");
    let (reader, _) = reader(text(Some(&selection), &document));
    let found = body_read(reader.read_body(
        &chrome(),
        TextBudget::from_tokens(100),
        true,
        None,
        &Cancel::default(),
    ));
    let slice = found.selection.expect("selection");
    assert_eq!(slice.text.chars().count(), selection.chars().count());
    assert_eq!(slice.chunk_end - slice.chunk_start, 2_500);
    assert!(!slice.truncated);
}

#[test]
fn a_body_read_caps_a_selection_at_the_selection_limit() {
    let selection = "s".repeat(MAX_LIVE_TEXT_SELECTION_CHARS + 10);
    let (reader, _) = reader(text(Some(&selection), &selection));
    let found = body_read(reader.read_body(
        &chrome(),
        TextBudget::from_tokens(100),
        true,
        None,
        &Cancel::default(),
    ));
    let slice = found.selection.expect("selection");
    assert_eq!(slice.text.chars().count(), MAX_LIVE_TEXT_SELECTION_CHARS);
    assert_eq!(
        slice.chunk_end - slice.chunk_start,
        MAX_LIVE_TEXT_SELECTION_CHARS as u32
    );
    assert!(slice.truncated);
}

#[test]
fn a_body_read_masks_secrets_in_both_slices() {
    let document = "before sk-1234567890abcdef after";
    let (reader, _) = reader(text(Some("sk-1234567890abcdef"), document));
    let found = body_read(reader.read_body(
        &chrome(),
        TextBudget::from_tokens(100),
        true,
        None,
        &Cancel::default(),
    ));
    let selection = found.selection.expect("selection");
    assert!(selection.redacted);
    assert!(selection.text.contains("[redacted token]"));
    let body = found.body.expect("body");
    assert!(body.redacted);
    assert!(!body.text.contains("sk-1234567890abcdef"));
    assert_eq!(body.chunk_start, 0);
    assert_eq!(body.chunk_end, document.chars().count() as u32);
    assert!(!body.truncated);
    assert!(found.selection_in_body);
}

#[test]
fn a_body_read_does_not_mark_an_unrelated_masked_selection_as_in_body() {
    let document = "other sk-9999999999999999 secret";
    let (reader, _) = reader(text(Some("sk-1234567890abcdef"), document));
    let found = body_read(reader.read_body(
        &chrome(),
        TextBudget::from_tokens(100),
        true,
        None,
        &Cancel::default(),
    ));
    let selection = found.selection.expect("selection");
    assert_eq!(selection.text, "[redacted token]");
    let body = found.body.expect("body");
    // The body carries another secret masked to the same token, not this selection.
    assert!(body.text.contains("[redacted token]"));
    assert!(!found.selection_in_body);
}

#[test]
fn a_body_read_refuses_a_password_field() {
    let mut password = text(None, "secret page");
    password.mode = DocumentTextMode::Password;
    let (reader, _) = reader(password);
    let issue = reader
        .read_body(
            &chrome(),
            TextBudget::from_tokens(100),
            true,
            None,
            &Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Unsupported);
    assert!(issue.message.contains("password"));
}

#[test]
fn a_body_read_without_a_live_handle_is_none() {
    let (reader, _) = reader(text(Some("selected"), "document"));
    let mut context = chrome();
    context.live = None;
    assert_eq!(
        reader
            .read_body(
                &context,
                TextBudget::from_tokens(100),
                true,
                None,
                &Cancel::default(),
            )
            .unwrap(),
        None
    );
}
