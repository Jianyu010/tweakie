//! Browser detection and address-bar candidate ranking.
//!
//! Pure logic: no Win32 and no UI Automation. `uia` collects the Edit controls of the focused
//! browser window and this module decides which one is the address bar. Keeping the heuristics
//! here makes them unit-testable without a browser or a desktop.
//!
//! The ranking requires both a locale-independent hint (Chromium and Firefox expose the omnibox
//! with automation ids such as `addressEditBox` or `urlbar-input`) and a URL-shaped value, so a
//! page search box that happens to contain a URL is not mistaken for the address bar. Localized
//! `Name` hints are a bonus, never a requirement.

use std::path::Path;

use tweakie_driver::FocusedApp;

/// Executables whose window we can read a URL from. The Chromium list mirrors macOS; Firefox is
/// best-effort because it does not always expose its URL bar through UI Automation.
const BROWSERS: &[&str] = &[
    "chrome.exe",
    "chromium.exe",
    "msedge.exe",
    "brave.exe",
    "vivaldi.exe",
    "arc.exe",
    "firefox.exe",
];

pub(crate) fn is_browser(exe: &str) -> bool {
    BROWSERS
        .iter()
        .any(|browser| browser.eq_ignore_ascii_case(exe))
}

/// The file name of the app's executable, when `FocusedApp::id` is a path.
pub(crate) fn exe_name(app: &FocusedApp) -> Option<String> {
    app.id
        .as_deref()
        .and_then(|id| Path::new(id).file_name())
        .and_then(|name| name.to_str())
        .map(str::to_string)
}

/// A rectangle in physical screen coordinates, as UI Automation reports it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub(crate) fn width(self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub(crate) fn height(self) -> i32 {
        (self.bottom - self.top).max(0)
    }
}

/// One Edit control collected from the browser window.
#[derive(Debug, Clone, Default)]
pub(crate) struct Candidate {
    pub value: String,
    pub automation_id: String,
    pub class_name: String,
    pub name: String,
    pub rect: Rect,
}

/// Pick the most address-bar-like candidate, if any.
pub(crate) fn choose_url(candidates: &[Candidate], window: Rect) -> Option<String> {
    candidates
        .iter()
        .filter_map(|candidate| score(candidate, window).map(|score| (score, candidate)))
        .max_by(|(left_score, left), (right_score, right)| {
            left_score
                .cmp(right_score)
                // A higher address bar wins: smaller top edge, then wider.
                .then_with(|| right.rect.top.cmp(&left.rect.top))
                .then_with(|| left.rect.width().cmp(&right.rect.width()))
        })
        .map(|(_, candidate)| candidate.value.trim().to_string())
}

fn score(candidate: &Candidate, window: Rect) -> Option<i32> {
    // A locale-independent automation id/class is required; a localized Name alone could be a
    // page form field labelled "URL". The name still adds a small bonus below.
    if candidate.value.trim().is_empty()
        || !is_url_like(&candidate.value)
        || !has_id_hint(candidate)
    {
        return None;
    }

    let mut score = if has_id_hint(candidate) { 6 } else { 0 };
    if has_name_hint(candidate) {
        score += 2;
    }
    score += if has_scheme(&candidate.value) { 6 } else { 4 };

    if window.height() > 0 {
        let top = candidate.rect.top - window.top;
        if top <= window.height() / 5 {
            score += 3;
        } else if top <= window.height() / 3 {
            score += 1;
        }
    }
    if window.width() > 0 && candidate.rect.width() >= window.width() / 4 {
        score += 1;
    }
    Some(score)
}

/// A locale-independent hint from a control's automation id or class name. `uia` uses this to
/// discard page fields before they consume the candidate budget.
pub(crate) fn has_id_hint_text(automation_id: &str, class_name: &str) -> bool {
    contains_hint(&automation_id.to_ascii_lowercase())
        || contains_hint(&class_name.to_ascii_lowercase())
}

fn has_id_hint(candidate: &Candidate) -> bool {
    has_id_hint_text(&candidate.automation_id, &candidate.class_name)
}

/// A best-effort hint from the (localized) accessible name.
fn has_name_hint(candidate: &Candidate) -> bool {
    let name = candidate.name.to_ascii_lowercase();
    name.contains("address")
        || name.contains("url")
        || name.contains("search or enter")
        || name.contains("enter address")
        || name.contains("search with")
}

fn contains_hint(value: &str) -> bool {
    value.contains("omnibox") || value.contains("urlbar") || value.contains("address")
}

fn has_scheme(value: &str) -> bool {
    const SCHEMES: &[&str] = &[
        "http://",
        "https://",
        "file://",
        "ftp://",
        "about:",
        "chrome://",
        "edge://",
        "brave://",
        "vivaldi://",
        "arc://",
        "view-source:",
    ];
    let value = value.trim().to_ascii_lowercase();
    SCHEMES.iter().any(|scheme| value.starts_with(scheme))
}

/// Whether a value looks like a URL or bare host rather than a search phrase. `uia` uses this to
/// keep page fields out of the candidate budget.
pub(crate) fn is_url_like(value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() || value.chars().any(char::is_whitespace) {
        return false;
    }
    if has_scheme(value) {
        return true;
    }

    let host = value
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(value)
        .rsplit('@')
        .next()
        .unwrap_or(value);

    // A bare IPv6 literal is bracketed (`[::1]:3000`); split(':') below would truncate it to `[`.
    if let Some(rest) = host.strip_prefix('[') {
        let Some((ip, tail)) = rest.split_once(']') else {
            return false;
        };
        return (tail.is_empty() || tail.starts_with(':'))
            && ip.parse::<std::net::Ipv6Addr>().is_ok();
    }

    let host = host.split(':').next().unwrap_or(host);
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    is_ipv4(host) || is_dotted_host(host)
}

