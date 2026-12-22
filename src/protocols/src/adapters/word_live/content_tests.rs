use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};

use super::*;
use crate::readers::ReaderApp;

struct FakeContentBackend {
    document: Mutex<String>,
    /// The story text that precedes the target, as the real backend's lookback would return it.
    story_before: String,
    text: String,
    /// The text a simulated write left behind, preferred over `text` once set.
    applied: Mutex<Option<String>>,
    start: u32,
    /// The target's bounds moving after a read, as a moved selection or a new page does.
    start_shift: AtomicU32,
    /// The read call (1-based) that applies a start shift, for a target that moves mid-apply;
    /// a negative delta moves the start left.
    shift_at: Mutex<Option<(usize, i64)>>,
    /// Absolute bounds the live selection reports instead of the body bounds, as a selection
    /// that moved or collapsed after the read.
    selection_bounds: Mutex<Option<(u32, u32)>>,
    /// Text of another story (a header or text box) the live selection reads from, with
    /// offsets relative to the selection bounds.
    selection_text: Mutex<Option<String>>,
    /// Extra UTF-16 units the reported end covers beyond the text, for an empty fetch.
    end_extra: u32,
    story: AtomicI32,
    protected: bool,
    read_only: bool,
    saved: Option<bool>,
    /// Reads fail once set, as a busy Word makes the post-write re-read fail.
    unreadable: AtomicBool,
    /// One target fails while the others still read, as a window read can fail after a selection.
    fail_target: Mutex<Option<WordTarget>>,
    calls: AtomicUsize,
    last: Mutex<Option<(WordTarget, Option<u32>)>>,
}

impl FakeContentBackend {
    fn with(text: &str) -> Arc<Self> {
        Arc::new(Self {
            document: Mutex::new(r"C:\docs\Report.docx".into()),
            story_before: String::new(),
            text: text.into(),
            applied: Mutex::new(None),
            start: 120,
            start_shift: AtomicU32::new(0),
            shift_at: Mutex::new(None),
            selection_bounds: Mutex::new(None),
            selection_text: Mutex::new(None),
            end_extra: 0,
            story: AtomicI32::new(edit::BODY_STORY),
            protected: false,
            read_only: false,
            saved: Some(true),
            unreadable: AtomicBool::new(false),
            fail_target: Mutex::new(None),
            calls: AtomicUsize::new(0),
            last: Mutex::new(None),
        })
    }

    fn start(&self) -> u32 {
        self.start
            .wrapping_add(self.start_shift.load(Ordering::SeqCst))
    }

    fn end(&self) -> u32 {
        self.start() + self.current().encode_utf16().count() as u32 + self.end_extra
    }

