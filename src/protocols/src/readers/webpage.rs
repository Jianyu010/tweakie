//! Web page reader: locator first, then the best available content channel (issue #230, part of
//! #205).
//!
//! The URL is always the first result. A public `http(s)` URL is fetched anonymously and reduced
//! with a small readability-style extractor; a `file://` HTML document is read from disk. A
//! controlled-Chromium snapshot can be injected as a [`LivePageProvider`] (the #227 channel
//! supplies `PageSnapshot`): it adds the page's own selection, scroll fraction and viewport text
//! and is labelled `app-live`. Without a channel, a login/captcha/anti-bot wall is a locator plus
//! an issue, never an empty success; Tweakie never reads the user's cookies or browser profile.
//!
//! Caps: a 5 MiB fetch/read, a 64 KiB inline body, 20 links and 2 KiB of viewport text. HTTP is a
//! read-only `GET`; the reader never navigates, clicks or types.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::Cancel;
use contracts::{
    Budget, Confidence, Issue, IssueKind, MAX_BODY_BUDGET, SideEffect, Tier, ToolManifest,
};

use crate::cdp::PageSnapshot;
use crate::fetchers::{HttpFetcher, WebFetcher, decode_body, read_local};
use crate::readers::context::ReaderContext;
use crate::readers::registry::{Reader, ReaderFailure};
use crate::readers::report::{
    ContentOrigin, MAX_INLINE_CONTENT_CHARS, PositionAlignment, ReaderKind, ReaderLocator,
    ReaderReport,
};
use crate::readers::url::{file_url_path, is_http_url, url_ends_with_extension};

/// The reader and `provenance.tool` name.
pub const WEBPAGE_TOOL: &str = "webpage_reader";

/// The largest clean body window, in characters.
pub const WEBPAGE_BODY_CHARS: usize = 64 * 1024;

/// The largest number of links reported.
pub const WEBPAGE_LINKS: usize = 20;

/// The largest viewport text window, in characters. It covers the largest configured body budget
/// for all-Latin text, so a viewport-anchored slice is not cut short.
pub const WEBPAGE_VIEWPORT_CHARS: usize = MAX_BODY_BUDGET.read_chars();

const LINK_SECTION_CHARS: usize = 4 * 1024;
const MAX_LINK_TEXT_CHARS: usize = 160;
const MAX_LINK_HREF_CHARS: usize = 2_048;
const MAX_TITLE_CHARS: usize = 300;
const WEB_FETCH_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_EXTRACTED_TEXT_CHARS: usize = 128 * 1024;
const MAX_HTML_NODES: usize = 100_000;
const MAX_HTML_DEPTH: usize = 256;
const MAX_ATTRIBUTES: usize = 64;
/// Across the whole document, not per element: repeated short attributes (`<i a b c ...>`) would
/// otherwise hold millions of pairs in a 5 MiB page and allocate far more than the node cap
/// suggests. Past the budget, attributes are dropped and the extraction is marked truncated.
const MAX_DOCUMENT_ATTRIBUTES: usize = 8_192;

/// A page snapshot from a content channel that can see the tab (the controlled Chromium channel
/// in #227). Implementations must be read-only and must not navigate the user's browser.
pub trait LivePageProvider: Send + Sync {
    fn snapshot(
        &self,
        context: &ReaderContext,
        cancel: &Cancel,
    ) -> Result<Option<PageSnapshot>, Issue>;
}

/// Reads a web page: a public HTTP(S) URL or a local HTML file, with an optional live snapshot.
pub struct WebPageReader {
    fetcher: Arc<dyn WebFetcher>,
    live: Option<Arc<dyn LivePageProvider>>,
}

impl WebPageReader {
    /// The production reader: an anonymous HTTP fetch or a local file, no live channel.
    pub fn new() -> Self {
        Self {
            fetcher: Arc::new(HttpFetcher::new()),
            live: None,
        }
    }

    /// A reader with a different fetch channel (a test or an extension bridge).
    pub fn with_fetcher(fetcher: Arc<dyn WebFetcher>) -> Self {
        Self {
            fetcher,
            live: None,
        }
    }

    /// A reader whose live snapshot takes precedence over fetching.
    pub fn with_live_page(provider: Arc<dyn LivePageProvider>) -> Self {
        Self {
            fetcher: Arc::new(HttpFetcher::new()),
            live: Some(provider),
        }
    }

    /// A reader with both an injected fetch channel and a live snapshot channel.
    pub fn with_fetcher_and_live(
        fetcher: Arc<dyn WebFetcher>,
        provider: Arc<dyn LivePageProvider>,
    ) -> Self {
        Self {
            fetcher,
            live: Some(provider),
        }
    }
}

impl Default for WebPageReader {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader for WebPageReader {
    fn manifest(&self) -> ToolManifest {
        ToolManifest {
            name: WEBPAGE_TOOL.into(),
            description: "Reads a web page's URL, title, bounded clean text and links, and a \
                          live tab's selection, scroll and viewport text. A public URL is fetched \
                          anonymously; a login or anti-bot wall is reported, never bypassed."
                .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            tier: Tier::Text,
            side_effect: SideEffect::ReadsUserState,
        }
    }

    fn kind(&self) -> ReaderKind {
        ReaderKind::WebPage
    }

    fn applies(&self, context: &ReaderContext) -> bool {
        detect(context).is_some()
    }

    /// The HTTP fallback: live document text is primary (#577).
    fn fallback(&self) -> bool {
        true
    }

