use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use super::*;
use crate::readers::ReaderApp;

struct FakeContentBackend {
    document: Mutex<String>,
    /// The story text that precedes the target, as the real backend's lookback would return it.
    story_before: String,
    text: String,
    start: u32,
    /// The target's bounds moving after a read, as a moved selection or a new page does.
    start_shift: AtomicU32,
    /// Extra UTF-16 units the reported end covers beyond the text, for an empty fetch.
    end_extra: u32,
    story: i32,
    protected: bool,
    read_only: bool,
    saved: Option<bool>,
    calls: AtomicUsize,
    last: Mutex<Option<(WordTarget, Option<u32>)>>,
}

impl FakeContentBackend {
    fn with(text: &str) -> Arc<Self> {
        Arc::new(Self {
            document: Mutex::new(r"C:\docs\Report.docx".into()),
            story_before: String::new(),
            text: text.into(),
            start: 120,
            start_shift: AtomicU32::new(0),
            end_extra: 0,
            story: edit::BODY_STORY,
            protected: false,
            read_only: false,
            saved: Some(true),
            calls: AtomicUsize::new(0),
            last: Mutex::new(None),
        })
    }

    fn start(&self) -> u32 {
        self.start + self.start_shift.load(Ordering::SeqCst)
    }

    fn end(&self) -> u32 {
        self.start() + self.text.encode_utf16().count() as u32 + self.end_extra
    }
}

impl WordContentBackend for FakeContentBackend {
    fn read(
        &self,
        target: WordTarget,
        from: Option<u32>,
        _: Option<Instant>,
        _: &common::Cancel,
    ) -> Result<Option<WordContentSnapshot>, Issue> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.last.lock().unwrap() = Some((target, from));
        let from = from.unwrap_or(self.start()).clamp(self.start(), self.end());
        let offset = (from - self.start()) as usize;
        let text: String = self
            .text
            .chars()
            .skip(offset)
            .take(CHUNK_UNITS as usize)
            .collect();
        let mut before: String = self.story_before.clone();
        before.extend(self.text.chars().take(offset));
        let count = before.chars().count();
        let before_story_start = count <= LOOKBACK_UNITS as usize;
        if count > LOOKBACK_UNITS as usize {
            before = before
                .chars()
                .skip(count - LOOKBACK_UNITS as usize)
                .collect();
        }
        Ok(Some(WordContentSnapshot {
            full_name: self.document.lock().unwrap().clone(),
            path_hint: r"C:\docs".into(),
            name: "Report.docx".into(),
            saved: self.saved,
            start: self.start,
            end: self.end(),
            from,
            text,
            before,
            before_story_start,
            story: self.story,
            protected: self.protected,
            read_only: self.read_only,
        }))
    }
}

fn word_context() -> ReaderContext {
    ReaderContext {
        app: Some(ReaderApp {
            id: Some("WINWORD.EXE".into()),
            ..ReaderApp::default()
        }),
        ..ReaderContext::default()
    }
}

fn slice(
    reader: &WordContentReader,
    reference: Option<&str>,
    cursor: Option<&str>,
) -> WordContentSlice {
    slice_of(reader, None, reference, cursor)
}

fn slice_of(
    reader: &WordContentReader,
    target: Option<WordTarget>,
    reference: Option<&str>,
    cursor: Option<&str>,
) -> WordContentSlice {
    let WordContentRead::Slice(slice) = reader
        .read(
            &word_context(),
            target,
            reference,
            cursor,
            None,
            &common::Cancel::default(),
        )
        .expect("the fake backend reads")
    else {
        panic!("a slice");
    };
    slice
}

