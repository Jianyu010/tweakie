//! Probe IPC contract (RFC #198, issue #192): the strict message schema spoken over the
//! loopback `TCP (protobuf + gRPC)` link between `AmbientRT` and the `sub-system: Probe`.
//! Field names are fixed here once so the two processes can never drift apart
//! (e.g. `video_enabled: bool` vs `enabled_video: 1`).

use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::{Budget, ContextBundle, Issue};

/// The wire schema version; bump on any breaking field change.
pub const PROTOCOL_VERSION: u32 = 1;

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
    /// Apps whose windows and text are never captured (the Recorder deny list).
    #[serde(default)]
    pub denied_apps: Vec<String>,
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
            denied_apps: Vec::new(),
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
        ];
        for message in messages {
            let json = serde_json::to_string(&message).unwrap();
            let back: ProbeMessage = serde_json::from_str(&json).unwrap();
            assert_eq!(message, back);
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