    fn read(
        &self,
        context: &ReaderContext,
        budget: Budget,
        cancel: &Cancel,
    ) -> Result<ReaderReport, ReaderFailure> {
        let started = Instant::now();
        let deadline = budget.time.and_then(|limit| started.checked_add(limit));
        if cancel.is_cancelled() {
            return Err(cancelled(started));
        }
        if out_of_time(deadline) {
            return Err(over_budget(started));
        }
        let Some(source) = detect(context) else {
            return Err(ReaderFailure::spent(
                Issue::new(
                    IssueKind::Unsupported,
                    "webpage_reader does not apply: the context names no web page",
                ),
                spent(started),
            ));
        };
        let mut report = ReaderReport::new(ReaderKind::WebPage, source.locator)
            .confidence(Confidence::Medium)
            .origin(ContentOrigin::None);

        if let Some(provider) = &self.live {
            match provider.snapshot(context, cancel) {
                Ok(Some(snapshot)) => {
                    return Ok(live_report(context, snapshot));
                }
                Ok(None) => {}
                Err(issue) => report = report.issue(issue),
            }
        }
        if cancel.is_cancelled() {
            return Err(cancelled(started));
        }
        if out_of_time(deadline) {
            return Err(over_budget(started));
        }

        // `detect` already accepted a local path by its HTML extension, so the prologue sniff
        // only applies to a fetched response.
        let local = matches!(&source.target, WebTarget::Local(_));
        let (channel, fetched) = match source.target {
            WebTarget::Remote(url) => {
                let timeout = fetch_timeout(budget, started);
                ("http", self.fetcher.fetch(&url, timeout, cancel))
            }
            WebTarget::Local(path) => ("file", read_local(&path, cancel)),
        };
        report = report.position("channel", channel);
        let page = match fetched {
            Ok(page) => page,
            Err(issue) => return Ok(report.issue(issue)),
        };
        if matches!(page.status, 401 | 403 | 429) {
            return Ok(report.issue(Issue::new(
                IssueKind::Downgraded,
                format!(
                    "the page refused an anonymous fetch (HTTP {}); it may need a login or a \
                     browser session, which Tweakie does not read",
                    page.status
                ),
            )));
        }
        if !(200..300).contains(&page.status) {
            return Ok(report.issue(Issue::new(
                IssueKind::Failed,
                format!("the page returned HTTP status {}", page.status),
            )));
        }
        let html = decode_body(&page.body, page.content_type.as_deref());
        if !local && !looks_like_html(&html, page.content_type.as_deref()) {
            return Ok(report.issue(Issue::new(
                IssueKind::Unsupported,
                "the URL did not return an HTML document",
            )));
        }
        if cancel.is_cancelled() {
            return Err(cancelled(started));
        }

        let extracted = extract_html(&html);
        if looks_like_challenge(&html, extracted.text_chars) {
            return Ok(report.issue(Issue::new(
                IssueKind::Downgraded,
                "the page looks like a login, consent or anti-bot wall; Tweakie does not read \
                 cookies or browser profiles",
            )));
        }
        report = report.position("http_status", page.status.to_string());
        if let Some(title) = extracted
            .title
            .clone()
            .filter(|title| !title.trim().is_empty())
            .or_else(|| {
                context
                    .app
                    .as_ref()
                    .and_then(|app| app.window_title.clone())
            })
        {
            report = report.position("title", title);
        }
        report = report
            .position("body_chars", extracted.text_chars.to_string())
            .position("links", extracted.links.len().to_string());
        if let Some(selection) = &context.selection {
            report = report.attention("selection", selection);
        }
        if extracted.text_chars == 0 {
            return Ok(report.issue(Issue::new(
                IssueKind::Downgraded,
                "the page has no readable text; it may need JavaScript or a login",
            )));
        }

        let (content, clipped) = build_content(&extracted.text, &extracted.links, None);
        report = report
            .origin(if matches!(channel, "file") {
                ContentOrigin::File
            } else {
                ContentOrigin::None
            })
            .content_window(content, MAX_INLINE_CONTENT_CHARS)
            .content_already_truncated(page.truncated || extracted.truncated || clipped)
            .confidence(Confidence::High);
        if out_of_time(deadline) {
            return Err(over_budget(started));
        }
        Ok(report)
    }
}

/// The locator and the source to read.
struct WebSource {
    locator: ReaderLocator,
    target: WebTarget,
}

enum WebTarget {
    Remote(String),
    Local(PathBuf),
}

fn detect(context: &ReaderContext) -> Option<WebSource> {
    if let Some(url) = context
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        if is_http_url(url) {
            // The PDF reader owns PDF URLs; a page that merely serves a PDF is not HTML.
            if url_ends_with_extension(url, "pdf") {
                return None;
            }
            return Some(WebSource {
                locator: ReaderLocator::url(url),
                target: WebTarget::Remote(url.to_owned()),
            });
        }
        if let Some(path) = file_url_path(url)
            && is_html_path(&path)
        {
            return Some(WebSource {
                locator: ReaderLocator::url(url),
                target: WebTarget::Local(path),
            });
        }
    }
    let path = context
        .document_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .filter(|path| is_html_path(path))?;
    let locator = ReaderLocator::file(path.to_string_lossy().into_owned());
    Some(WebSource {
        locator,
        target: WebTarget::Local(path),
    })
}

fn is_html_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("html")
                || extension.eq_ignore_ascii_case("htm")
                || extension.eq_ignore_ascii_case("xhtml")
        })
}

fn looks_like_html(html: &str, content_type: Option<&str>) -> bool {
    if content_type.is_some_and(|content_type| {
        let content_type = content_type.to_ascii_lowercase();
        content_type.contains("html") || content_type.contains("xml")
    }) {
        return true;
    }
    let mut end = html.len().min(1024);
    while !html.is_char_boundary(end) {
        end -= 1;
    }
    let prologue = html[..end].to_ascii_lowercase();
    ["<html", "<!doctype html", "<head", "<body", "<article"]
        .iter()
        .any(|marker| prologue.contains(marker))
}

fn fetch_timeout(budget: Budget, started: Instant) -> Duration {
    match budget.time {
        Some(limit) => limit
            .saturating_sub(started.elapsed())
            .min(WEB_FETCH_TIMEOUT),
        None => WEB_FETCH_TIMEOUT,
    }
}

fn cancelled(started: Instant) -> ReaderFailure {
    ReaderFailure::spent(
        Issue::new(
            IssueKind::Cancelled,
            "webpage_reader was cancelled; its partial result was dropped",
        ),
        spent(started),
    )
}

fn over_budget(started: Instant) -> ReaderFailure {
    ReaderFailure::spent(
        Issue::new(
            IssueKind::OverBudget,
            "webpage_reader ran out of time; its partial result was dropped",
        ),
        spent(started),
    )
}

fn spent(started: Instant) -> Budget {
    Budget {
        time: Some(started.elapsed()),
        ..Budget::default()
    }
}

fn out_of_time(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

/// Build the content window: cleaned body, a bounded link section, then a bounded viewport
/// section. Space is reserved before the body is clipped so the sections cannot be pushed off.
fn build_content(body: &str, links: &[Link], viewport: Option<&str>) -> (String, bool) {
    let mut link_lines = String::new();
    let mut link_chars = 0usize;
    let mut links_clipped = links.len() > WEBPAGE_LINKS;
    for link in links.iter().take(WEBPAGE_LINKS) {
        let line = format!("{} — {}\n", link.text, link.href);
        let chars = line.chars().count();
        if link_chars + chars > LINK_SECTION_CHARS {
            links_clipped = true;
            break;
        }
        link_chars += chars;
        link_lines.push_str(&line);
    }
    let viewport_raw = viewport
        .map(str::trim)
        .filter(|viewport| !viewport.is_empty());
    let viewport_chars = viewport_raw.map_or(0, |viewport| viewport.chars().count());
    let viewport_clipped = viewport_chars > WEBPAGE_VIEWPORT_CHARS;
    let viewport = viewport_raw.map(|viewport| clip_chars(viewport, WEBPAGE_VIEWPORT_CHARS));
    let reserved = link_chars + viewport_chars.min(WEBPAGE_VIEWPORT_CHARS) + 64;
    let body_cap = WEBPAGE_BODY_CHARS.saturating_sub(reserved);
    let body_clipped = body.chars().count() > body_cap;
    let mut content = clip_chars(body, body_cap);
    if !link_lines.is_empty() {
        content.push_str("\n--- links ---\n");
        content.push_str(&link_lines);
    }
    if let Some(viewport) = viewport {
        content.push_str("\n--- viewport ---\n");
        content.push_str(&viewport);
    }
    (content, body_clipped || links_clipped || viewport_clipped)
}

fn clip_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    text.chars().take(max_chars).collect()
}

/// One page link from the extractor.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Link {
    text: String,
    href: String,
}

/// The extractor's result before the reader applies its window.
struct Extracted {
    title: Option<String>,
    text: String,
    text_chars: usize,
    links: Vec<Link>,
    truncated: bool,
}

// --- Live page -------------------------------------------------------------------------------