    fn current(&self) -> String {
        self.applied
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| self.text.clone())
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
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.unreadable.load(Ordering::SeqCst)
            || *self.fail_target.lock().unwrap() == Some(target)
        {
            return Err(Issue::new(IssueKind::Failed, "Word is busy"));
        }
        if let Some((at, delta)) = *self.shift_at.lock().unwrap()
            && at == call
        {
            if delta >= 0 {
                self.start_shift.fetch_add(delta as u32, Ordering::SeqCst);
            } else {
                self.start_shift
                    .fetch_sub((-delta) as u32, Ordering::SeqCst);
            }
        }
        *self.last.lock().unwrap() = Some((target, from));
        let (start, end) = if target == WordTarget::Selection {
            self.selection_bounds
                .lock()
                .unwrap()
                .unwrap_or((self.start(), self.end()))
        } else {
            (self.start(), self.end())
        };
        let from = from.unwrap_or(start).clamp(start, end);
        let other_story = if target == WordTarget::Selection {
            self.selection_text.lock().unwrap().clone()
        } else {
            None
        };
        let (current, origin) = match other_story {
            Some(text) => (text, start),
            None => (self.current(), self.start()),
        };
        let offset = (from - origin) as usize;
        let limit = (CHUNK_UNITS as usize).min((end - from) as usize);
        let mut text = String::new();
        let mut units = 0usize;
        for ch in current.chars() {
            let width = ch.len_utf16();
            if units + width > offset + limit {
                break;
            }
            if units >= offset {
                text.push(ch);
            }
            units += width;
        }
        let mut before: String = self.story_before.clone();
        let mut prefix = 0usize;
        for ch in current.chars() {
            if prefix >= offset {
                break;
            }
            before.push(ch);
            prefix += ch.len_utf16();
        }
        let count = before.chars().count();
        let before_story_start = count <= LOOKBACK_UNITS as usize;
        if count > LOOKBACK_UNITS as usize {
            before = before
                .chars()
                .skip(count - LOOKBACK_UNITS as usize)
                .collect();
        }
        let anchor = (target == WordTarget::ParagraphWindow).then(|| {
            self.selection_bounds
                .lock()
                .unwrap()
                .map_or(self.start(), |(start, _)| start)
        });
        Ok(Some(WordContentSnapshot {
            full_name: self.document.lock().unwrap().clone(),
            path_hint: r"C:\docs".into(),
            name: "Report.docx".into(),
            saved: self.saved,
            start,
            end,
            from,
            text,
            before,
            before_story_start,
            story: self.story.load(Ordering::SeqCst),
            protected: self.protected,
            read_only: self.read_only,
            anchor,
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
fn a_window_slice_reports_the_caret_as_a_character_offset() {
    let backend = FakeContentBackend::with("a😀bc def");
    let reader = WordContentReader::with_backend(backend.clone());
    *backend.selection_bounds.lock().unwrap() = Some((123, 123));
    let slice = slice_of(&reader, Some(WordTarget::ParagraphWindow), None, None);
    assert_eq!(slice.anchor, Some(2));
    *backend.selection_bounds.lock().unwrap() = None;
    let selection = slice_of(&reader, Some(WordTarget::Selection), None, None);
    assert_eq!(selection.anchor, None);
}

#[test]
fn a_utf16_offset_maps_inside_surrogates_to_none() {
    assert_eq!(char_offset_of_utf16("a😀b", 0), Some(0));
    assert_eq!(char_offset_of_utf16("a😀b", 1), Some(1));
    assert_eq!(char_offset_of_utf16("a😀b", 2), None);
    assert_eq!(char_offset_of_utf16("a😀b", 3), Some(2));
    assert_eq!(char_offset_of_utf16("a😀b", 4), Some(3));
    assert_eq!(char_offset_of_utf16("a😀b", 5), None);
}

#[test]
fn a_body_read_keeps_raw_range_dedup_when_masking_changes_length() {
    let backend = FakeContentBackend::with("password=hunter2 SELECTED tail");
    let reader = WordContentReader::with_backend(backend.clone());
    *backend.selection_bounds.lock().unwrap() = Some((137, 145));
    *backend.selection_text.lock().unwrap() = Some("SELECTED".into());
    let read = reader
        .read_body(
            &word_context(),
            TextBudget::from_tokens(100),
            true,
            None,
            &common::Cancel::default(),
        )
        .unwrap();
    let WordBodyRead::Read(body) = read else {
        panic!("a body read")
    };
    let selection = body.selection.expect("selection");
    assert_eq!(selection.chunk_start, 137);
    assert_eq!(selection.chunk_end, 145);
    let window = body.body.expect("body");
    assert!(window.text.contains("[redacted]"));
    assert!(!window.text.contains("hunter2"));
    assert_eq!(window.chunk_start, 120);
    assert!(body.selection_in_body);
    assert_eq!(selection.chunk_start - window.chunk_start, 17);
    assert_eq!(window.anchor, Some(20));
}

#[test]
fn a_body_anchor_is_placed_on_the_masked_full_node() {
    let raw = format!(
        "{} password=hunter2 {}ANCHOR{}",
        "a".repeat(100),
        "b".repeat(20),
        "c".repeat(50)
    );
    let backend = FakeContentBackend::with(&raw);
    let reader = WordContentReader::with_backend(backend.clone());
    *backend.selection_bounds.lock().unwrap() = Some((258, 258));
    let read = reader
        .read_body(
            &word_context(),
            TextBudget::from_tokens(14),
            true,
            None,
            &common::Cancel::default(),
        )
        .unwrap();
    let WordBodyRead::Read(body) = read else {
        panic!("a body read")
    };
    let window = body.body.expect("body");
    assert_eq!(window.chunk_start, 120 + 110);
    assert!(window.text.starts_with("[redacted] "));
    assert_eq!(window.anchor, Some(31));
    assert!(!window.text.contains("hunter2"));
}

#[test]
fn a_body_read_keeps_the_selection_when_the_window_fails() {
    let backend = FakeContentBackend::with("password=hunter2 SELECTED tail");
    let reader = WordContentReader::with_backend(backend.clone());
    *backend.selection_bounds.lock().unwrap() = Some((137, 145));
    *backend.selection_text.lock().unwrap() = Some("SELECTED".into());
    *backend.fail_target.lock().unwrap() = Some(WordTarget::ParagraphWindow);
    let read = reader
        .read_body(
            &word_context(),
            TextBudget::from_tokens(100),
            true,
            None,
            &common::Cancel::default(),
        )
        .unwrap();
    let WordBodyRead::Read(body) = read else {
        panic!("a body read")
    };
    assert!(body.body.is_none());
    assert!(!body.selection_in_body);
    let selection = body.selection.expect("selection");
    assert_eq!(selection.text, "SELECTED");
    assert_eq!(selection.chunk_start, 137);
}

#[test]
fn a_withheld_selection_reads_word_from_the_document_head() {
    let backend = FakeContentBackend::with("0123456789abcdefghij");
    let reader = WordContentReader::with_backend(backend.clone());
    *backend.selection_bounds.lock().unwrap() = Some((150, 160));
    let read = reader
        .read_body(
            &word_context(),
            TextBudget::from_tokens(2),
            false,
            None,
            &common::Cancel::default(),
        )
        .unwrap();
    let WordBodyRead::Read(body) = read else {
        panic!("a body read")
    };
    assert!(body.selection.is_none());
    let window = body.body.expect("body");
    assert_eq!(window.target, WordTarget::Body);
    assert_eq!(window.chunk_start, 120);
    assert_eq!(window.chunk_end, 128);
    assert_eq!(window.text, "01234567");
    assert_eq!(
        *backend.last.lock().unwrap(),
        Some((WordTarget::Body, None))
    );
}

#[test]
fn each_channel_names_its_own_workspace() {
    assert_eq!(
        WordContentReader::new().workspace_id(),
        super::super::WORD_WORKSPACE_ID
    );
    assert_eq!(
        WordContentReader::wps_writer().workspace_id(),
        super::super::WPS_WORKSPACE_ID
    );
}

#[test]
fn a_body_read_refuses_a_non_word_front_before_any_live_call() {
    let backend = FakeContentBackend::with("text");
    let reader = WordContentReader::with_backend(backend.clone());
    let read = reader
        .read_body(
            &ReaderContext::default(),
            TextBudget::from_tokens(100),
            true,
            None,
            &common::Cancel::default(),
        )
        .unwrap();
    assert!(matches!(read, WordBodyRead::NotWord));
    assert_eq!(*backend.last.lock().unwrap(), None);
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
    Arc::get_mut(&mut backend)
        .unwrap()
        .story
        .store(6, Ordering::SeqCst);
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
    let (digest, target, start) =
        parse_word_ref(&reference, WordChannel::Word).expect("a well-formed ref");
    assert_eq!(digest, document_digest("doc"));
    assert_eq!(target, WordTarget::Page);
    assert_eq!(start, 7);
    assert_eq!(
        parse_word_cursor(&word_cursor(WordTarget::Paragraph, 9)),
        Some((WordTarget::Paragraph, 9))
    );
}

#[test]
fn a_ref_cannot_cross_channels() {
    let word = word_ref("doc", WordTarget::Page, 7);
    let wps = wps_ref("doc", WordTarget::Page, 7);
    assert!(wps.starts_with("wps:"));
    assert!(parse_word_ref(&word, WordChannel::Word).is_some());
    assert!(parse_word_ref(&wps, WordChannel::WpsWriter).is_some());
    assert!(parse_word_ref(&wps, WordChannel::Word).is_none());
    assert!(parse_word_ref(&word, WordChannel::WpsWriter).is_none());
}

#[test]
fn a_wps_channel_reads_the_page_read_only() {
    let backend = FakeContentBackend::with("wps body text");
    let reader = WordContentReader::with_channel(WordChannel::WpsWriter, backend.clone());
    let context = ReaderContext {
        app: Some(ReaderApp {
            id: Some("wps.exe".into()),
            name: Some("WPS Writer".into()),
            ..ReaderApp::default()
        }),
        ..ReaderContext::default()
    };
    let WordContentRead::Slice(slice) = reader
        .read(
            &context,
            Some(WordTarget::Page),
            None,
            None,
            None,
            &common::Cancel::default(),
        )
        .expect("the fake backend reads")
    else {
        panic!("a slice");
    };
    assert_eq!(slice.text, "wps body text");
    assert!(!slice.editable, "WPS Writer is read-only");
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);

    // The channel does not return another document's text under the focused window's title.
    let mismatch = ReaderContext {
        app: Some(ReaderApp {
            id: Some("wps.exe".into()),
            name: Some("WPS Office".into()),
            window_title: Some("notes.docx - WPS Office".into()),
            ..ReaderApp::default()
        }),
        ..ReaderContext::default()
    };
    let issue = WordContentReader::with_channel(
        WordChannel::WpsWriter,
        FakeContentBackend::with("other body"),
    )
    .read(
        &mismatch,
        Some(WordTarget::Page),
        None,
        None,
        None,
        &common::Cancel::default(),
    )
    .expect_err("another document's body is not this window's");
    assert_eq!(issue.kind, IssueKind::Downgraded);
    assert!(issue.message.contains("different document"), "{issue:?}");

    // The Word channel does not claim a WPS Writer window, so no COM call is made.
    let word = WordContentReader::with_backend(backend.clone());
    assert_eq!(
        word.read(&context, None, None, None, None, &common::Cancel::default())
            .expect("not this channel"),
        WordContentRead::NotWord
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn a_wps_body_read_reports_a_refused_foreign_document() {
    let mismatch = ReaderContext {
        app: Some(ReaderApp {
            id: Some("wps.exe".into()),
            name: Some("WPS Office".into()),
            window_title: Some("notes.docx - WPS Office".into()),
            ..ReaderApp::default()
        }),
        ..ReaderContext::default()
    };
    let reader = WordContentReader::with_channel(
        WordChannel::WpsWriter,
        FakeContentBackend::with("foreign body"),
    );
    for include_selection in [true, false] {
        let issue = reader
            .read_body(
                &mismatch,
                TextBudget::from_tokens(50),
                include_selection,
                None,
                &common::Cancel::default(),
            )
            .expect_err("another document's body is refused, not reported empty");
        assert_eq!(issue.kind, IssueKind::Downgraded);
        assert!(issue.message.contains("different document"), "{issue:?}");
    }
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

/// Applies the edit to the fake document and reports the receipt the COM backend would report.
struct FakeEditBackend {
    content: Arc<FakeContentBackend>,
    refusal: Option<edit::WordEditReason>,
    /// Make the document unreadable once the write lands, as a busy Word would.
    unreadable_after: AtomicBool,
    seen: Mutex<Option<edit::WordEdit>>,
    calls: AtomicUsize,
}

impl FakeEditBackend {
    fn for_content(content: &Arc<FakeContentBackend>) -> Arc<Self> {
        Arc::new(Self {
            content: Arc::clone(content),
            refusal: None,
            unreadable_after: AtomicBool::new(false),
            seen: Mutex::new(None),
            calls: AtomicUsize::new(0),
        })
    }
}

impl edit::WordEditBackend for FakeEditBackend {
    fn apply(
        &self,
        edit: edit::WordEdit,
        _: Option<Instant>,
        _: &common::Cancel,
        permit: crate::adapters::live::WritePermit,
    ) -> Result<edit::WordEditOutcome, Issue> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.seen.lock().unwrap() = Some(edit.clone());
        if !permit.begin() {
            return Err(Issue::new(
                IssueKind::Cancelled,
                "the caller stopped waiting",
            ));
        }
        if let Some(reason) = self.refusal {
            return Ok(edit::WordEditOutcome::Refused(edit::WordEditRefusal::new(
                reason,
            )));
        }
        let end = edit.start + edit.replacement.encode_utf16().count() as u32;
        // An insert writes an empty span at its offset; a replace rewrites the slice.
        let written = if edit.start == edit.end {
            let current = self.content.current();
            let offset = edit.start.saturating_sub(self.content.start());
            let mut out = String::new();
            let mut units = 0;
            let mut inserted = false;
            for ch in current.chars() {
                if !inserted && units >= offset {
                    out.push_str(&edit.replacement);
                    inserted = true;
                }
                out.push(ch);
                units += ch.len_utf16() as u32;
            }
            if !inserted {
                out.push_str(&edit.replacement);
            }
            out
        } else {
            edit.replacement.clone()
        };
        *self.content.applied.lock().unwrap() = Some(written);
        if self.unreadable_after.load(Ordering::SeqCst) {
            self.content.unreadable.store(true, Ordering::SeqCst);
        }
        Ok(edit::WordEditOutcome::Applied(edit::WordEditReceipt {
            document_id: edit.document_id.clone(),
            start: edit.start,
            end,
            hash: None,
            replacement_verified: true,
            undo_record_closed: true,
            effects: edit::WordEditEffects {
                focus_changed: false,
                selection_known: true,
                selection_start: end,
                selection_end: end,
            },
        }))
    }

    fn apply_and_undo(
        &self,
        _: edit::WordEdit,
        _: Option<Instant>,
        _: &common::Cancel,
        _: crate::adapters::live::WritePermit,
    ) -> Result<edit::WordRoundTrip, Issue> {
        Err(Issue::new(
            IssueKind::Unsupported,
            "a content apply never runs the round trip",
        ))
    }
}

fn apply_setup(
    text: &str,
) -> (
    WordContentReader,
    Arc<FakeContentBackend>,
    edit::WordEditor,
    Arc<FakeEditBackend>,
    WordContentSlice,
    String,
) {
    let content = FakeContentBackend::with(text);
    let reader = WordContentReader::with_backend(content.clone());
    let slice = slice(&reader, None, None);
    let reference = word_ref(&slice.document.id, slice.target, slice.chunk_start);
    let backend = FakeEditBackend::for_content(&content);
    let editor = edit::WordEditor::with_backend(backend.clone());
    (reader, content, editor, backend, slice, reference)
}

#[test]
fn an_apply_writes_the_slice_the_ref_names_and_returns_the_new_version() {
    let (reader, content, editor, backend, slice, reference) = apply_setup("hello");
    let request = WordContentEdit {
        reference: reference.clone(),
        op: contracts::EditOp::Replace,
        value: "world".into(),
        position: contracts::InsertPosition::Before,
    };
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &request,
            None,
            &common::Cancel::default(),
        )
        .expect("the fake write");
    let WordContentApply::Applied(applied) = outcome else {
        panic!("expected an applied edit, got {outcome:?}");
    };
    assert!(applied.verified);
    assert!(applied.undo_record_closed);
    assert_eq!(applied.document_id, slice.document.id);
    assert_eq!((applied.chunk_start, applied.chunk_end), (120, 125));
    let hash = applied.hash.expect("a fresh read after the write");
    assert_ne!(hash, slice.hash, "the version follows the write");
    assert_eq!(content.current(), "world");
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!((seen.start, seen.end), (120, 125));
    assert_eq!(seen.expected_hash, slice.hash);
    assert!(
        !seen.require_selection,
        "a range edit, not a selection edit"
    );
    assert!(!seen.continues);
    assert_eq!(
        applied.effects,
        edit::WordEditEffects {
            focus_changed: false,
            selection_known: true,
            selection_start: 125,
            selection_end: 125,
        }
    );
}

#[test]
fn a_ref_this_reader_did_not_issue_is_refused_before_any_write() {
    let (reader, _, editor, backend, _, _) = apply_setup("hello");
    let outcome = reader.apply(
        &word_context(),
        &editor,
        &WordContentEdit {
            reference: "word:0000000000000000000000000000000000000000:selection:120".into(),
            op: contracts::EditOp::Replace,
            value: "world".into(),
            position: contracts::InsertPosition::Before,
        },
        None,
        &common::Cancel::default(),
    );
    assert!(outcome.is_err(), "an unknown ref is a read failure");
    assert_eq!(
        backend.calls.load(Ordering::SeqCst),
        0,
        "nothing was written"
    );
}

#[test]
fn a_target_that_moved_between_the_read_and_the_apply_is_located_by_text_and_written() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    content.start_shift.store(10, Ordering::SeqCst);
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("the relocated write");
    let WordContentApply::Applied(applied) = outcome else {
        panic!("expected an applied edit, got {outcome:?}");
    };
    assert_eq!(applied.chunk_start, 130);
    assert_eq!(content.current(), "world");
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!((seen.start, seen.end), (130, 135));
    assert_eq!((seen.check_start, seen.check_end), (130, 135));
}

#[test]
fn text_that_shifted_earlier_in_the_target_is_located_by_text() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    // The user typed two units before the slice between the read and the apply.
    *content.applied.lock().unwrap() = Some("xxhello".into());
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("the relocated write");
    let WordContentApply::Applied(applied) = outcome else {
        panic!("expected an applied edit, got {outcome:?}");
    };
    assert_eq!(applied.chunk_start, 122);
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!((seen.start, seen.end), (122, 127));
    assert_eq!(
        seen.expected_hash,
        super::super::selection_hash(&seen.document_id, "hello", 122, 127, false)
    );
}

#[test]
fn text_appended_after_the_slice_keeps_the_recorded_offset() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    *content.applied.lock().unwrap() = Some("hello world".into());
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("the write at the recorded offset");
    let WordContentApply::Applied(applied) = outcome else {
        panic!("expected an applied edit, got {outcome:?}");
    };
    assert_eq!(applied.chunk_start, 120);
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!((seen.start, seen.end), (120, 125));
}

#[test]
fn a_relocation_over_a_private_key_masks_it_instead_of_echoing_it() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    *content.applied.lock().unwrap() = Some("-----BEGIN PRIVATE KEY----- secret".into());
    let edit = WordContentEdit {
        reference,
        op: contracts::EditOp::Replace,
        value: "world".into(),
        position: contracts::InsertPosition::Before,
    };
    let checked = reader
        .check(&word_context(), &edit, None, &common::Cancel::default())
        .expect("a refusal is not an error");
    let Some(WordContentApply::TargetChanged { current }) = checked else {
        panic!("expected a conflict, got {checked:?}");
    };
    assert!(current.contains("[redacted private key]"));
    assert!(!current.contains("secret"));
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &edit,
            None,
            &common::Cancel::default(),
        )
        .expect("a refusal is not an error");
    assert_eq!(outcome, WordContentApply::TargetChanged { current });
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn a_backward_relocation_scan_stops_at_its_window_and_ignores_a_later_key() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    // The slice moved to 20; a private-key block sits after the recorded 120, and the backend's
    // chunk fetch overruns the backward window into it.
    content
        .start_shift
        .store((-100i32) as u32, Ordering::SeqCst);
    *content.applied.lock().unwrap() = Some(format!(
        "hello{}-----BEGIN PRIVATE KEY-----\nMIIB",
        "x".repeat(200)
    ));
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("the relocated write");
    assert!(matches!(outcome, WordContentApply::Applied(_)));
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!((seen.start, seen.end), (20, 25));
}

