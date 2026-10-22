use std::time::SystemTime;

use tweakie_common::rfc3339_utc;

/// Everything Tweakie knows about "what the user is looking at" at the moment they asked.
/// Port of `ContextPacket.swift`; `describe` and `chip_summary` produce the same text.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextPacket {
    pub captured_at: SystemTime,
    pub app_name: Option<String>,
    /// Bundle id on macOS, AppUserModelID or executable path on Windows.
    pub app_id: Option<String>,
    pub window_title: Option<String>,
    pub document_path: Option<String>,
    /// Current page URL when the frontmost app is a known browser.
    pub url: Option<String>,
    pub selected_text: Option<String>,
    /// Cursor position as fractions (0..=1) of the screenshot, origin top-left.
    pub cursor_in_screenshot: Option<(f64, f64)>,
    pub screenshot_jpeg: Option<Vec<u8>>,
    /// Why parts of the context are missing (permissions off, capture errors). Shown to the user.
    pub capture_issues: Vec<String>,
}

impl Default for ContextPacket {
    fn default() -> Self {
        Self {
            captured_at: SystemTime::now(),
            app_name: None,
            app_id: None,
            window_title: None,
            document_path: None,
            url: None,
            selected_text: None,
            cursor_in_screenshot: None,
            screenshot_jpeg: None,
            capture_issues: Vec::new(),
        }
    }
}

impl ContextPacket {
    pub const MAX_SELECTED_TEXT_CHARS: usize = 8_000;

    /// Structured, model-readable description of the non-image context.
    pub fn describe(&self) -> String {
        let mut lines = vec![format!("captured_at: {}", rfc3339_utc(self.captured_at))];
        if let Some(app) = &self.app_name {
            let id = self
                .app_id
                .as_ref()
                .map(|id| format!(" ({id})"))
                .unwrap_or_default();
            lines.push(format!("app: {app}{id}"));
        }
        if let Some(title) = self.window_title.as_deref().filter(|t| !t.is_empty()) {
            lines.push(format!("window_title: {title}"));
        }
        if let Some(doc) = &self.document_path {
            lines.push(format!("document: {doc}"));
        }
        if let Some(url) = &self.url {
            lines.push(format!("url: {url}"));
        }
        if let Some((x, y)) = self.cursor_in_screenshot {
            lines.push(format!(
                "cursor: {:.0}% from left, {:.0}% from top of the screenshot",
                x * 100.0,
                y * 100.0
            ));
        }
        if let Some(text) = self.selected_text.as_deref().filter(|t| !t.is_empty()) {
            let clipped: String = text.chars().take(Self::MAX_SELECTED_TEXT_CHARS).collect();
            lines.push(format!("selected_text: |\n{clipped}"));
        }
        let shot = if self.screenshot_jpeg.is_some() {
            "attached"
        } else {
            "unavailable"
        };
        lines.push(format!("screenshot: {shot}"));
        lines.join("\n")
    }

    /// Short human-readable summary for the ask panel's context chip.
    pub fn chip_summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(app) = &self.app_name {
            parts.push(app.clone());
        }
        if let Some(name) = self.document_path.as_deref().and_then(file_name) {
            parts.push(name.to_owned());
        }
        if let Some(host) = self.url.as_deref().and_then(url_host) {
            parts.push(host.to_owned());
        }
        if self.selected_text.as_deref().is_some_and(|t| !t.is_empty()) {
            parts.push("selection".into());
        }
        parts.push(
            if self.screenshot_jpeg.is_some() {
                "screenshot"
            } else {
                "no screenshot"
            }
            .into(),
        );
        let mut summary = parts.join(" · ");
        if !self.capture_issues.is_empty() {
            summary += &format!(" ({})", self.capture_issues.join("; "));
        }
        summary
    }
}

/// Last path component for both `/` and `\` separators.
fn file_name(path: &str) -> Option<&str> {
    path.rsplit(['/', '\\']).find(|s| !s.is_empty())
}

/// Host of an absolute URL (`scheme://[user@]host[:port]/...`), without a URL-parsing crate.
fn url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if host_port.starts_with('[') {
        host_port.split_inclusive(']').next()?
    } else {
        host_port.split(':').next()?
    };
    (!host.is_empty()).then_some(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_includes_present_fields_only() {
        let packet = ContextPacket {
            app_name: Some("Safari".into()),
            app_id: Some("com.apple.Safari".into()),
            url: Some("https://www.youtube.com/watch?v=abc".into()),
            cursor_in_screenshot: Some((0.25, 0.5)),
            ..Default::default()
        };
        let text = packet.describe();
        assert!(text.contains("app: Safari (com.apple.Safari)"));
        assert!(text.contains("url: https://www.youtube.com/watch?v=abc"));
        assert!(text.contains("cursor: 25% from left, 50% from top"));
        assert!(text.contains("screenshot: unavailable"));
        assert!(!text.contains("window_title"));
        assert!(!text.contains("selected_text"));
    }

    #[test]
    fn chip_summary_uses_host() {
        let packet = ContextPacket {
            app_name: Some("Safari".into()),
            url: Some("https://www.youtube.com/watch?v=abc".into()),
            screenshot_jpeg: Some(vec![1]),
            ..Default::default()
        };
        assert_eq!(
            packet.chip_summary(),
            "Safari · www.youtube.com · screenshot"
        );
    }

    #[test]
    fn chip_summary_windows_path_and_issues() {
        let packet = ContextPacket {
            app_name: Some("Acrobat".into()),
            document_path: Some(r"C:\Users\me\Documents\paper.pdf".into()),
            capture_issues: vec!["Screen Recording off".into()],
            ..Default::default()
        };
        assert_eq!(
            packet.chip_summary(),
            "Acrobat · paper.pdf · no screenshot (Screen Recording off)"
        );
    }

    #[test]
    fn selected_text_is_clipped_by_chars() {
        let packet = ContextPacket {
            selected_text: Some("é".repeat(ContextPacket::MAX_SELECTED_TEXT_CHARS + 10)),
            ..Default::default()
        };
        let text = packet.describe();
        assert_eq!(
            text.matches('é').count(),
            ContextPacket::MAX_SELECTED_TEXT_CHARS
        );
    }

    #[test]
    fn url_hosts() {
        assert_eq!(
            url_host("https://user@example.com:8080/x"),
            Some("example.com")
        );
        assert_eq!(url_host("http://[::1]:3000/"), Some("[::1]"));
        assert_eq!(url_host("about:blank"), None);
    }
}