fn live_report(context: &ReaderContext, snapshot: PageSnapshot) -> ReaderReport {
    let locator = if !snapshot.url.trim().is_empty() {
        ReaderLocator::url(snapshot.url.clone())
    } else if let Some(url) = context.url.as_deref().filter(|url| !url.trim().is_empty()) {
        ReaderLocator::url(url.trim())
    } else {
        ReaderLocator::none()
    };
    let mut report = ReaderReport::new(ReaderKind::WebPage, locator)
        .origin(ContentOrigin::AppLive)
        .freshness(crate::readers::report::Freshness::Live)
        .position_alignment(PositionAlignment::SameSource)
        .confidence(Confidence::High)
        .position("channel", "cdp");
    let title = if snapshot.title.trim().is_empty() {
        context
            .app
            .as_ref()
            .and_then(|app| app.window_title.clone())
            .unwrap_or_default()
    } else {
        snapshot.title.clone()
    };
    if !title.trim().is_empty() {
        report = report.position("title", title);
    }
    let body = clean_text(&snapshot.text);
    let body_chars = visible_chars(&body);
    let viewport_text = snapshot.viewport_text.trim();
    let mut links = Vec::new();
    let mut links_seen = 0usize;
    for link in &snapshot.links {
        let text = clip_chars(link.text.trim(), MAX_LINK_TEXT_CHARS);
        let href = clip_chars(link.href.trim(), MAX_LINK_HREF_CHARS);
        if text.is_empty() || href.is_empty() {
            continue;
        }
        links_seen += 1;
        if links.len() < WEBPAGE_LINKS {
            links.push(Link { text, href });
        }
    }
    let links_clipped = links_seen > WEBPAGE_LINKS;
    report = report
        .position("body_chars", body_chars.to_string())
        .position("links", links.len().to_string())
        .position("viewport_scroll_pct", format!("{:.4}", snapshot.scroll_pct))
        .position(
            "viewport",
            format!("{}x{}", snapshot.viewport.width, snapshot.viewport.height),
        );
    if let Some(selection) = snapshot
        .selection
        .as_deref()
        .map(str::trim)
        .filter(|selection| !selection.is_empty())
        .or(context.selection.as_deref())
    {
        report = report.attention("selection", selection);
    }
    // A live snapshot is subject to the same wall rule as a fetch: a login, consent or CAPTCHA
    // page is a locator plus an issue, never a content-bearing success.
    if looks_like_challenge(&body, body_chars)
        || (!viewport_text.is_empty() && looks_like_challenge(viewport_text, body_chars))
    {
        return report.issue(Issue::new(
            IssueKind::Downgraded,
            "the live page looks like a login, consent or anti-bot wall; Tweakie does not read \
             cookies or browser profiles",
        ));
    }
    if body_chars == 0 && viewport_text.is_empty() && links.is_empty() {
        return report.issue(Issue::new(
            IssueKind::Downgraded,
            "the live page has no readable text; it may need JavaScript or a login",
        ));
    }
    let (content, clipped) = build_content(&body, &links, Some(viewport_text));
    report
        .content_window(content, MAX_INLINE_CONTENT_CHARS)
        .content_already_truncated(snapshot.truncated || clipped || links_clipped)
}

// --- Challenge detection ---------------------------------------------------------------------

/// Markers that only a login or anti-bot wall emits.
///
/// `HARD` markers are the wall itself and count wherever they appear. `WIDGET` markers (a
/// password field or a CAPTCHA) are also used by ordinary articles for a comment or newsletter
/// form, so they count only when the page has little text, as do the `SOFT` phrases. Without
/// that guard, a readable article with a reCAPTCHA-protected footer form loses its clean text to
/// a false wall verdict.
fn looks_like_challenge(html: &str, text_chars: usize) -> bool {
    const HARD: &[&str] = &[
        "cf-challenge",
        "checking your browser before accessing",
        "verify you are human",
    ];
    const WIDGET: &[&str] = &[
        "type=\"password\"",
        "type='password'",
        "type=password",
        "g-recaptcha",
        "h-captcha",
        "hcaptcha",
        "recaptcha/api",
    ];
    const SOFT: &[&str] = &[
        "sign in to continue",
        "log in to continue",
        "login required",
        "please sign in",
        "access denied",
    ];
    let lower = html.to_ascii_lowercase();
    HARD.iter().any(|marker| lower.contains(marker))
        || (text_chars < 1_200
            && (WIDGET.iter().any(|marker| lower.contains(marker))
                || SOFT.iter().any(|marker| lower.contains(marker))))
}

// --- HTML extraction -------------------------------------------------------------------------

const RAW_TAGS: &[&str] = &[
    "script", "style", "noscript", "template", "svg", "iframe", "object", "embed", "canvas",
];
const NOISE_TAGS: &[&str] = &[
    "script", "style", "noscript", "nav", "header", "footer", "aside", "form", "button", "input",
    "select", "textarea", "iframe", "svg", "template", "canvas", "object", "embed", "head",
];
/// Whole class/id tokens (a trailing `-` means "token prefix"). Full names keep words such as
/// "cookie" in `class="cookie-recipe"` from marking a whole article as chrome.
const NOISE_HINTS: &[&str] = &[
    "advert",
    "advertisement",
    "promo",
    "sponsor",
    "sidebar",
    "cookie-banner",
    "cookie-consent",
    "cookie-notice",
    "cookie-policy",
    "cookie-bar",
    "banner",
    "newsletter",
    "newsletter-signup",
    "newsletter-form",
    "social-share",
    "share-",
    "breadcrumb",
    "related-",
];
const VOID_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];
const BLOCK_TAGS: &[&str] = &[
    "p",
    "div",
    "br",
    "li",
    "tr",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "section",
    "article",
    "main",
    "blockquote",
    "pre",
    "td",
    "th",
    "dd",
    "dt",
    "figure",
    "figcaption",
    "ul",
    "ol",
    "table",
    "thead",
    "tbody",
    "tfoot",
    "hr",
];

#[derive(Debug)]
enum Node {
    Element(Element),
    Text(String),
}

#[derive(Debug)]
struct Element {
    tag: String,
    attrs: Vec<(String, String)>,
    children: Vec<Node>,
}

impl Element {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(attribute, _)| attribute == name)
            .map(|(_, value)| value.as_str())
    }

    fn is_noise(&self) -> bool {
        if NOISE_TAGS.contains(&self.tag.as_str()) {
            return true;
        }
        // The page's own article is never noise by a class hint: "cookie-recipe" and
        // "newsletter-post" are content, and dropping the candidate loses the whole page.
        if self.is_candidate() {
            return false;
        }
        // A hint is a whole class/id token (or a prefix when it ends with `-`), not a substring
        // inside an unrelated word. A generated class such as "cookie-banner__content" is not
        // matched, but the tag and text-weight rules still keep that chrome out of the candidate.
        let class = self.attr("class").unwrap_or_default();
        let id = self.attr("id").unwrap_or_default();
        class
            .split_whitespace()
            .chain(id.split_whitespace())
            .any(|token| {
                NOISE_HINTS.iter().any(|hint| {
                    if hint.ends_with('-') {
                        // Keep the separator: `share-` matches `share-buttons`, not `shared`.
                        token
                            .get(..hint.len())
                            .is_some_and(|start| start.eq_ignore_ascii_case(hint))
                            && token.len() > hint.len()
                    } else {
                        token.eq_ignore_ascii_case(hint)
                    }
                })
            })
    }

    fn is_candidate(&self) -> bool {
        self.tag == "article"
            || self.tag == "main"
            || self
                .attr("role")
                .is_some_and(|role| role.eq_ignore_ascii_case("main"))
            || self
                .attr("itemprop")
                .is_some_and(|item| item.eq_ignore_ascii_case("articleBody"))
    }
}

