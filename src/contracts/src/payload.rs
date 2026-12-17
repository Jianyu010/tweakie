//! The context payload (#297, spec §2): one set of fields for the user's ask and the cat's
//! proactive look. Plain serde data only; the Probe assembles it and `model-call` renders it.
//!
//! The payload is deliberately narrower than [`ContextPacket`](crate::ContextPacket): it carries
//! no screenshot bytes (an [`ImagePart`] holds a [`MediaRef`]; pixels travel over `FetchMedia`),
//! and the reader body is already sliced by the registry (spec §2.7③). Every field crosses to
//! another component, and the type stays deserializable for the out-of-process Probe (S7).

use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::attention::{AttentionEvent, AttentionTail};
use crate::evidence::ImageRegion;
use crate::media::MediaRef;

/// Everything Tweakie knows about one look: the ask or the proactive look takes the same shape.
/// Mode two is a narrow projection of it (`image` and `tail` are always `None`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextPayload {
    pub sensors: SensorsPart,
    pub recorder: RecorderPart,
    #[serde(default)]
    pub reader: Option<ReaderPart>,
    #[serde(default)]
    pub image: Option<ImagePart>,
    /// **This ask's return tail** (spec §2, #406): where the user went right after submitting,
    /// events only — a return tail never sends its frames (#385). It cannot exist when the
    /// payload is assembled, because that happens before the user submits; the session attaches
    /// it once the tail settles. The **previous turn's post tail** is [`RecorderPart::tail`],
    /// never this field.
    #[serde(default)]
    pub tail: Option<AttentionTail>,
}

/// Focus state, without the screenshot it used to carry (spec §2.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SensorsPart {
    pub captured_at: SystemTime,
    pub app_name: Option<String>,
    /// Bundle id on macOS, AppUserModelID or executable path on Windows.
    pub app_id: Option<String>,
    pub window_title: Option<String>,
    pub document_path: Option<String>,
    pub url: Option<String>,
    /// At most [`ContextPacket::MAX_SELECTED_TEXT`](crate::ContextPacket::MAX_SELECTED_TEXT)
    /// estimated tokens (8,000 Latin characters) when the payload is assembled.
    pub selected_text: Option<String>,
    /// Cursor position as fractions (0..=1) of the image, origin top-left. Meaningful only when
    /// an image travels with this payload.
    pub cursor: Option<(f64, f64)>,
    /// Milliseconds since the last keyboard or mouse input (`OsDriver::idle_time`, #301).
    pub idle_ms: u64,
    /// Why parts of the context are missing (permissions off, capture errors). Shown to the user.
    #[serde(default)]
    pub capture_issues: Vec<String>,
}

impl Default for SensorsPart {
    fn default() -> Self {
        Self {
            captured_at: SystemTime::now(),
            app_name: None,
            app_id: None,
            window_title: None,
            document_path: None,
            url: None,
            selected_text: None,
            cursor: None,
            idle_ms: 0,
            capture_issues: Vec::new(),
        }
    }
}

/// What the Recorder contributes: events, the text ring, and the previous turn's tail. The frame
/// track is not here; the text ring replaces it (ADR-0010).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RecorderPart {
    #[serde(default)]
    pub events: Vec<AttentionEvent>,
    #[serde(default)]
    pub spans: Vec<TextSpan>,
    /// **The post tail from the previous turn** (spec §2, #406): the first window the user went
    /// back to after the previous question's grace, with its events. It is fixed when the look is
    /// captured, and its frames are stripped before the payload leaves the assembler (the payload
    /// is metadata-only). This ask's own return tail is [`ContextPayload::tail`], never this
    /// field.
    #[serde(default)]
    pub tail: Option<AttentionTail>,
}

/// One entry of the in-memory text ring: what the page said, not what it looked like.
///
/// The body is stored in clear because the model needs it ("what did the previous page say?");
/// privacy is memory-only plus the five clearing rules (spec §2.2), not hashing. `hash` only
/// deduplicates a target whose body did not change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextSpan {
    pub at: SystemTime,
    pub target: TargetKey,
    /// At most `text-span-tokens` (default 400 estimated tokens).
    pub text: String,
    /// Total characters in the source document, for "there is more here".
    pub total_chars: usize,
    pub anchor: BodyAnchor,
    pub hash: u64,
}

