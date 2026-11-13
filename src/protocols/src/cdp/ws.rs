//! A small synchronous WebSocket client for the loopback DevTools endpoint.
//!
//! CDP is request/response over one WebSocket per target. A browser session is short and every
//! message is local, so this implements the client half of RFC 6455 directly: a handshake, masked
//! text frames, fragmentation, ping/pong and close. It deliberately has no reconnect and no
//! subscription API; each command has one id and events are skipped until its reply. Reads poll a
//! 100 ms timeout so cancellation and the hard deadline are checked while a browser is quiet.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use common::{Cancel, one_line};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use super::error::CdpError;

/// The handshake's fixed GUID (RFC 6455 §4.2.2).
const WEBSOCKET_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_BUFFER_BYTES: usize = MAX_MESSAGE_BYTES + 64 * 1024;
const READ_POLL: Duration = Duration::from_millis(100);
const WRITE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_MESSAGES_PER_COMMAND: usize = 10_000;

const OPCODE_CONTINUATION: u8 = 0x0;
const OPCODE_TEXT: u8 = 0x1;
const OPCODE_BINARY: u8 = 0x2;
const OPCODE_CLOSE: u8 = 0x8;
const OPCODE_PING: u8 = 0x9;
const OPCODE_PONG: u8 = 0xA;

/// One connection to a single CDP target. Only a read-only evaluation and a shadow-view
/// navigation are exposed.
pub(crate) struct WebSocket {
    stream: TcpStream,
    buffered: Vec<u8>,
    next_id: u64,
}