fn extract_html(html: &str) -> Extracted {
    let (roots, title, overflow) = parse_html(html);
    let mut elements = Vec::new();
    collect_elements(&roots, &mut elements);
    let candidate = elements
        .iter()
        .filter(|element| element.is_candidate())
        .map(|element| (text_weight(element), element))
        .filter(|(weight, _)| *weight > 0)
        .max_by_key(|(weight, _)| *weight)
        .map(|(_, element)| element);
    let body = elements.iter().find(|element| element.tag == "body");
    let children: &[Node] = match candidate.or(body) {
        Some(element) => &element.children,
        None => &roots,
    };
    let mut sink = Sink::default();
    render(children, &mut sink);
    let text = clean_text(&sink.text);
    let mut links = Vec::new();
    let links_clipped = collect_links(children, &mut links);
    let title = clean_inline(&decode_entities(&title));
    Extracted {
        title: (!title.is_empty()).then(|| clip_chars(&title, MAX_TITLE_CHARS)),
        text,
        text_chars: sink.chars,
        links,
        truncated: overflow || sink.truncated || links_clipped,
    }
}

fn parse_html(html: &str) -> (Vec<Node>, String, bool) {
    let mut roots = Vec::new();
    let mut stack: Vec<Element> = Vec::new();
    let mut title = String::new();
    let mut nodes = 0usize;
    let mut attributes = 0usize;
    let mut overflow = false;
    let mut index = 0usize;
    while index < html.len() {
        let rest = &html[index..];
        if rest.starts_with("<!--") {
            index = rest
                .find("-->")
                .map(|found| index + found + 3)
                .unwrap_or(html.len());
            continue;
        }
        let Some(after_lt) = rest.strip_prefix('<') else {
            let next = rest
                .find('<')
                .map(|found| index + found)
                .unwrap_or(html.len());
            let text = &html[index..next];
            if nodes < MAX_HTML_NODES {
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(Node::Text(decode_entities(text)));
                } else if !text.trim().is_empty() {
                    roots.push(Node::Text(decode_entities(text)));
                }
                nodes += 1;
            } else if !text.trim().is_empty() {
                overflow = true;
            }
            index = next;
            continue;
        };
        // A `<` starts a tag only when a tag can follow it. A literal `<` in prose (`a < b`) is
        // kept as text instead of dropping the span up to the next `>` or the rest of the page.
        if !after_lt
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'/' | b'!' | b'?'))
        {
            if nodes < MAX_HTML_NODES {
                match stack.last_mut() {
                    Some(parent) => parent.children.push(Node::Text("<".into())),
                    None => roots.push(Node::Text("<".into())),
                }
                nodes += 1;
            } else {
                overflow = true;
            }
            index += 1;
            continue;
        }
        if after_lt.starts_with('!') || after_lt.starts_with('?') {
            index = match rest.find('>') {
                Some(found) => index + found + 1,
                None => {
                    overflow = true;
                    html.len()
                }
            };
            continue;
        }
        let Some(end) = find_tag_end(html, index + 1) else {
            // An unterminated tag consumes the rest of the input; mark the report truncated.
            overflow = true;
            break;
        };
        let tag_body = &html[index + 1..end];
        index = end + 1;
        if let Some(closing) = tag_body.strip_prefix('/') {
            let name = tag_name(closing);
            if let Some(position) = stack.iter().rposition(|element| element.tag == name) {
                while stack.len() > position {
                    pop_element(&mut stack, &mut roots);
                }
            }
            continue;
        }
        let remaining = MAX_DOCUMENT_ATTRIBUTES.saturating_sub(attributes);
        let (name, attrs, self_closing) = parse_open_tag(tag_body, remaining.min(MAX_ATTRIBUTES));
        attributes += attrs.len();
        if attributes >= MAX_DOCUMENT_ATTRIBUTES {
            overflow = true;
        }
        if name.is_empty() {
            continue;
        }
        if name == "title" {
            if let Some(close) = find_close(html, index, "title") {
                title = html[index..close].to_owned();
                index = after_tag(html, close);
            }
            continue;
        }
        // `br` and `hr` are void but still separate the text around them. Keep the break as a
        // text node so rendering does not join the neighbouring words into one token.
        if matches!(name.as_str(), "br" | "hr") {
            if nodes < MAX_HTML_NODES {
                match stack.last_mut() {
                    Some(parent) => parent.children.push(Node::Text("\n".into())),
                    None => roots.push(Node::Text("\n".into())),
                }
                nodes += 1;
            }
            continue;
        }
        // A void element has no closing tag, and `embed` is both void and raw. Skip it before the
        // raw branch, which consumes to EOF when it finds no close tag; otherwise one `<embed>`
        // silently discards the rest of the page.
        if VOID_TAGS.contains(&name.as_str()) {
            continue;
        }
        if RAW_TAGS.contains(&name.as_str()) {
            // A script or style consumes to EOF when its close tag is missing, as in HTML; it
            // must not be parsed as page text, and a body cut at the byte cap often ends here.
            // A self-closing `/` on a non-void raw element is ignored, as in HTML.
            index = match find_close(html, index, &name) {
                Some(close) => after_tag(html, close),
                None => html.len(),
            };
            continue;
        }
        if self_closing {
            continue;
        }
        if nodes >= MAX_HTML_NODES {
            overflow = true;
            continue;
        }
        nodes += 1;
        if stack.len() < MAX_HTML_DEPTH {
            stack.push(Element {
                tag: name,
                attrs,
                children: Vec::new(),
            });
        }
    }
    while !stack.is_empty() {
        pop_element(&mut stack, &mut roots);
    }
    let title = clean_inline(&title);
    (roots, title, overflow)
}

fn pop_element(stack: &mut Vec<Element>, roots: &mut Vec<Node>) {
    let Some(element) = stack.pop() else {
        return;
    };
    match stack.last_mut() {
        Some(parent) => parent.children.push(Node::Element(element)),
        None => roots.push(Node::Element(element)),
    }
}

/// The index of the `>` that closes a tag, ignoring a `>` inside a quoted attribute value.
fn find_tag_end(html: &str, from: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut quote = None;
    let mut index = from;
    while index < bytes.len() {
        match bytes[index] {
            b'"' | b'\'' if quote == Some(bytes[index]) => quote = None,
            b'"' | b'\'' if quote.is_none() => quote = Some(bytes[index]),
            b'>' if quote.is_none() => return Some(index),
            _ => {}
        }
        index += 1;
    }
    None
}

fn tag_name(body: &str) -> String {
    body.chars()
        .take_while(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | ':')
        })
        .collect::<String>()
        .to_ascii_lowercase()
}