#[test]
fn text_removed_from_the_target_is_target_changed_with_the_current_text() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    *content.applied.lock().unwrap() = Some("goodbye".into());
    let edit = WordContentEdit {
        reference,
        op: contracts::EditOp::Replace,
        value: "world".into(),
        position: contracts::InsertPosition::Before,
    };
    let outcome = reader
        .check(&word_context(), &edit, None, &common::Cancel::default())
        .expect("a refusal is not an error");
    let current = "goodbye".to_string();
    assert_eq!(
        outcome,
        Some(WordContentApply::TargetChanged {
            current: current.clone()
        })
    );
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &edit,
            None,
            &common::Cancel::default(),
        )
        .expect("a refusal is not an error");
    assert_eq!(outcome, WordContentApply::TargetChanged { current });
    assert_eq!(
        backend.calls.load(Ordering::SeqCst),
        0,
        "nothing was written"
    );
}

#[test]
fn a_target_clamped_to_a_moved_start_maps_the_match_to_its_real_offset() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    // The slice now sits after two units, and the target's start shifts right between locate's
    // first read (call 2) and the relocation scan's first read (call 3), which clamps the scan.
    *content.applied.lock().unwrap() = Some("yyhello".into());
    *content.shift_at.lock().unwrap() = Some((3, 10));
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("the relocated write");
    let WordContentApply::Applied(applied) = outcome else {
        panic!("expected an applied edit, got {outcome:?}");
    };
    assert_eq!(applied.chunk_start, 132);
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!(
        (seen.start, seen.end),
        (132, 137),
        "offsets are counted from the chunk's reported position, not the requested one"
    );
}

