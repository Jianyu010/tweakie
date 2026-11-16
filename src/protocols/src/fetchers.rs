//! Read-only HTML fetch for the web reader (#230, part of #205).
//!
//! [`WebFetcher`] is the seam a reader uses for a public URL. [`HttpFetcher`] is the production
//! implementation: one anonymous `GET` with the system proxy, no cookies and no profile, a
//! bounded redirect chain, a hard timeout and a 5 MiB body cap. [`read_local`] reads a `file://`
//! HTML document with the same cap. Neither follows a login, sends credentials nor writes
//! anything.
//!
//! The body is decoded with its declared charset, or its `<meta charset>` fallback, or UTF-8,
//! or Windows-1252 in that order. A server that omits a charset (common for small test and
//! intranet servers) therefore does not mangle non-ASCII text as Latin-1.

use std::fs::File;
use std::io::Read;
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use common::Cancel;
use contracts::{Issue, IssueKind};
use encoding_rs::{Encoding, WINDOWS_1252};
use reqwest::blocking::Client;
use reqwest::header::CONTENT_TYPE;
use reqwest::redirect::Policy;

/// The largest body fetched or read locally, in bytes. The reader's inline window is smaller.
pub const MAX_WEB_BYTES: u64 = 5 * 1024 * 1024;

const USER_AGENT: &str = "Mozilla/5.0 (Tweakie webpage reader)";
const MAX_REDIRECTS: usize = 5;
const READ_CHUNK: usize = 64 * 1024;

/// One fetched or locally read HTML document, before decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedPage {
    /// The HTTP status; `200` for a local file.
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
    /// The body was larger than [`MAX_WEB_BYTES`] and was cut at the cap.
    pub truncated: bool,
}

/// A read-only HTML source. The production implementation is [`HttpFetcher`]; a test or an
/// alternate channel (an extension bridge) can inject another one.
pub trait WebFetcher: Send + Sync {
    fn fetch(&self, url: &str, timeout: Duration, cancel: &Cancel) -> Result<FetchedPage, Issue>;
}

/// An anonymous HTTP(S) `GET` with the system proxy and no session state.
#[derive(Debug, Default)]
pub struct HttpFetcher;

impl HttpFetcher {
    pub fn new() -> Self {
        Self
    }
}

impl WebFetcher for HttpFetcher {
    fn fetch(&self, url: &str, timeout: Duration, cancel: &Cancel) -> Result<FetchedPage, Issue> {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        if timeout.is_zero() {
            return Err(Issue::new(
                IssueKind::OverBudget,
                "no time is left for the web fetch",
            ));
        }
        let client = Client::builder()
            .timeout(timeout)
            // A public page must not redirect the daemon into a loopback, private or intranet
            // destination: the browser cannot read those cross-origin, and the daemon must not
            // become the proxy that does. The initial URL is the page the user is viewing and is
            // fetched as given.
            .redirect(Policy::custom(|attempt| {
                if attempt.previous().len() >= MAX_REDIRECTS || !is_public_redirect(attempt.url()) {
                    attempt.stop()
                } else {
                    attempt.follow()
                }
            }))
            .user_agent(USER_AGENT)
            .build()
            .map_err(|error| {
                Issue::new(
                    IssueKind::Failed,
                    format!("the web fetch client could not be built: {error}"),
                )
            })?;
        // `send()` blocks through DNS, connect and TLS and cannot be interrupted in place. Run it
        // on a worker so cancellation returns immediately; the request timeout still ends the
        // worker, which is detached if the caller has already moved on.
        let request_url = url.to_owned();
        let worker = std::thread::spawn(move || client.get(&request_url).send());
        while !worker.is_finished() {
            if cancel.is_cancelled() {
                return Err(cancelled());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let response = worker
            .join()
            .map_err(|_| {
                Issue::new(
                    IssueKind::Failed,
                    "the web fetch worker stopped unexpectedly",
                )
            })?
            .map_err(|error| fetch_issue(&error))?;
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let (body, truncated) = read_capped(response, MAX_WEB_BYTES, cancel)?;
        Ok(FetchedPage {
            status,
            content_type,
            body,
            truncated,
        })
    }
}

fn read_capped(
    source: impl Read,
    max_bytes: u64,
    cancel: &Cancel,
) -> Result<(Vec<u8>, bool), Issue> {
    let mut body = Vec::new();
    let mut reader = source.take(max_bytes + 1);
    let mut chunk = [0u8; READ_CHUNK];
    loop {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let read = reader.read(&mut chunk).map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("the web body could not be read: {error}"),
            )
        })?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    let truncated = body.len() as u64 > max_bytes;
    body.truncate(max_bytes as usize);
    Ok((body, truncated))
}