impl WebSocket {
    /// Open a WebSocket to a `ws://127.0.0.1:port/path` URL. A non-loopback host is refused: the
    /// DevTools endpoint is always local, and this channel must not become a general socket.
    pub(crate) fn connect(url: &str, deadline: Instant, cancel: &Cancel) -> Result<Self, CdpError> {
        let (host, port, path) = parse_ws_url(url)?;
        check(deadline, cancel)?;
        let mut stream = connect_any(
            (host.as_str(), port)
                .to_socket_addrs()
                .map_err(|error| {
                    CdpError::failed(format!("cannot resolve the CDP endpoint: {error}"))
                })?
                .filter(|addr| addr.ip().is_loopback()),
            deadline,
            cancel,
        )?;
        stream.set_read_timeout(Some(READ_POLL))?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        let key = STANDARD.encode(nonce());
        let expected = STANDARD.encode(Sha1::digest(format!("{key}{WEBSOCKET_GUID}").as_bytes()));
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n",
            host_header(&host, port)
        );
        check(deadline, cancel)?;
        stream
            .write_all(request.as_bytes())
            .map_err(|error| CdpError::failed(format!("cannot upgrade the CDP socket: {error}")))?;
        let mut socket = Self {
            stream,
            buffered: Vec::new(),
            next_id: 1,
        };
        socket.finish_handshake(&expected, deadline, cancel)?;
        Ok(socket)
    }

    fn finish_handshake(
        &mut self,
        expected_accept: &str,
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<(), CdpError> {
        let end = loop {
            if let Some(index) = find(&self.buffered, b"\r\n\r\n") {
                break index;
            }
            if self.buffered.len() > MAX_HEADER_BYTES {
                return Err(CdpError::failed("the CDP handshake headers were too large"));
            }
            self.fill(deadline, cancel)?;
        };
        let head: Vec<u8> = self.buffered.drain(..end + 4).collect();
        let head = String::from_utf8_lossy(&head);
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap_or_default();
        if !status.starts_with("HTTP/1.1 101") {
            return Err(CdpError::failed(format!(
                "the CDP socket refused the upgrade: {}",
                one_line(status, 160)
            )));
        }
        let accept = lines
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-accept"))
            .map(|(_, value)| value.trim());
        if accept != Some(expected_accept) {
            return Err(CdpError::failed(
                "the CDP socket returned an invalid WebSocket accept key",
            ));
        }
        Ok(())
    }

    /// Evaluate one expression and return its JSON value. `undefined` is `Value::Null`; a page
    /// exception is an error and never a value.
    pub(crate) fn evaluate(
        &mut self,
        expression: &str,
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<Value, CdpError> {
        let result = self.command(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true,
                "userGesture": false,
            }),
            deadline,
            cancel,
        )?;
        if let Some(details) = result.get("exceptionDetails") {
            let message = details
                .pointer("/exception/description")
                .or_else(|| details.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("the page evaluation threw");
            return Err(CdpError::failed(format!(
                "the page evaluation failed: {}",
                one_line(message, 300)
            )));
        }
        Ok(result
            .get("result")
            .and_then(|result| result.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// Send one command and wait for its reply, skipping events and other ids.
    pub(crate) fn command(
        &mut self,
        method: &str,
        params: Value,
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<Value, CdpError> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        let text = json!({ "id": id, "method": method, "params": params }).to_string();
        self.send(OPCODE_TEXT, text.as_bytes(), deadline, cancel)?;
        for _ in 0..MAX_MESSAGES_PER_COMMAND {
            let message = self.read_message(deadline, cancel)?;
            let value: Value = serde_json::from_str(&message)
                .map_err(|error| CdpError::failed(format!("invalid CDP message: {error}")))?;
            let Some(reply_id) = value.get("id").and_then(Value::as_u64) else {
                continue;
            };
            if reply_id != id {
                continue;
            }
            if let Some(error) = value.get("error") {
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown CDP error");
                return Err(CdpError::failed(format!(
                    "{method} was refused: {}",
                    one_line(message, 300)
                )));
            }
            return Ok(value.get("result").cloned().unwrap_or(Value::Null));
        }
        Err(CdpError::failed(format!(
            "{method} received too many event messages without a reply"
        )))
    }

    fn read_message(&mut self, deadline: Instant, cancel: &Cancel) -> Result<String, CdpError> {
        let mut message: Option<(u8, Vec<u8>)> = None;
        loop {
            let Some(frame) = self.take_frame()? else {
                check(deadline, cancel)?;
                if self.buffered.len() > MAX_BUFFER_BYTES {
                    return Err(CdpError::failed("a CDP frame was too large"));
                }
                self.fill(deadline, cancel)?;
                continue;
            };
            match frame.opcode {
                OPCODE_TEXT | OPCODE_BINARY => {
                    if message.is_some() {
                        return Err(CdpError::failed(
                            "a CDP message started before the last ended",
                        ));
                    }
                    if frame.fin {
                        return finish_message(frame.opcode, frame.payload);
                    }
                    message = Some((frame.opcode, frame.payload));
                }
                OPCODE_CONTINUATION => {
                    let Some((opcode, mut payload)) = message.take() else {
                        return Err(CdpError::failed("a CDP message had no start frame"));
                    };
                    payload.extend_from_slice(&frame.payload);
                    if payload.len() > MAX_MESSAGE_BYTES {
                        return Err(CdpError::failed("a CDP message was too large"));
                    }
                    if frame.fin {
                        return finish_message(opcode, payload);
                    }
                    message = Some((opcode, payload));
                }
                OPCODE_PING => {
                    self.send(OPCODE_PONG, &frame.payload, deadline, cancel)?;
                }
                OPCODE_PONG => {}
                OPCODE_CLOSE => {
                    return Err(CdpError::failed("the browser closed the CDP connection"));
                }
                other => {
                    return Err(CdpError::failed(format!(
                        "the browser sent an unknown WebSocket opcode {other}"
                    )));
                }
            }
        }
    }

    fn take_frame(&mut self) -> Result<Option<Frame>, CdpError> {
        if self.buffered.len() < 2 {
            return Ok(None);
        }
        let first = self.buffered[0];
        let second = self.buffered[1];
        if first & 0x70 != 0 {
            return Err(CdpError::failed(
                "the CDP server set a reserved WebSocket bit",
            ));
        }
        if second & 0x80 != 0 {
            return Err(CdpError::failed("the CDP server sent a masked frame"));
        }
        let fin = first & 0x80 != 0;
        let opcode = first & 0x0F;
        let length_byte = second & 0x7F;
        let (header, length) = match length_byte {
            126 => {
                if self.buffered.len() < 4 {
                    return Ok(None);
                }
                (
                    4,
                    usize::from(u16::from_be_bytes([self.buffered[2], self.buffered[3]])),
                )
            }
            127 => {
                if self.buffered.len() < 10 {
                    return Ok(None);
                }
                let mut bytes = [0u8; 8];
                bytes.copy_from_slice(&self.buffered[2..10]);
                let length = u64::from_be_bytes(bytes);
                let length = usize::try_from(length)
                    .map_err(|_| CdpError::failed("a CDP frame length did not fit memory"))?;
                (10, length)
            }
            length => (2, usize::from(length)),
        };
        if length > MAX_MESSAGE_BYTES {
            return Err(CdpError::failed("a CDP frame was too large"));
        }
        if opcode >= OPCODE_CLOSE && (!fin || length > 125) {
            return Err(CdpError::failed(
                "the browser sent an invalid control frame",
            ));
        }
        if self.buffered.len() < header + length {
            return Ok(None);
        }
        let payload = self.buffered[header..header + length].to_vec();
        self.buffered.drain(..header + length);
        Ok(Some(Frame {
            fin,
            opcode,
            payload,
        }))
    }

    fn send(
        &mut self,
        opcode: u8,
        payload: &[u8],
        deadline: Instant,
        cancel: &Cancel,
    ) -> Result<(), CdpError> {
        check(deadline, cancel)?;
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x80 | opcode);
        match payload.len() {
            length @ 0..=125 => frame.push(0x80 | length as u8),
            length @ 126..=65535 => {
                frame.push(0x80 | 126);
                frame.extend_from_slice(&(length as u16).to_be_bytes());
            }
            length => {
                frame.push(0x80 | 127);
                frame.extend_from_slice(&(length as u64).to_be_bytes());
            }
        }
        let mask = nonce();
        let mask = &mask[..4];
        frame.extend_from_slice(mask);
        frame.extend(
            payload
                .iter()
                .enumerate()
                .map(|(index, byte)| *byte ^ mask[index % mask.len()]),
        );
        self.stream
            .write_all(&frame)
            .map_err(|error| CdpError::failed(format!("cannot write to the CDP socket: {error}")))
    }

    /// Read at least one more byte into the frame buffer, polling so cancel and the deadline are
    /// visible even while the browser sends nothing.
    fn fill(&mut self, deadline: Instant, cancel: &Cancel) -> Result<(), CdpError> {
        let mut chunk = [0u8; 8192];
        loop {
            check(deadline, cancel)?;
            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    return Err(CdpError::failed("the browser closed the CDP connection"));
                }
                Ok(read) => {
                    self.buffered.extend_from_slice(&chunk[..read]);
                    return Ok(());
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) => {}
                Err(error) => {
                    return Err(CdpError::failed(format!(
                        "cannot read from the CDP socket: {error}"
                    )));
                }
            }
        }
    }
}

