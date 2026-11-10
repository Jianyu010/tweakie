//! Context extraction (#194): packages what the recorder saw into the observation payload —
//! a `ContextBundle` plus the `MediaRef`s the pixels live behind, never inline (Invariant 4).
//! Media crosses the boundary through the injected [`MediaPort`]; this crate never names a
//! concrete media store (#193 lands behind the port).

use std::time::{Duration, SystemTime};

use contracts::{
    AttentionClip, AttentionEventKind, Budget, CaptureMethod, Confidence, ContextBundle, Evidence,
    EvidenceContent, EvidenceHandle, Issue, MediaKind, MediaRef, ObserveRequest, Provenance,
    Redaction, RedactionStatus, Tier, Trust,
};

use crate::connector::{HighCost, MAX_SCREENSHOT_AGE_MINS};
use crate::ports::MediaPort;

/// The packaged observation payload: the ranked context, the media handles, and every note.
#[derive(Debug, Clone, PartialEq)]
pub struct Extraction {
    pub bundle: ContextBundle,
    pub media: Vec<MediaRef>,
    pub issues: Vec<Issue>,
}

/// Package one observation. `high_cost` is the Connector's lease verdict for the session: a
/// dead lease pauses video capture instead of running the sensor for a gone coordinator.
pub fn extract(
    request: &ObserveRequest,
    clip: &AttentionClip,
    media: &dyn MediaPort,
    high_cost: HighCost,
    now: SystemTime,
) -> Extraction {
    let mut out = Extraction {
        bundle: ContextBundle::default(),
        media: Vec::new(),
        issues: Vec::new(),
    };

    if request.privacy_policy.include_screenshots {
        let age = Duration::from_secs(
            u64::from(
                request
                    .screenshot_duration_mins
                    .min(MAX_SCREENSHOT_AGE_MINS),
            ) * 60,
        );
        let ttl = age.max(Duration::from_secs(60));
        for frame in &clip.frames {
            let fresh = now
                .duration_since(frame.at)
                .is_ok_and(|seen_for| seen_for <= age);
            if !fresh {
                continue;
            }
            let (media_ref, issues) = media.put_ephemeral(MediaKind::Screenshot, &frame.jpeg, ttl);
            out.issues.extend(issues);
            if media_ref.id.is_empty() {
                continue;
            }
            out.media.push(media_ref);
        }
    }

    if request.video_enabled {
        match high_cost {
            HighCost::Paused(issue) => out.issues.push(issue),
            HighCost::Allowed => {
                out.issues
                    .push(Issue::unsupported("probe.context_extractor.video"));
            }
        }
    }

    let lines = describe_events(request, clip);
    if !lines.is_empty() {
        out.bundle.evidence.push(Evidence {
            handle: EvidenceHandle(format!("probe-obs-{}", request.request_id)),
            tier: Tier::Text,
            content: EvidenceContent::Text(lines.join("\n")),
            provenance: Provenance {
                tool: "probe.context_extractor".into(),
                source: None,
                at: now,
                method: CaptureMethod::Sensor,
                confidence: Confidence::Medium,
            },
            trust: Trust::Untrusted,
            redaction: Redaction {
                status: RedactionStatus::None,
            },
            cost: Budget::default(),
            estimate_tokens: None,
        });
    }
    out
}