/// Read a local regular file with the same type checks, non-blocking open and cancellation
/// contract as [`read_local`], for a non-HTML bounded text file (a caption sidecar). `subject`
/// names the file in an issue so a failure says what could not be read.
pub(crate) fn read_text_file(
    path: &Path,
    max_bytes: u64,
    subject: &str,
    cancel: &Cancel,
) -> Result<(Vec<u8>, bool), Issue> {
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        Issue::new(
            IssueKind::Failed,
            format!("{subject} could not be opened: {error}"),
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(Issue::new(
            IssueKind::Unsupported,
            format!("{subject} is not a regular file; it was not opened"),
        ));
    }
    let file = open_local(path).map_err(|error| {
        Issue::new(
            IssueKind::Failed,
            format!("{subject} could not be opened: {error}"),
        )
    })?;
    let held = file.metadata().map_err(|error| {
        Issue::new(
            IssueKind::Failed,
            format!("{subject} could not be inspected after opening: {error}"),
        )
    })?;
    if !held.file_type().is_file() {
        return Err(Issue::new(
            IssueKind::Unsupported,
            format!("{subject} changed while it was being opened, so it is not a regular file"),
        ));
    }
    read_capped(file, max_bytes, cancel)
}

/// A local HTML file, read with the same cap and cancellation contract as a fetch. Only a
/// regular file is opened; a device, FIFO or symlink is an `Unsupported` issue.
pub fn read_local(path: &Path, cancel: &Cancel) -> Result<FetchedPage, Issue> {
    let (body, truncated) = read_text_file(path, MAX_WEB_BYTES, "the HTML file", cancel)?;
    Ok(FetchedPage {
        status: 200,
        content_type: None,
        body,
        truncated,
    })
}

/// Open a local file for reading. On Unix the open is non-blocking so a FIFO swapped in after
/// the pre-open type check returns immediately instead of waiting for a writer; the handle
/// metadata check then refuses it. `O_NONBLOCK` does not change reads from a regular file, the
/// only kind that is ever read.
#[cfg(unix)]
fn open_local(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    /// `O_NONBLOCK` on the Unix targets Tweakie builds for.
    #[cfg(target_os = "linux")]
    const O_NONBLOCK: i32 = 0o4000;
    #[cfg(not(target_os = "linux"))]
    const O_NONBLOCK: i32 = 0x0004;

    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(path)
}

#[cfg(not(unix))]
fn open_local(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

/// Decode a body with the declared charset, a `<meta charset>` fallback, UTF-8, then
/// Windows-1252. The return value is always bounded by the fetched bytes.
pub fn decode_body(body: &[u8], content_type: Option<&str>) -> String {
    let declared = content_type
        .and_then(header_charset)
        .filter(|label| !is_latin1(label))
        // A header label encoding_rs does not know must not shadow a valid `<meta charset>`.
        .filter(|label| Encoding::for_label(label.as_bytes()).is_some());
    let label = declared.or_else(|| meta_charset(body));
    if let Some(label) = label
        && let Some(encoding) = Encoding::for_label(label.as_bytes())
    {
        let (text, _, _) = encoding.decode(body);
        return text.into_owned();
    }
    match std::str::from_utf8(body) {
        Ok(text) => text.to_owned(),
        Err(_) => {
            let (text, _, _) = WINDOWS_1252.decode(body);
            text.into_owned()
        }
    }
}

fn header_charset(content_type: &str) -> Option<String> {
    content_type.split(';').find_map(|part| {
        let (name, value) = part.split_once('=')?;
        name.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches('"').to_owned())
    })
}

/// The first `charset=` in the document prologue. A meta declaration is advisory, so a label
/// that `encoding_rs` does not know is ignored instead of substituting a wrong decoder.
fn meta_charset(body: &[u8]) -> Option<String> {
    let prologue = String::from_utf8_lossy(&body[..body.len().min(2 * 1024)]).to_ascii_lowercase();
    let start = prologue.find("charset=")? + "charset=".len();
    let rest = prologue[start..].trim_start_matches(['"', '\'']);
    let value: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    (!value.is_empty()).then_some(value)
}

fn is_latin1(label: &str) -> bool {
    matches!(
        label.to_ascii_lowercase().as_str(),
        "iso-8859-1" | "iso8859-1" | "latin1" | "latin-1" | "l1"
    )
}

