use std::sync::{Arc, Mutex};

use common::Cancel;
use contracts::{ContentKind, ContentSource, IssueKind};
use driver::{BrowserText, BrowserTextMode, BrowserTextRequest};

use super::*;
use crate::readers::{LiveHandle, ReaderApp};

struct FakeBackend {
    text: Mutex<BrowserText>,
}

impl FakeBackend {
    fn new(text: BrowserText) -> Arc<Self> {
        Arc::new(Self {
            text: Mutex::new(text),
        })
    }

    fn set(&self, text: BrowserText) {
        *self.text.lock().unwrap() = text;
    }
}

impl BrowserTextBackend for FakeBackend {
    fn read(&self, _request: &BrowserTextRequest) -> Result<Option<BrowserText>, Issue> {
        Ok(Some(self.text.lock().unwrap().clone()))
    }
}

fn text(selection: Option<&str>, document: &str) -> BrowserText {
    BrowserText {
        mode: BrowserTextMode::Text,
        selection: selection.map(str::to_owned),
        selection_truncated: false,
        document: Some(document.to_owned()),
        document_truncated: false,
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

fn reader(text: BrowserText) -> (BrowserContentReader, Arc<FakeBackend>) {
    let backend = FakeBackend::new(text);
    (
        BrowserContentReader::with_backend(Arc::clone(&backend) as Arc<dyn BrowserTextBackend>),
        backend,
    )
}

fn slice(read: BrowserContentRead) -> BrowserContentSlice {
    match read {
        BrowserContentRead::Slice(slice) => *slice,
        other => panic!("expected a slice, got {other:?}"),
    }
}

#[test]
fn recognizes_chrome_and_edge_and_refuses_other_apps() {
    assert_eq!(BrowserContentReader::claimed(&chrome()), Some("Chrome"));
    assert_eq!(BrowserContentReader::claimed(&edge()), Some("Edge"));
    let mut notepad = chrome();
    notepad.app.as_mut().unwrap().id = Some("notepad.exe".into());
    notepad.app.as_mut().unwrap().name = Some("Notepad".into());
    assert_eq!(BrowserContentReader::claimed(&notepad), None);
    let mut lookalike = chrome();
    lookalike.app.as_mut().unwrap().id = Some("chrome-helper.exe".into());
    lookalike.app.as_mut().unwrap().name = Some("chrome helper".into());
    assert_eq!(BrowserContentReader::claimed(&lookalike), None);
}

#[test]
fn a_selection_read_returns_redacted_text_and_a_version() {
    let (reader, _) = reader(text(Some("reach me at sk-1234567890abcdef"), "Page body"));
    let read = reader
        .read(&chrome(), None, None, None, None, &Cancel::default())
        .unwrap();
    let slice = slice(read);
    assert_eq!(slice.target, BrowserTarget::Selection);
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
        BrowserContentRead::Empty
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
                Some(BrowserTarget::Page),
                None,
                None,
                None,
                &Cancel::default(),
            )
            .unwrap(),
    );
    assert_eq!(first.total_chars as usize, body.len());
    assert_eq!(first.chunk_start, 0);
    assert_eq!(first.chunk_end as usize, MAX_BROWSER_NODE_CHARS);
    assert_eq!(first.next, Some(MAX_BROWSER_NODE_CHARS as u32));
    assert_eq!(first.text, &body[..MAX_BROWSER_NODE_CHARS]);

    let cursor = browser_cursor(&first.fingerprint, BrowserTarget::Page, first.next.unwrap());
    let second = slice(
        reader
            .read(
                &chrome(),
                Some(BrowserTarget::Page),
                None,
                Some(&cursor),
                None,
                &Cancel::default(),
            )
            .unwrap(),
    );
    assert_eq!(second.chunk_start as usize, MAX_BROWSER_NODE_CHARS);
    assert_eq!(second.chunk_end as usize, MAX_BROWSER_NODE_CHARS * 2);

    let unissued = browser_cursor(&page_fingerprint(&body, false), BrowserTarget::Page, 1);
    let issue = reader
        .read(
            &chrome(),
            Some(BrowserTarget::Page),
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
                Some(BrowserTarget::Page),
                None,
                None,
                None,
                &Cancel::default(),
            )
            .unwrap(),
    );
    let fingerprint = page_fingerprint("one page", false);
    let reference = browser_ref(&fingerprint, BrowserTarget::Page, 0);
    assert_eq!(reference.len(), "web:".len() + 40 + ":page:0".len());

    backend.set(text(None, "another page entirely"));
    let issue = reader
        .read(
            &chrome(),
            Some(BrowserTarget::Page),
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
                Some(BrowserTarget::Selection),
                None,
                None,
                None,
                &Cancel::default(),
            )
            .unwrap(),
    );
    let reference = browser_ref(&first.fingerprint, BrowserTarget::Selection, 0);

    backend.set(text(Some("second selection"), "same page"));
    let issue = reader
        .read(
            &chrome(),
            Some(BrowserTarget::Selection),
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
    let body: String = "s".repeat(MAX_BROWSER_NODE_CHARS);
    let (reader, backend) = reader(text(Some(&body), "same page"));
    let first = slice(
        reader
            .read(
                &chrome(),
                Some(BrowserTarget::Selection),
                None,
                None,
                None,
                &Cancel::default(),
            )
            .unwrap(),
    );
    let reference = browser_ref(&first.fingerprint, BrowserTarget::Selection, 0);

    // The same bounded prefix now stands for a longer selection: the truncation flag alone must
    // invalidate the ref, or the stale one would be read at an unchanged offset.
    let mut grown = text(Some(&body), "same page");
    grown.selection_truncated = true;
    backend.set(grown);
    let issue = reader
        .read(
            &chrome(),
            Some(BrowserTarget::Selection),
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
                Some(BrowserTarget::Page),
                None,
                None,
                None,
                &Cancel::default(),
            )
            .unwrap(),
    );
    let cursor = browser_cursor(&first.fingerprint, BrowserTarget::Page, first.next.unwrap());

    // Read the new page fresh, which also issues the same offset on it; the cursor from the old
    // page must still be refused instead of returning the new page at that offset.
    backend.set(text(None, &page_b));
    let fresh = slice(
        reader
            .read(
                &chrome(),
                Some(BrowserTarget::Page),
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
            Some(BrowserTarget::Page),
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
    let body: String = (0..MAX_BROWSER_DOCUMENT_CHARS).map(|_| 'x').collect();
    let mut truncated = text(None, &body);
    truncated.document_truncated = true;
    let (reader, _) = reader(truncated);
    let mut position = 0u32;
    let mut fingerprint = String::new();
    let last = loop {
        let cursor =
            (position > 0).then(|| browser_cursor(&fingerprint, BrowserTarget::Page, position));
        let slice = slice(
            reader
                .read(
                    &chrome(),
                    Some(BrowserTarget::Page),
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
    let body: String = (0..MAX_BROWSER_DOCUMENT_CHARS).map(|_| 's').collect();
    let mut truncated = text(Some(&body), "page");
    truncated.selection_truncated = true;
    let (reader, _) = reader(truncated);
    let mut position = 0u32;
    let mut fingerprint = String::new();
    let last = loop {
        let cursor = (position > 0)
            .then(|| browser_cursor(&fingerprint, BrowserTarget::Selection, position));
        let slice = slice(
            reader
                .read(
                    &chrome(),
                    Some(BrowserTarget::Selection),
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
    backend.set(BrowserText {
        mode: BrowserTextMode::NoPattern,
        selection: None,
        selection_truncated: false,
        document: None,
        document_truncated: false,
    });
    let issue = reader
        .read(&chrome(), None, None, None, None, &Cancel::default())
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Unsupported);
}

#[test]
fn a_password_field_is_refused() {
    let (reader, backend) = reader(text(None, "body"));
    backend.set(BrowserText {
        mode: BrowserTextMode::Password,
        selection: None,
        selection_truncated: false,
        document: None,
        document_truncated: false,
    });
    let issue = reader
        .read(&chrome(), None, None, None, None, &Cancel::default())
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Unsupported);
    assert!(issue.message.contains("password"));
}

#[test]
fn a_read_without_a_live_binding_is_refused_before_any_platform_call() {
    let (reader, backend) = reader(text(None, "body"));
    let mut context = chrome();
    context.live = None;
    let issue = reader
        .read(&context, None, None, None, None, &Cancel::default())
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Unsupported);
    assert!(issue.message.contains("binding"));
    assert_eq!(backend.text.lock().unwrap().mode, BrowserTextMode::Text);
}

#[test]
fn a_non_browser_capture_is_not_browser() {
    let (reader, _) = reader(text(None, "body"));
    let mut context = chrome();
    context.app.as_mut().unwrap().id = Some("notepad.exe".into());
    assert_eq!(
        reader
            .read(&context, None, None, None, None, &Cancel::default())
            .unwrap(),
        BrowserContentRead::NotBrowser
    );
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
    impl BrowserTextBackend for NoBackend {
        fn read(&self, _: &BrowserTextRequest) -> Result<Option<BrowserText>, Issue> {
            Err(Issue::new(
                IssueKind::Unsupported,
                "browser text reads are not available on this platform",
            ))
        }
    }
    let reader = BrowserContentReader::with_backend(Arc::new(NoBackend));
    let issue = reader
        .read(&chrome(), None, None, None, None, &Cancel::default())
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Unsupported);
}