/// What a text span is about: the app plus a web host or a document path. Both location fields
/// are optional because a reader may know only one of them. `app_name` is the app's display
/// name for a model-facing label; `app_id` stays the identity key (on Windows it is the
/// executable path, which is not a useful label).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetKey {
    pub app_id: Option<String>,
    /// The app's display name as the driver reported it, when known. Absent in older payloads
    /// and when the platform gives no name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    pub host: Option<String>,
    pub document: Option<String>,
}

/// The reader's report, sliced to what the payload will send (spec §2.3).
///
/// `tool`, `position`, `attention` and `freshness` stay because the three-source status line
/// shows them; dropping them makes "why did the model answer that?" impossible to answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReaderPart {
    /// The reader's manifest name (`webpage_reader`, `pdf_reader`, `screen_text_reader`, …).
    pub tool: String,
    /// `(kind, value)` of the locator: a path, a URL or a display name.
    pub locator: (String, String),
    /// The reader's own position keys (`viewport_scroll_pct`, `page`, `line`, `*_anchor_s`, …).
    #[serde(default)]
    pub position: Vec<(String, String)>,
    /// Attention anchors; today only `selection`.
    #[serde(default)]
    pub attention: Vec<(String, String)>,
    pub freshness: Freshness,
    /// At most `body-tokens` (default 400 for a look, 3 000 for a dialogue turn); already sliced.
    pub body: String,
    /// Total characters in the source, carried from `content_total_chars`; never re-derived.
    pub total_chars: usize,
    pub truncated: bool,
    /// The anchor the slice actually used, after the fallback in spec §2.4.
    pub anchor: BodyAnchor,
}

/// Which part of a reader's content the body was sliced around (spec §2.4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BodyAnchor {
    /// `attention.selection` was non-empty.
    Selection,
    /// `position.viewport_scroll_pct`.
    Viewport { scroll_pct: f64 },
    /// `position.page`.
    Page { page: u32 },
    /// `position.line`.
    Line { line: u64 },
    /// `position.*_anchor_s`; the video/audio window is already centred on the time.
    Timecode { anchor_s: f64 },
    /// The end of the content, where a chat, log or editor keeps its newest text. Used by
    /// `screen-text`, whose reading order runs top to bottom.
    Tail,
    /// None of the above, or the anchor was missing: the front of the content.
    #[default]
    Head,
}

/// The one image an ask may carry, extracted from `sensors` (spec §2.5).
///
/// No field may hold pixels: `media` is a [`MediaRef`] and the bytes travel over `FetchMedia`
/// (ADR-0008). The acceptance for this shape is "no byte container + a serde sample under 1 KB",
/// not `size_of`, which is constant for a `Vec` no matter how many bytes it holds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImagePart {
    pub media: MediaRef,
    /// Real pixel dimensions as recorded by the producer; the assembler prices from these.
    pub width: u32,
    pub height: u32,
    /// The display it was captured from, as the driver numbers them.
    pub display: u64,
    pub region: ImageRegion,
    /// Cursor position as fractions of the image, when the capture recorded it.
    pub cursor: Option<(f64, f64)>,
    pub reason: ImageReason,
    pub consent: ImageConsent,
}

/// Why this look carries an image (frozen to five values, spec §2.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImageReason {
    /// The body is empty or below `text-floor-tokens`.
    TextTooShort,
    /// Readers failed or degraded; the issues stay in the payload.
    ReaderFailed,
    /// A visual app (fullscreen or SMTC playback). The user-editable app class was removed in
    /// #417; this value stays in the frozen enum but no longer comes from a class list.
    VisualApp,
    /// The user asked for an image in the dialogue.
    UserAsked,
    /// The user referred to a figure that scrolled by.
    Referent,
}