/// Whether a URL that came from page content (a caption track) is a public destination. Unlike a
/// redirect check, this validates the initial URL too: the user is not looking at this address.
pub(crate) fn is_public_http_url(value: &str) -> bool {
    reqwest::Url::parse(value)
        .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && is_public_url(&url))
}

/// Whether a redirect target is a public destination. A literal loopback/private/link-local IP,
/// `localhost`, a `.local`/`.internal` name or a single-label intranet name is refused. The
/// initial URL is exempt: the user is already looking at it.
fn is_public_redirect(url: &reqwest::Url) -> bool {
    is_public_url(url)
}

fn is_public_url(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    // A trailing root dot is the same destination (`localhost.` resolves like `localhost`), so
    // strip every trailing dot before classifying the host. Otherwise `localhost.`,
    // `127.0.0.1.` and `router.local.` would all look like ordinary public names.
    let host = host.to_ascii_lowercase();
    let host = host.trim_end_matches('.');
    if host.is_empty() {
        return false;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return is_public_ip(ip);
    }
    !(host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || !host.contains('.'))
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip.octets()[0] == 0)
        }
        IpAddr::V6(ip) => {
            // An IPv4-mapped address reaches the same service as the IPv4 address; judge it as
            // one instead of treating `::ffff:127.0.0.1` as an ordinary global IPv6 address.
            if let Some(ip) = ip.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(ip));
            }
            let segments = ip.segments();
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || (segments[0] & 0xffc0) == 0xfe80
                || (segments[0] & 0xfe00) == 0xfc00)
        }
    }
}

fn fetch_issue(error: &reqwest::Error) -> Issue {
    let kind = if error.is_timeout() {
        IssueKind::OverBudget
    } else {
        IssueKind::Failed
    };
    Issue::new(kind, format!("the web fetch failed: {error}"))
}