#[test]
fn a_target_that_moves_mid_scan_restarts_from_its_new_position() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    *content.applied.lock().unwrap() = Some(format!("{}hello", "x".repeat(CHUNK_UNITS as usize)));
    // Call 4 is the scan's second chunk read; shifting the target start right by 3200 there
    // makes the backend clamp the requested start, so the scan restarts at the new position.
    *content.shift_at.lock().unwrap() = Some((4, 3200));
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("the restarted scan");
    let WordContentApply::Applied(applied) = outcome else {
        panic!("expected an applied edit, got {outcome:?}");
    };
    let expected = 120 + 3200 + CHUNK_UNITS;
    assert!(applied.verified);
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!((seen.start, seen.end), (expected, expected + 5));
}

#[test]
fn a_collapsed_selection_still_locates_the_slice_in_the_body() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    // The user clicked to the end of the word after the read, collapsing the selection.
    *content.selection_bounds.lock().unwrap() = Some((125, 125));
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("the relocated write");
    let WordContentApply::Applied(applied) = outcome else {
        panic!("expected an applied edit, got {outcome:?}");
    };
    assert_eq!(applied.chunk_start, 120);
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!((seen.start, seen.end), (120, 125));
    assert_eq!(content.current(), "world");
}

#[test]
fn a_moved_selection_still_locates_the_slice_in_the_body() {
    let content = FakeContentBackend::with("hello goodbye");
    *content.selection_bounds.lock().unwrap() = Some((120, 125));
    let reader = WordContentReader::with_backend(content.clone());
    let slice = slice(&reader, None, None);
    assert_eq!(slice.text, "hello");
    let reference = word_ref(&slice.document.id, slice.target, slice.chunk_start);
    let backend = FakeEditBackend::for_content(&content);
    let editor = edit::WordEditor::with_backend(backend.clone());
    // The user clicked onto another word after the read.
    *content.selection_bounds.lock().unwrap() = Some((126, 133));
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("the relocated write");
    let WordContentApply::Applied(applied) = outcome else {
        panic!("expected an applied edit, got {outcome:?}");
    };
    assert_eq!(applied.chunk_start, 120);
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!((seen.start, seen.end), (120, 125));
}