struct Frame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

fn finish_message(opcode: u8, payload: Vec<u8>) -> Result<String, CdpError> {
    if opcode != OPCODE_TEXT {
        return Err(CdpError::failed("the browser sent a binary CDP message"));
    }
    String::from_utf8(payload)
        .map_err(|_| CdpError::failed("the browser sent a CDP message that was not UTF-8"))
}

/// Parse a CDP WebSocket URL. Only `ws://` on a loopback host is accepted; `wss://` and remote
/// hosts would turn this read-only channel into an arbitrary network client.
pub(crate) fn parse_ws_url(url: &str) -> Result<(String, u16, String), CdpError> {
    let rest = url
        .strip_prefix("ws://")
        .ok_or_else(|| CdpError::failed("the CDP WebSocket URL must use ws:// on loopback"))?;
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => return Err(CdpError::failed("the CDP WebSocket URL has no path")),
    };
    if authority.is_empty() || path == "/" {
        return Err(CdpError::failed("the CDP WebSocket URL is incomplete"));
    }
    if url.len() > 4096 || !path.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        return Err(CdpError::failed(
            "the CDP WebSocket URL contains invalid characters",
        ));
    }
    let (host, port) = authority
        .rsplit_once(':')
        .ok_or_else(|| CdpError::failed("the CDP WebSocket URL has no port"))?;
    let port: u16 = port
        .parse()
        .map_err(|_| CdpError::failed("the CDP WebSocket URL has an invalid port"))?;
    if port == 0 {
        return Err(CdpError::failed(
            "the CDP WebSocket URL has an invalid port",
        ));
    }
    let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
    if !matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return Err(CdpError::failed(
            "the CDP WebSocket URL must point at a loopback address",
        ));
    }
    Ok((host, port, path))
}