fn parse_open_tag(body: &str, max_attributes: usize) -> (String, Vec<(String, String)>, bool) {
    let body = body.trim_end();
    let self_closing = body.ends_with('/');
    let body = body.trim_end_matches('/').trim_end();
    let name = tag_name(body);
    let mut attrs = Vec::new();
    let rest = &body[name.len()..];
    let bytes = rest.as_bytes();
    let mut index = 0usize;
    while index < rest.len() && attrs.len() < max_attributes {
        while index < rest.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= rest.len() {
            break;
        }
        // A stray separator cannot start an attribute name. Skip it so the loop always makes
        // progress on malformed input such as `<div a/b>` instead of spinning on the same byte.
        if bytes[index] == b'/' {
            index += 1;
            continue;
        }
        let start = index;
        while index < rest.len()
            && !bytes[index].is_ascii_whitespace()
            && !matches!(bytes[index], b'=' | b'/')
        {
            index += 1;
        }
        let attribute = rest[start..index].to_ascii_lowercase();
        while index < rest.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let mut value = String::new();
        if index < rest.len() && bytes[index] == b'=' {
            index += 1;
            while index < rest.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            if index < rest.len() && matches!(bytes[index], b'"' | b'\'') {
                let quote = bytes[index];
                index += 1;
                let start = index;
                while index < rest.len() && bytes[index] != quote {
                    index += 1;
                }
                value = rest[start..index].to_owned();
                if index < rest.len() {
                    index += 1;
                }
            } else {
                let start = index;
                while index < rest.len() && !bytes[index].is_ascii_whitespace() {
                    index += 1;
                }
                value = rest[start..index].to_owned();
            }
        }
        if !attribute.is_empty() {
            attrs.push((attribute, decode_entities(&value)));
        }
    }
    (name, attrs, self_closing)
}

fn find_close(html: &str, from: usize, tag: &str) -> Option<usize> {
    let mut search = from;
    while let Some(found) = html[search..].find("</") {
        let position = search + found;
        let after = &html.as_bytes()[position + 2..];
        if after.len() >= tag.len() && after[..tag.len()].eq_ignore_ascii_case(tag.as_bytes()) {
            // `</scriptx>` is a different end tag, not the close of an open `<script>`; only a
            // delimiter (or EOF) after the name closes it. Otherwise its body would be parsed
            // as page text.
            let closes = html
                .as_bytes()
                .get(position + 2 + tag.len())
                .is_none_or(|byte| {
                    matches!(byte, b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
                });
            if closes {
                return Some(position);
            }
        }
        search = position + 2;
    }
    None
}

/// The index just past the `>` of a tag that starts at `close`'s `</`, or the end of input.
fn after_tag(html: &str, close: usize) -> usize {
    html[close..]
        .find('>')
        .map(|found| close + found + 1)
        .unwrap_or(html.len())
}

fn collect_elements<'a>(nodes: &'a [Node], out: &mut Vec<&'a Element>) {
    for node in nodes {
        if let Node::Element(element) = node {
            out.push(element);
            collect_elements(&element.children, out);
        }
    }
}

fn text_weight(element: &Element) -> usize {
    if element.is_noise() {
        return 0;
    }
    element
        .children
        .iter()
        .map(|node| match node {
            Node::Text(text) => text
                .chars()
                .filter(|character| !character.is_whitespace())
                .count(),
            Node::Element(element) => text_weight(element),
        })
        .sum()
}

/// Collect at most [`WEBPAGE_LINKS`] links. Returns whether more links were dropped, so the
/// caller can report the truncation instead of presenting a capped list as the whole page.
fn collect_links(nodes: &[Node], out: &mut Vec<Link>) -> bool {
    let mut clipped = false;
    collect_links_into(nodes, out, &mut clipped);
    clipped
}

fn collect_links_into(nodes: &[Node], out: &mut Vec<Link>, clipped: &mut bool) {
    for node in nodes {
        if let Node::Element(element) = node {
            if element.is_noise() {
                continue;
            }
            if element.tag == "a"
                && let Some(href) = element.attr("href")
            {
                let href = href.trim();
                if !href.is_empty()
                    && !href.starts_with('#')
                    && !href.to_ascii_lowercase().starts_with("javascript:")
                {
                    let mut sink = Sink::default();
                    render(&element.children, &mut sink);
                    let text = clean_inline(&sink.text);
                    if !text.is_empty() {
                        if out.len() < WEBPAGE_LINKS {
                            out.push(Link {
                                text: clip_chars(&text, MAX_LINK_TEXT_CHARS),
                                href: clip_chars(href, MAX_LINK_HREF_CHARS),
                            });
                        } else {
                            *clipped = true;
                        }
                    }
                }
            }
            collect_links_into(&element.children, out, clipped);
        }
    }
}

#[derive(Default)]
struct Sink {
    text: String,
    /// Visible (non-whitespace) characters, including text past the stored window.
    chars: usize,
    stored: usize,
    truncated: bool,
}

impl Sink {
    fn push(&mut self, value: &str) {
        self.chars += visible_chars(value);
        let room = MAX_EXTRACTED_TEXT_CHARS.saturating_sub(self.stored);
        if room == 0 {
            self.truncated |= !value.trim().is_empty();
            return;
        }
        let mut taken = 0usize;
        for character in value.chars().take(room) {
            self.text.push(character);
            taken += 1;
        }
        self.stored += taken;
        self.truncated |= taken < value.chars().count();
    }

    fn newline(&mut self) {
        if !self.text.is_empty() && !self.text.ends_with('\n') {
            self.text.push('\n');
        }
    }
}

fn render(nodes: &[Node], sink: &mut Sink) {
    for node in nodes {
        match node {
            Node::Text(text) => sink.push(text),
            Node::Element(element) => {
                if element.is_noise() {
                    continue;
                }
                let block = BLOCK_TAGS.contains(&element.tag.as_str());
                if block {
                    sink.newline();
                }
                render(&element.children, sink);
                if block {
                    sink.newline();
                }
            }
        }
    }
}

fn visible_chars(text: &str) -> usize {
    text.chars()
        .filter(|character| !character.is_whitespace())
        .count()
}

fn clean_text(text: &str) -> String {
    let mut out = String::new();
    for line in text.replace("\r\n", "\n").split('\n') {
        let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&collapsed);
    }
    out
}

fn clean_inline(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;
    while let Some(found) = text[index..].find('&') {
        let amp = index + found;
        out.push_str(&text[index..amp]);
        let rest = &text[amp..];
        let end = rest
            .char_indices()
            .nth(12)
            .map(|(index, _)| index)
            .unwrap_or(rest.len());
        let Some(semi) = rest[..end].find(';') else {
            out.push('&');
            index = amp + 1;
            continue;
        };
        match decode_entity(&rest[1..semi]) {
            Some(character) => {
                out.push(character);
                index = amp + semi + 1;
            }
            None => {
                out.push('&');
                index = amp + 1;
            }
        }
    }
    out.push_str(&text[index..]);
    out
}