/// The user's image consent for this look (spec §2.5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImageConsent {
    /// Never send an image with a request. The shared pre-UI capture may still take an in-memory
    /// snapshot until it can be gated on this value; capture gating is a separate change.
    Never,
    /// Send the current screen only when the text body is absent, empty, below the text floor,
    /// or the app is classified Visual.
    #[default]
    Fallback,
    /// Send the current screen whenever the target model accepts images.
    Always,
}

/// Whether a reader read the live source or a saved copy (spec §2.3). Mirrors the vocabulary in
/// `protocols`, but lives in `contracts` because the payload crosses the boundary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Freshness {
    Live,
    Saved,
    Stale,
    #[default]
    Unknown,
}

/// The longest draft the tray keeps, in characters. A draft is glance-sized text the user may
/// want after the moment passed; it is not a document.
pub const MAX_DRAFT_CHARS: usize = 600;

/// The longest cat commentary that may sit beside a draft card.
pub const MAX_DRAFT_COMMENTARY_CHARS: usize = 200;

/// The longest optional draft field (subject, recipient, context or source).
pub const MAX_DRAFT_FIELD_CHARS: usize = 120;

/// A structured draft for the tray: the text the user may reuse, never prose the UI has to
/// search for a body in. The body is what a copy writes; the other fields name what it answers
/// and how it should be used.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftPayload {
    /// The reusable text. Empty means there is no draft.
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub subject: String,
    #[serde(default)]
    pub recipient: String,
    #[serde(default)]
    pub context: String,
    /// What the draft answers: a message, a page or a selected line.
    #[serde(default)]
    pub source: String,
    /// The cat's own note about the draft, shown above the body and never copied with it.
    #[serde(default)]
    pub commentary: String,
}

impl DraftPayload {
    pub fn is_empty(&self) -> bool {
        self.body.trim().is_empty()
    }
}

