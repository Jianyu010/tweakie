//! Read-only page snapshots returned by one CDP evaluation.
//!
//! The JavaScript collects the page's own values; Rust bounds and validates them before a reader
//! can put anything into an evidence block. A field of the wrong type is absent rather than a
//! panic, and page text is clipped to the reader's window cap.

use common::one_line;
use contracts::{ContextPacket, MAX_BODY_BUDGET};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::error::CdpError;

/// The web body window a reader may publish as L3 content.
pub const MAX_PAGE_TEXT_CHARS: usize = 64 * 1024;
/// The visible section kept after the live viewport marker; it covers the largest configured body
/// budget for all-Latin text so a viewport-anchored slice is not cut short.
pub const MAX_VIEWPORT_TEXT_CHARS: usize = MAX_BODY_BUDGET.read_chars();
pub const MAX_TITLE_CHARS: usize = 300;
pub const MAX_URL_CHARS: usize = 8 * 1024;
/// The selection field's own semantic limit at the all-Latin rate, so a Latin selection is not
/// cut before the payload's selected-text budget is reached.
pub const MAX_SELECTION_CHARS: usize = ContextPacket::MAX_SELECTED_TEXT.read_chars();
pub const MAX_LINKS: usize = 50;
pub const MAX_LINK_TEXT_CHARS: usize = 160;
pub const MAX_LINK_HREF_CHARS: usize = 2_048;
pub const MAX_SOURCES: usize = 8;
pub const MAX_TRACKS: usize = 20;

/// URL, DOM body, selection, scroll and viewport from one controlled tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageSnapshot {
    pub url: String,
    pub title: String,
    /// The current selection as one line; absent when the page has no selection.
    pub selection: Option<String>,
    /// Vertical scroll as a fraction of the scrollable range, clamped to `0.0..=1.0`.
    pub scroll_pct: f64,
    pub viewport: Viewport,
    /// The main container's text, bounded to [`MAX_PAGE_TEXT_CHARS`].
    pub text: String,
    /// The body text visible from the top, bounded to [`MAX_VIEWPORT_TEXT_CHARS`].
    pub viewport_text: String,
    /// The full text length before clipping, as the page measured it.
    pub text_chars: usize,
    pub truncated: bool,
    pub links: Vec<PageLink>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Viewport {
    pub width: f64,
    pub height: f64,
    pub scroll_x: f64,
    pub scroll_y: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageLink {
    pub text: String,
    pub href: String,
}

/// The first `<video>`, else the first `<audio>`, on the controlled tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaState {
    pub element: MediaElement,
    pub src: String,
    pub sources: Vec<String>,
    pub current_time: Option<f64>,
    pub duration: Option<f64>,
    pub paused: bool,
    pub ended: bool,
    pub ready_state: u32,
    pub muted: bool,
    pub volume: Option<f64>,
    pub playback_rate: Option<f64>,
    /// The element has encrypted media extensions attached. Detection only: Tweakie never parses
    /// protected content.
    pub encrypted: bool,
    pub tracks: Vec<TextTrack>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaElement {
    Video,
    Audio,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextTrack {
    pub kind: String,
    pub label: String,
    pub language: String,
    pub mode: String,
    /// The `<track>` element's resolved URL, when Chrome exposes one. An added `TextTrack` with
    /// no element has no source, so this is empty rather than guessed.
    pub src: String,
}

/// Chrome's built-in PDF viewer page selector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PdfPosition {
    pub page: u32,
    pub pages: Option<u32>,
}

/// The snapshot expression. It reads only: no click, focus, scroll, selection or navigation.
pub(crate) fn page_expression() -> String {
    format!(
        r#"(() => {{
          const main = document.querySelector('article, main, [role=main], [itemprop=articleBody]') || document.body;
          const selection = window.getSelection ? String(window.getSelection() || '').trim() : '';
          const doc = document.documentElement;
          const maxScroll = Math.max(1, (doc ? doc.scrollHeight : 0) - (window.innerHeight || 0));
          const text = main ? (main.innerText || '') : '';
          const viewportText = document.body ? (document.body.innerText || '') : '';
          const links = main ? [...main.querySelectorAll('a[href]')].slice(0, {max_links}).map(a => ({{
            text: (a.innerText || '').trim().slice(0, {link_text}),
            href: (a.href || '').slice(0, {link_href})
          }})).filter(x => x.text && x.href && !x.href.startsWith('javascript:')) : [];
          return {{
            url: (location.href || '').slice(0, {max_url}),
            title: (document.title || '').slice(0, {max_title}),
            selection: selection.slice(0, {max_selection}),
            scroll_pct: Math.max(0, Math.min(1, (window.scrollY || 0) / maxScroll)),
            viewport: {{
              width: window.innerWidth || 0,
              height: window.innerHeight || 0,
              scroll_x: window.scrollX || 0,
              scroll_y: window.scrollY || 0
            }},
            text: text.slice(0, {max_text}),
            viewport_text: viewportText.slice(0, {max_viewport_text}),
            text_chars: text.length,
            truncated: text.length > {max_text},
            links
          }};
        }})()"#,
        max_links = MAX_LINKS,
        link_text = MAX_LINK_TEXT_CHARS,
        link_href = MAX_LINK_HREF_CHARS,
        max_url = MAX_URL_CHARS,
        max_title = MAX_TITLE_CHARS,
        max_selection = MAX_SELECTION_CHARS,
        max_text = MAX_PAGE_TEXT_CHARS,
        max_viewport_text = MAX_VIEWPORT_TEXT_CHARS,
    )
}

