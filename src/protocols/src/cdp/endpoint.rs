//! Target discovery and the read-only page handle for a CDP endpoint.
//!
//! The endpoint is always an explicit loopback port. Nothing scans for one, so a normal user
//! browser is never discovered or attached to; only the browser Tweakie started (or a caller that
//! deliberately names a debug port) is reachable. A tab created here is about:blank in a private
//! profile, and every navigation stays inside that shadow view.

use std::thread::sleep;
use std::time::{Duration, Instant};

use common::one_line;
use contracts::{SideEffect, Tier, ToolManifest};
use serde_json::{Value, json};

use super::error::CdpError;
use super::http;
use super::snapshot::{
    MediaState, PageSnapshot, PdfPosition, media_expression, page_expression, pdf_expression,
};
use super::ws::WebSocket;

/// The tool name the channel's manifest uses; concrete readers add their own reader tool names.
pub const CDP_TOOL: &str = "cdp_channel";

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const EVALUATE_TIMEOUT: Duration = Duration::from_secs(5);
const NAVIGATE_TIMEOUT: Duration = Duration::from_secs(15);
const PDF_VIEWER_TIMEOUT: Duration = Duration::from_secs(8);
const POLL: Duration = Duration::from_millis(100);

/// Chrome's built-in PDF viewer extension. Its toolbar is a target of its own, not the page's.
const PDF_VIEWER_TARGET_MARKER: &str = "mhjfbmdgcfjbbpaeojofohoefgiehjai";

/// The channel's declared side effect. It opens a private, headless browser and changes only that
/// copy; the user's own browser, tabs and profile are never touched.
pub fn cdp_manifest() -> ToolManifest {
    ToolManifest {
        name: CDP_TOOL.into(),
        description: "Reads a page in a controlled Chromium browser through the DevTools \
                      Protocol: URL, DOM text, selection, scroll/viewport, PDF page position and \
                      media state. The browser uses a private profile and never the user's tabs."
            .into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "url": { "type": "string" }
            },
            "required": ["url"],
            "additionalProperties": false
        }),
        tier: Tier::Text,
        side_effect: SideEffect::MutatesShadowView,
    }
}

/// One browser target from `/json/list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdpTarget {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub url: String,
    pub websocket_url: Option<String>,
}

impl CdpTarget {
    fn from_value(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let id = object.get("id")?.as_str().filter(|id| !id.is_empty())?;
        let websocket_url = object
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .map(str::to_owned);
        Some(Self {
            id: one_line(id, 200),
            kind: object
                .get("type")
                .and_then(Value::as_str)
                .map(|kind| one_line(kind, 40))
                .unwrap_or_default(),
            title: object
                .get("title")
                .and_then(Value::as_str)
                .map(|title| one_line(title, 300))
                .unwrap_or_default(),
            url: object
                .get("url")
                .and_then(Value::as_str)
                .map(|url| one_line(url, 8 * 1024))
                .unwrap_or_default(),
            websocket_url,
        })
    }

    /// A normal tab, not a DevTools or service-worker target.
    pub fn is_page(&self) -> bool {
        self.kind == "page" && !self.url.starts_with("devtools://")
    }
}

/// A loopback DevTools endpoint. The port is explicit: no discovery, no scanning, and no default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CdpEndpoint {
    port: u16,
}

impl CdpEndpoint {
    pub fn loopback(port: u16) -> Result<Self, CdpError> {
        if port == 0 {
            return Err(CdpError::failed("the CDP endpoint has no port"));
        }
        Ok(Self { port })
    }

    pub fn port(self) -> u16 {
        self.port
    }

    /// Every target the browser reports, including extension and worker targets.
    pub fn targets(&self, cancel: &common::Cancel) -> Result<Vec<CdpTarget>, CdpError> {
        self.targets_until(Instant::now() + DISCOVERY_TIMEOUT, cancel)
    }