/// The proactive judge's answer (`inference::judge`, #297 §4.3). It is a cross-crate value:
/// `ambient-rt` reads it and the UI shows `line`, so it lives in `contracts` (D4).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    /// False is the normal outcome; the judge exists to decide when to stay silent.
    pub speak: bool,
    /// One line for the user, at most 30 characters.
    pub line: String,
    /// Why it spoke or stayed silent; for logs and threshold tuning, never shown in the UI.
    pub why: String,
    /// A structured draft for the tray, never a bubble. Empty when there is nothing to keep. A
    /// verdict that both speaks and offers a draft is a bubble: one look, one delivery.
    #[serde(default)]
    pub draft: DraftPayload,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::media::{MediaKind, MediaLocation, MediaRef, TtlPolicy};

    use super::*;

    fn media_ref() -> MediaRef {
        MediaRef {
            id: "media-1".into(),
            kind: MediaKind::Screenshot,
            location: MediaLocation::Memory,
            ttl: Some(TtlPolicy {
                created_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
                duration: Duration::from_secs(30),
            }),
            size_bytes: 24_000,
            created_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1),
            issues: Vec::new(),
        }
    }

    fn image_part() -> ImagePart {
        ImagePart {
            media: media_ref(),
            width: 1512,
            height: 982,
            display: 7,
            region: ImageRegion::Rect {
                x: 0.1,
                y: 0.2,
                w: 0.4,
                h: 0.3,
            },
            cursor: Some((0.3, 0.4)),
            reason: ImageReason::TextTooShort,
            consent: ImageConsent::Fallback,
        }
    }

    #[test]
    fn context_payload_round_trips() {
        let payload = ContextPayload {
            sensors: SensorsPart {
                captured_at: SystemTime::UNIX_EPOCH + Duration::from_secs(10),
                app_name: Some("Edge".into()),
                app_id: Some("msedge".into()),
                window_title: Some("Example".into()),
                document_path: None,
                url: Some("https://example.com/a".into()),
                selected_text: Some("selected".into()),
                cursor: Some((0.25, 0.75)),
                idle_ms: 1_500,
                capture_issues: vec!["accessibility off".into()],
            },
            recorder: RecorderPart {
                events: Vec::new(),
                spans: vec![TextSpan {
                    at: SystemTime::UNIX_EPOCH + Duration::from_secs(9),
                    target: TargetKey {
                        app_id: Some("msedge".into()),
                        app_name: Some("Microsoft Edge".into()),
                        host: Some("example.com".into()),
                        document: None,
                    },
                    text: "the previous page said this".into(),
                    total_chars: 3_200,
                    anchor: BodyAnchor::Viewport { scroll_pct: 0.4 },
                    hash: 42,
                }],
                tail: None,
            },
            reader: Some(ReaderPart {
                tool: "webpage_reader".into(),
                locator: ("url".into(), "https://example.com/a".into()),
                position: vec![("viewport_scroll_pct".into(), "0.4".into())],
                attention: vec![("selection".into(), "selected".into())],
                freshness: Freshness::Live,
                body: "body text".into(),
                total_chars: 3_200,
                truncated: true,
                anchor: BodyAnchor::Selection,
            }),
            image: Some(image_part()),
            tail: None,
        };

        let json = serde_json::to_string(&payload).unwrap();
        let back: ContextPayload = serde_json::from_str(&json).unwrap();
        assert_eq!(back, payload);
    }

    /// #406: the two tail fields are independently owned. The recorder carries the previous
    /// turn's post tail; the top-level field carries this ask's return tail. A round trip must
    /// keep them distinct, so neither can silently stand in for the other.
    #[test]
    fn the_payload_keeps_the_post_tail_and_the_return_tail_distinct() {
        use crate::attention::TailKind;

        let post = AttentionTail {
            kind: TailKind::Post,
            left_at: SystemTime::UNIX_EPOCH + Duration::from_secs(4),
            returned_to: None,
            frames: Vec::new(),
            events: Vec::new(),
            issues: Vec::new(),
        };
        let returned = AttentionTail {
            kind: TailKind::Return,
            left_at: SystemTime::UNIX_EPOCH + Duration::from_secs(8),
            ..post.clone()
        };
        let payload = ContextPayload {
            recorder: RecorderPart {
                tail: Some(post.clone()),
                ..RecorderPart::default()
            },
            tail: Some(returned.clone()),
            ..ContextPayload::default()
        };

        let json = serde_json::to_string(&payload).unwrap();
        let back: ContextPayload = serde_json::from_str(&json).unwrap();
        assert_eq!(back.recorder.tail, Some(post));
        assert_eq!(back.tail, Some(returned));
    }

    #[test]
    fn image_part_has_no_inline_bytes_and_stays_small() {
        let json = serde_json::to_string(&image_part()).unwrap();
        assert!(
            json.len() < 1_024,
            "an ImagePart sample must stay under 1 KB, got {}",
            json.len()
        );
        // No field may carry pixels: `media` is a reference, and the JSON has no byte array.
        assert!(!json.contains("jpeg"));
        assert!(!json.contains("base64"));
    }

    #[test]
    fn missing_body_anchor_falls_back_to_head() {
        assert_eq!(BodyAnchor::default(), BodyAnchor::Head);
        assert_eq!(Freshness::default(), Freshness::Unknown);
        assert_eq!(ImageConsent::default(), ImageConsent::Fallback);
    }

    #[test]
    fn a_target_without_an_app_name_still_deserializes() {
        let target: TargetKey =
            serde_json::from_str(r#"{"app_id":"msedge","host":"example.com","document":null}"#)
                .unwrap();
        assert_eq!(target.app_id.as_deref(), Some("msedge"));
        assert_eq!(target.app_name, None);
        assert_eq!(target.host.as_deref(), Some("example.com"));
    }

    #[test]
    fn payload_default_has_an_empty_sensor_snapshot() {
        let payload = ContextPayload::default();
        assert!(payload.sensors.captured_at > SystemTime::UNIX_EPOCH);
        assert!(payload.sensors.capture_issues.is_empty());
        assert!(payload.reader.is_none());
        assert!(payload.image.is_none());
        assert!(payload.tail.is_none());
    }
}