#[test]
fn an_empty_slice_is_refused_for_apply() {
    let content = FakeContentBackend::with("");
    let reader = WordContentReader::with_backend(content.clone());
    let slice = slice_of(&reader, Some(WordTarget::Paragraph), None, None);
    assert_eq!(slice.text, "");
    let reference = word_ref(&slice.document.id, slice.target, slice.chunk_start);
    let backend = FakeEditBackend::for_content(&content);
    let editor = edit::WordEditor::with_backend(backend.clone());
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("a refusal is not an error");
    assert_eq!(
        outcome,
        WordContentApply::NotDone(edit::WordEditReason::EmptyTarget)
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn a_certificate_header_split_across_a_fetch_chunk_is_not_taken_for_a_private_key() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    let header = "-----BEGIN CERTIFICATE-----";
    // The fetch boundary falls inside the header, after the `-----BEGIN ` literal.
    let prefix = "x".repeat(CHUNK_UNITS as usize - 14);
    let text = format!("{prefix}{header}\nMIIB\n-----END CERTIFICATE-----\nhello");
    let expected = 120 + text.encode_utf16().count() as u32 - 5;
    *content.applied.lock().unwrap() = Some(text);
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("the relocated write");
    let WordContentApply::Applied(applied) = outcome else {
        panic!("expected an applied edit, got {outcome:?}");
    };
    assert!(applied.verified);
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!((seen.start, seen.end), (expected, expected + 5));
}

#[test]
fn a_scan_restarts_from_the_requested_start_after_the_target_shrinks() {
    let content = FakeContentBackend::with(&format!("{}hello", "x".repeat(CHUNK_UNITS as usize)));
    let reader = WordContentReader::with_backend(content.clone());
    // The scan's second chunk (call 2) sees the target moved left by 100 units, so the requested
    // 3120 lies past the new end 3025 and the backend clamps it there.
    *content.shift_at.lock().unwrap() = Some((2, -100));
    let scan = reader
        .target_text(
            WordTarget::Selection,
            120,
            u32::MAX,
            None,
            &common::Cancel::default(),
        )
        .expect("the scan reads")
        .expect("a target");
    assert_eq!(scan.base, 120);
    assert!(!scan.text.is_empty(), "the restart keeps the target's text");
    assert!(scan.text.ends_with("hello"));
    assert_eq!(
        utf16_find_all(&scan.text, "hello"),
        vec![scan.text.encode_utf16().count() as u32 - 5],
        "the match is found in the restarted scan"
    );
}

#[test]
fn a_body_scan_that_moves_mid_scan_restarts_from_its_window_start() {
    let content = FakeContentBackend::with(&format!("{}{}", "p".repeat(4_880), "q".repeat(5_120)));
    let reader = WordContentReader::with_backend(content.clone());
    // The body runs 120..10120. The scan starts at 5000 and reads 3000 units; call 2 shifts the
    // body start right by 10, leaving the requested 8000 inside the new bounds.
    *content.shift_at.lock().unwrap() = Some((2, 10));
    let scan = reader
        .target_text(
            WordTarget::Body,
            5_000,
            u32::MAX,
            None,
            &common::Cancel::default(),
        )
        .expect("the scan reads")
        .expect("a body");
    assert_eq!(
        scan.base, 5_000,
        "the window start is kept, not the body's own start"
    );
    assert_eq!(scan.text.encode_utf16().count() as u32, 10_130 - 5_000);
}

#[test]
fn a_window_ending_inside_a_surrogate_pair_stops_cleanly() {
    let content = FakeContentBackend::with("abcd\u{1F600}efgh");
    let reader = WordContentReader::with_backend(content.clone());
    // The window ends after four BMP units; the next character is a two-unit surrogate pair
    // that must not trigger a re-read at end - 1 and a no-progress error.
    let scan = reader
        .target_text(WordTarget::Body, 120, 125, None, &common::Cancel::default())
        .expect("the scan reads")
        .expect("a body");
    assert_eq!(scan.base, 120);
    assert_eq!(scan.text, "abcd");
}

#[test]
fn a_backward_scan_covers_the_overlap_tail_of_a_long_slice() {
    let slice_text = "\u{1F600}".repeat(1_000);
    let recorded_start = 120 + 262_144;
    let content = FakeContentBackend::with(&format!("{}{slice_text}", "x".repeat(262_144)));
    *content.selection_bounds.lock().unwrap() = Some((recorded_start, recorded_start + 2_000));
    let reader = WordContentReader::with_backend(content.clone());
    let issued = slice(&reader, None, None);
    assert_eq!(issued.text.chars().count(), 1_000);
    let reference = word_ref(&issued.document.id, issued.target, issued.chunk_start);
    let backend = FakeEditBackend::for_content(&content);
    let editor = edit::WordEditor::with_backend(backend.clone());
    // The slice now starts 100 units before the recorded offset, straddling it with a
    // 2000-unit tail past the 256 K cap.
    *content.applied.lock().unwrap() = Some(format!(
        "{}{slice_text}{}",
        "a".repeat(262_044),
        "b".repeat(100)
    ));
    *content.selection_bounds.lock().unwrap() = Some((264_264, 264_264));
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("the relocated write");
    assert!(matches!(outcome, WordContentApply::Applied(_)));
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!(
        (seen.start, seen.end),
        (recorded_start - 100, recorded_start - 100 + 2_000)
    );
}

#[test]
fn text_shifted_more_than_eight_kib_earlier_is_still_located() {
    let content = FakeContentBackend::with(&format!("{}hello", "x".repeat(20_000)));
    *content.selection_bounds.lock().unwrap() = Some((20_120, 20_125));
    let reader = WordContentReader::with_backend(content.clone());
    let slice = slice(&reader, None, None);
    assert_eq!(slice.text, "hello");
    let reference = word_ref(&slice.document.id, slice.target, slice.chunk_start);
    let backend = FakeEditBackend::for_content(&content);
    let editor = edit::WordEditor::with_backend(backend.clone());
    // The user deleted ten thousand units before the slice and clicked elsewhere.
    *content.applied.lock().unwrap() = Some(format!("{}hello", "x".repeat(10_000)));
    *content.selection_bounds.lock().unwrap() = Some((20_125, 20_125));
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("the relocated write");
    let WordContentApply::Applied(applied) = outcome else {
        panic!("expected an applied edit, got {outcome:?}");
    };
    assert!(applied.verified);
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!((seen.start, seen.end), (10_120, 10_125));
}

#[test]
fn a_caret_moved_into_a_header_still_locates_the_body_slice() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    // The user clicked into a header after the read: the live selection is now empty and in a
    // non-body story, while the body slice is unchanged.
    content.story.store(6, Ordering::SeqCst);
    *content.selection_bounds.lock().unwrap() = Some((125, 125));
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("the relocated write");
    let WordContentApply::Applied(applied) = outcome else {
        panic!("expected an applied edit, got {outcome:?}");
    };
    assert!(applied.verified);
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!((seen.start, seen.end), (120, 125));
    assert_eq!(content.current(), "world");
}