fn decode_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        "mdash" => Some('—'),
        "ndash" => Some('–'),
        "hellip" => Some('…'),
        "rsquo" => Some('’'),
        "lsquo" => Some('‘'),
        "rdquo" => Some('”'),
        "ldquo" => Some('“'),
        "copy" => Some('©'),
        "reg" => Some('®'),
        "trade" => Some('™'),
        _ => {
            let digits = entity.strip_prefix('#')?;
            let value = if let Some(hex) = digits
                .strip_prefix('x')
                .or_else(|| digits.strip_prefix('X'))
            {
                u32::from_str_radix(hex, 16).ok()?
            } else {
                digits.parse::<u32>().ok()?
            };
            char::from_u32(value)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::cdp::Viewport;
    use crate::fetchers::FetchedPage;
    use contracts::{EvidenceContent, Trust};

    use super::*;

    struct FixedFetch(FetchedPage);

    impl WebFetcher for FixedFetch {
        fn fetch(&self, _: &str, _: Duration, _: &Cancel) -> Result<FetchedPage, Issue> {
            Ok(self.0.clone())
        }
    }

    struct FailingFetch;

    impl WebFetcher for FailingFetch {
        fn fetch(&self, _: &str, _: Duration, _: &Cancel) -> Result<FetchedPage, Issue> {
            Err(Issue::new(IssueKind::Failed, "the network is down"))
        }
    }

    struct FixedSnapshot(Option<PageSnapshot>);

    impl LivePageProvider for FixedSnapshot {
        fn snapshot(&self, _: &ReaderContext, _: &Cancel) -> Result<Option<PageSnapshot>, Issue> {
            Ok(self.0.clone())
        }
    }

    struct FailingSnapshot;

    impl LivePageProvider for FailingSnapshot {
        fn snapshot(&self, _: &ReaderContext, _: &Cancel) -> Result<Option<PageSnapshot>, Issue> {
            Err(Issue::new(
                IssueKind::Downgraded,
                "no controlled tab is attached",
            ))
        }
    }

    fn html_page(body: &str) -> FetchedPage {
        FetchedPage {
            status: 200,
            content_type: Some("text/html; charset=utf-8".into()),
            body: body.as_bytes().to_vec(),
            truncated: false,
        }
    }

    fn context(url: &str) -> ReaderContext {
        ReaderContext {
            url: Some(url.into()),
            selection: Some("selected text".into()),
            ..ReaderContext::default()
        }
    }

    fn read(reader: &WebPageReader, context: &ReaderContext) -> ReaderReport {
        reader
            .read(context, Budget::default(), &Cancel::default())
            .expect("a report")
    }

    fn text_of(report: &ReaderReport) -> String {
        report.render()
    }

    fn article_page() -> FetchedPage {
        html_page(
            r##"<html><head><title>Deep work &amp; focus</title>
<style>body { color: red }</style></head><body>
<nav class="menu">Navigation noise</nav>
<article><h1>Deep work</h1><p>Focused work is valuable.</p>
<a href="https://example.test/one">One</a>
<a href="#skip">Skip</a>
<a href="javascript:void(0)">Bad</a>
</article>
<footer>Footer noise</footer></body></html>"##,
        )
    }

    #[test]
    fn a_public_article_yields_url_title_clean_text_and_links() {
        let reader = WebPageReader::with_fetcher(Arc::new(FixedFetch(article_page())));
        let report = read(&reader, &context("https://example.test/article"));
        let text = text_of(&report);
        assert!(
            !text.contains(
                "
kind:"
            ),
            "{text}"
        );
        assert!(text.contains("locator.type: url"), "{text}");
        assert!(text.contains("https://example.test/article"), "{text}");
        assert!(text.contains("position.channel: http"), "{text}");
        assert!(text.contains("position.title: Deep work & focus"), "{text}");
        assert!(text.contains("Focused work is valuable."), "{text}");
        assert!(!text.contains("Navigation noise"), "{text}");
        assert!(!text.contains("Footer noise"), "{text}");
        assert!(!text.contains("color: red"), "{text}");
        assert!(text.contains("position.links: 1"), "{text}");
        assert!(text.contains("https://example.test/one"), "{text}");
        assert!(
            text.contains("attention.selection: selected text"),
            "{text}"
        );
        assert!(!text.contains("content.origin"), "{text}");
        assert!(text.contains("content.freshness: unknown"), "{text}");
    }

    #[test]
    fn the_extractor_prefers_the_article_container() {
        let extracted = extract_html(
            r#"<html><body><p>Body intro</p><main><p>Main text</p></main>
            <article><p>Article text</p></article></body></html>"#,
        );
        assert!(
            extracted.text.contains("Article text"),
            "{:?}",
            extracted.text
        );
        assert!(
            !extracted.text.contains("Body intro"),
            "{:?}",
            extracted.text
        );
        assert!(
            !extracted.text.contains("Main text"),
            "{:?}",
            extracted.text
        );
    }

    #[test]
    fn a_login_wall_is_a_locator_plus_an_issue() {
        let page = html_page(
            r#"<html><head><title>Sign in</title></head><body>
            <form><input type="password"><button>Sign in</button></form>
            <p>Sign in to continue</p></body></html>"#,
        );
        let reader = WebPageReader::with_fetcher(Arc::new(FixedFetch(page)));
        let report = read(&reader, &context("https://example.test/private"));
        let text = text_of(&report);
        assert!(text.contains("https://example.test/private"), "{text}");
        assert!(text.contains("anti-bot wall"), "{text}");
        assert!(!text.contains("Sign in to continue"), "{text}");
        assert!(text.split_once("---\n").unwrap().1.is_empty(), "{text}");
        assert!(!text.contains("content.chars"), "{text}");
    }

    #[test]
    fn a_refused_status_is_a_locator_plus_an_issue() {
        let page = FetchedPage {
            status: 401,
            content_type: Some("text/html".into()),
            body: Vec::new(),
            truncated: false,
        };
        let reader = WebPageReader::with_fetcher(Arc::new(FixedFetch(page)));
        let text = text_of(&read(&reader, &context("https://example.test/private")));
        assert!(
            text.contains("refused an anonymous fetch (HTTP 401)"),
            "{text}"
        );
    }

    #[test]
    fn a_non_html_response_is_not_extracted() {
        let page = FetchedPage {
            status: 200,
            content_type: Some("application/pdf".into()),
            body: b"%PDF-1.7".to_vec(),
            truncated: false,
        };
        let reader = WebPageReader::with_fetcher(Arc::new(FixedFetch(page)));
        let text = text_of(&read(&reader, &context("https://example.test/file")));
        assert!(text.contains("did not return an HTML document"), "{text}");
    }

    #[test]
    fn a_fetch_failure_keeps_the_url_locator() {
        let reader = WebPageReader::with_fetcher(Arc::new(FailingFetch));
        let text = text_of(&read(&reader, &context("https://example.test/down")));
        assert!(text.contains("locator.type: url"), "{text}");
        assert!(text.contains("the network is down"), "{text}");
    }

    #[test]
    fn a_local_file_is_read_without_a_network() {
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("webpage-reader-tests");
        std::fs::create_dir_all(&directory).expect("the test scratch directory");
        let path = directory.join(format!("local-{}.html", std::process::id()));
        std::fs::write(
            &path,
            "<html><head><title>Local page</title></head><body><p>local body</p></body></html>",
        )
        .expect("a local HTML file");
        let url = format!("file:///{}", path.to_string_lossy().replace('\\', "/"));
        let reader = WebPageReader::new();
        assert!(reader.applies(&context(&url)));
        let text = text_of(&read(&reader, &context(&url)));
        assert!(text.contains("position.channel: file"), "{text}");
        assert!(text.contains("position.title: Local page"), "{text}");
        assert!(text.contains("local body"), "{text}");
        assert!(!text.contains("content.origin"), "{text}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_local_html_fragment_is_not_re_sniffed() {
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("webpage-reader-tests");
        std::fs::create_dir_all(&directory).expect("the test scratch directory");
        let path = directory.join(format!("fragment-{}.html", std::process::id()));
        std::fs::write(&path, "<div>fragment only</div>").expect("a local HTML fragment");
        let url = format!("file:///{}", path.to_string_lossy().replace('\\', "/"));
        let text = text_of(&read(&WebPageReader::new(), &context(&url)));
        let _ = std::fs::remove_file(&path);
        assert!(text.contains("fragment only"), "{text}");
        assert!(!text.contains("did not return an HTML document"), "{text}");
    }

    #[test]
    fn a_controlled_snapshot_adds_selection_scroll_and_viewport_text() {
        let links = (0..25)
            .map(|index| crate::cdp::PageLink {
                text: format!("link-{index}"),
                href: format!("https://example.test/{index}"),
            })
            .collect();
        let snapshot = PageSnapshot {
            url: "https://example.test/article".into(),
            title: "Snapshot title".into(),
            selection: Some("picked words".into()),
            scroll_pct: 0.25,
            viewport: Viewport {
                width: 1280.0,
                height: 720.0,
                scroll_x: 0.0,
                scroll_y: 180.0,
            },
            text: "Body from the tab".into(),
            viewport_text: "视".repeat(WEBPAGE_VIEWPORT_CHARS + 1),
            text_chars: 17,
            truncated: false,
            links,
        };
        let reader = WebPageReader::with_fetcher_and_live(
            Arc::new(FailingFetch),
            Arc::new(FixedSnapshot(Some(snapshot))),
        );
        let report = read(&reader, &context("https://example.test/article"));
        let text = text_of(&report);
        assert!(text.contains("position.channel: cdp"), "{text}");
        assert!(!text.contains("content.origin"), "{text}");
        assert!(text.contains("content.freshness: live"), "{text}");
        assert!(!text.contains("content.position_alignment"), "{text}");
        assert!(text.contains("attention.selection: picked words"), "{text}");
        assert!(
            text.contains("position.viewport_scroll_pct: 0.2500"),
            "{text}"
        );
        assert!(text.contains("position.links: 20"), "{text}");
        assert!(text.contains("link-19"), "{text}");
        assert!(!text.contains("link-20"), "{text}");
        assert!(text.contains("--- viewport ---"), "{text}");
        assert!(
            text.contains(&"视".repeat(WEBPAGE_VIEWPORT_CHARS)),
            "{text}"
        );
        assert!(
            !text.contains(&"视".repeat(WEBPAGE_VIEWPORT_CHARS + 1)),
            "{text}"
        );
        assert!(!text.contains("the network is down"), "{text}");
    }

    #[test]
    fn a_live_failure_falls_back_to_the_fetch_with_an_issue() {
        let reader = WebPageReader::with_fetcher_and_live(
            Arc::new(FixedFetch(article_page())),
            Arc::new(FailingSnapshot),
        );
        let text = text_of(&read(&reader, &context("https://example.test/article")));
        assert!(text.contains("no controlled tab is attached"), "{text}");
        assert!(text.contains("Focused work is valuable."), "{text}");
        assert!(text.contains("position.channel: http"), "{text}");
    }

    #[test]
    fn a_pdf_url_belongs_to_the_pdf_reader() {
        assert!(!WebPageReader::new().applies(&context("https://example.test/paper.pdf")));
    }

    #[test]
    fn a_non_web_context_does_not_run() {
        let failure = WebPageReader::new()
            .read(
                &ReaderContext::default(),
                Budget::default(),
                &Cancel::default(),
            )
            .expect_err("no web page");
        assert_eq!(failure.issue.kind, IssueKind::Unsupported);
    }

    #[test]
    fn a_cancelled_read_drops_its_partial_report() {
        let cancel = Cancel::default();
        cancel.cancel();
        let failure = WebPageReader::with_fetcher(Arc::new(FixedFetch(article_page())))
            .read(
                &context("https://example.test/a"),
                Budget::default(),
                &cancel,
            )
            .expect_err("cancelled");
        assert_eq!(failure.issue.kind, IssueKind::Cancelled);
    }

    #[test]
    fn the_manifest_is_read_only_text() {
        let manifest = WebPageReader::new().manifest();
        assert_eq!(manifest.name, WEBPAGE_TOOL);
        assert_eq!(manifest.tier, Tier::Text);
        assert_eq!(manifest.side_effect, SideEffect::ReadsUserState);
    }

    #[test]
    fn the_page_is_untrusted_text_evidence() {
        let reader = WebPageReader::with_fetcher(Arc::new(FixedFetch(article_page())));
        let registry = crate::readers::registry::ReaderRegistry::new(vec![Arc::new(reader)]);
        let evidence = registry
            .invoke(
                WEBPAGE_TOOL,
                &context("https://example.test/article"),
                Budget::default(),
                &Cancel::default(),
                None,
            )
            .expect("evidence");
        assert_eq!(evidence.provenance.tool, WEBPAGE_TOOL);
        assert_eq!(evidence.trust, Trust::Untrusted);
        assert!(matches!(evidence.content, EvidenceContent::Text(_)));
    }

    #[test]
    fn entities_are_decoded() {
        assert_eq!(
            decode_entities("a &amp; b &#38; c &#x26; d &unknown;"),
            "a & b & c & d &unknown;"
        );
        assert_eq!(decode_entities("&lt;tag&gt;"), "<tag>");
    }

    #[test]
    fn challenge_markers_on_a_long_page_need_the_wall_itself() {
        assert!(looks_like_challenge("<p>Login required</p>", 20));
        assert!(!looks_like_challenge(
            &format!("<p>Login required</p>{}", "article ".repeat(300)),
            2_000
        ));
        // A comment or newsletter form with a password or CAPTCHA field is common on ordinary
        // articles; it only counts as a wall when the page itself has little text.
        assert!(!looks_like_challenge("<input type=\"password\">", 5_000));
        assert!(looks_like_challenge("<input type=\"password\">", 40));
        assert!(looks_like_challenge("<div class=\"cf-challenge\">", 5_000));
    }

    #[test]
    fn a_void_embed_does_not_end_the_page() {
        let extracted =
            extract_html("<article><p>before</p><embed src=\"movie\"><p>after</p></article>");
        assert!(extracted.text.contains("before"), "{:?}", extracted.text);
        assert!(extracted.text.contains("after"), "{:?}", extracted.text);
    }

    #[test]
    fn a_link_cap_is_reported_as_truncation() {
        let anchors: String = (0..25)
            .map(|index| format!("<a href=\"https://example.test/{index}\">link {index}</a>"))
            .collect();
        let extracted = extract_html(&format!("<article>{anchors}</article>"));
        assert_eq!(extracted.links.len(), WEBPAGE_LINKS);
        assert!(extracted.truncated);
    }

    #[test]
    fn a_multibyte_prologue_is_not_sliced_mid_character() {
        let mut html = "<html>".to_owned();
        html.push_str(&"中".repeat(340));
        assert!(!html.is_char_boundary(1024));
        assert!(looks_like_html(&html, None));
    }

    #[test]
    fn an_entity_after_multibyte_text_is_still_decoded() {
        assert_eq!(decode_entities("AT&amp;B 中文中文"), "AT&B 中文中文");
        assert_eq!(decode_entities("中文 &mdash; 中文"), "中文 — 中文");
    }

    #[test]
    fn an_unclosed_script_or_style_is_dropped_to_the_end() {
        let extracted = extract_html("<article><p>visible</p><script>var secret = 1;");
        assert!(extracted.text.contains("visible"), "{:?}", extracted.text);
        assert!(!extracted.text.contains("secret"), "{:?}", extracted.text);
        let extracted = extract_html("<article><p>visible</p><style>.secret { color: red }");
        assert!(!extracted.text.contains("secret"), "{:?}", extracted.text);
    }

    #[test]
    fn a_stray_slash_in_a_tag_is_skipped() {
        let (name, attrs, self_closing) = parse_open_tag("div a/b", MAX_ATTRIBUTES);
        assert_eq!(name, "div");
        assert!(
            attrs
                .iter()
                .any(|(key, value)| key == "a" && value.is_empty())
        );
        assert!(!self_closing);
        let (_, attrs, _) = parse_open_tag("div class=\"a\"/data-x=\"1\"", MAX_ATTRIBUTES);
        assert!(
            attrs
                .iter()
                .any(|(key, value)| key == "class" && value == "a")
        );
        assert!(
            attrs
                .iter()
                .any(|(key, value)| key == "data-x" && value == "1")
        );
    }

    #[test]
    fn a_hint_word_inside_a_class_does_not_drop_the_article() {
        let extracted =
            extract_html(r#"<article class="cookie-recipe"><p>recipe text</p></article>"#);
        assert!(
            extracted.text.contains("recipe text"),
            "{:?}",
            extracted.text
        );
        let extracted =
            extract_html(r#"<article class="newsletter-post"><p>archive post</p></article>"#);
        assert!(
            extracted.text.contains("archive post"),
            "{:?}",
            extracted.text
        );
    }

    #[test]
    fn a_whole_hint_token_is_still_noise() {
        let extracted = extract_html(
            r#"<article><p>article text</p><div class="cookie-banner"><p>accept cookies</p></div></article>"#,
        );
        assert!(
            extracted.text.contains("article text"),
            "{:?}",
            extracted.text
        );
        assert!(
            !extracted.text.contains("accept cookies"),
            "{:?}",
            extracted.text
        );
    }

    #[test]
    fn a_prefix_hint_requires_its_separator() {
        let extracted = extract_html(
            r#"<article><p>article text</p><div class="shared"><p>shared text</p></div><div class="shareholder-info"><p>holder text</p></div><div class="share-buttons"><p>share chrome</p></div></article>"#,
        );
        assert!(
            extracted.text.contains("shared text"),
            "{:?}",
            extracted.text
        );
        assert!(
            extracted.text.contains("holder text"),
            "{:?}",
            extracted.text
        );
        assert!(
            !extracted.text.contains("share chrome"),
            "{:?}",
            extracted.text
        );
    }

    #[test]
    fn a_literal_less_than_stays_in_the_text() {
        let extracted = extract_html("<article><p>a < b and 5 > 2</p><p>after</p></article>");
        assert!(extracted.text.contains("a < b"), "{:?}", extracted.text);
        assert!(extracted.text.contains("after"), "{:?}", extracted.text);
        let extracted = extract_html("<article><p>text < unclosed");
        assert!(
            extracted.text.contains("text < unclosed"),
            "{:?}",
            extracted.text
        );
        let extracted = extract_html("<article><p>text <div attr=\"x");
        assert!(extracted.truncated);
    }

    #[test]
    fn the_document_attribute_budget_is_enforced() {
        let tag = "<i a b c d e f g h i j k l m n o p q r s t u v w x y z>";
        let html = format!("<article><p>body text</p>{}</article>", tag.repeat(1_000));
        let extracted = extract_html(&html);
        assert!(extracted.text.contains("body text"), "{:?}", extracted.text);
        assert!(extracted.truncated);
    }

    #[test]
    fn a_close_tag_prefix_does_not_close_a_raw_element() {
        assert_eq!(find_close("</scriptx><p>", 0, "script"), None);
        assert_eq!(find_close("</script >", 0, "script"), Some(0));
        assert_eq!(find_close("</script/>", 0, "script"), Some(0));
        let extracted = extract_html(
            r#"<article><p>visible</p><script>var html = "</scriptx>"; secret()</script><p>after</p></article>"#,
        );
        assert!(!extracted.text.contains("secret"), "{:?}", extracted.text);
        assert!(extracted.text.contains("after"), "{:?}", extracted.text);
    }

    #[test]
    fn a_br_separates_the_text_around_it() {
        let extracted = extract_html("<article><p>Hello<br>World</p></article>");
        assert!(
            extracted.text.contains("Hello\nWorld"),
            "{:?}",
            extracted.text
        );
    }

    #[test]
    fn malformed_html_does_not_panic() {
        let _ = extract_html("<article><p>open <b>unclosed <a href='x'>link</article></p>");
        let extracted = extract_html("<body><p>text");
        assert!(extracted.text.contains("text"), "{:?}", extracted.text);
    }

    fn live_snapshot(
        text: &str,
        viewport_text: &str,
        links: Vec<crate::cdp::PageLink>,
    ) -> PageSnapshot {
        PageSnapshot {
            url: "https://example.test/private".into(),
            title: "Sign in".into(),
            selection: None,
            scroll_pct: 0.0,
            viewport: Viewport {
                width: 1280.0,
                height: 720.0,
                scroll_x: 0.0,
                scroll_y: 0.0,
            },
            text: text.into(),
            viewport_text: viewport_text.into(),
            text_chars: visible_chars(text),
            truncated: false,
            links,
        }
    }

    #[test]
    fn a_live_wall_is_a_locator_plus_an_issue() {
        let reader = WebPageReader::with_live_page(Arc::new(FixedSnapshot(Some(live_snapshot(
            "Sign in to continue",
            "",
            Vec::new(),
        )))));
        let text = text_of(&read(&reader, &context("https://example.test/private")));
        assert!(text.contains("https://example.test/private"), "{text}");
        assert!(text.contains("anti-bot wall"), "{text}");
        assert!(!text.contains("Sign in to continue"), "{text}");
        assert!(text.split_once("---\n").unwrap().1.is_empty(), "{text}");
    }

    #[test]
    fn an_empty_live_snapshot_is_not_an_empty_success() {
        let reader = WebPageReader::with_live_page(Arc::new(FixedSnapshot(Some(live_snapshot(
            "",
            "",
            Vec::new(),
        )))));
        let text = text_of(&read(&reader, &context("https://example.test/empty")));
        assert!(text.contains("no readable text"), "{text}");
        assert!(text.split_once("---\n").unwrap().1.is_empty(), "{text}");
        assert!(!text.contains("content.chars"), "{text}");
    }

    #[test]
    fn a_live_link_cap_is_reported_as_truncation() {
        let links = (0..25)
            .map(|index| crate::cdp::PageLink {
                text: format!("link-{index}"),
                href: format!("https://example.test/{index}"),
            })
            .collect();
        let reader = WebPageReader::with_live_page(Arc::new(FixedSnapshot(Some(live_snapshot(
            "body text",
            "",
            links,
        )))));
        let text = text_of(&read(&reader, &context("https://example.test/article")));
        assert!(text.contains("position.links: 20"), "{text}");
        assert!(text.contains("content.truncated: true"), "{text}");
    }

    #[test]
    fn a_snapshot_marks_its_content_as_truncated_when_the_page_was() {
        let snapshot = PageSnapshot {
            url: "https://example.test/a".into(),
            title: "A".into(),
            selection: None,
            scroll_pct: 0.0,
            viewport: Viewport {
                width: 800.0,
                height: 600.0,
                scroll_x: 0.0,
                scroll_y: 0.0,
            },
            text: "body".into(),
            viewport_text: String::new(),
            text_chars: 4,
            truncated: true,
            links: Vec::new(),
        };
        let reader = WebPageReader::with_live_page(Arc::new(FixedSnapshot(Some(snapshot))));
        let report = read(&reader, &context("https://example.test/a"));
        let text = text_of(&report);
        assert!(text.contains("content.truncated: true"), "{text}");
        assert!(text.contains("content.freshness: live"), "{text}");
    }
}