    /// [`CdpEndpoint::targets`] bounded by the caller's deadline.
    pub(crate) fn targets_until(
        &self,
        deadline: Instant,
        cancel: &common::Cancel,
    ) -> Result<Vec<CdpTarget>, CdpError> {
        let value = http::request_json(self.port, "GET", "/json/list", deadline, cancel)?;
        Ok(value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(CdpTarget::from_value)
            .collect())
    }

    /// The first normal page target, or `None` when the browser has none.
    pub fn page_target(&self, cancel: &common::Cancel) -> Result<Option<CdpTarget>, CdpError> {
        Ok(self
            .targets(cancel)?
            .into_iter()
            .find(|target| target.is_page() && target.websocket_url.is_some()))
    }

    /// The first page whose URL or title contains `hint`, case-insensitively.
    pub fn target_for(
        &self,
        hint: &str,
        cancel: &common::Cancel,
    ) -> Result<Option<CdpTarget>, CdpError> {
        let hint = hint.to_lowercase();
        Ok(self.targets(cancel)?.into_iter().find(|target| {
            target.is_page()
                && target.websocket_url.is_some()
                && (target.url.to_lowercase().contains(&hint)
                    || target.title.to_lowercase().contains(&hint))
        }))
    }

    /// A fresh about:blank tab in the controlled browser.
    pub(crate) fn new_target(&self, cancel: &common::Cancel) -> Result<CdpTarget, CdpError> {
        let deadline = Instant::now() + DISCOVERY_TIMEOUT;
        let value =
            http::request_json(self.port, "PUT", "/json/new?about:blank", deadline, cancel)?;
        let target = CdpTarget::from_value(&value)
            .ok_or_else(|| CdpError::failed("the browser did not return a new target"))?;
        if !target.is_page() {
            return Err(CdpError::failed(
                "the browser did not create a normal page target",
            ));
        }
        if target.websocket_url.is_none() {
            return Err(CdpError::failed(
                "the new target has no WebSocket debugger URL",
            ));
        }
        Ok(target)
    }

    /// Close a target created by [`CdpEndpoint::new_target`].
    pub(crate) fn close_target(
        &self,
        target_id: &str,
        cancel: &common::Cancel,
    ) -> Result<(), CdpError> {
        if target_id.is_empty()
            || !target_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        {
            return Err(CdpError::failed("the CDP target id is not valid"));
        }
        let deadline = Instant::now() + DISCOVERY_TIMEOUT;
        http::request(
            self.port,
            "GET",
            &format!("/json/close/{target_id}"),
            deadline,
            cancel,
        )?;
        Ok(())
    }

    /// Connect to one target's WebSocket.
    pub(crate) fn connect(
        &self,
        target: &CdpTarget,
        cancel: &common::Cancel,
    ) -> Result<CdpConnection, CdpError> {
        self.connect_until(target, Instant::now() + CONNECT_TIMEOUT, cancel)
    }

    /// [`CdpEndpoint::connect`] bounded by the caller's deadline.
    pub(crate) fn connect_until(
        &self,
        target: &CdpTarget,
        deadline: Instant,
        cancel: &common::Cancel,
    ) -> Result<CdpConnection, CdpError> {
        let url = target
            .websocket_url
            .as_deref()
            .ok_or_else(|| CdpError::failed("the CDP target has no WebSocket debugger URL"))?;
        let socket = WebSocket::connect(url, deadline, cancel)?;
        Ok(CdpConnection { socket })
    }
}

/// One target connection. Only `Runtime.evaluate` and `Page.navigate` are reachable through it;
/// there is no method to click, type or run a user gesture.
pub(crate) struct CdpConnection {
    socket: WebSocket,
}

impl CdpConnection {
    /// Evaluate one expression in the controlled page. The caller is responsible for the
    /// expression being a read; this handle offers no input, navigation history or clipboard API.
    pub(crate) fn evaluate(
        &mut self,
        expression: &str,
        cancel: &common::Cancel,
    ) -> Result<Value, CdpError> {
        self.evaluate_until(expression, Instant::now() + EVALUATE_TIMEOUT, cancel)
    }