#[test]
fn a_header_selection_is_not_scanned_as_body_offsets() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    // The caret moved into a header whose text holds the slice near the recorded offset, while
    // the body slice moved to 320; header offsets must not be compared with body offsets.
    content.story.store(6, Ordering::SeqCst);
    *content.applied.lock().unwrap() = Some(format!("{}hello", "x".repeat(200)));
    *content.selection_text.lock().unwrap() = Some("Xhello".into());
    *content.selection_bounds.lock().unwrap() = Some((121, 127));
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("the relocated write");
    assert!(matches!(outcome, WordContentApply::Applied(_)));
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!((seen.start, seen.end), (320, 325));
}

#[test]
fn a_nearer_earlier_duplicate_wins_over_a_farther_later_one() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    // The user deleted a hundred units before the slice: the body now starts at 20 and holds
    // `hello` at 50 (70 before the recorded 120) and at 200 (80 after).
    content
        .start_shift
        .store((-100i32) as u32, Ordering::SeqCst);
    *content.applied.lock().unwrap() =
        Some(format!("{}hello{}hello", "x".repeat(30), "y".repeat(145)));
    *content.selection_bounds.lock().unwrap() = Some((205, 205));
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("the relocated write");
    assert!(matches!(outcome, WordContentApply::Applied(_)));
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!((seen.start, seen.end), (50, 55));
}

