use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use driver::Platform;

use super::*;
use crate::readers::{LiveHandle, PageProvider, ViewedPage};
use contracts::IssueKind;

#[derive(Default)]
struct FakeBackend {
    snapshot: Mutex<Option<WpsSnapshot>>,
    calls: AtomicUsize,
    delay: Duration,
}

impl FakeBackend {
    fn with(snapshot: WpsSnapshot) -> Arc<Self> {
        Arc::new(Self {
            snapshot: Mutex::new(Some(snapshot)),
            ..Self::default()
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl WpsBackend for FakeBackend {
    fn snapshot(
        &self,
        _: WpsApp,
        _: Option<&Path>,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<WpsSnapshot>, Issue> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        if cancel.is_cancelled() {
            return Err(Issue::new(IssueKind::Cancelled, "cancelled in the worker"));
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(Issue::new(IssueKind::OverBudget, "deadline in the worker"));
        }
        Ok(self.snapshot.lock().unwrap().clone())
    }
}

#[derive(Default)]
struct FakePdf {
    path: Option<PathBuf>,
    page: Option<ViewedPage>,
    calls: AtomicUsize,
    /// The window binding the provider forwarded to the page read (#423).
    binding: Mutex<Option<(Option<driver::WindowId>, Option<u64>)>>,
}

impl WpsPdfBackend for FakePdf {
    fn document_path(
        &self,
        _: u32,
        _: Option<Instant>,
        _: &Cancel,
    ) -> Result<Option<PathBuf>, Issue> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.path.clone())
    }

    fn viewed_page(
        &self,
        _: u32,
        window: Option<driver::WindowId>,
        started_at: Option<u64>,
        _: Option<Instant>,
        _: &Cancel,
    ) -> Result<Option<ViewedPage>, Issue> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        *self.binding.lock().unwrap() = Some((window, started_at));
        Ok(self.page)
    }
}

fn context(id: &str, path: Option<&str>) -> ReaderContext {
    ReaderContext {
        app: Some(crate::readers::ReaderApp {
            id: Some(id.into()),
            pid: Some(42),
            ..crate::readers::ReaderApp::default()
        }),
        document_path: path.map(str::to_owned),
        platform: Platform::Windows,
        ..ReaderContext::default()
    }
}

fn state(provider: &WpsPositionProvider, context: &ReaderContext) -> DocumentLiveState {
    let format = wps_app(context).expect("a WPS app").format();
    provider
        .live_state(context, format, None, &Cancel::default())
        .expect("the fake backend reads")
        .expect("a live document")
}

fn writer_snapshot() -> WpsSnapshot {
    WpsSnapshot {
        full_name: r"C:\Users\example\Report.docx".into(),
        name: "Report.docx".into(),
        saved: Some(true),
        page: Some(3),
        pages: Some(10),
        selection: Some("range 5..20, length 15".into()),
        ..WpsSnapshot::default()
    }
}

#[test]
fn a_saved_writer_document_yields_path_page_and_saved_flag() {
    let backend = FakeBackend::with(writer_snapshot());
    let provider = WpsPositionProvider::with_backends(backend, Arc::new(FakePdf::default()));
    let state = state(
        &provider,
        &context(r"C:\Program Files\WPS Office\wps.exe", None),
    );
    assert_eq!(
        state.path.as_deref(),
        Some(Path::new(r"C:\Users\example\Report.docx"))
    );
    assert_eq!(state.display_name.as_deref(), Some("Report.docx"));
    assert!(!state.unsaved);
    assert_eq!(state.saved, Some(true));
    assert_eq!(state.dirty_source.as_deref(), Some(WPS_DIRTY_SOURCE));
    assert_eq!(state.position.page, Some(3));
    assert_eq!(state.position.pages, Some(10));
    assert_eq!(
        state.position.selection.as_deref(),
        Some("range 5..20, length 15")
    );
    assert_eq!(state.position.source.as_deref(), Some("com"));
}

#[test]
fn an_unsaved_document_has_a_display_name_and_no_path() {
    let backend = FakeBackend::with(WpsSnapshot {
        full_name: String::new(),
        path_hint: String::new(),
        name: "Document1".into(),
        saved: Some(false),
        sheet: Some("Sheet1".into()),
        sheets: Some(1),
        ..WpsSnapshot::default()
    });
    let provider = WpsPositionProvider::with_backends(backend, Arc::new(FakePdf::default()));
    let state = provider
        .live_state(
            &context(r"C:\WPS\et.exe", None),
            DocumentFormat::Xlsx,
            None,
            &Cancel::default(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(state.path, None);
    assert!(state.unsaved);
    assert_eq!(state.display_name.as_deref(), Some("Document1"));
    assert_eq!(state.saved, Some(false));
    assert_eq!(state.position.sheet.as_deref(), Some("Sheet1"));
}

#[test]
fn an_unsaved_name_is_never_turned_into_a_path() {
    let backend = FakeBackend::with(WpsSnapshot {
        full_name: "Document1".into(),
        name: "Document1".into(),
        ..WpsSnapshot::default()
    });
    let provider = WpsPositionProvider::with_backends(backend, Arc::new(FakePdf::default()));
    let state = state(&provider, &context("wps.exe", None));
    assert_eq!(state.path, None);
    assert!(state.unsaved);
    assert_eq!(state.display_name.as_deref(), Some("Document1"));
}

#[test]
fn an_empty_full_name_with_a_rooted_path_hint_forms_the_path() {
    let backend = FakeBackend::with(WpsSnapshot {
        full_name: String::new(),
        path_hint: r"C:\Users\example".into(),
        name: "Report.docx".into(),
        saved: Some(true),
        ..WpsSnapshot::default()
    });
    let provider = WpsPositionProvider::with_backends(backend, Arc::new(FakePdf::default()));
    let state = state(&provider, &context("wps.exe", None));
    assert_eq!(
        state.path.as_deref(),
        Some(Path::new(r"C:\Users\example\Report.docx"))
    );
    assert!(!state.unsaved);
}

#[test]
fn a_web_hosted_document_is_saved_with_a_url_and_no_path() {
    let backend = FakeBackend::with(WpsSnapshot {
        full_name: "https://example.sharepoint.com/sites/team/Report.docx".into(),
        name: "Report.docx".into(),
        saved: Some(true),
        ..WpsSnapshot::default()
    });
    let provider = WpsPositionProvider::with_backends(backend, Arc::new(FakePdf::default()));
    let state = state(&provider, &context("wps.exe", None));
    assert_eq!(state.path, None);
    assert!(!state.unsaved);
    assert_eq!(
        state.url.as_deref(),
        Some("https://example.sharepoint.com/sites/team/Report.docx")
    );
}

#[test]
fn a_format_mismatch_does_not_attach() {
    let backend = FakeBackend::with(writer_snapshot());
    let fake = backend.clone() as Arc<dyn WpsBackend>;
    let provider = WpsPositionProvider::with_backends(fake, Arc::new(FakePdf::default()));
    let result = provider
        .live_state(
            &context("wps.exe", None),
            DocumentFormat::Pptx,
            None,
            &Cancel::default(),
        )
        .unwrap();
    assert!(result.is_none());
    assert_eq!(backend.calls(), 0);
}

#[test]
fn a_non_wps_app_and_a_pdf_context_do_not_attach_as_a_document() {
    let backend = FakeBackend::with(writer_snapshot());
    let provider = WpsPositionProvider::with_backends(backend, Arc::new(FakePdf::default()));
    assert!(
        provider
            .live_state(
                &context("winword.exe", None),
                DocumentFormat::Docx,
                None,
                &Cancel::default(),
            )
            .unwrap()
            .is_none()
    );
    assert!(
        provider
            .live_state(
                &context("wps.exe", Some(r"C:\docs\paper.pdf")),
                DocumentFormat::Docx,
                None,
                &Cancel::default(),
            )
            .unwrap()
            .is_none()
    );
    assert!(provider.live_format(&context("wps.exe", None)).is_some());
    assert!(
        provider
            .live_format(&context("notepad.exe", None))
            .is_none()
    );
}

#[test]
fn wps_apps_are_recognized_by_executable_and_name() {
    assert_eq!(
        wps_app(&context(r"C:\WPS\wps.exe", None)),
        Some(WpsApp::Writer)
    );
    assert_eq!(wps_app(&context("et.exe", None)), Some(WpsApp::Spreadsheet));
    assert_eq!(
        wps_app(&context("wpp.exe", None)),
        Some(WpsApp::Presentation)
    );
    let mut named = context("other.exe", None);
    named.app.as_mut().unwrap().name = Some("WPS Spreadsheet".into());
    assert_eq!(wps_app(&named), Some(WpsApp::Spreadsheet));
    assert_eq!(wps_app(&context("wpspdf.exe", None)), None);
}

#[test]
fn wps_office_12_module_is_taken_from_the_focused_document_name() {
    let mut presentation = context(r"C:\Program Files\WPS Office\12\office6\wps.exe", None);
    presentation.app.as_mut().unwrap().window_title = Some("deck.pptx - WPS Office".into());
    assert_eq!(wps_app(&presentation), Some(WpsApp::Presentation));

    let mut spreadsheet = context("wps.exe", None);
    spreadsheet.app.as_mut().unwrap().window_title = Some("budget.xlsx - WPS Office".into());
    assert_eq!(wps_app(&spreadsheet), Some(WpsApp::Spreadsheet));

    let mut writer = context("wps.exe", None);
    writer.app.as_mut().unwrap().window_title = Some("notes.docx - WPS Office".into());
    assert_eq!(wps_app(&writer), Some(WpsApp::Writer));

    let mut path_only = context("wps.exe", Some(r"C:\docs\slides.dps"));
    path_only.app.as_mut().unwrap().window_title = None;
    assert_eq!(wps_app(&path_only), Some(WpsApp::Presentation));
}

#[test]
fn a_wps_writer_body_must_belong_to_the_focused_window_document() {
    let mut writer = context("wps.exe", None);
    writer.app.as_mut().unwrap().name = Some("WPS Office".into());
    writer.app.as_mut().unwrap().window_title = Some("notes.docx - WPS Office".into());
    assert!(wps_document_matches(
        &writer,
        r"C:\docs\notes.docx",
        "",
        "notes.docx"
    ));

    let mut compat = writer.clone();
    compat.app.as_mut().unwrap().window_title = Some("notes.docx [兼容模式] - WPS Office".into());
    assert!(wps_document_matches(
        &compat,
        r"C:\docs\notes.docx",
        "",
        "notes.docx"
    ));

    let mut unsaved = writer.clone();
    unsaved.app.as_mut().unwrap().window_title = Some("文字文稿1 - WPS Office".into());
    assert!(!wps_document_matches(
        &unsaved,
        r"C:\docs\notes.docx",
        "",
        "notes.docx"
    ));

    let mut presentation = writer.clone();
    presentation.app.as_mut().unwrap().window_title = Some("deck.pptx - WPS Office".into());
    assert!(!wps_document_matches(
        &presentation,
        r"C:\docs\notes.docx",
        "",
        "notes.docx"
    ));

    let mut titled = writer.clone();
    titled.app.as_mut().unwrap().window_title = Some("report - final.docx - WPS Office".into());
    assert!(!wps_document_matches(
        &titled,
        r"C:\docs\notes.docx",
        "",
        "notes.docx"
    ));

    // A context that names no document cannot contradict the COM document.
    assert!(wps_document_matches(
        &context("wps.exe", None),
        r"C:\docs\notes.docx",
        "",
        "notes.docx"
    ));
}

#[test]
fn a_path_shaped_or_bare_wps_title_still_matches_the_focused_document() {
    let mut writer = context("wps.exe", None);
    writer.app.as_mut().unwrap().name = Some("WPS Office".into());
    let mut titled = writer.clone();
    titled.app.as_mut().unwrap().window_title = Some(r"C:\docs\notes.docx - WPS Office".into());
    assert_eq!(wps_app(&titled), Some(WpsApp::Writer));
    assert!(wps_document_matches(
        &titled,
        r"C:\docs\notes.docx",
        "",
        "notes.docx"
    ));

    let mut bare = writer.clone();
    bare.app.as_mut().unwrap().window_title = Some(r"C:\docs\notes.docx".into());
    assert!(wps_document_matches(
        &bare,
        r"C:\docs\notes.docx",
        "",
        "notes.docx"
    ));

    let mut bare_name = writer.clone();
    bare_name.app.as_mut().unwrap().window_title = Some("notes.docx".into());
    assert!(wps_document_matches(
        &bare_name,
        r"C:\docs\notes.docx",
        "",
        "notes.docx"
    ));

    // A URL title keeps its query and fragment out of the comparison.
    let mut url = writer.clone();
    url.app.as_mut().unwrap().window_title =
        Some("https://example.sharepoint.com/sites/team/notes.docx?download=1 - WPS Office".into());
    assert!(wps_document_matches(
        &url,
        "https://example.sharepoint.com/sites/team/notes.docx",
        "",
        "notes.docx"
    ));
}

#[test]
fn unsaved_wps_windows_name_their_module() {
    for (title, app) in [
        ("Book1 - WPS Office", WpsApp::Spreadsheet),
        ("工作簿1 - WPS Office", WpsApp::Spreadsheet),
        ("演示文稿1 - WPS Office", WpsApp::Presentation),
        ("Presentation1", WpsApp::Presentation),
        ("文字文稿1 - WPS Office", WpsApp::Writer),
    ] {
        let mut unsaved = context("wps.exe", None);
        unsaved.app.as_mut().unwrap().window_title = Some(title.into());
        assert_eq!(wps_app(&unsaved), Some(app), "{title}");
    }
    // A module-specific app name decides an untitled `wps.exe` window.
    let mut named = context("wps.exe", None);
    named.app.as_mut().unwrap().name = Some("WPS 演示".into());
    named.app.as_mut().unwrap().window_title = Some("无标题".into());
    assert_eq!(wps_app(&named), Some(WpsApp::Presentation));
}

#[test]
fn an_unsaved_title_with_another_app_name_is_checked_against_the_com_document() {
    let mut writer = context("wps.exe", None);
    writer.app.as_mut().unwrap().name = Some("WPS Writer".into());
    writer.app.as_mut().unwrap().window_title = Some("演示文稿1 - WPS Office".into());
    assert_eq!(wps_app(&writer), Some(WpsApp::Presentation));
    assert!(!wps_document_matches(
        &writer,
        r"C:\docs\notes.docx",
        "",
        "notes.docx"
    ));
}

#[test]
fn a_wps_filename_containing_a_hash_keeps_its_module() {
    assert_eq!(
        wps_app(&context("wps.exe", Some(r"C:\docs\Invoice #123.xlsx"))),
        Some(WpsApp::Spreadsheet)
    );
    let mut deck = context("wps.exe", None);
    deck.app.as_mut().unwrap().name = Some("WPS Office".into());
    deck.app.as_mut().unwrap().window_title = Some("deck #2.pptx - WPS Office".into());
    assert_eq!(wps_app(&deck), Some(WpsApp::Presentation));
    assert!(wps_document_matches(
        &deck,
        r"C:\docs\deck #2.pptx",
        "",
        "deck #2.pptx"
    ));
    // A URL's fragment still ends the URL path, not the file name.
    let mut url = context("wps.exe", None);
    url.url = Some("https://example.sharepoint.com/sites/team/deck.pptx#page=2".into());
    url.app.as_mut().unwrap().window_title = None;
    assert_eq!(wps_app(&url), Some(WpsApp::Presentation));
}

#[test]
fn a_longer_file_name_does_not_match_the_com_document() {
    let mut writer = context("wps.exe", None);
    writer.app.as_mut().unwrap().name = Some("WPS Office".into());
    for title in [
        "notes.docx backup.docx - WPS Office",
        "notes.docx (2).docx - WPS Office",
        "notes.docx.pptx - WPS Office",
    ] {
        writer.app.as_mut().unwrap().window_title = Some(title.into());
        assert!(
            !wps_document_matches(&writer, r"C:\docs\notes.docx", "", "notes.docx"),
            "{title}"
        );
    }
    for title in [
        "notes.docx [只读] - WPS Office",
        "notes.docx (只读) - WPS Office",
        "notes.docx* - WPS Office",
    ] {
        writer.app.as_mut().unwrap().window_title = Some(title.into());
        assert!(
            wps_document_matches(&writer, r"C:\docs\notes.docx", "", "notes.docx"),
            "{title}"
        );
    }
}

#[test]
fn a_url_named_wps_document_is_checked_against_the_com_document() {
    let mut cloud = context("wps.exe", None);
    cloud.url = Some("https://example.sharepoint.com/sites/team/notes.docx?download=1".into());
    assert_eq!(wps_app(&cloud), Some(WpsApp::Writer));
    assert!(wps_document_matches(
        &cloud,
        "https://example.sharepoint.com/sites/team/notes.docx",
        "",
        "notes.docx"
    ));
    assert!(!wps_document_matches(
        &cloud,
        r"C:\docs\Report.docx",
        "",
        "Report.docx"
    ));
}

#[test]
fn same_named_wps_documents_in_different_folders_do_not_match() {
    let mut one = context("wps.exe", Some(r"C:\a\notes.docx"));
    one.app.as_mut().unwrap().name = Some("WPS Office".into());
    one.app.as_mut().unwrap().window_title = Some("notes.docx - WPS Office".into());
    assert!(!wps_document_matches(
        &one,
        r"C:\b\notes.docx",
        "",
        "notes.docx"
    ));
    assert!(!wps_document_matches(
        &one,
        r"D:\a\notes.docx",
        "",
        "notes.docx"
    ));
    // The same path with another separator or ASCII case matches.
    assert!(wps_document_matches(
        &one,
        "c:/A/Notes.docx",
        "",
        "Notes.docx"
    ));
    assert!(wps_document_matches(
        &one,
        r"C:\a\notes.docx",
        "",
        "notes.docx"
    ));
}

#[test]
fn editor_markers_do_not_refuse_the_focused_wps_document() {
    let mut writer = context("wps.exe", None);
    writer.app.as_mut().unwrap().name = Some("WPS Office".into());
    for title in [
        "notes.docx* [兼容模式] - WPS Office",
        "● notes.docx - WPS Office",
        "notes.docx • - WPS Office",
        "notes.docx 已修改 - WPS Office",
        "notes.docx 未保存 - WPS Office",
        "notes.docx [Modified] - WPS Office",
        "notes.docx* (只读) - WPS Office",
    ] {
        writer.app.as_mut().unwrap().window_title = Some(title.into());
        assert!(
            wps_document_matches(&writer, r"C:\docs\notes.docx", "", "notes.docx"),
            "{title}"
        );
    }
}

#[test]
fn a_document_name_with_repeated_or_full_width_space_still_matches() {
    let mut writer = context("wps.exe", None);
    writer.app.as_mut().unwrap().name = Some("WPS Office".into());
    for (title, full, name) in [
        (
            "Q3  Budget.docx - WPS Office",
            r"C:\docs\Q3  Budget.docx",
            "Q3  Budget.docx",
        ),
        (
            "2026　年度报告.docx - WPS Office",
            r"C:\docs\2026　年度报告.docx",
            "2026　年度报告.docx",
        ),
    ] {
        writer.app.as_mut().unwrap().window_title = Some(title.into());
        assert!(wps_document_matches(&writer, full, "", name), "{title}");
    }
}

#[test]
fn real_file_names_containing_marker_text_still_match() {
    let mut writer = context("wps.exe", None);
    writer.app.as_mut().unwrap().name = Some("WPS Office".into());
    for name in [
        "未保存的草稿.docx",
        "Project • Plan.docx",
        "[Modified] notes.docx",
        "已修改.docx",
    ] {
        writer.app.as_mut().unwrap().window_title = Some(format!("{name} - WPS Office"));
        let full = format!(r"C:\docs\{name}");
        assert!(wps_document_matches(&writer, &full, "", name), "{name}");
        assert!(
            !wps_document_matches(&writer, r"C:\docs\notes.docx", "", "notes.docx"),
            "{name}"
        );
    }
}

#[test]
fn a_wrapped_wps_document_title_still_matches() {
    let mut writer = context("wps.exe", None);
    writer.app.as_mut().unwrap().name = Some("WPS Office".into());
    for title in ["(notes.docx) - WPS Office", "[notes.docx] - WPS Office"] {
        writer.app.as_mut().unwrap().window_title = Some(title.into());
        assert_eq!(wps_app(&writer), Some(WpsApp::Writer), "{title}");
        assert!(
            wps_document_matches(&writer, r"C:\docs\notes.docx", "", "notes.docx"),
            "{title}"
        );
    }
}

#[test]
fn a_full_wps_location_decides_when_both_sides_have_one() {
    // COM full_name empty with a rooted path_hint: the formed path is compared.
    let mut with_path = context("wps.exe", Some(r"C:\a\notes.docx"));
    with_path.app.as_mut().unwrap().name = Some("WPS Office".into());
    with_path.app.as_mut().unwrap().window_title = Some("notes.docx - WPS Office".into());
    assert!(!wps_document_matches(&with_path, "", r"C:\b", "notes.docx"));
    assert!(wps_document_matches(&with_path, "", r"C:\a", "notes.docx"));

    // A path-shaped title gives the focused location.
    let mut titled = context("wps.exe", None);
    titled.app.as_mut().unwrap().name = Some("WPS Office".into());
    titled.app.as_mut().unwrap().window_title = Some(r"C:\a\notes.docx - WPS Office".into());
    assert!(!wps_document_matches(
        &titled,
        r"C:\b\notes.docx",
        "",
        "notes.docx"
    ));
    assert!(wps_document_matches(
        &titled,
        "c:/A/Notes.docx",
        "",
        "Notes.docx"
    ));

    // Two URLs are compared by their normalized URL.
    let mut cloud = context("wps.exe", None);
    cloud.url = Some("https://siteA/team/notes.docx".into());
    assert!(!wps_document_matches(
        &cloud,
        "https://siteB/team/notes.docx",
        "",
        "notes.docx"
    ));
    assert!(wps_document_matches(
        &cloud,
        "https://sitea/team/notes.docx?x=1",
        "",
        "notes.docx"
    ));
}

#[test]
fn a_wps_title_separator_without_a_leading_space_still_names_the_document() {
    let mut writer = context("wps.exe", None);
    writer.app.as_mut().unwrap().window_title = Some("notes.docx -WPS Office".into());
    assert_eq!(wps_app(&writer), Some(WpsApp::Writer));
    assert!(wps_document_matches(
        &writer,
        r"C:\docs\notes.docx",
        "",
        "notes.docx"
    ));
    assert!(!wps_document_matches(
        &writer,
        r"C:\docs\report.docx",
        "",
        "report.docx"
    ));

    // A path-shaped title with the same suffix keys the document path.
    let mut titled = writer.clone();
    titled.app.as_mut().unwrap().window_title = Some(r"C:\a\notes.docx -WPS Office".into());
    assert!(!wps_document_matches(
        &titled,
        r"C:\b\notes.docx",
        "",
        "notes.docx"
    ));
    assert!(wps_document_matches(
        &titled,
        r"C:\a\notes.docx",
        "",
        "notes.docx"
    ));

    // A titled window whose title names no document cannot be confirmed.
    let mut unnamed = context("wps.exe", None);
    unnamed.app.as_mut().unwrap().name = Some("WPS Office".into());
    unnamed.app.as_mut().unwrap().window_title = Some("无标题".into());
    assert!(!wps_document_matches(
        &unnamed,
        r"C:\docs\notes.docx",
        "",
        "notes.docx"
    ));
}

#[test]
fn attached_wps_editor_markers_do_not_refuse_the_focused_document() {
    let mut writer = context("wps.exe", None);
    writer.app.as_mut().unwrap().name = Some("WPS Office".into());
    for title in [
        "notes.docx[兼容模式] - WPS Office",
        "notes.docx*(只读) - WPS Office",
        "●notes.docx - WPS Office",
        "notes.docx[兼容模式]",
    ] {
        writer.app.as_mut().unwrap().window_title = Some(title.into());
        assert!(
            wps_document_matches(&writer, r"C:\docs\notes.docx", "", "notes.docx"),
            "{title}"
        );
    }
}

#[test]
fn attached_parenthesized_markers_keep_the_module_and_whole_title() {
    for (title, app) in [
        ("deck.pptx(只读) - WPS Office", WpsApp::Presentation),
        ("budget.xlsx(只读) - WPS Office", WpsApp::Spreadsheet),
        ("deck.pptx*(只读) - WPS Office", WpsApp::Presentation),
        ("budget.xlsx*(只读)", WpsApp::Spreadsheet),
        ("工作簿1*(只读)", WpsApp::Spreadsheet),
        ("notes.docx*(只读)", WpsApp::Writer),
    ] {
        let mut document = context("wps.exe", None);
        document.app.as_mut().unwrap().name = Some("WPS Office".into());
        document.app.as_mut().unwrap().window_title = Some(title.into());
        assert_eq!(wps_app(&document), Some(app), "{title}");
    }

    let mut titled = context("wps.exe", None);
    titled.app.as_mut().unwrap().name = Some("WPS Office".into());
    titled.app.as_mut().unwrap().window_title = Some(r"C:\docs\report - final.docx(只读)".into());
    assert!(wps_document_matches(
        &titled,
        r"C:\docs\report - final.docx",
        "",
        "report - final.docx"
    ));
    assert!(!wps_document_matches(
        &titled,
        r"C:\docs\report.docx",
        "",
        "report.docx"
    ));
}

#[test]
fn a_real_document_name_starting_with_a_bullet_still_matches() {
    let mut writer = context("wps.exe", None);
    writer.app.as_mut().unwrap().name = Some("WPS Office".into());
    for name in ["• Review.docx", "● Notes.docx"] {
        writer.app.as_mut().unwrap().window_title = Some(format!("{name} - WPS Office"));
        let full = format!(r"C:\docs\{name}");
        assert!(wps_document_matches(&writer, &full, "", name), "{name}");
        assert!(
            !wps_document_matches(&writer, r"C:\docs\report.docx", "", "report.docx"),
            "{name}"
        );
    }
}

#[test]
fn a_decorated_wps_path_or_url_title_keys_its_document_location() {
    let mut writer = context("wps.exe", None);
    writer.app.as_mut().unwrap().name = Some("WPS Office".into());
    for title in [
        r"C:\docs\notes.docx* - WPS Office",
        r"C:\docs\notes.docx [兼容模式] - WPS Office",
        r"(C:\docs\notes.docx) - WPS Office",
        r"C:\docs\notes.docx -WPS Office",
    ] {
        writer.app.as_mut().unwrap().window_title = Some(title.into());
        assert!(
            wps_document_matches(&writer, r"C:\docs\notes.docx", "", "notes.docx"),
            "{title}"
        );
        assert!(
            !wps_document_matches(&writer, r"C:\other\notes.docx", "", "notes.docx"),
            "{title}"
        );
    }
    let mut cloud = writer.clone();
    cloud.app.as_mut().unwrap().window_title =
        Some("https://example.sharepoint.com/sites/team/notes.docx [兼容模式] - WPS Office".into());
    assert!(wps_document_matches(
        &cloud,
        "https://example.sharepoint.com/sites/team/notes.docx",
        "",
        "notes.docx"
    ));
}

#[test]
fn a_bare_path_title_with_a_dash_in_its_name_keeps_the_whole_path() {
    let mut writer = context("wps.exe", None);
    writer.app.as_mut().unwrap().name = Some("WPS Office".into());
    writer.app.as_mut().unwrap().window_title = Some(r"C:\docs\report - final.docx".into());
    assert!(wps_document_matches(
        &writer,
        r"C:\docs\report - final.docx",
        "",
        "report - final.docx"
    ));
    assert!(!wps_document_matches(
        &writer,
        r"C:\docs\report.docx",
        "",
        "report.docx"
    ));

    let mut url = context("wps.exe", None);
    url.app.as_mut().unwrap().window_title =
        Some("https://example.sharepoint.com/sites/team/notes - final.docx".into());
    assert!(wps_document_matches(
        &url,
        "https://example.sharepoint.com/sites/team/notes - final.docx",
        "",
        "notes - final.docx"
    ));
}

#[test]
fn a_position_read_refuses_another_wps_document() {
    let backend = FakeBackend::with(writer_snapshot());
    let provider = WpsPositionProvider::with_backends(backend, Arc::new(FakePdf::default()));
    let mut focused = context("wps.exe", None);
    focused.app.as_mut().unwrap().name = Some("WPS Office".into());
    focused.app.as_mut().unwrap().window_title = Some("notes.docx - WPS Office".into());
    let issue = provider
        .live_state(&focused, DocumentFormat::Docx, None, &Cancel::default())
        .expect_err("the active WPS document is not the focused window's");
    assert_eq!(issue.kind, IssueKind::Downgraded);
    assert!(issue.message.contains("different document"), "{issue:?}");

    let backend = FakeBackend::with(WpsSnapshot {
        full_name: r"C:\docs\notes.docx".into(),
        name: "notes.docx".into(),
        saved: Some(true),
        ..WpsSnapshot::default()
    });
    let provider = WpsPositionProvider::with_backends(backend, Arc::new(FakePdf::default()));
    let state = provider
        .live_state(&focused, DocumentFormat::Docx, None, &Cancel::default())
        .expect("the focused document reads")
        .expect("a live document");
    assert_eq!(state.display_name.as_deref(), Some("notes.docx"));
}

#[test]
fn a_wps_app_on_another_platform_is_recognized_so_the_backend_can_report_unsupported() {
    let mut mac = context("wps.exe", None);
    mac.platform = Platform::MacOs;
    assert_eq!(wps_app(&mac), Some(WpsApp::Writer));
    let mut pdf = context("wpspdf.exe", None);
    pdf.platform = Platform::MacOs;
    assert_eq!(wps_pdf_pid(&pdf), Some(42));
}

#[test]
fn a_document_whose_path_or_title_mentions_pdf_is_still_a_document() {
    for path in [
        r"C:\Users\me\My PDF Notes\notes.docx",
        r"C:\work\a.pdf\report.docx",
        r"C:\docs\pdf-guide.docx",
    ] {
        assert_eq!(
            wps_app(&context("wps.exe", Some(path))),
            Some(WpsApp::Writer),
            "{path}"
        );
    }
    let mut titled = context("wps.exe", None);
    titled.app.as_mut().unwrap().window_title = Some("my pdf notes.docx - WPS Office".into());
    assert_eq!(wps_app(&titled), Some(WpsApp::Writer));
    let mut pdf_titled = context("wps.exe", None);
    pdf_titled.app.as_mut().unwrap().window_title = Some("paper.pdf - WPS Office".into());
    assert_eq!(wps_app(&pdf_titled), None);
}

#[test]
fn a_busy_pdf_page_guard_does_not_block_the_command_line_path() {
    let pdf = Arc::new(FakePdf {
        path: Some(PathBuf::from(r"C:\docs\paper.pdf")),
        page: Some(ViewedPage {
            page: 2,
            pages: Some(5),
        }),
        ..FakePdf::default()
    });
    let provider = WpsPositionProvider::with_backends(
        Arc::new(FakeBackend::default()),
        pdf as Arc<dyn WpsPdfBackend>,
    );
    provider.busy[PDF_PAGE_GUARD].store(true, Ordering::SeqCst);
    let context = context("wps.exe", None);
    assert_eq!(
        provider
            .viewed_page(&context, &Cancel::default())
            .unwrap_err()
            .kind,
        IssueKind::Downgraded
    );
    assert_eq!(
        provider
            .document_path(&context, &Cancel::default())
            .unwrap()
            .as_deref(),
        Some(Path::new(r"C:\docs\paper.pdf"))
    );
}

#[test]
fn cancellation_before_the_worker_returns_cancelled() {
    let backend = FakeBackend::with(writer_snapshot());
    let fake = backend.clone() as Arc<dyn WpsBackend>;
    let provider = WpsPositionProvider::with_backends(fake, Arc::new(FakePdf::default()));
    let cancel = Cancel::default();
    cancel.cancel();
    let issue = provider
        .live_state(
            &context("wps.exe", None),
            DocumentFormat::Docx,
            None,
            &cancel,
        )
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Cancelled);
    assert_eq!(backend.calls(), 0);
}

#[test]
fn a_hung_worker_is_abandoned_and_the_next_call_is_not_stacked() {
    let backend = Arc::new(FakeBackend {
        snapshot: Mutex::new(Some(writer_snapshot())),
        delay: Duration::from_millis(150),
        ..FakeBackend::default()
    });
    let fake = backend.clone() as Arc<dyn WpsBackend>;
    let provider = WpsPositionProvider::with_backends(fake, Arc::new(FakePdf::default()));
    let deadline = Instant::now() + Duration::from_millis(30);
    let issue = provider
        .live_state(
            &context("wps.exe", None),
            DocumentFormat::Docx,
            Some(deadline),
            &Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::OverBudget);

    let issue = provider
        .live_state(
            &context("wps.exe", None),
            DocumentFormat::Docx,
            None,
            &Cancel::default(),
        )
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Downgraded);
    assert_eq!(backend.calls(), 1);

    std::thread::sleep(Duration::from_millis(250));
    assert!(
        provider
            .live_state(
                &context("wps.exe", None),
                DocumentFormat::Docx,
                None,
                &Cancel::default(),
            )
            .unwrap()
            .is_some()
    );
    assert_eq!(backend.calls(), 2);
}

#[test]
fn a_wedged_writer_worker_does_not_block_spreadsheet() {
    let backend = Arc::new(FakeBackend {
        snapshot: Mutex::new(Some(writer_snapshot())),
        delay: Duration::from_millis(150),
        ..FakeBackend::default()
    });
    let fake = backend.clone() as Arc<dyn WpsBackend>;
    let provider = WpsPositionProvider::with_backends(fake, Arc::new(FakePdf::default()));
    let deadline = Instant::now() + Duration::from_millis(30);
    assert_eq!(
        provider
            .live_state(
                &context("wps.exe", None),
                DocumentFormat::Docx,
                Some(deadline),
                &Cancel::default()
            )
            .unwrap_err()
            .kind,
        IssueKind::OverBudget
    );
    assert!(
        provider
            .live_state(
                &context("et.exe", None),
                DocumentFormat::Xlsx,
                None,
                &Cancel::default(),
            )
            .unwrap()
            .is_some()
    );
    assert_eq!(backend.calls(), 2);
}

#[test]
fn a_path_shaped_title_token_is_reduced_to_its_file_name() {
    let provider = WpsPositionProvider::with_backends(
        Arc::new(FakeBackend::default()),
        Arc::new(FakePdf {
            path: Some(PathBuf::from(r"C:\docs\paper.pdf")),
            ..FakePdf::default()
        }) as Arc<dyn WpsPdfBackend>,
    );
    for title in [
        r"C:\docs\paper.pdf - WPS Office",
        r"(paper.pdf) - WPS Office",
        r#""paper.pdf" - WPS Office"#,
    ] {
        let mut context = context("wps.exe", None);
        context.app.as_mut().unwrap().window_title = Some(title.into());
        assert_eq!(
            provider
                .document_path(&context, &Cancel::default())
                .unwrap()
                .as_deref(),
            Some(Path::new(r"C:\docs\paper.pdf")),
            "{title}"
        );
    }
}

#[test]
fn a_multi_word_pdf_file_name_matches_its_title() {
    for (path, title) in [
        (r"C:\docs\My Thesis v2.pdf", "My Thesis v2.pdf - WPS Office"),
        (
            r"C:\docs\Report (final).pdf",
            "Report (final).pdf - WPS Office",
        ),
        (r"C:\docs\My - Thesis.pdf", "My - Thesis.pdf - WPS Office"),
    ] {
        let provider = WpsPositionProvider::with_backends(
            Arc::new(FakeBackend::default()),
            Arc::new(FakePdf {
                path: Some(PathBuf::from(path)),
                ..FakePdf::default()
            }) as Arc<dyn WpsPdfBackend>,
        );
        let mut context = context("wps.exe", None);
        context.app.as_mut().unwrap().window_title = Some(title.into());
        assert_eq!(
            provider
                .document_path(&context, &Cancel::default())
                .unwrap()
                .as_deref(),
            Some(Path::new(path)),
            "{title}"
        );
    }
}

#[test]
fn the_pdf_seam_honours_the_readers_deadline() {
    let pdf = Arc::new(FakePdf {
        path: Some(PathBuf::from(r"C:\docs\paper.pdf")),
        page: Some(ViewedPage {
            page: 2,
            pages: Some(5),
        }),
        ..FakePdf::default()
    });
    let provider = WpsPositionProvider::with_backends(
        Arc::new(FakeBackend::default()),
        pdf.clone() as Arc<dyn WpsPdfBackend>,
    );
    let mut context = context("wps.exe", None);
    context.app.as_mut().unwrap().window_title = Some("paper.pdf - WPS Office".into());
    let deadline = Instant::now().checked_sub(Duration::from_millis(1));
    assert_eq!(
        provider
            .viewed_page_with_deadline(&context, deadline, &Cancel::default())
            .unwrap_err()
            .kind,
        IssueKind::OverBudget
    );
    assert_eq!(
        provider
            .document_path_with_deadline(&context, deadline, &Cancel::default())
            .unwrap_err()
            .kind,
        IssueKind::OverBudget
    );
    assert_eq!(pdf.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn the_pdf_seam_uses_the_wps_backends() {
    let pdf = Arc::new(FakePdf {
        path: Some(PathBuf::from(r"C:\docs\paper.pdf")),
        page: Some(ViewedPage {
            page: 3,
            pages: Some(10),
        }),
        ..FakePdf::default()
    });
    let provider = WpsPositionProvider::with_backends(
        Arc::new(FakeBackend::default()),
        pdf.clone() as Arc<dyn WpsPdfBackend>,
    );
    let mut context = context("wps.exe", None);
    context.app.as_mut().unwrap().window_title = Some("paper.pdf - WPS Office".into());
    assert!(provider.applies(&context));
    assert_eq!(
        provider
            .document_path(&context, &Cancel::default())
            .unwrap()
            .as_deref(),
        Some(Path::new(r"C:\docs\paper.pdf"))
    );
    assert_eq!(
        provider.viewed_page(&context, &Cancel::default()).unwrap(),
        Some(ViewedPage {
            page: 3,
            pages: Some(10)
        })
    );
    assert_eq!(pdf.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn the_pdf_page_read_carries_the_capture_binding() {
    // #423: after the panel opens the page label is read through the captured window.
    let pdf = Arc::new(FakePdf {
        page: Some(ViewedPage {
            page: 3,
            pages: Some(10),
        }),
        ..FakePdf::default()
    });
    let provider = WpsPositionProvider::with_backends(
        Arc::new(FakeBackend::default()),
        pdf.clone() as Arc<dyn WpsPdfBackend>,
    );
    let mut context = context("wps.exe", None);
    context.app.as_mut().unwrap().window_title = Some("paper.pdf - WPS Office".into());
    context.live = Some(LiveHandle {
        app_id: Some("wps.exe".into()),
        pid: 42,
        window: Some(driver::WindowId(11)),
        process_started_at: Some(900),
    });
    assert!(
        provider
            .viewed_page(&context, &Cancel::default())
            .unwrap()
            .is_some()
    );
    assert_eq!(
        *pdf.binding.lock().unwrap(),
        Some((Some(driver::WindowId(11)), Some(900)))
    );
}

#[test]
fn a_binding_from_another_process_is_not_used() {
    // #423 review: the handle must name the process the read targets, or a stale capture
    // would pair one pid with another pid's window.
    let (pdf, provider) = binding_case();
    let mut context = pdf_context();
    context.live = Some(LiveHandle {
        app_id: Some("wps.exe".into()),
        pid: 7,
        window: Some(driver::WindowId(11)),
        process_started_at: Some(900),
    });
    provider.viewed_page(&context, &Cancel::default()).unwrap();
    assert_eq!(*pdf.binding.lock().unwrap(), Some((None, None)));
}

#[test]
fn a_start_time_without_a_window_is_not_forwarded() {
    // A stamp revalidates only alongside a window; alone it would bind nothing.
    let (pdf, provider) = binding_case();
    let mut context = pdf_context();
    context.live = Some(LiveHandle {
        app_id: Some("wps.exe".into()),
        pid: 42,
        window: None,
        process_started_at: Some(900),
    });
    provider.viewed_page(&context, &Cancel::default()).unwrap();
    assert_eq!(*pdf.binding.lock().unwrap(), Some((None, None)));
}

#[test]
fn a_window_without_a_start_time_is_still_forwarded() {
    // The creation stamp is best effort; the bound read still runs without it.
    let (pdf, provider) = binding_case();
    let mut context = pdf_context();
    context.live = Some(LiveHandle {
        app_id: Some("wps.exe".into()),
        pid: 42,
        window: Some(driver::WindowId(11)),
        process_started_at: None,
    });
    provider.viewed_page(&context, &Cancel::default()).unwrap();
    assert_eq!(
        *pdf.binding.lock().unwrap(),
        Some((Some(driver::WindowId(11)), None))
    );
}

fn binding_case() -> (Arc<FakePdf>, WpsPositionProvider) {
    let pdf = Arc::new(FakePdf {
        page: Some(ViewedPage {
            page: 3,
            pages: Some(10),
        }),
        ..FakePdf::default()
    });
    let provider = WpsPositionProvider::with_backends(
        Arc::new(FakeBackend::default()),
        pdf.clone() as Arc<dyn WpsPdfBackend>,
    );
    (pdf, provider)
}

fn pdf_context() -> ReaderContext {
    let mut context = context("wps.exe", None);
    context.app.as_mut().unwrap().window_title = Some("paper.pdf - WPS Office".into());
    context
}

#[test]
fn the_pdf_seam_does_not_apply_outside_a_wps_pdf_process() {
    let provider = WpsPositionProvider::with_backends(
        Arc::new(FakeBackend::default()),
        Arc::new(FakePdf::default()) as Arc<dyn WpsPdfBackend>,
    );
    assert!(!provider.applies(&context("wps.exe", None)));
    assert!(!provider.applies(&context("winword.exe", None)));
    let mut writer_tab = context("wps.exe", None);
    writer_tab.app.as_mut().unwrap().window_title = Some("notes.docx - WPS Office".into());
    assert!(!provider.applies(&writer_tab));
    assert!(
        provider
            .document_path(&context("winword.exe", None), &Cancel::default())
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_second_pdf_tab_does_not_borrow_the_launch_file_path() {
    let provider = WpsPositionProvider::with_backends(
        Arc::new(FakeBackend::default()),
        Arc::new(FakePdf {
            path: Some(PathBuf::from(r"C:\docs\paper.pdf")),
            ..FakePdf::default()
        }) as Arc<dyn WpsPdfBackend>,
    );
    let mut context = context("wps.exe", None);
    context.app.as_mut().unwrap().window_title = Some("other.pdf - WPS Office".into());
    assert!(provider.applies(&context));
    let issue = provider
        .document_path(&context, &Cancel::default())
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Downgraded);
    assert!(issue.message.contains("not the file named"));
}