pub(crate) fn media_expression() -> String {
    format!(
        r#"(() => {{
          const v = document.querySelector('video') || document.querySelector('audio');
          if (!v) return null;
          const finite = (n) => Number.isFinite(n) ? n : null;
          // `TextTrack` has no `src`; the `<track>` element does. Chrome links the two with
          // `element.track`, so match by identity instead of by index: a track added through
          // `addTextTrack` (common for MSE players) has no element and therefore no source.
          const trackElements = [...(v.querySelectorAll ? v.querySelectorAll('track') : [])];
          const tracks = [...(v.textTracks || [])].slice(0, {max_tracks}).map((t) => {{
            const element = trackElements.find((candidate) => candidate.track === t);
            let src = '';
            try {{
              src = element && element.src
                ? new URL(element.src, location.href).href.slice(0, {max_href})
                : '';
            }} catch (e) {{
              src = '';
            }}
            return {{
              kind: (t.kind || '').slice(0, 40),
              label: (t.label || '').slice(0, 200),
              language: (t.language || '').slice(0, 40),
              mode: (t.mode || '').slice(0, 20),
              src
            }};
          }});
          const sources = [...(v.querySelectorAll ? v.querySelectorAll('source') : [])]
            .slice(0, {max_sources}).map(s => (s.src || '').slice(0, {max_href}));
          return {{
            element: v.tagName.toLowerCase(),
            src: (v.currentSrc || v.src || '').slice(0, {max_href}),
            sources,
            current_time: finite(v.currentTime),
            duration: finite(v.duration),
            paused: !!v.paused,
            ended: !!v.ended,
            ready_state: Number(v.readyState) || 0,
            muted: !!v.muted,
            volume: finite(v.volume),
            playback_rate: finite(v.playbackRate),
            encrypted: !!(v.mediaKeys),
            tracks
          }};
        }})()"#,
        max_tracks = MAX_TRACKS,
        max_sources = MAX_SOURCES,
        max_href = MAX_LINK_HREF_CHARS,
    )
}