#[test]
fn a_target_whose_bounds_change_mid_scan_restarts_from_its_new_start() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    // The slice moved to 3110 after a paste; the target start then moves right by 10 while the
    // scan's second chunk is read (call 4), shifting the slice to 3120. The requested position
    // stays inside the new bounds, so only the changed bounds reveal the move.
    *content.applied.lock().unwrap() =
        Some(format!("{}hello{}", "x".repeat(2990), "y".repeat(100)));
    *content.shift_at.lock().unwrap() = Some((4, 10));
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("the restarted scan");
    assert!(matches!(outcome, WordContentApply::Applied(_)));
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!((seen.start, seen.end), (3120, 3125));
}

#[test]
fn a_conflict_window_starting_inside_a_private_key_is_refused_without_echoing_it() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    // The body now starts at 20 and a private key spans the recorded 120; the slice text is
    // gone, so the conflict window would otherwise start inside the key body.
    content
        .start_shift
        .store((-100i32) as u32, Ordering::SeqCst);
    let secret = "A".repeat(200);
    *content.applied.lock().unwrap() = Some(format!(
        "-----BEGIN PRIVATE KEY-----\n{secret}\n-----END PRIVATE KEY-----"
    ));
    let edit = WordContentEdit {
        reference,
        op: contracts::EditOp::Replace,
        value: "world".into(),
        position: contracts::InsertPosition::Before,
    };
    for error in [
        reader
            .check(&word_context(), &edit, None, &common::Cancel::default())
            .unwrap_err(),
        reader
            .apply(
                &word_context(),
                &editor,
                &edit,
                None,
                &common::Cancel::default(),
            )
            .unwrap_err(),
    ] {
        assert_eq!(error.kind, IssueKind::Failed);
        assert!(error.message.contains("private key"));
        assert!(!error.message.contains(&secret[..40]));
    }
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn a_slice_issued_in_a_header_story_is_refused_as_not_body_text() {
    let mut content = FakeContentBackend::with("hello");
    Arc::get_mut(&mut content)
        .unwrap()
        .story
        .store(6, Ordering::SeqCst);
    let reader = WordContentReader::with_backend(content.clone());
    let slice = slice(&reader, None, None);
    assert!(!slice.editable);
    let reference = word_ref(&slice.document.id, slice.target, slice.chunk_start);
    let backend = FakeEditBackend::for_content(&content);
    let editor = edit::WordEditor::with_backend(backend.clone());
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("a refusal is not an error");
    assert_eq!(
        outcome,
        WordContentApply::NotDone(edit::WordEditReason::NotBodyText)
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn a_partial_private_key_header_is_still_refused_but_another_label_is_not() {
    for partial in [
        "-----BEGIN ",
        "-----BEGIN RSA PRIVA",
        "-----BEGIN ENCRYPTED PRIVATE KEY",
    ] {
        assert!(ends_inside_private_key(partial), "{partial:?}");
    }
    for partial in [
        "-----BEGIN CERT",
        "-----BEGIN PGP SIG",
        "-----BEGIN X509 CERT",
    ] {
        assert!(!ends_inside_private_key(partial), "{partial:?}");
    }
}

#[test]
fn check_passes_an_apply_that_would_write() {
    let (reader, _, _, _, _, reference) = apply_setup("hello");
    let edit = WordContentEdit {
        reference,
        op: contracts::EditOp::Replace,
        value: "world".into(),
        position: contracts::InsertPosition::Before,
    };
    let outcome = reader
        .check(&word_context(), &edit, None, &common::Cancel::default())
        .expect("a pre-flight read");
    assert_eq!(outcome, None);
}

#[test]
fn the_nearest_of_repeated_slice_text_is_chosen_and_utf16_offsets_are_counted() {
    assert_eq!(utf16_find_all("hello hello", "hello"), vec![0, 6]);
    assert_eq!(
        utf16_find_all("aaaaa", "aaa"),
        vec![0, 1, 2],
        "overlapping occurrences are all reported"
    );
    // A surrogate pair is two UTF-16 units.
    assert_eq!(utf16_find_all("\u{1F600}a\u{1F600}a", "a"), vec![2, 5]);
    assert_eq!(pick_match(&[0, 6], 5, 0), Some(6));
    assert_eq!(
        pick_match(&[0, 6], 3, 0),
        Some(0),
        "the earliest wins a tie"
    );
    assert_eq!(pick_match(&[10], 120, 112), Some(10));
    assert_eq!(pick_match(&[], 120, 0), None);
}

#[test]
fn a_read_only_slice_and_a_gate_refusal_are_not_done() {
    let mut content = FakeContentBackend::with("hello");
    Arc::get_mut(&mut content).unwrap().protected = true;
    let reader = WordContentReader::with_backend(content.clone());
    let read_only_slice = slice(&reader, None, None);
    let reference = word_ref(
        &read_only_slice.document.id,
        read_only_slice.target,
        read_only_slice.chunk_start,
    );
    let backend = FakeEditBackend::for_content(&content);
    let editor = edit::WordEditor::with_backend(backend.clone());
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference: reference.clone(),
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("a refusal is not an error");
    assert_eq!(
        outcome,
        WordContentApply::NotDone(edit::WordEditReason::ReadOnly)
    );
    assert_eq!(backend.calls.load(Ordering::SeqCst), 0);

    let composing_content = FakeContentBackend::with("hello");
    let composing_reader = WordContentReader::with_backend(composing_content.clone());
    let composing_slice = slice(&composing_reader, None, None);
    let composing_reference = word_ref(
        &composing_slice.document.id,
        composing_slice.target,
        composing_slice.chunk_start,
    );
    let mut backend = FakeEditBackend::for_content(&composing_content);
    Arc::get_mut(&mut backend).unwrap().refusal = Some(edit::WordEditReason::ImeComposing);
    let editor = edit::WordEditor::with_backend(backend);
    let outcome = composing_reader
        .apply(
            &word_context(),
            &editor,
            &WordContentEdit {
                reference: composing_reference,
                op: contracts::EditOp::Replace,
                value: "world".into(),
                position: contracts::InsertPosition::Before,
            },
            None,
            &common::Cancel::default(),
        )
        .expect("a refusal is not an error");
    assert_eq!(
        outcome,
        WordContentApply::NotDone(edit::WordEditReason::ImeComposing)
    );
}

#[test]
fn an_insert_writes_an_empty_span_before_the_slice_text() {
    let (reader, content, editor, backend, slice, reference) = apply_setup("hello");
    let request = WordContentEdit {
        reference,
        op: contracts::EditOp::Insert,
        value: "> ".into(),
        position: contracts::InsertPosition::Before,
    };
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &request,
            None,
            &common::Cancel::default(),
        )
        .expect("the fake write");
    let WordContentApply::Applied(applied) = outcome else {
        panic!("expected an applied insert, got {outcome:?}");
    };
    assert!(applied.verified);
    assert_eq!(applied.chunk_start, 120);
    assert_eq!(content.current(), "> hello");
    let hash = applied.hash.expect("a fresh read after the insert");
    assert_eq!(
        hash,
        super::super::selection_hash(&slice.document.id, "> hello", 120, 127, false)
    );
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!((seen.start, seen.end), (120, 120));
    assert_eq!(seen.replacement, "> ");
}

#[test]
fn an_insert_after_a_relocated_slice_writes_at_its_relocated_end() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    content.start_shift.store(10, Ordering::SeqCst);
    let request = WordContentEdit {
        reference,
        op: contracts::EditOp::Insert,
        value: " world".into(),
        position: contracts::InsertPosition::After,
    };
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &request,
            None,
            &common::Cancel::default(),
        )
        .expect("the relocated insert");
    let WordContentApply::Applied(applied) = outcome else {
        panic!("expected an applied insert, got {outcome:?}");
    };
    assert!(applied.verified);
    assert_eq!(content.current(), "hello world");
    assert_eq!(applied.chunk_start, 130);
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!(
        (seen.start, seen.end),
        (135, 135),
        "an after insert writes an empty span at the relocated slice's end"
    );
    assert_eq!(
        (seen.check_start, seen.check_end),
        (130, 135),
        "the gate verifies the relocated slice"
    );
    assert_eq!(seen.replacement, " world");
}