/// Try every loopback address the resolver returned with the remaining deadline. A dual-stack
/// `localhost` can list `::1` before `127.0.0.1`, while the browser listens on only one of them.
fn connect_any(
    addresses: impl IntoIterator<Item = SocketAddr>,
    deadline: Instant,
    cancel: &Cancel,
) -> Result<TcpStream, CdpError> {
    connect_any_with(addresses, deadline, cancel, TcpStream::connect_timeout)
}

fn connect_any_with(
    addresses: impl IntoIterator<Item = SocketAddr>,
    deadline: Instant,
    cancel: &Cancel,
    mut connect: impl FnMut(&SocketAddr, Duration) -> std::io::Result<TcpStream>,
) -> Result<TcpStream, CdpError> {
    let mut last_error = None;
    let mut any = false;
    for addr in addresses {
        any = true;
        check(deadline, cancel)?;
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(2))
            .max(Duration::from_millis(1));
        match connect(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }
    if !any {
        return Err(CdpError::failed(
            "the CDP endpoint is not a loopback address",
        ));
    }
    check(deadline, cancel)?;
    let error = last_error.ok_or_else(|| CdpError::failed("cannot connect to the CDP endpoint"))?;
    Err(CdpError::failed(format!(
        "cannot connect to the CDP endpoint: {error}"
    )))
}