    /// Evaluate with a caller-owned overall deadline, capped by the per-command timeout.
    fn evaluate_until(
        &mut self,
        expression: &str,
        deadline: Instant,
        cancel: &common::Cancel,
    ) -> Result<Value, CdpError> {
        let deadline = deadline.min(Instant::now() + EVALUATE_TIMEOUT);
        self.socket.evaluate(expression, deadline, cancel)
    }

    /// Navigate the controlled tab. Only a document URL is accepted; `javascript:`, `chrome://`
    /// and other privileged schemes are refused.
    pub(crate) fn navigate(&mut self, url: &str, cancel: &common::Cancel) -> Result<(), CdpError> {
        if !is_document_url(url) {
            return Err(CdpError::failed(
                "the controlled tab only navigates to http, https, file, data or about:blank URLs",
            ));
        }
        let deadline = Instant::now() + NAVIGATE_TIMEOUT;
        let result =
            self.socket
                .command("Page.navigate", json!({ "url": url }), deadline, cancel)?;
        if let Some(error) = result
            .get("errorText")
            .and_then(Value::as_str)
            .filter(|error| !error.is_empty())
        {
            return Err(CdpError::failed(format!(
                "the controlled tab could not open the page: {}",
                one_line(error, 200)
            )));
        }
        self.wait_ready(url, deadline, cancel)
    }

    /// Wait for the new document to commit and reach a readable state. A new target starts at
    /// about:blank, whose `readyState` is already `complete`; returning on that value alone would
    /// read the old blank document before `Page.navigate` commits.
    fn wait_ready(
        &mut self,
        expected: &str,
        deadline: Instant,
        cancel: &common::Cancel,
    ) -> Result<(), CdpError> {
        loop {
            let probe = self.socket.evaluate(
                "({ state: document.readyState, href: location.href })",
                deadline,
                cancel,
            )?;
            let state = probe.get("state").and_then(Value::as_str);
            let href = probe
                .get("href")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if is_error_page(href) {
                return Err(CdpError::failed(
                    "the controlled tab reached a browser network-error page",
                ));
            }
            if has_navigated(expected, href) && matches!(state, Some("interactive" | "complete")) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(CdpError::Timeout);
            }
            sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
        }
    }
}

/// A tab in the controlled browser with the probes readers need.
pub struct CdpPage {
    connection: CdpConnection,
    endpoint: CdpEndpoint,
    target: CdpTarget,
}

impl CdpPage {
    pub(crate) fn new(connection: CdpConnection, endpoint: CdpEndpoint, target: CdpTarget) -> Self {
        Self {
            connection,
            endpoint,
            target,
        }
    }

    pub fn target(&self) -> &CdpTarget {
        &self.target
    }

    /// URL, title, selection, scroll, viewport, bounded DOM text and links.
    pub fn snapshot(&mut self, cancel: &common::Cancel) -> Result<PageSnapshot, CdpError> {
        let value = self.connection.evaluate(&page_expression(), cancel)?;
        PageSnapshot::from_value(&value)
    }

    /// The first video, else the first audio element; `None` when the page has neither.
    pub fn media_state(&mut self, cancel: &common::Cancel) -> Result<Option<MediaState>, CdpError> {
        let value = self.connection.evaluate(&media_expression(), cancel)?;
        MediaState::from_value(&value)
    }

    /// Chrome's PDF viewer page and total. The viewer's toolbar lives in its own extension target
    /// and appears after the document starts loading, so this polls until the viewer answers or
    /// the viewer deadline passes. A non-PDF page returns `None` after up to 8 seconds; callers
    /// that are only testing a tab should use [`CdpPage::pdf_position_with_timeout`] with their
    /// remaining budget.
    pub fn pdf_position(
        &mut self,
        cancel: &common::Cancel,
    ) -> Result<Option<PdfPosition>, CdpError> {
        self.pdf_position_with_timeout(PDF_VIEWER_TIMEOUT, cancel)
    }

