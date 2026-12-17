//! Probe IPC contract (RFC #198, issue #192): the strict message schema spoken over the
//! loopback TCP link between `AmbientRT` and the `sub-system: Probe` — a 4-byte big-endian
//! length followed by one JSON-encoded message (`server::read_frame` / `write_frame`).
//! Field names are fixed here once so the two processes can never drift apart
//! (e.g. `video_enabled: bool` vs `enabled_video: 1`).

use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::{Budget, ContextBundle, Issue, MediaId};

/// The wire schema version; bump on any breaking field change.
///
/// 2 removed `ProbeMessage::Presence`, which was defined but never produced or consumed
/// (#408). A peer that still sends it now fails to parse, so the version moves with it; the
/// migration is the removal itself, since no build ever emitted the message.
///
/// 3 removed `PrivacyPolicy.denied_apps` (#417). The struct keeps `serde(default)` without
/// `deny_unknown_fields`, so without the bump an older peer's deny list would be silently
/// ignored instead of failing the handshake; the app policy is now the allowlist, carried as
/// `CapturePolicySnapshot.allow`.
pub const PROTOCOL_VERSION: u32 = 3;

/// Correlates every request/response pair on the link.
pub type RequestId = String;

/// Groups observations belonging to one Probe capture conversation.
pub type ProbeSessionId = String;

/// Deduplicates observations: the Connector drops a second delivery of the same id.
pub type ObservationId = String;

/// Every message on the Probe link, so the envelope itself is schema-checked too.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ProbeMessage {
    GetCapabilities(GetCapabilitiesRequest),
    Capabilities(Capabilities),
    Observe(ObserveRequest),
    ObserveResponse(ObserveResponse),
    Subscribe(SubscribeRequest),
    Observation(ObservationEvent),
    Cancel(CancelRequest),
    Cancelled(Cancelled),
    Heartbeat(Heartbeat),
    FetchMedia(FetchMediaRequest),
    MediaChunk(MediaChunk),
    /// Freeze the sensors for one look. Carries the per-launch bearer and the policy the Probe
    /// must apply before reading any pixel or body text.
    Freeze(FreezeRequest),
    /// The frozen look; metadata only (an [`ImagePart`] holds a `MediaRef`), bytes via
    /// `FetchMedia`.
    Frozen(Box<FreezeResponse>),
}

/// The wire form of the driver's default-deny capture policy (ADR-0003 #177, ADR-0010): only
/// the named stable ids may be captured; an empty list denies everything, Tweakie always.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapturePolicySnapshot {
    /// Stable ids (bundle ids / executable paths) allowed to appear.
    #[serde(default)]
    pub allow: Vec<String>,
    /// The caller's policy revision. The Probe refuses a freeze built on a stale revision.
    #[serde(default)]
    pub revision: u64,
    /// Honour Secure Input, lock and the user's pause. Default true.
    #[serde(default = "default_true")]
    pub respect_pause: bool,
}

impl Default for CapturePolicySnapshot {
    fn default() -> Self {
        Self {
            allow: Vec::new(),
            revision: 0,
            respect_pause: true,
        }
    }
}

/// One freeze. Only the sensors are frozen here; the body read runs beside it (spec §3.0).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FreezeRequest {
    pub request_id: RequestId,
    /// The per-launch bearer; never logged. Empty means the caller sent no token.
    #[serde(default)]
    pub token: String,
    /// Serde-defaulted so a frame that omits it still reaches the guard and is refused with an
    /// issue, instead of failing to parse and closing the connection. The default grants no app.
    #[serde(default)]
    pub policy: CapturePolicySnapshot,
    /// Take the screenshot now. False is a deferred capture (#605): sensors and the display under
    /// the cursor are read, no pixels are taken; default true for older senders.
    #[serde(default = "default_true")]
    pub screenshot: bool,
}

