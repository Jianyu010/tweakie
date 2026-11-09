//! HTTP request shape and streaming helpers shared by the API providers. Kept apart from the
//! HTTP client so request shapes can be tested without a network.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ApiRequest {
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Value,
}

impl ApiRequest {
    #[cfg(test)]
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Splits a byte stream into lines, keeping partial lines (and split UTF-8) across chunks.
#[derive(Default)]
pub(crate) struct LineBuffer(Vec<u8>);

impl LineBuffer {
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.0.extend_from_slice(chunk);
        let mut lines = Vec::new();
        while let Some(i) = self.0.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.0.drain(..=i).collect();
            let line = String::from_utf8_lossy(&line[..i]);
            lines.push(line.trim_end_matches('\r').to_owned());
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_buffer_keeps_partial_lines_and_utf8() {
        let mut buf = LineBuffer::default();
        let text = "data: é\r\nnext";
        let bytes = text.as_bytes();
        let split = 7; // inside the two-byte 'é'
        assert!(buf.push(&bytes[..split]).is_empty());
        assert_eq!(buf.push(&bytes[split..]), ["data: é"]);
        assert_eq!(buf.push(b"\n"), ["next"]);
    }
}