    /// [`CdpPage::pdf_position`] bounded by the caller's timeout, never longer than the 8-second
    /// viewer deadline. Use this when the caller's own budget is shorter.
    pub fn pdf_position_with_timeout(
        &mut self,
        timeout: Duration,
        cancel: &common::Cancel,
    ) -> Result<Option<PdfPosition>, CdpError> {
        let deadline = Instant::now() + timeout.min(PDF_VIEWER_TIMEOUT);
        match self.read_pdf_position(deadline, cancel) {
            Ok(Some(position)) => return Ok(Some(position)),
            Ok(None) => {}
            Err(CdpError::Timeout) if Instant::now() >= deadline => return Ok(None),
            Err(error) => return Err(error),
        }
        loop {
            if cancel.is_cancelled() {
                return Err(CdpError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            let targets = match self.endpoint.targets_until(deadline, cancel) {
                Ok(targets) => targets,
                Err(CdpError::Timeout) if Instant::now() >= deadline => return Ok(None),
                Err(error) => return Err(error),
            };
            for target in targets {
                if target.id == self.target.id || !target.url.contains(PDF_VIEWER_TARGET_MARKER) {
                    continue;
                }
                let mut viewer = match self.endpoint.connect_until(&target, deadline, cancel) {
                    Ok(viewer) => viewer,
                    Err(CdpError::Cancelled) => return Err(CdpError::Cancelled),
                    Err(CdpError::Timeout) if Instant::now() >= deadline => return Ok(None),
                    // The extension target can be replaced while the document loads; the next
                    // discovery round may find the new one.
                    Err(_) => continue,
                };
                for _ in 0..5 {
                    let Ok(value) = viewer.evaluate_until(pdf_expression(), deadline, cancel)
                    else {
                        break;
                    };
                    if let Some(position) = PdfPosition::from_value(&value) {
                        return Ok(Some(position));
                    }
                    sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
                }
            }
            sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
        }
    }

    fn read_pdf_position(
        &mut self,
        deadline: Instant,
        cancel: &common::Cancel,
    ) -> Result<Option<PdfPosition>, CdpError> {
        let value = self
            .connection
            .evaluate_until(pdf_expression(), deadline, cancel)?;
        Ok(PdfPosition::from_value(&value))
    }

    /// Close this tab. The browser itself stays alive for the owner to reuse.
    pub fn close(self, cancel: &common::Cancel) -> Result<(), CdpError> {
        self.endpoint.close_target(&self.target.id, cancel)
    }
}

/// A blank target reports `complete` before navigation commits; require the location to leave
/// about:blank unless about:blank is the requested page.
pub(crate) fn has_navigated(expected: &str, href: &str) -> bool {
    expected == "about:blank" || (!href.is_empty() && href != "about:blank")
}

/// Chromium replaces a failed navigation with an internal error document. Reading that document as
/// the requested page would turn a network failure into empty evidence.
pub(crate) fn is_error_page(href: &str) -> bool {
    href.starts_with("chrome-error://") || href.starts_with("edge-error://")
}

pub(crate) fn is_document_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    (lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("file://")
        || lower.starts_with("data:"))
        || lower == "about:blank"
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn targets_are_parsed_and_a_page_is_preferred() {
        let port = http_server(|request| {
            assert!(request.starts_with("GET /json/list HTTP/1.1"), "{request}");
            json_response(
                r#"[
                    {"id":"worker","type":"service_worker","title":"w","url":"devtools://x"},
                    {"id":"page","type":"page","title":"Example","url":"https://example.com/",
                     "webSocketDebuggerUrl":"ws://127.0.0.1:9/devtools/page/page"}
                ]"#,
            )
        });
        let endpoint = CdpEndpoint::loopback(port).unwrap();
        let target = endpoint
            .page_target(&common::Cancel::default())
            .unwrap()
            .expect("a page target");
        assert_eq!(target.id, "page");
        assert_eq!(target.title, "Example");
        assert!(target.is_page());
    }

