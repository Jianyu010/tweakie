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
use crate::ports::{CapturePolicy, MediaPort, MediaPriority, MediaPutPolicy};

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
        // The recorder attaches a cursor crop only to the display under the cursor, and only
        // where the platform can provide one. The newest fresh crop is the latest observation of
        // where the cursor is: a clip can retain crops from a display the user has since left.
        // Without any crop we cannot tell which display is active, so no frame is marked
        // inactive: guessing would tell the store to evict the display the user is looking at
        // first.
        let active_display = clip
            .frames
            .iter()
            .filter(|frame| frame.cursor_crop.is_some())
            .filter(|frame| {
                now.duration_since(frame.at)
                    .is_ok_and(|seen_for| seen_for <= age)
            })
            .max_by_key(|frame| frame.at)
            .map(|frame| frame.display);
        for frame in &clip.frames {
            let fresh = now
                .duration_since(frame.at)
                .is_ok_and(|seen_for| seen_for <= age);
            if !fresh {
                continue;
            }
            // The Probe only sees frames that capture admission already produced, so it has no
            // pause signal of its own. The focus event in force when this frame was captured is
            // the app it knows; a denied or unknown app fails closed in the store.
            let capture = CapturePolicy {
                paused: false,
                denied_apps: &request.privacy_policy.denied_apps,
                frontmost_app: frontmost_app_at(clip, frame.at),
            };
            let (media_ref, issues) = media.put_ephemeral_with(
                MediaKind::Screenshot,
                &frame.jpeg,
                ttl,
                now,
                MediaPutPolicy {
                    display: Some(frame.display),
                    priority: if active_display == Some(frame.display) || active_display.is_none() {
                        MediaPriority::Normal
                    } else {
                        MediaPriority::InactiveDisplay
                    },
                },
                &capture,
            );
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

/// The app named by the latest `FocusChanged` event strictly before `at`, when the clip knows
/// one. A change at the same instant is ambiguous — the frame may show either side — so it
/// yields `None`, which the store treats as denied whenever a deny list exists. This fails
/// closed in both directions: an earlier denied app cannot be displaced by an allowed boundary
/// app, and a boundary denied app cannot be hidden behind an earlier allowed one. `None` also
/// means unknown when there is no earlier focus event or it could not identify the app.
fn frontmost_app_at(clip: &AttentionClip, at: SystemTime) -> Option<&str> {
    if clip.events.iter().any(|event| {
        event.at == at && matches!(event.kind, AttentionEventKind::FocusChanged { .. })
    }) {
        return None;
    }
    clip.events
        .iter()
        .filter(|event| event.at < at)
        .filter_map(|event| match &event.kind {
            AttentionEventKind::FocusChanged { app, .. } => Some((event.at, app.as_deref())),
            _ => None,
        })
        .max_by_key(|(event_at, _)| *event_at)
        .and_then(|(_, app)| app)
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

    use contracts::{
        AttentionEvent, AttentionEventKind, Frame, FrameTier, IssueKind, PrivacyPolicy,
    };

    use super::*;

    fn t(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_000 + secs)
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct CapturedPolicy {
        paused: bool,
        denied_apps: Vec<String>,
        frontmost_app: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq)]
    struct Put {
        kind: MediaKind,
        len: usize,
        ttl: Duration,
        now: SystemTime,
        policy: MediaPutPolicy,
        capture: CapturedPolicy,
    }

    /// Records every put; returns refs honouring the caller's clock and TTL.
    #[derive(Default)]
    struct FakeMedia {
        puts: Mutex<Vec<Put>>,
        /// The byte length this store refuses with an over-budget note.
        refuse_len: Option<usize>,
    }

    impl FakeMedia {
        fn refusing(len: usize) -> Self {
            Self {
                refuse_len: Some(len),
                ..Self::default()
            }
        }
    }

    impl MediaPort for FakeMedia {
        fn put_ephemeral(
            &self,
            kind: MediaKind,
            bytes: &[u8],
            ttl: Duration,
            capture: &CapturePolicy<'_>,
        ) -> (MediaRef, Vec<Issue>) {
            self.put_ephemeral_with(kind, bytes, ttl, t(0), MediaPutPolicy::default(), capture)
        }

        fn put_ephemeral_with(
            &self,
            kind: MediaKind,
            bytes: &[u8],
            ttl: Duration,
            now: SystemTime,
            policy: MediaPutPolicy,
            capture: &CapturePolicy<'_>,
        ) -> (MediaRef, Vec<Issue>) {
            let mut puts = self.puts.lock().unwrap();
            puts.push(Put {
                kind,
                len: bytes.len(),
                ttl,
                now,
                policy,
                capture: CapturedPolicy {
                    paused: capture.paused,
                    denied_apps: capture.denied_apps.to_vec(),
                    frontmost_app: capture.frontmost_app.map(str::to_owned),
                },
            });
            if self.refuse_len == Some(bytes.len()) {
                return (
                    MediaRef {
                        id: String::new(),
                        kind,
                        location: contracts::MediaLocation::Memory,
                        ttl: None,
                        size_bytes: 0,
                        created_at: now,
                        issues: vec![],
                    },
                    vec![Issue::new(
                        IssueKind::OverBudget,
                        "fake: the item is over budget",
                    )],
                );
            }
            (
                MediaRef {
                    id: format!("m-{}", puts.len()),
                    kind,
                    location: contracts::MediaLocation::Memory,
                    ttl: Some(contracts::TtlPolicy {
                        created_at: now,
                        duration: ttl,
                    }),
                    size_bytes: bytes.len() as u64,
                    created_at: now,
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
            width: 1512,
            height: 982,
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
    fn the_display_under_the_cursor_is_normal_and_other_displays_are_inactive() {
        let media = FakeMedia::default();
        let mut under_cursor = frame(t(1), 1);
        under_cursor.display = 2;
        under_cursor.cursor_crop = Some(contracts::CursorCrop {
            jpeg: vec![1],
            region: (0.5, 0.5, 0.1, 0.1),
        });
        let mut other = frame(t(2), 2);
        other.display = 3;
        let clip = AttentionClip {
            frames: vec![under_cursor, other],
            ..Default::default()
        };

        extract(&request(), &clip, &media, HighCost::Allowed, t(3));

        let puts = media.puts.lock().unwrap();
        assert_eq!(puts.len(), 2);
        assert_eq!(
            puts[0].policy,
            MediaPutPolicy {
                display: Some(2),
                priority: MediaPriority::Normal
            },
            "the display with the cursor crop is the one being looked at"
        );
        assert_eq!(
            puts[1].policy,
            MediaPutPolicy {
                display: Some(3),
                priority: MediaPriority::InactiveDisplay
            }
        );
    }

    #[test]
    fn puts_carry_the_deny_list_and_the_focus_in_force_for_each_frame() {
        let media = FakeMedia::default();
        let mut req = request();
        req.privacy_policy.denied_apps = vec!["BankApp".into()];
        let clip = AttentionClip {
            frames: vec![frame(t(1), 1), frame(t(3), 2)],
            events: vec![
                AttentionEvent {
                    at: t(0),
                    kind: AttentionEventKind::FocusChanged {
                        display: Some(1),
                        display_since: None,
                        app: Some("BankApp".into()),
                        window_title: None,
                    },
                },
                AttentionEvent {
                    at: t(2),
                    kind: AttentionEventKind::FocusChanged {
                        display: Some(1),
                        display_since: None,
                        app: Some("IDE".into()),
                        window_title: None,
                    },
                },
            ],
            ..Default::default()
        };

        extract(&req, &clip, &media, HighCost::Allowed, t(4));

        let puts = media.puts.lock().unwrap();
        assert_eq!(puts.len(), 2);
        assert_eq!(
            puts[0].capture,
            CapturedPolicy {
                paused: false,
                denied_apps: vec!["BankApp".into()],
                frontmost_app: Some("BankApp".into()),
            },
            "the BankApp frame carries the denied app in force when it was captured"
        );
        assert_eq!(
            puts[1].capture,
            CapturedPolicy {
                paused: false,
                denied_apps: vec!["BankApp".into()],
                frontmost_app: Some("IDE".into()),
            },
            "the later frame carries the app in force at its capture time"
        );
    }

    #[test]
    fn a_focus_change_at_the_frame_time_is_ambiguous_and_fails_closed() {
        // Either side of the boundary may be on screen, so neither an earlier allowed app may
        // hide a newly denied one, nor an earlier denied app be cleared by an allowed one.
        for (earlier, boundary) in [("BankApp", "IDE"), ("IDE", "BankApp")] {
            let media = FakeMedia::default();
            let mut req = request();
            req.privacy_policy.denied_apps = vec!["BankApp".into()];
            let clip = AttentionClip {
                frames: vec![frame(t(1), 1)],
                events: vec![
                    AttentionEvent {
                        at: t(0),
                        kind: AttentionEventKind::FocusChanged {
                            display: Some(1),
                            display_since: None,
                            app: Some(earlier.into()),
                            window_title: None,
                        },
                    },
                    AttentionEvent {
                        at: t(1),
                        kind: AttentionEventKind::FocusChanged {
                            display: Some(1),
                            display_since: None,
                            app: Some(boundary.into()),
                            window_title: None,
                        },
                    },
                ],
                ..Default::default()
            };

            extract(&req, &clip, &media, HighCost::Allowed, t(2));

            let puts = media.puts.lock().unwrap();
            assert_eq!(
                puts[0].capture.frontmost_app, None,
                "{earlier} -> {boundary} at the frame time must be unknown so the store denies it"
            );
        }
    }

    #[test]
    fn a_clip_without_a_focus_event_passes_an_unknown_frontmost_app() {
        let media = FakeMedia::default();
        let mut req = request();
        req.privacy_policy.denied_apps = vec!["BankApp".into()];
        let clip = AttentionClip {
            frames: vec![frame(t(1), 1)],
            ..Default::default()
        };

        extract(&req, &clip, &media, HighCost::Allowed, t(3));

        let puts = media.puts.lock().unwrap();
        assert_eq!(puts[0].capture.frontmost_app, None);
        assert_eq!(puts[0].capture.denied_apps, ["BankApp".to_owned()]);
    }

    #[test]
    fn the_newest_cursor_crop_names_the_active_display() {
        let media = FakeMedia::default();
        let mut left = frame(t(1), 1);
        left.display = 2;
        left.cursor_crop = Some(contracts::CursorCrop {
            jpeg: vec![1],
            region: (0.5, 0.5, 0.1, 0.1),
        });
        let mut now_here = frame(t(2), 2);
        now_here.display = 3;
        now_here.cursor_crop = Some(contracts::CursorCrop {
            jpeg: vec![2],
            region: (0.5, 0.5, 0.1, 0.1),
        });
        let clip = AttentionClip {
            frames: vec![left, now_here],
            ..Default::default()
        };

        extract(&request(), &clip, &media, HighCost::Allowed, t(3));

        let puts = media.puts.lock().unwrap();
        assert_eq!(puts.len(), 2);
        assert_eq!(
            puts[0].policy.priority,
            MediaPriority::InactiveDisplay,
            "the display the user left is reclaimable"
        );
        assert_eq!(
            puts[1].policy.priority,
            MediaPriority::Normal,
            "the newest crop names the display the user is looking at"
        );
    }

    #[test]
    fn without_cursor_information_no_display_is_marked_inactive() {
        let media = FakeMedia::default();
        let mut first = frame(t(1), 1);
        first.display = 2;
        let mut second = frame(t(2), 2);
        second.display = 3;
        let clip = AttentionClip {
            frames: vec![first, second],
            ..Default::default()
        };

        extract(&request(), &clip, &media, HighCost::Allowed, t(3));

        let puts = media.puts.lock().unwrap();
        assert_eq!(puts.len(), 2);
        assert!(
            puts.iter()
                .all(|put| put.policy.priority == MediaPriority::Normal),
            "with no cursor crop the active display is unknown, so none is marked inactive"
        );
    }

    #[test]
    fn media_puts_receive_the_extraction_clock() {
        let media = FakeMedia::default();
        let clip = AttentionClip {
            frames: vec![frame(t(1), 1)],
            ..Default::default()
        };

        extract(&request(), &clip, &media, HighCost::Allowed, t(9));

        let puts = media.puts.lock().unwrap();
        assert_eq!(puts[0].now, t(9));
        assert_eq!(puts[0].ttl, Duration::from_secs(600));
    }

    #[test]
    fn a_refused_put_contributes_no_media_ref_and_keeps_its_note() {
        let media = FakeMedia::refusing(1);
        let clip = AttentionClip {
            frames: vec![frame(t(1), 1), frame(t(2), 2)],
            ..Default::default()
        };

        let out = extract(&request(), &clip, &media, HighCost::Allowed, t(3));

        assert_eq!(media.puts.lock().unwrap().len(), 2, "both frames were put");
        assert!(out.media.is_empty(), "a refused put yields no media ref");
        assert_eq!(out.issues.len(), 2);
        assert!(
            out.issues
                .iter()
                .all(|issue| issue.kind == IssueKind::OverBudget)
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