fn cancelled() -> Issue {
    Issue::new(
        IssueKind::Cancelled,
        "the web fetch was cancelled; its partial result was dropped",
    )
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::net::TcpListener;
    use std::path::PathBuf;

    use super::*;

    fn scratch_dir() -> PathBuf {
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("webpage-reader-tests");
        std::fs::create_dir_all(&directory).expect("the test scratch directory");
        directory
    }

    #[test]
    fn only_public_initial_urls_are_accepted_for_page_content() {
        for private in [
            "http://127.0.0.1:9/a.vtt",
            "http://[::1]/a.vtt",
            "http://[::ffff:127.0.0.1]/a.vtt",
            "http://169.254.169.254/latest",
            "http://10.0.0.1/a.vtt",
            "http://localhost/a.vtt",
            "http://localhost./a.vtt",
            "http://localhost../a.vtt",
            "http://127.0.0.1./a.vtt",
            "http://router.local./a.vtt",
            "http://intranet./a.vtt",
            "file:///tmp/a.vtt",
        ] {
            assert!(!is_public_http_url(private), "{private}");
        }
        for public in [
            "https://example.com/a.vtt",
            "https://example.com./a.vtt",
            "http://example.com:8080/a.vtt?x=1",
        ] {
            assert!(is_public_http_url(public), "{public}");
        }
    }

    /// A one-request loopback server; returns its URL and the serving thread.
    fn serve(response: &'static [u8]) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback listener");
        let address = listener.local_addr().expect("a local address");
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 2048];
                let _ = stream.read(&mut request);
                let _ = stream.write_all(response);
            }
        });
        (format!("http://{address}/"), handle)
    }

    #[test]
    fn an_http_fetch_returns_status_type_and_body() {
        let (url, handle) = serve(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: 13\r\nConnection: close\r\n\r\n<p>hello</p>\n",
        );
        let page = HttpFetcher::new()
            .fetch(&url, Duration::from_secs(3), &Cancel::default())
            .expect("a fetched page");
        handle.join().expect("the server thread");
        assert_eq!(page.status, 200);
        assert_eq!(
            page.content_type.as_deref(),
            Some("text/html; charset=utf-8")
        );
        assert!(page.body.ends_with(b"<p>hello</p>\n"));
        assert!(!page.truncated);
    }

    #[test]
    fn a_denied_status_is_a_page_not_a_fetch_error() {
        let (url, handle) = serve(
            b"HTTP/1.1 401 Unauthorized\r\nContent-Type: text/html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let page = HttpFetcher::new()
            .fetch(&url, Duration::from_secs(3), &Cancel::default())
            .expect("a status is not an error");
        handle.join().expect("the server thread");
        assert_eq!(page.status, 401);
    }

    #[test]
    fn a_cancelled_fetch_does_not_connect() {
        let cancel = Cancel::default();
        cancel.cancel();
        let issue = HttpFetcher::new()
            .fetch("http://127.0.0.1:1/", Duration::from_secs(1), &cancel)
            .expect_err("cancelled");
        assert_eq!(issue.kind, IssueKind::Cancelled);
    }

    #[test]
    fn a_cancel_is_observed_while_the_request_is_in_flight() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a loopback listener");
        let address = listener.local_addr().expect("a local address");
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0u8; 2048];
                let _ = stream.read(&mut request);
                std::thread::sleep(Duration::from_millis(600));
            }
        });
        let cancel = Cancel::default();
        let canceller = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            canceller.cancel();
        });
        let started = std::time::Instant::now();
        let issue = HttpFetcher::new()
            .fetch(
                &format!("http://{address}/"),
                Duration::from_secs(3),
                &cancel,
            )
            .expect_err("cancelled");
        assert_eq!(issue.kind, IssueKind::Cancelled);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "the fetch waited for the server"
        );
        server.join().expect("the server thread");
    }

    #[test]
    fn a_redirect_to_a_private_address_is_not_followed() {
        let (url, handle) = serve(
            b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/private\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
        let page = HttpFetcher::new()
            .fetch(&url, Duration::from_secs(3), &Cancel::default())
            .expect("the redirect response itself");
        handle.join().expect("the server thread");
        assert_eq!(page.status, 302);
    }

    #[test]
    fn a_local_file_is_capped_and_a_directory_is_refused() {
        let path = scratch_dir().join(format!("tweakie-web-{}-large.html", std::process::id()));
        let file = File::create(&path).expect("a large HTML file");
        file.set_len(MAX_WEB_BYTES + 1).expect("a sparse length");
        drop(file);
        let page = read_local(&path, &Cancel::default()).expect("a local page");
        assert_eq!(page.body.len() as u64, MAX_WEB_BYTES);
        assert!(page.truncated);
        let _ = std::fs::remove_file(&path);

        let directory = scratch_dir().join(format!("tweakie-web-{}-dir.html", std::process::id()));
        std::fs::create_dir_all(&directory).expect("a directory");
        let issue = read_local(&directory, &Cancel::default()).expect_err("not a file");
        assert_eq!(issue.kind, IssueKind::Unsupported);
        let _ = std::fs::remove_dir(&directory);
    }

    #[cfg(unix)]
    #[test]
    fn opening_a_fifo_does_not_block() {
        let path = scratch_dir().join(format!("tweakie-web-{}-fifo.html", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let status = std::process::Command::new("mkfifo")
            .arg(&path)
            .status()
            .expect("mkfifo");
        assert!(status.success());
        let issue = read_local(&path, &Cancel::default()).expect_err("a FIFO is not a file");
        let _ = std::fs::remove_file(&path);
        assert_eq!(issue.kind, IssueKind::Unsupported);
    }

    #[test]
    fn utf8_wins_over_a_latin1_default_and_meta_is_honored() {
        let text = "中文 page";
        assert_eq!(decode_body(text.as_bytes(), Some("text/html")), text);
        assert_eq!(
            decode_body(text.as_bytes(), Some("text/html; charset=iso-8859-1")),
            text
        );
        let (gbk, _, _) = encoding_rs::GBK.encode(text);
        assert_eq!(decode_body(&gbk, Some("text/html; charset=gbk")), text);
    }

    #[test]
    fn an_unknown_header_charset_does_not_shadow_meta() {
        let mut body = b"<html><head><meta charset=\"gbk\"></head><body>".to_vec();
        let (gbk, _, _) = encoding_rs::GBK.encode("中文");
        body.extend_from_slice(&gbk);
        body.extend_from_slice(b"</body></html>");
        assert_eq!(
            decode_body(&body, Some("text/html; charset=definitely-unknown")),
            "<html><head><meta charset=\"gbk\"></head><body>中文</body></html>"
        );
    }

    #[test]
    fn a_meta_charset_is_read_from_the_prologue() {
        let mut body = b"<html><head><meta charset=\"gbk\"></head><body>".to_vec();
        let (gbk, _, _) = encoding_rs::GBK.encode("中文");
        body.extend_from_slice(&gbk);
        body.extend_from_slice(b"</body></html>");
        assert_eq!(
            decode_body(&body, None),
            "<html><head><meta charset=\"gbk\"></head><body>中文</body></html>"
        );
    }
}