#[test]
fn a_selection_slice_carries_identity_bounds_and_a_raw_hash() {
    let backend = FakeContentBackend::with("hello");
    let reader = WordContentReader::with_backend(backend.clone());
    let slice = slice(&reader, None, None);
    assert_eq!(slice.document.id, r"C:\docs\Report.docx");
    assert_eq!(slice.target, WordTarget::Selection);
    assert_eq!((slice.start, slice.end), (120, 125));
    assert_eq!((slice.chunk_start, slice.chunk_end), (120, 125));
    assert_eq!(slice.text, "hello");
    assert!(!slice.redacted);
    assert_eq!(
        slice.hash,
        super::super::selection_hash(r"C:\docs\Report.docx", "hello", 120, 125, false)
    );
    assert!(slice.editable);
    assert_eq!(slice.next, None);
    assert_eq!(
        *backend.last.lock().unwrap(),
        Some((WordTarget::Selection, None))
    );
}

#[test]
fn a_long_target_pages_by_cursor_without_returning_the_whole_text() {
    let text = "x".repeat(4_000);
    let backend = FakeContentBackend::with(&text);
    let reader = WordContentReader::with_backend(backend.clone());
    let first = slice(&reader, None, None);
    assert_eq!(first.text.chars().count(), MAX_CONTENT_NODE_CHARS);
    assert_eq!(first.chunk_start, 120);
    assert_eq!(first.chunk_end, 120 + MAX_CONTENT_NODE_CHARS as u32);
    let next = first.next.expect("the target continues");
    assert_eq!(next, first.chunk_end);

    let cursor = word_cursor(WordTarget::Selection, next);
    let second = slice(&reader, None, Some(&cursor));
    assert_eq!(second.chunk_start, next);
    assert!(second.text.starts_with('x'));
    assert_eq!(
        *backend.last.lock().unwrap(),
        Some((WordTarget::Selection, Some(next)))
    );
}