/// A bracketed IPv6 authority is required in the `Host` header; the resolver wants it unbracketed.
fn host_header(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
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

/// 16 bytes for a handshake key or a frame mask. This is not a cryptographic protocol risk on a
/// loopback socket, but each key must still be distinct; time, pid and a counter are hashed.
fn nonce() -> [u8; 16] {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = Sha1::new();
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(counter.to_le_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_ws_urls_are_accepted() {
        assert_eq!(
            parse_ws_url("ws://127.0.0.1:9222/devtools/page/ABC").unwrap(),
            ("127.0.0.1".into(), 9222, "/devtools/page/ABC".into())
        );
        assert_eq!(
            parse_ws_url("ws://localhost:1/devtools/browser/x")
                .unwrap()
                .1,
            1
        );
        assert_eq!(
            parse_ws_url("ws://[::1]:9222/devtools/page/A").unwrap(),
            ("::1".into(), 9222, "/devtools/page/A".into())
        );
        for url in [
            "wss://127.0.0.1:9222/devtools/page/A",
            "ws://example.com:9222/devtools/page/A",
            "ws://127.0.0.1:0/devtools/page/A",
            "ws://127.0.0.1:9222",
            "http://127.0.0.1:9222/json",
            "ws://127.0.0.1:9222/devtools/page/A\r\nInjected: 1",
            "ws://127.0.0.1:9222/devtools/page/A B",
        ] {
            assert!(parse_ws_url(url).is_err(), "{url}");
        }
    }

    #[test]
    fn an_ipv6_host_header_keeps_its_brackets() {
        assert_eq!(host_header("::1", 9222), "[::1]:9222");
        assert_eq!(host_header("127.0.0.1", 9222), "127.0.0.1:9222");
    }

    #[test]
    fn a_dead_loopback_address_falls_through_to_a_live_one() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let live = listener.local_addr().unwrap();
        let dead = SocketAddr::from(([127, 0, 0, 1], 9));
        let mut attempts = 0;
        let stream = connect_any_with(
            [dead, live],
            Instant::now() + Duration::from_secs(2),
            &Cancel::default(),
            |addr, timeout| {
                attempts += 1;
                if attempts == 1 {
                    Err(std::io::Error::new(
                        ErrorKind::ConnectionRefused,
                        "the first address is dead",
                    ))
                } else {
                    TcpStream::connect_timeout(addr, timeout)
                }
            },
        )
        .unwrap();
        assert_eq!(attempts, 2);
        drop(stream);
    }

    #[test]
    fn a_client_frame_is_masked_and_round_trips() {
        let payload = b"{\"id\":1}";
        let frame = encode_for_test(OPCODE_TEXT, payload);
        assert_eq!(frame[0], 0x81);
        assert_eq!(frame[1] & 0x80, 0x80);
        let mask = &frame[2..6];
        let decoded: Vec<u8> = frame[6..]
            .iter()
            .enumerate()
            .map(|(index, byte)| byte ^ mask[index % 4])
            .collect();
        assert_eq!(&decoded, payload);
    }

    #[test]
    fn frames_parse_lengths_fragmentation_and_reject_masked_servers() {
        let mut socket = fake_socket();
        socket.buffered = server_frame(true, OPCODE_TEXT, b"one");
        let frame = socket.take_frame().unwrap().unwrap();
        assert!(frame.fin);
        assert_eq!(frame.opcode, OPCODE_TEXT);
        assert_eq!(frame.payload, b"one");

        socket.buffered = server_frame(false, OPCODE_TEXT, b"tw");
        assert!(!socket.take_frame().unwrap().unwrap().fin);
        socket
            .buffered
            .extend(server_frame(true, OPCODE_CONTINUATION, b"o"));
        assert_eq!(socket.take_frame().unwrap().unwrap().payload, b"o");

        let mut reserved = server_frame(true, OPCODE_TEXT, b"x");
        reserved[0] |= 0x40;
        socket.buffered = reserved;
        assert!(socket.take_frame().is_err());

        let mut masked = server_frame(true, OPCODE_TEXT, b"x");
        masked[1] |= 0x80;
        socket.buffered = masked;
        assert!(socket.take_frame().is_err());
    }

    #[test]
    fn a_message_joins_fragments_and_answers_pings() {
        let mut socket = fake_socket();
        socket.buffered = server_frame(false, OPCODE_TEXT, b"{\"id\":");
        socket
            .buffered
            .extend(server_frame(true, OPCODE_PING, b"p"));
        socket
            .buffered
            .extend(server_frame(true, OPCODE_CONTINUATION, b"1}"));
        assert_eq!(
            socket
                .read_message(Instant::now() + Duration::from_secs(1), &Cancel::default())
                .unwrap(),
            "{\"id\":1}"
        );
    }

    fn fake_socket() -> WebSocket {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        // Keep the peer open for the test's writes; this is one socket in a test process.
        std::mem::forget(listener.accept().unwrap().0);
        WebSocket {
            stream,
            buffered: Vec::new(),
            next_id: 1,
        }
    }

    fn server_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![if fin { 0x80 } else { 0 } | opcode];
        assert!(payload.len() < 126);
        frame.push(payload.len() as u8);
        frame.extend_from_slice(payload);
        frame
    }

    fn encode_for_test(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![0x80 | opcode];
        frame.push(0x80 | payload.len() as u8);
        let mask = [1u8, 2, 3, 4];
        frame.extend_from_slice(&mask);
        frame.extend(
            payload
                .iter()
                .enumerate()
                .map(|(index, byte)| byte ^ mask[index % mask.len()]),
        );
        frame
    }

    #[test]
    fn commands_skip_events_and_return_the_matching_reply() {
        let port = fake_server(|mut stream| {
            let request = read_head(&mut stream);
            let key = header(&request, "sec-websocket-key").expect("a client key");
            accept(&mut stream, key);
            let command = read_client_message(&mut stream);
            let value: Value = serde_json::from_str(&command).unwrap();
            let id = value["id"].as_u64().unwrap();
            send_text(
                &mut stream,
                &json!({"method": "Runtime.executionContextCreated", "params": {}}).to_string(),
            );
            send_text(
                &mut stream,
                &json!({
                    "id": id,
                    "result": {"result": {"type": "object", "value": {"url": "https://example.com"}}}
                })
                .to_string(),
            );
        });
        let mut socket = WebSocket::connect(
            &format!("ws://127.0.0.1:{port}/devtools/page/T"),
            Instant::now() + Duration::from_secs(2),
            &Cancel::default(),
        )
        .unwrap();
        let value = socket
            .evaluate(
                "location.href",
                Instant::now() + Duration::from_secs(2),
                &Cancel::default(),
            )
            .unwrap();
        assert_eq!(value["url"], "https://example.com");
    }

    #[test]
    fn a_closed_browser_is_an_issue_not_a_panic() {
        let port = fake_server(|mut stream| {
            let request = read_head(&mut stream);
            let key = header(&request, "sec-websocket-key").expect("a client key");
            accept(&mut stream, key);
        });
        let mut socket = WebSocket::connect(
            &format!("ws://127.0.0.1:{port}/devtools/page/T"),
            Instant::now() + Duration::from_secs(2),
            &Cancel::default(),
        )
        .unwrap();
        let result = socket.evaluate(
            "location.href",
            Instant::now() + Duration::from_secs(2),
            &Cancel::default(),
        );
        assert!(matches!(result, Err(CdpError::Failed(_))), "{result:?}");
    }

    #[test]
    fn a_silent_browser_is_a_deadline_not_a_hang() {
        let port = fake_server(|mut stream| {
            let request = read_head(&mut stream);
            let key = header(&request, "sec-websocket-key").expect("a client key");
            accept(&mut stream, key);
            let _command = read_client_message(&mut stream);
            std::thread::sleep(Duration::from_secs(1));
        });
        let mut socket = WebSocket::connect(
            &format!("ws://127.0.0.1:{port}/devtools/page/T"),
            Instant::now() + Duration::from_secs(2),
            &Cancel::default(),
        )
        .unwrap();
        let result = socket.command(
            "Runtime.evaluate",
            json!({"expression": "hang"}),
            Instant::now() + Duration::from_millis(150),
            &Cancel::default(),
        );
        assert_eq!(result, Err(CdpError::Timeout));
    }

    #[test]
    fn cancellation_is_visible_while_the_socket_is_quiet() {
        let port = fake_server(|mut stream| {
            let request = read_head(&mut stream);
            let key = header(&request, "sec-websocket-key").expect("a client key");
            accept(&mut stream, key);
            let _command = read_client_message(&mut stream);
            std::thread::sleep(Duration::from_secs(1));
        });
        let cancel = Cancel::default();
        let mut socket = WebSocket::connect(
            &format!("ws://127.0.0.1:{port}/devtools/page/T"),
            Instant::now() + Duration::from_secs(2),
            &cancel,
        )
        .unwrap();
        let caller = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            caller.cancel();
        });
        let result = socket.command(
            "Runtime.evaluate",
            json!({"expression": "hang"}),
            Instant::now() + Duration::from_secs(3),
            &cancel,
        );
        assert_eq!(result, Err(CdpError::Cancelled));
    }

    fn fake_server(handler: impl FnOnce(TcpStream) + Send + 'static) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handler(stream);
        });
        port
    }

    fn read_head(stream: &mut TcpStream) -> String {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        String::from_utf8(head).unwrap()
    }

    fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
        head.lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
    }

    fn accept(stream: &mut TcpStream, key: &str) {
        let accept = STANDARD.encode(Sha1::digest(format!("{key}{WEBSOCKET_GUID}").as_bytes()));
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        stream.write_all(response.as_bytes()).unwrap();
    }

    fn read_client_message(stream: &mut TcpStream) -> String {
        let mut header = [0u8; 2];
        stream.read_exact(&mut header).unwrap();
        assert_eq!(header[1] & 0x80, 0x80, "the client must mask its frame");
        let mut length = usize::from(header[1] & 0x7F);
        if length == 126 {
            let mut extended = [0u8; 2];
            stream.read_exact(&mut extended).unwrap();
            length = usize::from(u16::from_be_bytes(extended));
        } else if length == 127 {
            let mut extended = [0u8; 8];
            stream.read_exact(&mut extended).unwrap();
            length = usize::try_from(u64::from_be_bytes(extended)).unwrap();
        }
        let mut mask = [0u8; 4];
        stream.read_exact(&mut mask).unwrap();
        let mut payload = vec![0u8; length];
        stream.read_exact(&mut payload).unwrap();
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[index % 4];
        }
        String::from_utf8(payload).unwrap()
    }

    fn send_text(stream: &mut TcpStream, text: &str) {
        let payload = text.as_bytes();
        let mut frame = vec![0x81];
        if payload.len() < 126 {
            frame.push(payload.len() as u8);
        } else {
            frame.push(126);
            frame.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        }
        frame.extend_from_slice(payload);
        stream.write_all(&frame).unwrap();
    }
}