#[test]
fn an_insert_after_the_slice_writes_at_its_end_and_still_hashes_the_slice() {
    let (reader, content, editor, backend, _, reference) = apply_setup("hello");
    let request = WordContentEdit {
        reference,
        op: contracts::EditOp::Insert,
        value: " world".into(),
        position: contracts::InsertPosition::After,
    };
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &request,
            None,
            &common::Cancel::default(),
        )
        .expect("the fake write");
    let WordContentApply::Applied(applied) = outcome else {
        panic!("expected an applied insert, got {outcome:?}");
    };
    assert!(applied.verified);
    assert_eq!(content.current(), "hello world");
    assert_eq!(applied.chunk_start, 120);
    let seen = backend
        .seen
        .lock()
        .unwrap()
        .clone()
        .expect("the editor saw");
    assert_eq!(
        (seen.start, seen.end),
        (125, 125),
        "an after insert writes an empty span at the slice's end"
    );
    assert_eq!(
        (seen.check_start, seen.check_end),
        (120, 125),
        "the gate still verifies the slice the ref named"
    );
    assert_eq!(seen.replacement, " world");
}

#[test]
fn a_failed_re_read_after_an_insert_names_the_ref_the_reader_issued() {
    // The post-write re-read can fail (Word busy). The receipt's ref must still name the
    // position the reader issued; an insert-after write starts at the slice's end, which no
    // read issued, so handing that back would make the next read refuse the ref (#546 review F2).
    let (reader, content, editor, backend, slice, reference) = apply_setup("hello");
    backend.unreadable_after.store(true, Ordering::SeqCst);
    let request = WordContentEdit {
        reference,
        op: contracts::EditOp::Insert,
        value: " world".into(),
        position: contracts::InsertPosition::After,
    };
    let outcome = reader
        .apply(
            &word_context(),
            &editor,
            &request,
            None,
            &common::Cancel::default(),
        )
        .expect("the fake write");
    let WordContentApply::Applied(applied) = outcome else {
        panic!("expected an applied insert, got {outcome:?}");
    };
    assert_eq!(content.current(), "hello world");
    assert_eq!(
        applied.chunk_start, slice.chunk_start,
        "the ref names the start the read issued, not the write offset"
    );
    assert!(applied.hash.is_none(), "no fresh version without a re-read");
}
