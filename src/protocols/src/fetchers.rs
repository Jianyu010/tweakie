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
            .redirect(Policy::limited(MAX_REDIRECTS))
            .user_agent(USER_AGENT)
            .build()
            .map_err(|error| {
                Issue::new(
                    IssueKind::Failed,
                    format!("the web fetch client could not be built: {error}"),
                )
            })?;
        let response = client
            .get(url)
            .send()
            .map_err(|error| fetch_issue(&error))?;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let (body, truncated) = read_capped(response, cancel)?;
        Ok(FetchedPage {
            status,
            content_type,
            body,
            truncated,
        })
    }
}

fn read_capped(source: impl Read, cancel: &Cancel) -> Result<(Vec<u8>, bool), Issue> {
    let mut body = Vec::new();
    let mut reader = source.take(MAX_WEB_BYTES + 1);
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
    let truncated = body.len() as u64 > MAX_WEB_BYTES;
    body.truncate(MAX_WEB_BYTES as usize);
    Ok((body, truncated))
}

/// A local HTML file, read with the same cap and cancellation contract as a fetch. Only a
/// regular file is opened; a device, FIFO or symlink is an `Unsupported` issue.
pub fn read_local(path: &Path, cancel: &Cancel) -> Result<FetchedPage, Issue> {
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    let metadata = std::fs::symlink_metadata(path).map_err(|error| {
        Issue::new(
            IssueKind::Failed,
            format!("the HTML file could not be opened: {error}"),
        )
    })?;
    if !metadata.file_type().is_file() {
        return Err(Issue::new(
            IssueKind::Unsupported,
            "the HTML locator is not a regular file; it was not opened",
        ));
    }
    let file = File::open(path).map_err(|error| {
        Issue::new(
            IssueKind::Failed,
            format!("the HTML file could not be opened: {error}"),
        )
    })?;
    let (body, truncated) = read_capped(file, cancel)?;
    Ok(FetchedPage {
        status: 200,
        content_type: None,
        body,
        truncated,
    })
}

/// Decode a body with the declared charset, a `<meta charset>` fallback, UTF-8, then
/// Windows-1252. The return value is always bounded by the fetched bytes.
pub fn decode_body(body: &[u8], content_type: Option<&str>) -> String {
    let declared = content_type
        .and_then(header_charset)
        .filter(|label| !is_latin1(label));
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