#[test]
fn a_ref_names_its_document_target_and_chunk_and_another_documents_ref_is_refused() {
    let backend = FakeContentBackend::with("hello");
    let reader = WordContentReader::with_backend(backend.clone());
    let issued = slice_of(&reader, Some(WordTarget::Paragraph), None, None);
    let reference = word_ref(
        r"C:\docs\Report.docx",
        WordTarget::Paragraph,
        issued.chunk_start,
    );
    let slice = slice(&reader, Some(&reference), None);
    assert_eq!(slice.target, WordTarget::Paragraph);
    assert_eq!(slice.chunk_start, 120);

    let other = word_ref(r"C:\docs\Other.docx", WordTarget::Selection, 0);
    let error = reader
        .read(
            &word_context(),
            None,
            Some(&other),
            None,
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(error.kind, IssueKind::Failed);
    assert!(error.message.contains("content.read returned"));
}

#[test]
fn a_follow_up_read_is_refused_after_the_target_moves() {
    let backend = FakeContentBackend::with("hello");
    let reader = WordContentReader::with_backend(backend.clone());
    let first = slice(&reader, None, None);
    let reference = word_ref(
        r"C:\docs\Report.docx",
        WordTarget::Selection,
        first.chunk_start,
    );
    let cursor = word_cursor(WordTarget::Selection, first.chunk_start);
    backend.start_shift.store(10, Ordering::SeqCst);
    for (reference, cursor) in [
        (Some(reference.as_str()), None),
        (None, Some(cursor.as_str())),
    ] {
        let error = reader
            .read(
                &word_context(),
                None,
                reference,
                cursor,
                None,
                &common::Cancel::default(),
            )
            .unwrap_err();
        assert_eq!(error.kind, IssueKind::Failed);
        assert!(error.message.contains("moved"), "{error:?}");
    }
}

#[test]
fn an_explicit_target_reads_that_part_without_a_ref() {
    let backend = FakeContentBackend::with("page text");
    let reader = WordContentReader::with_backend(backend.clone());
    let slice = slice_of(&reader, Some(WordTarget::Page), None, None);
    assert_eq!(slice.target, WordTarget::Page);
    assert_eq!(
        *backend.last.lock().unwrap(),
        Some((WordTarget::Page, None))
    );
}

#[test]
fn the_window_target_is_direct_only_and_reads_as_a_paragraph() {
    let backend = FakeContentBackend::with("three paragraphs");
    let reader = WordContentReader::with_backend(backend.clone());
    let slice = slice_of(&reader, Some(WordTarget::ParagraphWindow), None, None);
    assert_eq!(slice.target, WordTarget::ParagraphWindow);
    assert_eq!(slice.target.kind(), contracts::ContentKind::Paragraph);
    assert_eq!(
        *backend.last.lock().unwrap(),
        Some((WordTarget::ParagraphWindow, None))
    );
    // A model cannot ask for it through a target string, a ref or a cursor.
    assert_eq!(WordTarget::parse("window"), None);
    assert_ne!(
        WordTarget::ParagraphWindow.as_str(),
        WordTarget::Paragraph.as_str()
    );
}

#[test]
fn a_target_that_contradicts_its_ref_or_cursor_is_refused() {
    let backend = FakeContentBackend::with("hello");
    let reader = WordContentReader::with_backend(backend.clone());
    let reference = word_ref(r"C:\docs\Report.docx", WordTarget::Paragraph, 120);
    let error = reader
        .read(
            &word_context(),
            Some(WordTarget::Page),
            Some(&reference),
            None,
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(error.kind, IssueKind::Failed);
    assert!(error.message.contains("different target"));
    let cursor = word_cursor(WordTarget::Selection, 200);
    let error = reader
        .read(
            &word_context(),
            Some(WordTarget::Page),
            None,
            Some(&cursor),
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(error.kind, IssueKind::Failed);
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn an_empty_fetch_for_a_non_empty_target_is_refused_instead_of_looping() {
    let mut backend = FakeContentBackend::with("");
    Arc::get_mut(&mut backend).unwrap().end_extra = 30;
    let reader = WordContentReader::with_backend(backend);
    let error = reader
        .read(
            &word_context(),
            None,
            None,
            None,
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(error.kind, IssueKind::Failed);
    assert!(error.message.contains("made no progress"));
}

#[test]
fn a_malformed_ref_or_cursor_is_refused_before_any_read() {
    let backend = FakeContentBackend::with("hello");
    let reader = WordContentReader::with_backend(backend.clone());
    for (reference, cursor) in [
        (Some("content-node-1"), None),
        (None, Some("selection")),
        (None, Some("page:not-a-number")),
        (Some("word:short:selection:0"), None),
    ] {
        let error = reader
            .read(
                &word_context(),
                None,
                reference,
                cursor,
                None,
                &common::Cancel::default(),
            )
            .unwrap_err();
        assert_eq!(error.kind, IssueKind::Failed, "{reference:?} {cursor:?}");
    }
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn a_cursor_or_ref_position_the_reader_did_not_issue_is_refused() {
    let text = format!("-----BEGIN RSA PRIVATE KEY-----\n{}", "A".repeat(200));
    let backend = FakeContentBackend::with(&text);
    let reader = WordContentReader::with_backend(backend.clone());
    // The read is refused because the target ends inside the key, so nothing is issued.
    assert!(
        reader
            .read(
                &word_context(),
                None,
                None,
                None,
                None,
                &common::Cancel::default()
            )
            .is_err()
    );
    let calls = backend.calls.load(Ordering::SeqCst);
    let inside = word_cursor(WordTarget::Selection, 150);
    let error = reader
        .read(
            &word_context(),
            None,
            None,
            Some(&inside),
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert!(error.message.contains("not one content.read returned"));
    assert_eq!(backend.calls.load(Ordering::SeqCst), calls);
    let reference = word_ref(r"C:\docs\Report.docx", WordTarget::Selection, 999);
    let error = reader
        .read(
            &word_context(),
            None,
            Some(&reference),
            None,
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert!(error.message.contains("not one content.read returned"));
    assert_eq!(backend.calls.load(Ordering::SeqCst), calls);
}

#[test]
fn a_slice_that_starts_inside_a_private_key_is_refused() {
    let backend = FakeContentBackend::with("MIIEow\nAAAA\n-----END RSA PRIVATE KEY-----\ntail");
    let mut backend = backend;
    Arc::get_mut(&mut backend).unwrap().story_before = "-----BEGIN RSA PRIVATE KEY-----\n".into();
    let reader = WordContentReader::with_backend(backend);
    let error = reader
        .read(
            &word_context(),
            None,
            None,
            None,
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(error.kind, IssueKind::Failed);
    assert!(error.message.contains("private key"));
}

#[test]
fn a_slice_that_began_inside_a_key_is_refused_by_its_end_marker() {
    let backend = FakeContentBackend::with("AAAA\n-----END RSA PRIVATE KEY-----\ntail");
    let reader = WordContentReader::with_backend(backend);
    let error = reader
        .read(
            &word_context(),
            None,
            None,
            None,
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(error.kind, IssueKind::Failed);
    assert!(error.message.contains("private key"));
}

#[test]
fn a_slice_deep_inside_a_key_body_with_no_marker_in_the_window_is_refused() {
    let body = "AbCdEf0123456789".repeat(600);
    let backend = FakeContentBackend::with(&body);
    let mut backend = backend;
    Arc::get_mut(&mut backend).unwrap().story_before = body.clone();
    let reader = WordContentReader::with_backend(backend);
    let error = reader
        .read(
            &word_context(),
            None,
            None,
            None,
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(error.kind, IssueKind::Failed);
    assert!(error.message.contains("private key"));
}

#[test]
fn a_window_that_starts_inside_a_key_header_is_refused() {
    let fragment = "GIN RSA PRIVATE KEY-----\n";
    let body = "Ab3d".repeat(2041) + "Ab";
    let backend = FakeContentBackend::with(&format!(
        "{}-----END RSA PRIVATE KEY-----",
        "b3d4".repeat(400)
    ));
    let mut backend = backend;
    Arc::get_mut(&mut backend).unwrap().story_before = format!("-----BE{fragment}{body}");
    let reader = WordContentReader::with_backend(backend);
    let error = reader
        .read(
            &word_context(),
            None,
            None,
            None,
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(error.kind, IssueKind::Failed);
    assert!(error.message.contains("private key"));
}

#[test]
fn a_window_that_starts_inside_the_label_with_a_body_is_refused() {
    let body = "Ab3d".repeat(2044);
    let story = format!("PRIVATE KEY-----\n{body}");
    assert_eq!(story.len(), LOOKBACK_UNITS as usize + 1);
    let backend = FakeContentBackend::with(&format!(
        "{}-----END RSA PRIVATE KEY-----",
        "b3d4".repeat(400)
    ));
    let mut backend = backend;
    Arc::get_mut(&mut backend).unwrap().story_before = story;
    let reader = WordContentReader::with_backend(backend);
    let error = reader
        .read(
            &word_context(),
            None,
            None,
            None,
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(error.kind, IssueKind::Failed);
    assert!(error.message.contains("private key"));
}

#[test]
fn a_window_that_starts_in_the_final_dashes_of_the_label_is_refused() {
    let body = format!("{}Abc", "Ab3d".repeat(2_046));
    let story = format!("a----\n{body}");
    assert_eq!(story.len(), LOOKBACK_UNITS as usize + 1);
    let backend = FakeContentBackend::with(&format!(
        "{}-----END RSA PRIVATE KEY-----",
        "b3d4".repeat(400)
    ));
    let mut backend = backend;
    Arc::get_mut(&mut backend).unwrap().story_before = story;
    let reader = WordContentReader::with_backend(backend);
    let error = reader
        .read(
            &word_context(),
            None,
            None,
            None,
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(error.kind, IssueKind::Failed);
    assert!(error.message.contains("private key"));
}

#[test]
fn a_story_that_opens_with_a_dash_rule_is_not_refused() {
    let backend = FakeContentBackend::with("hello");
    let mut backend = backend;
    Arc::get_mut(&mut backend).unwrap().story_before = "---\n".into();
    let reader = WordContentReader::with_backend(backend);
    let slice = slice(&reader, None, None);
    assert_eq!(slice.text, "hello");
}

#[test]
fn a_window_that_starts_in_dashes_before_prose_is_not_refused() {
    let mut story = String::from("a----\nthe report is due\n");
    story.push_str(&"word ".repeat(1_633));
    story.push_str("word");
    assert_eq!(story.len(), LOOKBACK_UNITS as usize + 1);
    let backend = FakeContentBackend::with("hello");
    let mut backend = backend;
    Arc::get_mut(&mut backend).unwrap().story_before = story;
    let reader = WordContentReader::with_backend(backend);
    let slice = slice(&reader, None, None);
    assert_eq!(slice.text, "hello");
}

#[test]
fn a_window_that_cuts_a_prose_mention_of_the_label_is_not_refused() {
    let mut story = String::from("the PRIVATE KEY----- format\n");
    story.push_str(&"word ".repeat(1634));
    assert_eq!(story.len(), LOOKBACK_UNITS as usize + 6);
    let backend = FakeContentBackend::with("hello");
    let mut backend = backend;
    Arc::get_mut(&mut backend).unwrap().story_before = story;
    let reader = WordContentReader::with_backend(backend);
    assert_eq!(slice(&reader, None, None).text, "hello");
}

#[test]
fn a_window_inside_a_header_of_a_key_closed_before_the_slice_is_not_refused() {
    let mut story = String::from("-----BEGIN RSA PRIVATE KEY-----\n");
    story.push_str(&"Ab3d".repeat(200));
    story.push_str("\n-----END RSA PRIVATE KEY-----\n");
    let pad = LOOKBACK_UNITS as usize + 6 - story.len();
    story.push_str(&"z".repeat(pad));
    let backend = FakeContentBackend::with("hello");
    let mut backend = backend;
    Arc::get_mut(&mut backend).unwrap().story_before = story;
    let reader = WordContentReader::with_backend(backend);
    assert_eq!(slice(&reader, None, None).text, "hello");
}

#[test]
fn a_slice_that_starts_inside_a_key_header_is_refused() {
    let backend = FakeContentBackend::with(&format!("ATE KEY-----\n{}", "Ab3d".repeat(600)));
    let mut backend = backend;
    Arc::get_mut(&mut backend).unwrap().story_before = "-----BEGIN RSA PRIV".into();
    let reader = WordContentReader::with_backend(backend);
    let error = reader
        .read(
            &word_context(),
            None,
            None,
            None,
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(error.kind, IssueKind::Failed);
    assert!(error.message.contains("private key"));
}

#[test]
fn a_slice_that_starts_inside_a_certificate_header_is_not_refused() {
    let backend =
        FakeContentBackend::with("GIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\ntail");
    let mut backend = backend;
    Arc::get_mut(&mut backend).unwrap().story_before = "-----BE".into();
    let reader = WordContentReader::with_backend(backend);
    assert!(
        slice(&reader, None, None)
            .text
            .starts_with("GIN CERTIFICATE")
    );
}

#[test]
fn a_blank_or_numeric_lookback_is_not_mistaken_for_a_key_body() {
    for before in [
        "\r\n".repeat(LOOKBACK_UNITS as usize),
        "1234567890123456789012345678901234567890".repeat(250),
    ] {
        let backend = FakeContentBackend::with("hello");
        let mut backend = backend;
        Arc::get_mut(&mut backend).unwrap().story_before = before;
        let reader = WordContentReader::with_backend(backend);
        assert_eq!(slice(&reader, None, None).text, "hello");
    }
}

#[test]
fn a_long_prose_lookback_is_not_mistaken_for_a_key_body() {
    let backend = FakeContentBackend::with("hello");
    let mut backend = backend;
    Arc::get_mut(&mut backend).unwrap().story_before =
        "the quick brown fox jumps over the lazy dog ".repeat(300);
    let reader = WordContentReader::with_backend(backend);
    assert_eq!(slice(&reader, None, None).text, "hello");
}

#[test]
fn a_certificate_or_a_closed_key_before_the_slice_is_not_refused() {
    for before in [
        "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
        "-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----\n",
    ] {
        let backend = FakeContentBackend::with("hello");
        let mut backend = backend;
        Arc::get_mut(&mut backend).unwrap().story_before = before.into();
        let reader = WordContentReader::with_backend(backend);
        assert_eq!(slice(&reader, None, None).text, "hello");
    }
}

#[test]
fn a_cursor_issued_for_another_document_is_refused() {
    let text = "x".repeat(4_000);
    let backend = FakeContentBackend::with(&text);
    let reader = WordContentReader::with_backend(backend.clone());
    let first = slice(&reader, None, None);
    let cursor = word_cursor(WordTarget::Selection, first.next.expect("more text"));
    *backend.document.lock().unwrap() = r"C:\docs\Other.docx".into();
    let error = reader
        .read(
            &word_context(),
            None,
            None,
            Some(&cursor),
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(error.kind, IssueKind::Failed);
    assert!(error.message.contains("not one content.read returned"));
}

#[test]
fn an_empty_selection_is_empty_not_a_text_node() {
    let mut backend = FakeContentBackend::with("");
    Arc::get_mut(&mut backend).unwrap().start = 40;
    let reader = WordContentReader::with_backend(backend);
    assert_eq!(
        reader
            .read(
                &word_context(),
                None,
                None,
                None,
                None,
                &common::Cancel::default()
            )
            .unwrap(),
        WordContentRead::Empty
    );
}

#[test]
fn a_non_word_app_costs_no_read() {
    let backend = FakeContentBackend::with("hello");
    let reader = WordContentReader::with_backend(backend.clone());
    let context = ReaderContext {
        app: Some(ReaderApp {
            id: Some("notepad.exe".into()),
            ..ReaderApp::default()
        }),
        ..ReaderContext::default()
    };
    assert_eq!(
        reader
            .read(&context, None, None, None, None, &common::Cancel::default())
            .unwrap(),
        WordContentRead::NotWord
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn recognized_secrets_are_masked_but_the_version_hash_covers_the_raw_text() {
    let raw = "user=alice password=hunter2 tail";
    let backend = FakeContentBackend::with(raw);
    let reader = WordContentReader::with_backend(backend.clone());
    let slice = slice(&reader, None, None);
    assert!(slice.redacted);
    assert_eq!(slice.text, "user=alice password=[redacted] tail");
    assert_eq!(
        slice.hash,
        super::super::selection_hash(
            r"C:\docs\Report.docx",
            raw,
            120,
            120 + raw.encode_utf16().count() as u32,
            false
        )
    );
}

#[test]
fn a_private_key_longer_than_the_node_bound_is_refused_instead_of_leaking() {
    let text = format!(
        "-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END RSA PRIVATE KEY-----",
        "A".repeat(2_000)
    );
    let backend = FakeContentBackend::with(&text);
    let reader = WordContentReader::with_backend(backend);
    let error = reader
        .read(
            &word_context(),
            None,
            None,
            None,
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(error.kind, IssueKind::Failed);
    assert!(error.message.contains("private key"));
}

#[test]
fn a_target_that_ends_inside_a_private_key_is_refused_even_without_a_cut() {
    let text = "-----BEGIN RSA PRIVATE KEY-----\nMIIEow";
    let backend = FakeContentBackend::with(text);
    let reader = WordContentReader::with_backend(backend);
    let error = reader
        .read(
            &word_context(),
            None,
            None,
            None,
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(error.kind, IssueKind::Failed);
    assert!(error.message.contains("private key"));
}

#[test]
fn a_key_marker_straddling_the_node_bound_never_leaks_a_later_slice() {
    let text = format!(
        "{}{}\n{}\n-----END RSA PRIVATE KEY-----",
        "x".repeat(MAX_CONTENT_NODE_CHARS - 5),
        "-----BEGIN RSA PRIVATE KEY-----",
        "A".repeat(2_000)
    );
    let backend = FakeContentBackend::with(&text);
    let reader = WordContentReader::with_backend(backend);
    let first = slice(&reader, None, None);
    assert!(!first.text.contains("-----B"));
    assert!(first.next.is_some());
    let cursor = word_cursor(WordTarget::Selection, first.next.unwrap());
    let error = reader
        .read(
            &word_context(),
            None,
            None,
            Some(&cursor),
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(error.kind, IssueKind::Failed);
    assert!(error.message.contains("private key"));
}

#[test]
fn a_long_certificate_or_pgp_block_is_not_mistaken_for_a_private_key() {
    for label in ["CERTIFICATE", "PGP SIGNED MESSAGE"] {
        let text = format!(
            "-----BEGIN {label}-----\n{}\n-----END {label}-----",
            "A".repeat(2_000)
        );
        let backend = FakeContentBackend::with(&text);
        let reader = WordContentReader::with_backend(backend);
        let slice = slice(&reader, None, None);
        assert!(slice.text.starts_with("-----BEGIN "));
        assert!(slice.next.is_some());
    }
}

#[test]
fn a_private_key_inside_one_node_is_still_masked() {
    let text = format!(
        "before\n-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END RSA PRIVATE KEY-----\nafter",
        "A".repeat(60)
    );
    let backend = FakeContentBackend::with(&text);
    let reader = WordContentReader::with_backend(backend);
    let slice = slice(&reader, None, None);
    assert!(slice.redacted);
    assert_eq!(slice.text, "before\n[redacted private key]\nafter");
}

#[test]
fn a_protected_or_non_body_document_offers_no_edit_capability() {
    let mut backend = FakeContentBackend::with("hello");
    Arc::get_mut(&mut backend).unwrap().protected = true;
    let reader = WordContentReader::with_backend(backend);
    assert!(!slice(&reader, None, None).editable);

    let mut backend = FakeContentBackend::with("hello");
    Arc::get_mut(&mut backend).unwrap().read_only = true;
    let reader = WordContentReader::with_backend(backend);
    assert!(!slice(&reader, None, None).editable);

    let mut backend = FakeContentBackend::with("hello");
    Arc::get_mut(&mut backend).unwrap().story = 6;
    let reader = WordContentReader::with_backend(backend);
    assert!(!slice(&reader, None, None).editable);
}

#[test]
fn targets_spell_their_kind_and_opaque_values() {
    assert_eq!(
        WordTarget::Selection.kind(),
        contracts::ContentKind::TextRange
    );
    assert_eq!(
        WordTarget::Paragraph.kind(),
        contracts::ContentKind::Paragraph
    );
    assert_eq!(WordTarget::Page.kind(), contracts::ContentKind::Page);
    let reference = word_ref("doc", WordTarget::Page, 7);
    let (digest, target, start) = parse_word_ref(&reference).expect("a well-formed ref");
    assert_eq!(digest, document_digest("doc"));
    assert_eq!(target, WordTarget::Page);
    assert_eq!(start, 7);
    assert_eq!(
        parse_word_cursor(&word_cursor(WordTarget::Paragraph, 9)),
        Some((WordTarget::Paragraph, 9))
    );
}

#[cfg(not(windows))]
#[test]
fn a_recognized_word_app_reports_the_content_channel_unsupported() {
    let issue = WordContentReader::new()
        .read(
            &word_context(),
            None,
            None,
            None,
            None,
            &common::Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Unsupported);
    assert!(issue.message.contains("COM on Windows"));
}