    #[test]
    fn a_new_tab_is_created_with_put_and_needs_a_debugger_url() {
        let port = http_server(|request| {
            assert!(
                request.starts_with("PUT /json/new?about:blank HTTP/1.1"),
                "{request}"
            );
            assert!(request.contains("Content-Length: 0"), "{request}");
            json_response(
                r#"{"id":"new","type":"page","title":"","url":"about:blank",
                    "webSocketDebuggerUrl":"ws://127.0.0.1:9/devtools/page/new"}"#,
            )
        });
        let endpoint = CdpEndpoint::loopback(port).unwrap();
        let target = endpoint.new_target(&common::Cancel::default()).unwrap();
        assert_eq!(target.id, "new");
        assert!(target.websocket_url.is_some());
    }

    #[test]
    fn a_non_page_target_is_not_selected() {
        let target = CdpTarget::from_value(&json!({
            "id": "devtools",
            "type": "page",
            "title": "DevTools",
            "url": "devtools://devtools/bundled/inspector.html",
            "webSocketDebuggerUrl": "ws://127.0.0.1:9/devtools/page/devtools"
        }))
        .unwrap();
        assert!(!target.is_page());
    }

    #[test]
    fn a_target_id_is_checked_before_it_reaches_a_url() {
        let endpoint = CdpEndpoint::loopback(9).unwrap();
        for id in ["", "../list", "a/b", "a b"] {
            assert!(
                endpoint
                    .close_target(id, &common::Cancel::default())
                    .is_err(),
                "{id}"
            );
        }
        assert!(CdpEndpoint::loopback(0).is_err());
    }

    #[test]
    fn an_expired_deadline_stops_discovery_and_connect() {
        let endpoint = CdpEndpoint::loopback(9).unwrap();
        let cancel = common::Cancel::default();
        assert!(matches!(
            endpoint.targets_until(Instant::now(), &cancel),
            Err(CdpError::Timeout)
        ));
        let target = CdpTarget {
            id: "page".into(),
            kind: "page".into(),
            title: String::new(),
            url: "about:blank".into(),
            websocket_url: Some("ws://127.0.0.1:9/devtools/page/page".into()),
        };
        assert!(matches!(
            endpoint.connect_until(&target, Instant::now(), &cancel),
            Err(CdpError::Timeout)
        ));
    }

    #[test]
    fn a_blank_target_is_not_a_committed_navigation() {
        assert!(!has_navigated("https://example.com", "about:blank"));
        assert!(!has_navigated("https://example.com", ""));
        assert!(has_navigated("https://example.com", "https://example.com/"));
        assert!(has_navigated("about:blank", "about:blank"));
    }

    #[test]
    fn a_browser_error_document_is_not_the_requested_page() {
        assert!(is_error_page("chrome-error://chromewebdata/"));
        assert!(is_error_page("edge-error://chromewebdata/"));
        assert!(!is_error_page("https://example.com/"));
        assert!(!is_error_page("chrome://settings"));
    }

    #[test]
    fn only_document_urls_are_navigable() {
        assert!(is_document_url("https://example.com"));
        assert!(is_document_url("about:blank"));
        assert!(!is_document_url("javascript:alert(1)"));
        assert!(!is_document_url("chrome://settings"));
        assert!(!is_document_url("devtools://devtools"));
    }

    fn http_server(handler: impl FnOnce(&str) -> String + Send + 'static) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap();
            let response = handler(&head);
            stream.write_all(response.as_bytes()).unwrap();
        });
        port
    }

    fn json_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }
}
