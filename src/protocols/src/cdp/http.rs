//! The DevTools HTTP endpoints used for target discovery and target creation.
//!
//! Only `127.0.0.1` is contacted, only `/json/...` paths are allowed, and the response is bounded.
//! A CDP browser exposes its target list and creates a new tab over this small HTTP API; the
//! WebSocket transport carries the reads.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use common::{Cancel, one_line};
use serde_json::Value;

use super::error::CdpError;

const READ_POLL: Duration = Duration::from_millis(100);
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// `GET`/`PUT` one `/json/...` path and parse its JSON body.
pub(crate) fn request_json(
    port: u16,
    method: &str,
    path: &str,
    deadline: Instant,
    cancel: &Cancel,
) -> Result<Value, CdpError> {
    let body = request(port, method, path, deadline, cancel)?;
    serde_json::from_slice(&body).map_err(|error| {
        CdpError::failed(format!(
            "the DevTools endpoint returned invalid JSON: {error}"
        ))
    })
}

/// The raw response body of one endpoint.
pub(crate) fn request(
    port: u16,
    method: &str,
    path: &str,
    deadline: Instant,
    cancel: &Cancel,
) -> Result<Vec<u8>, CdpError> {
    if port == 0 {
        return Err(CdpError::failed("the DevTools endpoint has no port"));
    }
    if !matches!(method, "GET" | "PUT") {
        return Err(CdpError::failed(
            "the DevTools endpoint only accepts GET and PUT",
        ));
    }
    if !path.starts_with("/json/") {
        return Err(CdpError::failed("only DevTools /json/ paths are allowed"));
    }
    check(deadline, cancel)?;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let timeout = deadline
        .saturating_duration_since(Instant::now())
        .min(CONNECT_TIMEOUT)
        .max(Duration::from_millis(1));
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|error| {
        CdpError::failed(format!("cannot reach the DevTools endpoint: {error}"))
    })?;
    stream.set_read_timeout(Some(READ_POLL))?;
    stream.set_write_timeout(Some(CONNECT_TIMEOUT))?;
    check(deadline, cancel)?;
    let body_header = if method == "PUT" {
        "Content-Length: 0\r\n"
    } else {
        ""
    };
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\n\
         {body_header}Connection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).map_err(|error| {
        CdpError::failed(format!("cannot query the DevTools endpoint: {error}"))
    })?;

    let mut buffered = Vec::new();
    let (status, content_length, head_end) = loop {
        if let Some(head_end) = find(&buffered, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffered[..head_end]).into_owned();
            let mut lines = head.split("\r\n");
            let status_line = lines.next().unwrap_or_default();
            let status = status_line
                .strip_prefix("HTTP/")
                .and_then(|_| status_line.split_whitespace().nth(1))
                .and_then(|code| code.parse::<u16>().ok())
                .ok_or_else(|| {
                    CdpError::failed("the DevTools endpoint returned an invalid status line")
                })?;
            let length = lines
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok());
            break (status, length, head_end + 4);
        }
        if buffered.len() > MAX_HEADER_BYTES {
            return Err(CdpError::failed(
                "the DevTools response headers were too large",
            ));
        }
        if !read_more(&mut stream, &mut buffered, deadline, cancel)? {
            return Err(CdpError::failed(
                "the DevTools endpoint closed before its headers",
            ));
        }
    };

    if status != 200 {
        let snippet = String::from_utf8_lossy(&buffered[head_end..]);
        return Err(CdpError::failed(format!(
            "the DevTools endpoint returned HTTP {status}: {}",
            one_line(&snippet, 200)
        )));
    }

    if let Some(length) = content_length {
        if length > MAX_BODY_BYTES {
            return Err(CdpError::failed("the DevTools response body was too large"));
        }
        while buffered.len() < head_end + length {
            if !read_more(&mut stream, &mut buffered, deadline, cancel)? {
                return Err(CdpError::failed(
                    "the DevTools endpoint closed before the response body ended",
                ));
            }
        }
        return Ok(buffered[head_end..head_end + length].to_vec());
    }

    // No Content-Length: the endpoint closes the connection after the body.
    loop {
        if buffered.len() > head_end + MAX_BODY_BYTES {
            return Err(CdpError::failed("the DevTools response body was too large"));
        }
        if !read_more(&mut stream, &mut buffered, deadline, cancel)? {
            return Ok(buffered[head_end..].to_vec());
        }
    }
}

/// Read one chunk into `buffered`; `false` means the peer closed the connection.
fn read_more(
    stream: &mut TcpStream,
    buffered: &mut Vec<u8>,
    deadline: Instant,
    cancel: &Cancel,
) -> Result<bool, CdpError> {
    let mut chunk = [0u8; 8192];
    loop {
        check(deadline, cancel)?;
        match stream.read(&mut chunk) {
            Ok(0) => return Ok(false),
            Ok(read) => {
                buffered.extend_from_slice(&chunk[..read]);
                return Ok(true);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(error) => {
                return Err(CdpError::failed(format!(
                    "cannot read from the DevTools endpoint: {error}"
                )));
            }
        }
    }
}

fn check(deadline: Instant, cancel: &Cancel) -> Result<(), CdpError> {
    if cancel.is_cancelled() {
        Err(CdpError::Cancelled)
    } else if Instant::now() >= deadline {
        Err(CdpError::Timeout)
    } else {
        Ok(())
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