/// The frozen look and why parts of it are missing. `screen` is present when a fallback image
/// was taken, so the caller can map the payload's fractional cursor without fetching bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FreezeResponse {
    pub request_id: RequestId,
    pub payload: crate::ContextPayload,
    #[serde(default)]
    pub screen: Option<ScreenMeta>,
    #[serde(default)]
    pub issues: Vec<Issue>,
    /// The process and window the frozen focus was sampled from (#418). Transport metadata,
    /// never part of the model-bound payload: it lets the caller bind a later reader read to the
    /// same window after Tweakie's own panel becomes frontmost.
    #[serde(default)]
    pub live: Option<LiveTarget>,
    /// The display a deferred capture recorded for a later submit-time screenshot (#605).
    #[serde(default)]
    pub screenshot_display: Option<u64>,
}

/// The platform ids of the target a freeze sampled, as plain wire data (#418).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveTarget {
    /// Stable app id when the capture kept one (bundle id or executable path).
    pub app_id: Option<String>,
    pub pid: u32,
    /// The focused top-level window, where the platform names one for that pid.
    pub window: Option<u64>,
    /// The process creation stamp sampled with the handle; `None` where the platform has none.
    pub process_started_at: Option<u64>,
}

/// Geometry of the display the fallback image was taken from, in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ScreenMeta {
    pub display: u64,
    pub width: u32,
    pub height: u32,
}

/// A request for one byte range of an ephemeral media item the Probe holds. The server clamps
/// `max_bytes` to the chunk size it advertised; a media id is producer-relative, so only a peer
/// that received the ref should ask for it. `token` is the per-launch bearer token.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FetchMediaRequest {
    pub request_id: RequestId,
    pub media_id: MediaId,
    pub offset: u64,
    pub max_bytes: u32,
    /// Never logged; an empty value means the caller sent no token.
    #[serde(default)]
    pub token: String,
}

/// One range of an ephemeral item. Bytes travel base64-encoded inside the JSON frame; an unknown,
/// expired or refused item carries an `Issue` and no bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaChunk {
    pub request_id: RequestId,
    pub media_id: MediaId,
    pub offset: u64,
    #[serde(with = "base64_bytes")]
    pub bytes: Vec<u8>,
    /// The item's full length, so the caller can size the reassembly and detect truncation.
    pub total_len: u64,
    pub eof: bool,
    #[serde(default)]
    pub issues: Vec<Issue>,
}

