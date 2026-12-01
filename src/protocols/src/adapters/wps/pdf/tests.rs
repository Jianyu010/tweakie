use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use driver::{DriverError, UiNode};

use super::*;

fn args(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn tree(label: Option<&str>) -> UiNode {
    UiNode {
        name: Some("document".into()),
        children: vec![UiNode {
            name: label.map(str::to_owned),
            platform_role: "StatusBar".into(),
            ..UiNode::default()
        }],
        ..UiNode::default()
    }
}

#[test]
fn the_pdf_argument_is_read_from_the_wps_command_line() {
    let line = args(&[
        r"C:\WPS\wps.exe",
        "/prometheus",
        "/pdf",
        r"C:\docs\paper.pdf",
    ]);
    assert_eq!(
        pdf_path_from_arguments(&line).as_deref(),
        Some(r"C:\docs\paper.pdf")
    );
    let colon = args(&["wps.exe", r"/pdf:C:\docs\paper.pdf"]);
    assert_eq!(
        pdf_path_from_arguments(&colon).as_deref(),
        Some(r"C:\docs\paper.pdf")
    );
    assert_eq!(pdf_path_from_arguments(&args(&["wps.exe", "/pdf"])), None);
    assert_eq!(
        pdf_path_from_arguments(&args(&["wps.exe", r"C:\docs\paper.docx"])),
        None
    );
}

#[test]
fn a_non_ascii_argument_near_the_prefix_does_not_panic() {
    // The prefix is 5 (`/pdf:`) or 6 (`--pdf=`) bytes; a multibyte character can straddle that
    // offset. These used to slice a `&str` at a non-char boundary and panic.
    assert_eq!(
        pdf_path_from_arguments(&args(&["wps.exe", "/pdf报告", "/prometheus"])),
        None
    );
    assert_eq!(
        pdf_path_from_arguments(&args(&["wps.exe", "--pdf报告", "/prometheus"])),
        None
    );
    let ok = args(&["wps.exe", "/pdf:D:\\文档\\报告.pdf"]);
    assert_eq!(
        pdf_path_from_arguments(&ok).as_deref(),
        Some(r"D:\文档\报告.pdf")
    );
}

#[test]
fn page_labels_are_parsed_in_the_shapes_the_viewer_uses() {
    assert_eq!(
        parse_page_label("3/10"),
        Some((
            ViewedPage {
                page: 3,
                pages: Some(10)
            },
            false
        ))
    );
    assert_eq!(
        parse_page_label(" 3 / 10 "),
        Some((
            ViewedPage {
                page: 3,
                pages: Some(10)
            },
            false
        ))
    );
    assert_eq!(
        parse_page_label("Page 3 of 10"),
        Some((
            ViewedPage {
                page: 3,
                pages: Some(10)
            },
            true
        ))
    );
    assert_eq!(
        parse_page_label("第 3 页/共 10 页"),
        Some((
            ViewedPage {
                page: 3,
                pages: Some(10)
            },
            true
        ))
    );
    assert_eq!(
        parse_page_label("3页/共10页"),
        Some((
            ViewedPage {
                page: 3,
                pages: Some(10)
            },
            true
        ))
    );
    assert_eq!(parse_page_label("0/10"), None);
    assert_eq!(parse_page_label("11/10"), None);
    assert_eq!(
        parse_page_label("11/16"),
        Some((
            ViewedPage {
                page: 11,
                pages: Some(16)
            },
            false
        ))
    );
    assert_eq!(parse_page_label("100%"), None);
    assert_eq!(parse_page_label("3/10 saved"), None);
    assert_eq!(parse_page_label("2026-11-17"), None);
}

#[test]
fn a_strong_page_label_is_found_in_the_tree() {
    let page = find_page_label(&tree(Some("Page 4 of 12"))).unwrap();
    assert_eq!(
        page,
        ViewedPage {
            page: 4,
            pages: Some(12)
        }
    );
}

#[test]
fn a_single_bare_ratio_is_accepted() {
    let page = find_page_label(&tree(Some("4/12"))).unwrap();
    assert_eq!(
        page,
        ViewedPage {
            page: 4,
            pages: Some(12)
        }
    );
}

#[test]
fn a_bare_ratio_outside_the_status_bar_is_not_a_page() {
    let mut root = tree(None);
    root.children.push(UiNode {
        name: Some("11/2026".into()),
        ..UiNode::default()
    });
    let issue = find_page_label(&root).unwrap_err();
    assert!(issue.message.contains("no readable current/total"));
}

#[test]
fn document_content_is_not_read_for_a_page_label() {
    let mut root = tree(None);
    root.children.push(UiNode {
        role: UiRole::Document,
        name: Some("Page 3 of 10".into()),
        children: vec![UiNode {
            name: Some("3/10".into()),
            platform_role: "StatusBar".into(),
            ..UiNode::default()
        }],
        ..UiNode::default()
    });
    let issue = find_page_label(&root).unwrap_err();
    assert!(issue.message.contains("no readable current/total"));
}

#[test]
fn several_page_like_numbers_are_not_guessed_between() {
    let mut root = tree(Some("4/12"));
    root.children.push(UiNode {
        name: Some("1/5".into()),
        platform_role: "StatusBar".into(),
        ..UiNode::default()
    });
    let issue = find_page_label(&root).unwrap_err();
    assert_eq!(issue.kind, IssueKind::Downgraded);
    assert!(issue.message.contains("several"));
}

#[test]
fn a_truncated_tree_without_a_label_says_so() {
    let mut root = tree(None);
    root.truncated = true;
    let issue = find_page_label(&root).unwrap_err();
    assert!(issue.message.contains("truncated"));
}

#[test]
fn a_tree_without_a_label_reports_an_issue() {
    let issue = find_page_label(&tree(None)).unwrap_err();
    assert!(
        issue
            .message
            .contains("no readable current/total page label")
    );
}

struct FakeProcess(Option<String>);

impl CommandLineSource for FakeProcess {
    fn command_line(&self, _: u32) -> Result<Option<String>, Issue> {
        Ok(self.0.clone())
    }
}

struct FakeUia {
    tree: UiNode,
    calls: AtomicUsize,
    requests: Mutex<Vec<UiTreeRequest>>,
}

impl UiTreeSource for FakeUia {
    fn ui_tree(&self, request: &UiTreeRequest) -> Result<UiNode, DriverError> {
        assert_eq!(request.expected_pid, Some(7));
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().unwrap().push(*request);
        Ok(self.tree.clone())
    }
}

fn backend(line: &str, tree: UiNode) -> PdfBackend {
    PdfBackend {
        process: Arc::new(FakeProcess(Some(line.to_owned()))),
        uia: Arc::new(FakeUia {
            tree,
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
        }),
    }
}

#[test]
fn a_pdf_path_is_rooted_and_pdf_named() {
    let pdf = backend(r#"wps.exe /pdf C:\docs\paper.pdf"#, tree(Some("1/2")));
    assert_eq!(
        pdf.document_path(7, None, &Cancel::default())
            .unwrap()
            .as_deref(),
        Some(Path::new(r"C:\docs\paper.pdf"))
    );
    let relative = backend(r"wps.exe /pdf docs\paper.pdf", tree(None));
    assert_eq!(
        relative
            .document_path(7, None, &Cancel::default())
            .unwrap_err()
            .kind,
        IssueKind::Downgraded
    );
    let wrong = backend(r"wps.exe /pdf C:\docs\report.docx", tree(None));
    assert_eq!(
        wrong
            .document_path(7, None, &Cancel::default())
            .unwrap_err()
            .kind,
        IssueKind::Unsupported
    );
}

#[test]
fn the_viewed_page_comes_from_the_uia_label() {
    let pdf = backend(r"wps.exe /pdf C:\docs\paper.pdf", tree(Some("2/7")));
    assert_eq!(
        pdf.viewed_page(7, None, None, None, &Cancel::default())
            .unwrap(),
        Some(ViewedPage {
            page: 2,
            pages: Some(7)
        })
    );
}

#[test]
fn the_page_read_is_bound_to_the_captured_window() {
    // #423: the page label can be read after Tweakie's panel takes focus because the request
    // names the captured window and process.
    let uia = Arc::new(FakeUia {
        tree: tree(Some("2/7")),
        calls: AtomicUsize::new(0),
        requests: Mutex::new(Vec::new()),
    });
    let pdf = PdfBackend {
        process: Arc::new(FakeProcess(Some(r"wps.exe /pdf C:\docs\paper.pdf".into()))),
        uia: uia.clone() as Arc<dyn UiTreeSource>,
    };
    assert!(
        pdf.viewed_page(7, Some(WindowId(11)), Some(900), None, &Cancel::default())
            .unwrap()
            .is_some()
    );
    let request = uia.requests.lock().unwrap()[0];
    assert_eq!(request.expected_window, Some(WindowId(11)));
    assert_eq!(request.expected_started_at, Some(900));
}

#[test]
fn a_different_uia_tree_yields_an_issue_not_a_page() {
    let pdf = backend(r"wps.exe /pdf C:\docs\paper.pdf", UiNode::default());
    let issue = pdf
        .viewed_page(7, None, None, None, &Cancel::default())
        .unwrap_err();
    assert_eq!(issue.kind, IssueKind::Downgraded);
    assert!(issue.message.contains("no UI Automation tree"));
}

#[test]
fn cancellation_stops_the_pdf_read() {
    let pdf = backend(r"wps.exe /pdf C:\docs\paper.pdf", tree(Some("2/7")));
    let cancel = Cancel::default();
    cancel.cancel();
    assert_eq!(
        pdf.viewed_page(7, None, None, None, &cancel)
            .unwrap_err()
            .kind,
        IssueKind::Cancelled
    );
    assert_eq!(
        pdf.document_path(7, None, &cancel).unwrap_err().kind,
        IssueKind::Cancelled
    );
}