/// One line per noteworthy event, honouring the request's privacy policy: denied apps
/// contribute nothing, URLs and selections only when the policy includes them.
fn describe_events(request: &ObserveRequest, clip: &AttentionClip) -> Vec<String> {
    let denied = &request.privacy_policy.denied_apps;
    let mut lines = Vec::new();
    for event in &clip.events {
        match &event.kind {
            AttentionEventKind::FocusChanged {
                app, window_title, ..
            } => {
                if app.as_ref().is_some_and(|app| denied.contains(app)) {
                    continue;
                }
                let mut line = format!("focus: {}", app.as_deref().unwrap_or("an unknown app"));
                if let Some(title) = window_title {
                    line.push_str(&format!(" — {title:?}"));
                }
                lines.push(line);
            }
            AttentionEventKind::UrlChanged { url } => {
                if request.privacy_policy.include_urls {
                    lines.push(format!("url: {url}"));
                }
            }
            AttentionEventKind::SelectionChanged => {
                if request.privacy_policy.include_selection {
                    lines.push("selection changed".into());
                }
            }
            AttentionEventKind::Click { .. } | AttentionEventKind::Scroll { .. } => {}
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::UNIX_EPOCH;

    use contracts::{Frame, FrameTier, IssueKind, PrivacyPolicy};

    use super::*;

    fn t(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_000 + secs)
    }

    /// Records every put; returns refs with ttl honouring the caller.
    #[derive(Default)]
    struct FakeMedia {
        puts: Mutex<Vec<(MediaKind, usize, Duration)>>,
    }

    impl MediaPort for FakeMedia {
        fn put_ephemeral(
            &self,
            kind: MediaKind,
            bytes: &[u8],
            ttl: Duration,
        ) -> (MediaRef, Vec<Issue>) {
            self.puts.lock().unwrap().push((kind, bytes.len(), ttl));
            (
                MediaRef {
                    id: format!("m-{}", self.puts.lock().unwrap().len()),
                    kind,
                    location: contracts::MediaLocation::Memory,
                    ttl: Some(contracts::TtlPolicy {
                        created_at: t(0),
                        duration: ttl,
                    }),
                    size_bytes: bytes.len() as u64,
                    created_at: t(0),
                    issues: vec![],
                },
                vec![],
            )
        }
    }

    fn request() -> ObserveRequest {
        ObserveRequest {
            request_id: "r1".into(),
            session_id: "s".into(),
            trigger: contracts::ProbeTrigger::Hotkey,
            occurred_at: t(0),
            deadline: None,
            budget: Budget::default(),
            privacy_policy: PrivacyPolicy::default(),
            video_enabled: false,
            video_duration_secs: 0,
            screenshot_duration_mins: 10,
        }
    }

    fn frame(at: SystemTime, byte: u8) -> Frame {
        Frame {
            at,
            display: 1,
            tier: FrameTier::Dense,
            jpeg: vec![byte],
            cursor_crop: None,
        }
    }

    #[test]
    fn fresh_frames_become_media_refs_never_inline() {
        let media = FakeMedia::default();
        let clip = AttentionClip {
            frames: vec![frame(t(1), 1), frame(t(2), 2)],
            ..Default::default()
        };
        let out = extract(&request(), &clip, &media, HighCost::Allowed, t(3));
        assert_eq!(out.media.len(), 2);
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert_eq!(media.puts.lock().unwrap().len(), 2);
        assert!(
            out.bundle
                .evidence
                .iter()
                .all(|item| !matches!(item.content, EvidenceContent::Image(_))),
            "pixels stay behind media refs, never inline in the bundle"
        );
    }

    #[test]
    fn frames_older_than_the_request_window_are_skipped() {
        let media = FakeMedia::default();
        let mut req = request();
        req.screenshot_duration_mins = 1;
        let clip = AttentionClip {
            // At t(1)+90 s the t(1) frame is 90 s old (outside the 60 s window) and the
            // t(31) frame exactly 60 s old (the inclusive window edge).
            frames: vec![frame(t(1), 1), frame(t(31), 2)],
            ..Default::default()
        };
        let out = extract(
            &req,
            &clip,
            &media,
            HighCost::Allowed,
            t(1) + Duration::from_secs(90),
        );
        assert_eq!(out.media.len(), 1, "only the in-window frame is stored");
        assert_eq!(out.media[0].size_bytes, 1);
        assert_eq!(
            out.media[0].id, "m-1",
            "the skipped frame never reached the port"
        );
    }

    #[test]
    fn screenshots_off_in_the_policy_store_no_media() {
        let media = FakeMedia::default();
        let mut req = request();
        req.privacy_policy.include_screenshots = false;
        let clip = AttentionClip {
            frames: vec![frame(t(1), 1)],
            ..Default::default()
        };
        let out = extract(&req, &clip, &media, HighCost::Allowed, t(2));
        assert!(out.media.is_empty());
        assert!(media.puts.lock().unwrap().is_empty());
    }

    #[test]
    fn video_wants_a_live_lease_and_a_video_capture_path() {
        let media = FakeMedia::default();
        let mut req = request();
        req.video_enabled = true;
        let clip = AttentionClip::default();
        let paused = extract(
            &req,
            &clip,
            &media,
            HighCost::Paused(Issue::new(
                IssueKind::Unsupported,
                "high-cost capture paused: heartbeat lease expired",
            )),
            t(1),
        );
        assert_eq!(paused.issues.len(), 1);
        assert!(paused.issues[0].message.contains("lease"));

        let allowed = extract(&req, &clip, &media, HighCost::Allowed, t(1));
        assert!(
            allowed
                .issues
                .iter()
                .any(|issue| issue.message.contains("probe.context_extractor.video")),
            "a live lease but no video capture path yet is an honest unsupported note: {:?}",
            allowed.issues
        );
    }

    #[test]
    fn the_bundle_text_honours_denied_apps_and_policy_switches() {
        use contracts::AttentionEvent;
        let mut req = request();
        req.privacy_policy.denied_apps = vec!["BankApp".into()];
        let clip = AttentionClip {
            events: vec![
                AttentionEvent {
                    at: t(1),
                    kind: AttentionEventKind::FocusChanged {
                        display: None,
                        display_since: None,
                        app: Some("BankApp".into()),
                        window_title: None,
                    },
                },
                AttentionEvent {
                    at: t(2),
                    kind: AttentionEventKind::FocusChanged {
                        display: None,
                        display_since: None,
                        app: Some("Editor".into()),
                        window_title: Some("notes.md".into()),
                    },
                },
                AttentionEvent {
                    at: t(3),
                    kind: AttentionEventKind::UrlChanged {
                        url: "https://a.test".into(),
                    },
                },
                AttentionEvent {
                    at: t(4),
                    kind: AttentionEventKind::SelectionChanged,
                },
            ],
            ..Default::default()
        };
        let out = extract(&req, &clip, &FakeMedia::default(), HighCost::Allowed, t(5));
        let text = match &out.bundle.evidence[0].content {
            EvidenceContent::Text(text) => text.clone(),
            other => panic!("expected text, got {other:?}"),
        };
        assert!(
            !text.contains("BankApp"),
            "denied apps contribute nothing: {text}"
        );
        assert!(text.contains("Editor"));
        assert!(text.contains("url: https://a.test"));
        assert!(text.contains("selection changed"));

        let mut no_urls = req.clone();
        no_urls.privacy_policy.include_urls = false;
        no_urls.privacy_policy.include_selection = false;
        let out = extract(
            &no_urls,
            &clip,
            &FakeMedia::default(),
            HighCost::Allowed,
            t(5),
        );
        let text = match &out.bundle.evidence[0].content {
            EvidenceContent::Text(text) => text.clone(),
            other => panic!("expected text, got {other:?}"),
        };
        assert!(!text.contains("https://a.test"), "{text}");
        assert!(!text.contains("selection"), "{text}");
    }
}