mod base64_bytes {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        STANDARD.decode(text).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GetCapabilitiesRequest {
    pub request_id: RequestId,
    pub protocol_version: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Capabilities {
    pub request_id: RequestId,
    pub protocol_version: u32,
    pub captures: Vec<CaptureKind>,
    /// Hard ceilings the Probe enforces regardless of what a request asks for.
    pub max_video_duration_secs: u32,
    pub max_screenshot_age_mins: u32,
    /// Whether this Probe serves `FetchMedia`; serde-defaulted off so an older peer never gets
    /// fetch traffic.
    #[serde(default)]
    pub media_fetch: bool,
    /// The largest raw chunk a `MediaChunk` may carry, zero when `media_fetch` is off.
    #[serde(default)]
    pub max_media_chunk_bytes: u32,
    /// Whether this Probe accepts `Freeze`. Serde-defaulted off, so a client that has not seen
    /// the flag — including one talking to a Probe older than the message — never sends one and
    /// never meets the frame parser's unknown-type close.
    #[serde(default)]
    pub freeze: bool,
    pub issues: Vec<Issue>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CaptureKind {
    Screenshot,
    CursorRegion,
    UiTree,
    BrowserUrl,
    Selection,
    Audio,
    Video,
}

/// Why the Probe was asked to look. The same trigger vocabulary is reused by the `Rules (Data)`
/// activation tables (`rules::RuleSet`), so a rule and an observation always mean the same thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProbeTrigger {
    /// Movement only: mechanical response, no capture.
    MouseMove,
    /// Movement only: mechanical response, no capture.
    WindowMove,
    /// Typing began somewhere: session/animation-level response only.
    TypingStart,
    /// The selection held still for the rule's stable window: strong trigger.
    SelectionStable,
    /// The user paused, seeked or looped a video: strong trigger.
    VideoPauseOrSeek,
    /// An error dialog appeared: strong trigger.
    ErrorDialog,
    /// The global hotkey: an explicit ask, always captured.
    Hotkey,
    /// A direct call, e.g. the ask panel or a use case.
    Explicit,
}

/// What an `Observe`/`Subscribe` may collect; the Probe enforces it per item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PrivacyPolicy {
    /// Honour `capture_pause` (Secure Input, lock) by dropping everything.
    #[serde(default = "default_true")]
    pub respect_pause: bool,
    #[serde(default = "default_true")]
    pub include_urls: bool,
    #[serde(default = "default_true")]
    pub include_selection: bool,
    #[serde(default = "default_true")]
    pub include_screenshots: bool,
}

impl Default for PrivacyPolicy {
    fn default() -> Self {
        Self {
            respect_pause: true,
            include_urls: true,
            include_selection: true,
            include_screenshots: true,
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObserveRequest {
    pub request_id: RequestId,
    pub session_id: ProbeSessionId,
    pub trigger: ProbeTrigger,
    /// When the triggering user action happened, from the recorder clock.
    pub occurred_at: SystemTime,
    /// Hard deadline: the Probe drops the observation past it and reports why, instead of
    /// returning a stale result.
    pub deadline: Option<SystemTime>,
    pub budget: Budget,
    pub privacy_policy: PrivacyPolicy,
    pub video_enabled: bool,
    pub video_duration_secs: u32,
    pub screenshot_duration_mins: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObserveResponse {
    pub request_id: RequestId,
    pub session_id: ProbeSessionId,
    /// The packaged observation; `cursor` is 0 (not part of a subscription).
    pub observation: ObservationEvent,
    pub issues: Vec<Issue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubscribeRequest {
    pub request_id: RequestId,
    pub session_id: ProbeSessionId,
    /// Resume position for a reconnecting subscriber: events after this cursor are replayed.
    pub resume_cursor: Option<u64>,
    /// Empty means every trigger.
    #[serde(default)]
    pub triggers: Vec<ProbeTrigger>,
    pub privacy_policy: PrivacyPolicy,
}

/// One observation on a subscription stream. Also the payload of `ObserveResponse`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ObservationEvent {
    /// Monotonic stream position; what a subscriber passes back as `resume_cursor`.
    pub cursor: u64,
    /// Deduplication key: a redelivery of the same observation shares it.
    pub observation_id: ObservationId,
    pub session_id: ProbeSessionId,
    pub trigger: ProbeTrigger,
    pub occurred_at: SystemTime,
    pub deadline: Option<SystemTime>,
    /// Ranked, budget-fitted context; media lives behind `media` refs, never inline.
    pub bundle: ContextBundle,
    /// Where the Probe wrote the underlying pixels/clips.
    #[serde(default)]
    pub media: Vec<crate::MediaRef>,
    pub issues: Vec<Issue>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CancelRequest {
    pub request_id: RequestId,
    pub target: CancelTarget,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CancelTarget {
    /// One in-flight observation.
    Request(RequestId),
    /// Everything for one session.
    Session(ProbeSessionId),
    /// Everything.
    All,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cancelled {
    pub request_id: RequestId,
    pub cancelled: Vec<RequestId>,
}

/// Liveness: while `AmbientRT` heartbeats, the Probe keeps capturing for the session; a lease
/// that is not renewed stops the high-cost capture (video, OCR) so a dead coordinator never
/// leaves the sensor running.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Heartbeat {
    pub request_id: RequestId,
    pub session_id: ProbeSessionId,
    pub sent_at: SystemTime,
    /// Capture continues this long after the last heartbeat before pausing.
    pub lease_secs: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_observe() -> ObserveRequest {
        ObserveRequest {
            request_id: "req-1".into(),
            session_id: "sess-1".into(),
            trigger: ProbeTrigger::SelectionStable,
            occurred_at: SystemTime::UNIX_EPOCH,
            deadline: None,
            budget: Budget::default(),
            privacy_policy: PrivacyPolicy::default(),
            video_enabled: true,
            video_duration_secs: 30,
            screenshot_duration_mins: 10,
        }
    }

    #[test]
    fn every_message_round_trips_as_json() {
        let messages = vec![
            ProbeMessage::GetCapabilities(GetCapabilitiesRequest {
                request_id: "r".into(),
                protocol_version: PROTOCOL_VERSION,
            }),
            ProbeMessage::Capabilities(Capabilities {
                request_id: "r".into(),
                protocol_version: PROTOCOL_VERSION,
                captures: vec![CaptureKind::Screenshot, CaptureKind::Video],
                max_video_duration_secs: 60,
                max_screenshot_age_mins: 10,
                media_fetch: true,
                max_media_chunk_bytes: 4 * 1024 * 1024,
                freeze: true,
                issues: vec![],
            }),
            ProbeMessage::FetchMedia(FetchMediaRequest {
                request_id: "r".into(),
                media_id: "m-1".into(),
                offset: 0,
                max_bytes: 1024,
                token: "secret".into(),
            }),
            ProbeMessage::MediaChunk(MediaChunk {
                request_id: "r".into(),
                media_id: "m-1".into(),
                offset: 0,
                bytes: vec![0x00, 0xff, 0x10],
                total_len: 3,
                eof: true,
                issues: vec![],
            }),
            ProbeMessage::Observe(sample_observe()),
            ProbeMessage::ObserveResponse(ObserveResponse {
                request_id: "r".into(),
                session_id: "s".into(),
                observation: sample_event(),
                issues: vec![],
            }),
            ProbeMessage::Subscribe(SubscribeRequest {
                request_id: "r".into(),
                session_id: "s".into(),
                resume_cursor: Some(41),
                triggers: vec![ProbeTrigger::VideoPauseOrSeek],
                privacy_policy: PrivacyPolicy::default(),
            }),
            ProbeMessage::Observation(sample_event()),
            ProbeMessage::Cancel(CancelRequest {
                request_id: "r".into(),
                target: CancelTarget::Session("s".into()),
            }),
            ProbeMessage::Cancelled(Cancelled {
                request_id: "r".into(),
                cancelled: vec!["a".into()],
            }),
            ProbeMessage::Heartbeat(Heartbeat {
                request_id: "r".into(),
                session_id: "s".into(),
                sent_at: SystemTime::UNIX_EPOCH,
                lease_secs: 5,
            }),
            ProbeMessage::Freeze(FreezeRequest {
                request_id: "r".into(),
                token: "secret".into(),
                policy: CapturePolicySnapshot {
                    allow: vec!["msedge".into()],
                    revision: 7,
                    respect_pause: true,
                },
                screenshot: true,
            }),
            ProbeMessage::Frozen(Box::new(FreezeResponse {
                request_id: "r".into(),
                payload: crate::ContextPayload::default(),
                screen: Some(ScreenMeta {
                    display: 3,
                    width: 1_512,
                    height: 982,
                }),
                issues: vec![],
                live: None,
                screenshot_display: None,
            })),
        ];
        for message in messages {
            let json = serde_json::to_string(&message).unwrap();
            let back: ProbeMessage = serde_json::from_str(&json).unwrap();
            assert_eq!(message, back);
        }
    }

    /// #408: `Presence` was defined but never produced, so it was removed with the version bump.
    /// A peer still sending the old tag must be rejected rather than silently ignored.
    #[test]
    fn the_removed_presence_message_is_no_longer_on_the_wire() {
        for json in [
            r#"{"type":"presence"}"#,
            r#"{"type":"presence","at":0,"idle_ms":0,"paused":false}"#,
        ] {
            assert!(
                serde_json::from_str::<ProbeMessage>(json).is_err(),
                "{json} must not parse"
            );
        }
    }

    #[test]
    fn field_names_are_fixed_on_the_wire() {
        let json = serde_json::to_string(&sample_observe()).unwrap();
        for field in [
            "request_id",
            "session_id",
            "trigger",
            "occurred_at",
            "deadline",
            "budget",
            "privacy_policy",
            "video_enabled",
            "video_duration_secs",
            "screenshot_duration_mins",
        ] {
            assert!(
                json.contains(&format!("\"{field}\"")),
                "missing {field} in {json}"
            );
        }
        assert!(json.contains("\"video_enabled\":true"));
    }

    #[test]
    fn an_older_capabilities_payload_defaults_media_fetch_and_freeze_off() {
        let json = r#"{"request_id":"r","protocol_version":1,"captures":[],
            "max_video_duration_secs":60,"max_screenshot_age_mins":10,"issues":[]}"#;
        let capabilities: Capabilities = serde_json::from_str(json).unwrap();
        assert!(!capabilities.media_fetch);
        assert_eq!(capabilities.max_media_chunk_bytes, 0);
        assert!(!capabilities.freeze);
    }

    #[test]
    fn media_chunk_bytes_are_base64_on_the_wire() {
        let chunk = MediaChunk {
            request_id: "r".into(),
            media_id: "m-1".into(),
            offset: 0,
            bytes: vec![0x00, 0xff, 0x10],
            total_len: 3,
            eof: true,
            issues: vec![],
        };
        let json = serde_json::to_string(&chunk).unwrap();
        assert!(json.contains(r#""bytes":"AP8Q""#), "{json}");
        let back: MediaChunk = serde_json::from_str(&json).unwrap();
        assert_eq!(back, chunk);
    }

    #[test]
    fn freeze_wire_names_and_defaults_are_fixed() {
        let request = ProbeMessage::Freeze(FreezeRequest {
            request_id: "r".into(),
            token: "secret".into(),
            policy: CapturePolicySnapshot {
                allow: vec!["msedge".into()],
                revision: 7,
                respect_pause: true,
            },
            screenshot: true,
        });
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains(r#""type":"freeze""#), "{json}");
        for field in [
            "request_id",
            "token",
            "policy",
            "allow",
            "revision",
            "respect_pause",
        ] {
            assert!(
                json.contains(&format!("\"{field}\"")),
                "missing {field} in {json}"
            );
        }

        // A frame that omits the token and the whole policy still parses: it sends no credential
        // and grants no app, so the daemon's guard refuses it instead of the parser dropping the
        // connection. The pause flag stays on.
        let lenient: FreezeRequest = serde_json::from_str(r#"{"request_id":"r"}"#).unwrap();
        assert!(lenient.token.is_empty());
        assert_eq!(lenient.policy, CapturePolicySnapshot::default());
        assert!(lenient.policy.allow.is_empty());
        assert_eq!(lenient.policy.revision, 0);
        assert!(lenient.policy.respect_pause);
        // An older sender that never heard of the deferred capture still gets the screenshot.
        assert!(lenient.screenshot);
        let deferred: FreezeRequest =
            serde_json::from_str(r#"{"request_id":"r","screenshot":false}"#).unwrap();
        assert!(!deferred.screenshot);
        // A partial policy object keeps the same defaults per field.
        let partial: FreezeRequest =
            serde_json::from_str(r#"{"request_id":"r","policy":{"allow":["msedge"]}}"#).unwrap();
        assert_eq!(partial.policy.allow, ["msedge"]);
        assert_eq!(partial.policy.revision, 0);
        assert!(partial.policy.respect_pause);
    }

    #[test]
    fn a_fetch_request_without_a_token_defaults_it_empty() {
        let json = r#"{"type":"fetch-media","request_id":"r","media_id":"m-1",
            "offset":0,"max_bytes":1024}"#;
        let request: ProbeMessage = serde_json::from_str(json).unwrap();
        let ProbeMessage::FetchMedia(request) = request else {
            panic!("a fetch request was expected");
        };
        assert!(request.token.is_empty());
    }

    #[test]
    fn a_deadline_is_optional_and_serializes() {
        let mut observe = sample_observe();
        observe.deadline = Some(SystemTime::UNIX_EPOCH);
        let back: ObserveRequest =
            serde_json::from_str(&serde_json::to_string(&observe).unwrap()).unwrap();
        assert_eq!(back.deadline, Some(SystemTime::UNIX_EPOCH));
    }

    fn sample_event() -> ObservationEvent {
        ObservationEvent {
            cursor: 42,
            observation_id: "obs-1".into(),
            session_id: "sess-1".into(),
            trigger: ProbeTrigger::ErrorDialog,
            occurred_at: SystemTime::UNIX_EPOCH,
            deadline: None,
            bundle: ContextBundle::default(),
            media: vec![],
            issues: vec![],
        }
    }
}