fn is_ipv4(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').collect();
    labels.len() == 4 && labels.iter().all(|label| label.parse::<u8>().is_ok())
}

fn is_dotted_host(host: &str) -> bool {
    let labels: Vec<&str> = host.split('.').collect();
    let Some(tld) = labels.last() else {
        return false;
    };
    labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty() && label.chars().all(|c| c.is_alphanumeric() || c == '-')
        })
        && plausible_tld(tld)
}

/// A bare-host top-level label must be a real-looking TLD, not a version number or a sentence
/// tail (`3.14`, `e.g.`). ASCII TLDs need two letters; internationalized TLDs are Unicode
/// letters (`рф`, `中国`) or punycode (`xn--p1ai`). A value such as `node.js` still looks like a
/// host: the omnibox alone cannot tell a typed search from a bare host.
fn plausible_tld(tld: &str) -> bool {
    let ascii = tld.chars().count() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic());
    let idn = tld.chars().count() >= 2 && !tld.is_ascii() && tld.chars().all(char::is_alphabetic);
    let punycode = tld.len() > 4 && tld.starts_with("xn--");
    ascii || idn || punycode
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(value: &str, id: &str) -> Candidate {
        Candidate {
            value: value.into(),
            automation_id: id.into(),
            rect: Rect {
                left: 120,
                top: 60,
                right: 1500,
                bottom: 90,
            },
            ..Default::default()
        }
    }

    fn window() -> Rect {
        Rect {
            left: 0,
            top: 0,
            right: 1600,
            bottom: 1000,
        }
    }

    #[test]
    fn recognizes_supported_browsers_case_insensitively() {
        assert!(is_browser("chrome.exe"));
        assert!(is_browser("MSEDGE.EXE"));
        assert!(is_browser("firefox.exe"));
        assert!(!is_browser("explorer.exe"));
        assert!(!is_browser("msedgewebview2.exe"));
        assert!(!is_browser("notepad.exe"));
    }

    #[test]
    fn recognizes_urls_and_bare_hosts() {
        for value in [
            "https://example.com/a?b=c",
            "http://localhost:3000",
            "chrome://settings",
            "about:blank",
            "example.com",
            "github.com/Jianyu010/tweakie",
            "LOCALHOST:5173",
            "127.0.0.1:8080",
            "[::1]:3000",
            "[2001:db8::1]:8080",
            "пример.рф",
            "xn--e1afmkfd.xn--p1ai",
            "例子.中国",
        ] {
            assert!(is_url_like(value), "{value}");
        }
        for value in ["hello world", "hello", "how to build a rust app", ""] {
            assert!(!is_url_like(value), "{value}");
        }
    }

    #[test]
    fn rejects_dotted_tokens_that_are_not_hosts() {
        for value in ["3.14", "v1.2", "e.g.", "[not-ipv6]:3000", "[::1"] {
            assert!(!is_url_like(value), "{value}");
        }
    }

    #[test]
    fn prefers_the_omnibox_over_a_page_search_box() {
        let mut page = candidate("https://example.com/search", "");
        page.name = "Search".into();
        page.rect = Rect {
            left: 200,
            top: 400,
            right: 1200,
            bottom: 440,
        };
        let omnibox = candidate("https://example.com/page", "addressEditBox");

        assert_eq!(
            choose_url(&[page, omnibox], window()).as_deref(),
            Some("https://example.com/page")
        );
    }

    #[test]
    fn accepts_a_localized_name_when_the_id_matches() {
        let edge = Candidate {
            value: "https://github.com".into(),
            automation_id: "omnibox".into(),
            name: "地址和搜索栏".into(),
            rect: Rect {
                left: 100,
                top: 50,
                right: 1500,
                bottom: 80,
            },
            ..Default::default()
        };
        assert_eq!(
            choose_url(&[edge], window()).as_deref(),
            Some("https://github.com")
        );
    }

    #[test]
    fn accepts_the_firefox_urlbar() {
        let firefox = candidate("https://example.org", "urlbar-input");
        assert_eq!(
            choose_url(&[firefox], window()).as_deref(),
            Some("https://example.org")
        );
    }

    #[test]
    fn rejects_a_url_in_a_page_field_without_a_hint() {
        let page = candidate("https://example.com", "some-page-field");
        assert_eq!(choose_url(&[page], window()), None);
    }

    #[test]
    fn rejects_a_name_only_page_field() {
        let mut page = candidate("https://example.com", "");
        page.name = "URL".into();
        assert_eq!(choose_url(&[page], window()), None);
    }

    #[test]
    fn rejects_a_search_phrase_in_the_omnibox() {
        let omnibox = candidate("how to build a rust app", "addressEditBox");
        assert_eq!(choose_url(&[omnibox], window()), None);
    }

    #[test]
    fn prefers_the_higher_address_bar() {
        let toolbar = candidate("example.com", "addressEditBox");
        let lower = Candidate {
            value: "example.org".into(),
            automation_id: "some_address_2".into(),
            rect: Rect {
                left: 120,
                top: 400,
                right: 1500,
                bottom: 440,
            },
            ..Default::default()
        };
        assert_eq!(
            choose_url(&[lower, toolbar], window()).as_deref(),
            Some("example.com")
        );
    }

    #[test]
    fn exe_name_reads_the_app_id_path() {
        let app = FocusedApp {
            id: Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe".into()),
            ..Default::default()
        };
        assert_eq!(exe_name(&app).as_deref(), Some("chrome.exe"));
    }
}