/// Chrome keeps the PDF toolbar in the built-in viewer's extension target. The selector lives
/// under nested shadow roots; a page without the viewer returns `null`.
pub(crate) fn pdf_expression() -> &'static str {
    r#"(() => {
      try {
        const deep = (root, pred) => {
          for (const el of root.querySelectorAll('*')) {
            if (pred(el)) return el;
            if (el.shadowRoot) {
              const found = deep(el.shadowRoot, pred);
              if (found) return found;
            }
          }
          return null;
        };
        const selector = deep(document, (el) => el.tagName === 'VIEWER-PAGE-SELECTOR');
        if (!selector) return null;
        const root = selector.shadowRoot;
        const input = root && root.querySelector('#pageSelector');
        const length = root && root.querySelector('#pagelength');
        const page = Number(selector.pageNo) || Number(input && input.value) || null;
        const pages = Number(length && length.textContent.replace(/\D+/g, '')) || null;
        return { page, pages };
      } catch (error) {
        return null;
      }
    })()"#
}

impl PageSnapshot {
    pub(crate) fn from_value(value: &Value) -> Result<Self, CdpError> {
        let object = value
            .as_object()
            .ok_or_else(|| CdpError::failed("the page evaluation returned no snapshot"))?;
        let url = object
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .map(|url| one_line(url, MAX_URL_CHARS))
            .ok_or_else(|| CdpError::failed("the page evaluation returned no URL"))?;
        let raw_text = object
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let raw_chars = raw_text.chars().count();
        let text = clip(raw_text, MAX_PAGE_TEXT_CHARS);
        let viewport_text = object
            .get("viewport_text")
            .and_then(Value::as_str)
            .map(|text| clip(text, MAX_VIEWPORT_TEXT_CHARS))
            .unwrap_or_default();
        let text_chars = object
            .get("text_chars")
            .and_then(Value::as_u64)
            .and_then(|chars| usize::try_from(chars).ok())
            .unwrap_or(raw_chars)
            .max(raw_chars);
        let truncated = object
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || text_chars > MAX_PAGE_TEXT_CHARS;
        let viewport = object.get("viewport").map(viewport).unwrap_or(Viewport {
            width: 0.0,
            height: 0.0,
            scroll_x: 0.0,
            scroll_y: 0.0,
        });
        let links = object
            .get("links")
            .and_then(Value::as_array)
            .map(|links| {
                links
                    .iter()
                    .take(MAX_LINKS)
                    .filter_map(link)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Ok(Self {
            url,
            title: object
                .get("title")
                .and_then(Value::as_str)
                .map(|title| one_line(title, MAX_TITLE_CHARS))
                .unwrap_or_default(),
            selection: object
                .get("selection")
                .and_then(Value::as_str)
                .map(|selection| one_line(selection, MAX_SELECTION_CHARS))
                .filter(|selection| !selection.trim().is_empty()),
            scroll_pct: object
                .get("scroll_pct")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
                .unwrap_or(0.0)
                .clamp(0.0, 1.0),
            viewport,
            text,
            viewport_text,
            text_chars,
            truncated,
            links,
        })
    }
}

impl MediaState {
    pub(crate) fn from_value(value: &Value) -> Result<Option<Self>, CdpError> {
        if value.is_null() {
            return Ok(None);
        }
        let object = value
            .as_object()
            .ok_or_else(|| CdpError::failed("the media evaluation returned no state"))?;
        let element = match object.get("element").and_then(Value::as_str) {
            Some("video") => MediaElement::Video,
            Some("audio") => MediaElement::Audio,
            _ => {
                return Err(CdpError::failed(
                    "the media evaluation returned an unknown element",
                ));
            }
        };
        let tracks = object
            .get("tracks")
            .and_then(Value::as_array)
            .map(|tracks| {
                tracks
                    .iter()
                    .take(MAX_TRACKS)
                    .filter_map(|track| {
                        let track = track.as_object()?;
                        Some(TextTrack {
                            kind: text(track.get("kind"), 40),
                            label: text(track.get("label"), 200),
                            language: text(track.get("language"), 40),
                            mode: text(track.get("mode"), 20),
                            src: text(track.get("src"), MAX_LINK_HREF_CHARS),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let sources = object
            .get("sources")
            .and_then(Value::as_array)
            .map(|sources| {
                sources
                    .iter()
                    .take(MAX_SOURCES)
                    .filter_map(Value::as_str)
                    .map(|source| one_line(source, MAX_LINK_HREF_CHARS))
                    .filter(|source| !source.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        Ok(Some(Self {
            element,
            src: object
                .get("src")
                .and_then(Value::as_str)
                .map(|src| one_line(src, MAX_LINK_HREF_CHARS))
                .unwrap_or_default(),
            sources,
            current_time: time(object.get("current_time")),
            duration: time(object.get("duration")),
            paused: object
                .get("paused")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            ended: object
                .get("ended")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            ready_state: object
                .get("ready_state")
                .and_then(Value::as_u64)
                .and_then(|state| u32::try_from(state).ok())
                .unwrap_or(0),
            muted: object
                .get("muted")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            volume: object
                .get("volume")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite())
                .map(|value| value.clamp(0.0, 1.0)),
            playback_rate: object
                .get("playback_rate")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite() && *value > 0.0),
            encrypted: object
                .get("encrypted")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            tracks,
        }))
    }
}

impl PdfPosition {
    pub(crate) fn from_value(value: &Value) -> Option<Self> {
        if value.is_null() {
            return None;
        }
        let object = value.as_object()?;
        let page = object
            .get("page")
            .and_then(Value::as_u64)
            .and_then(|page| u32::try_from(page).ok())
            .filter(|page| *page > 0)?;
        let pages = object
            .get("pages")
            .and_then(Value::as_u64)
            .and_then(|pages| u32::try_from(pages).ok())
            .filter(|pages| *pages >= page);
        Some(Self { page, pages })
    }
}

fn viewport(value: &Value) -> Viewport {
    let number = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .unwrap_or(0.0)
    };
    Viewport {
        width: number("width"),
        height: number("height"),
        scroll_x: number("scroll_x"),
        scroll_y: number("scroll_y"),
    }
}

fn link(value: &Value) -> Option<PageLink> {
    let object = value.as_object()?;
    let text = one_line(object.get("text")?.as_str()?, MAX_LINK_TEXT_CHARS);
    let href = one_line(object.get("href")?.as_str()?, MAX_LINK_HREF_CHARS);
    if text.trim().is_empty()
        || href.is_empty()
        || href.to_ascii_lowercase().starts_with("javascript:")
    {
        return None;
    }
    Some(PageLink { text, href })
}

fn text(value: Option<&Value>, max: usize) -> String {
    value
        .and_then(Value::as_str)
        .map(|text| one_line(text, max))
        .unwrap_or_default()
}

fn time(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value >= 0.0)
}

fn clip(value: &str, max: usize) -> String {
    let mut text: String = value.chars().take(max).collect();
    if value.chars().count() > max {
        text.push('…');
    }
    text
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_page_snapshot_is_bounded_and_keeps_its_fields() {
        let snapshot = PageSnapshot::from_value(&json!({
            "url": "https://example.com/a",
            "title": "A\nPage",
            "selection": "  picked  ",
            "scroll_pct": 4.2,
            "viewport": {"width": 800, "height": 600, "scroll_x": 0, "scroll_y": 90},
            "text": "body",
            "viewport_text": "body",
            "text_chars": 4,
            "truncated": false,
            "links": [
                {"text": "link", "href": "https://example.com/b"},
                {"text": "", "href": "https://example.com/empty"},
                {"text": "x", "href": "javascript:alert(1)"}
            ]
        }))
        .unwrap();
        assert_eq!(snapshot.url, "https://example.com/a");
        assert_eq!(snapshot.title, "A Page");
        assert_eq!(snapshot.selection.as_deref(), Some("  picked  "));
        assert_eq!(snapshot.scroll_pct, 1.0);
        assert_eq!(snapshot.viewport.scroll_y, 90.0);
        assert_eq!(snapshot.viewport_text, "body");
        assert_eq!(snapshot.links.len(), 1);
    }

    #[test]
    fn a_page_without_a_url_is_an_error() {
        assert!(PageSnapshot::from_value(&json!({"title": "nothing"})).is_err());
    }

    #[test]
    fn long_page_text_is_clipped_and_flagged() {
        let text = "a".repeat(MAX_PAGE_TEXT_CHARS + 5);
        let snapshot = PageSnapshot::from_value(&json!({
            "url": "https://example.com",
            "text": text,
            "truncated": false
        }))
        .unwrap();
        assert_eq!(snapshot.text.chars().count(), MAX_PAGE_TEXT_CHARS + 1);
        assert!(snapshot.text.ends_with('…'));
        assert_eq!(snapshot.text_chars, MAX_PAGE_TEXT_CHARS + 5);
        assert!(snapshot.truncated);
    }

    #[test]
    fn the_media_expression_matches_tracks_by_identity() {
        let expression = media_expression();
        assert!(expression.contains("candidate.track === t"), "{expression}");
        assert!(!expression.contains("trackElements[i]"), "{expression}");
    }

    #[test]
    fn media_state_parses_video_and_absent_media() {
        assert_eq!(MediaState::from_value(&Value::Null).unwrap(), None);
        let state = MediaState::from_value(&json!({
            "element": "video",
            "src": "https://example.com/v.mp4",
            "sources": ["https://example.com/v.mp4", ""],
            "current_time": 12.5,
            "duration": 90,
            "paused": true,
            "ended": false,
            "ready_state": 4,
            "muted": true,
            "volume": 2.0,
            "playback_rate": 1.25,
            "encrypted": true,
            "tracks": [
                {"kind": "captions", "label": "English", "language": "en", "mode": "showing",
                 "src": "https://example.com/v.en.vtt"}
            ]
        }))
        .unwrap()
        .unwrap();
        assert_eq!(state.element, MediaElement::Video);
        assert_eq!(state.current_time, Some(12.5));
        assert_eq!(state.volume, Some(1.0));
        assert_eq!(state.sources.len(), 1);
        assert_eq!(state.tracks[0].mode, "showing");
        assert_eq!(state.tracks[0].src, "https://example.com/v.en.vtt");
        assert!(state.encrypted);
    }

    #[test]
    fn a_track_without_a_source_and_media_without_eme_parse_as_absent() {
        let state = MediaState::from_value(&json!({
            "element": "video",
            "tracks": [
                {"kind": "captions", "label": "Added", "language": "", "mode": "hidden"}
            ]
        }))
        .unwrap()
        .unwrap();
        assert_eq!(state.tracks[0].src, "");
        assert!(!state.encrypted);
    }

    #[test]
    fn invalid_media_times_are_absent() {
        let state = MediaState::from_value(&json!({
            "element": "audio",
            "current_time": -1,
            "duration": 0,
            "volume": 0.5,
            "playback_rate": 0
        }))
        .unwrap()
        .unwrap();
        assert_eq!(state.current_time, None);
        assert_eq!(state.duration, Some(0.0));
        assert_eq!(state.playback_rate, None);
    }

    #[test]
    fn a_pdf_position_needs_a_page_and_keeps_a_consistent_total() {
        assert_eq!(PdfPosition::from_value(&Value::Null), None);
        assert_eq!(
            PdfPosition::from_value(&json!({"page": 4, "pages": 12})),
            Some(PdfPosition {
                page: 4,
                pages: Some(12)
            })
        );
        assert_eq!(
            PdfPosition::from_value(&json!({"page": 4, "pages": 2})),
            Some(PdfPosition {
                page: 4,
                pages: None
            })
        );
        assert_eq!(
            PdfPosition::from_value(&json!({"page": 0, "pages": 2})),
            None
        );
    }
}
