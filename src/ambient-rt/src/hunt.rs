//! The ask flow's hunt (#4, slice D): the Runtime runs `Hunter::hunt` over the packet captured
//! before any Tweakie UI appeared, while the tail grace runs beside it.
//!
//! No producer beyond the screen exists yet (a UI tree, OCR and adapters come with M2), so the
//! registry has one tool: the screen the user was on, which is the screenshot rung. The packet's
//! always-on pieces — metadata, selection, recent activity, earlier screens, the post tail — are
//! the hunt's seed, not a rung: a rung that finds a richer read (a UI tree) replaces the screen
//! without removing them. The return tail arrives after the hunt and is set on the bundle by the
//! session, not gathered here (it is rendered as its own block).

use std::sync::Arc;
use std::time::Duration;

use common::Cancel;
use common::tokens::image_tokens;
use contracts::{
    AttentionClip, Budget, ContextPacket, Evidence, EvidenceHandle, HuntOutcome, HuntRequest,
    Issue, SideEffect, TargetModel, Tier, ToolManifest,
};
use probe::api::{
    EvidenceCachePort, Hunter, ModelPort, Ports, RecorderPort, ToolFailure, ToolOutcome,
    ToolRegistryPort, v0_screen, v0_seed,
};

use crate::diff::{self, DiffBaseline};
use crate::lanes::Lane;

/// What one ask's hunt reads: the capture taken before any Tweakie UI appeared, the clip the
/// recorder took with it, the question, the lane and what the receiving model can take.
pub struct HuntInput<'a> {
    pub packet: &'a ContextPacket,
    pub clip: Arc<AttentionClip>,
    pub question: &'a str,
    pub lane: Lane,
    pub supports_images: bool,
    /// Whether a return tail may attach one more screen after the fit.
    pub recording: bool,
    /// The cache session captured when the ask began. The hunt's inserts carry it, so a hunt
    /// abandoned by a new ask or a conversation switch cannot write into the next session.
    pub cache_session: u64,
    /// The previous finished turn's baseline, captured when the ask began. When it is still a
    /// valid base, the description-backed text becomes a diff of what changed (#4, slice F).
    pub previous: Option<DiffBaseline>,
    /// The `proactive.text-floor` rule for this hunt (spec §2.4.1②). The ask and the proactive
    /// look share it: a caller that has loaded the rule table passes its value, and until the UI
    /// does (S6-1) callers pass [`contracts::DEFAULT_TEXT_FLOOR`], the rule's own default.
    pub text_floor: usize,
    /// The reader rung (spec §3.0): the ask's pre-read, served as-is, or the ladder fallback
    /// bound to the context sampled before the UI appeared. `None` leaves the catalog with the
    /// screen only.
    pub readers: Option<Arc<dyn ToolRegistryPort>>,
    /// Whether the request itself carries the screen: the ask's answer is read beside the screen
    /// the user was on, so a text rung adds text rather than replacing it (S3-5a). A proactive
    /// look passes `false` and takes the ladder's usual replacement rule.
    pub keep_screen: bool,
    /// The `apps` rule classed the captured app as `Visual` (spec §9): its text read failed the
    /// gate, so the screen stays beside the text on every turn, whatever the body length.
    pub visual_app: bool,
}

/// Runs the lane's hunt and returns the assembled bundle plus its issues and trace. Every full
/// item is stored in `cache` under the handle the bundle carries (#4, slice E).
///
/// `recording` matters to the budget: a return tail may attach one more screen after the fit, so
/// its price stays unspent while the recorder can produce one.
pub fn hunt(
    input: HuntInput<'_>,
    cache: Arc<dyn EvidenceCachePort>,
    cancel: Cancel,
) -> HuntOutcome {
    let HuntInput {
        packet,
        clip,
        question,
        lane,
        supports_images,
        recording,
        cache_session,
        previous,
        text_floor,
        readers,
        keep_screen,
        visual_app,
    } = input;
    let target = lane.target(supports_images);
    let mut budget = lane.budget();
    if recording && target.supports_images {
        // The session sets the return tail after the hunt, and the bridge attaches its last
        // frame; hold one image's worth of the budget so the bundle still fits. The reserve is
        // the largest screen the pre-ask clip recorded, priced by the same dimensions rule as
        // the item itself (#404); with no sized frame it falls back to the target's fixed
        // price. A text-only model is sent no frame, so nothing is held back from its text.
        let reserve = clip
            .frames
            .iter()
            .filter_map(|frame| image_tokens(frame.width, frame.height))
            .max()
            .unwrap_or(target.image_tokens);
        budget.tokens = budget.tokens.map(|tokens| tokens.saturating_sub(reserve));
    }
    // The ask serves its pre-read as a text rung and still sends the screen it was on: the
    // pre-read adds text beside the screen rather than replacing it (S3-5a). A follow-up with no
    // pre-read keeps the ladder's usual replacement rule. A `Visual` app (spec §9) keeps the
    // screen on every turn: its text read is the one that failed the gate, so a long body is not
    // evidence the image is unnecessary.
    let keep_screen = keep_screen || visual_app;
    let tools = Arc::new(PacketTools {
        screen: v0_screen(packet),
        readers,
    });
    // The diff mints its item's handle after the hunt, so it needs its own reference to the
    // same cache the Hunter stores into.
    let diff_cache = Arc::clone(&cache);
    let hunter = Hunter::new(Ports {
        model: Arc::new(NoModel),
        tools,
        recorder: Arc::new(NoRecorder),
        cache,
        cache_session,
    });
    let mut outcome = hunter.hunt(
        HuntRequest {
            question: question.into(),
            // Moved, not copied: the clip shares the session's frames.
            clip,
            target,
            seed: v0_seed(packet),
            text_floor,
            keep_screen,
        },
        budget,
        cancel,
    );
    // On a follow-up whose base is still valid, the description-backed text becomes a line diff
    // against the previous turn; images are untouched (#4, slice F). The traces reach the panel
    // notes with the hunt's.
    // The hunt's issues name handles for items the bundle dropped or truncated; the diff keeps
    // them live, so expanding one still works after the text became a diff.
    let trace = diff::apply(
        &mut outcome.bundle,
        previous.as_ref(),
        packet,
        diff_cache.as_ref(),
        cache_session,
        &outcome.issues,
    );
    outcome.trace.extend(trace);
    outcome
}

/// The Runtime's route for an API provider's `context.expand` (#4, slice E): the full item the
/// ask's cache stored before the hunt fitted it, re-trimmed to `budget` for `target`. The
/// Runtime owns the cache the ask hunted into, so the handle resolves only in that session;
/// Claude Code stays read-only and is not given this tool (the M3 open question).
pub fn expand(
    cache: Arc<dyn EvidenceCachePort>,
    handle: EvidenceHandle,
    budget: Budget,
    target: TargetModel,
) -> HuntOutcome {
    Hunter::new(Ports {
        model: Arc::new(NoModel),
        // Nothing is gathered: the item is already in the cache.
        tools: Arc::new(NoTools),
        recorder: Arc::new(NoRecorder),
        cache_session: cache.session(),
        cache,
    })
    .expand(handle, budget, target)
}

/// What a failed hunt sends instead: everything the capture had, with the failure noted. A panic
/// or abort in the hunt must not turn the ask into one with no context at all. The bundle was not
/// assembled, so its handles are minted here: a fallback item is expandable in the same session
/// as one the hunt produced (#4, slice E).
pub fn fallback(
    packet: &ContextPacket,
    issue: Issue,
    cache: &dyn EvidenceCachePort,
    session: u64,
) -> HuntOutcome {
    let mut bundle = probe::api::v0_bundle(packet);
    let refs: Vec<&Evidence> = bundle.evidence.iter().collect();
    let handles = cache.insert_all(session, &refs);
    for (item, handle) in bundle.evidence.iter_mut().zip(handles) {
        if let Some(handle) = handle {
            item.handle = handle;
        }
    }
    HuntOutcome {
        bundle,
        issues: vec![issue],
        trace: Vec::new(),
    }
}

/// The read-only tools over the captured packet: the screen, and the reader rung when the ask
/// brought one (the pre-read or its ladder fallback).
struct PacketTools {
    screen: Option<Evidence>,
    readers: Option<Arc<dyn ToolRegistryPort>>,
}

impl ToolRegistryPort for PacketTools {
    fn catalog(&self) -> Vec<ToolManifest> {
        let mut catalog: Vec<ToolManifest> = self
            .screen
            .is_some()
            .then(|| ToolManifest {
                name: "screenshot".into(),
                description: "the screen the user was on when they asked, captured before any \
                              Tweakie UI appeared"
                    .into(),
                input_schema: serde_json::json!({"type": "object", "properties": {}}),
                tier: Tier::Screenshot,
                side_effect: SideEffect::ReadsUserState,
            })
            .into_iter()
            .collect();
        if let Some(readers) = &self.readers {
            catalog.extend(readers.catalog());
        }
        catalog
    }

    fn invoke(
        &self,
        tool: &str,
        args: &serde_json::Value,
        budget: Budget,
        cancel: &Cancel,
    ) -> Result<ToolOutcome, ToolFailure> {
        match (&self.screen, tool) {
            // Already in memory: no OS call, nothing to spend, nothing to cancel.
            (Some(screen), "screenshot") => Ok(ToolOutcome::one(screen.clone())),
            _ => match &self.readers {
                Some(readers) => readers.invoke(tool, args, budget, cancel),
                None => Err(Issue::unsupported("runtime.tools.invoke").into()),
            },
        }
    }
}

/// An expand gathers nothing: the cache has the item.
struct NoTools;

impl ToolRegistryPort for NoTools {
    fn catalog(&self) -> Vec<ToolManifest> {
        Vec::new()
    }

    fn invoke(
        &self,
        _: &str,
        _: &serde_json::Value,
        _: Budget,
        _: &Cancel,
    ) -> Result<ToolOutcome, ToolFailure> {
        Err(Issue::unsupported("runtime.expand.tools").into())
    }
}

/// No model leaf runs in the Quick lane yet (#53): the planner is deterministic.
struct NoModel;

impl ModelPort for NoModel {
    fn infer(
        &self,
        _: &str,
        _: &[Vec<u8>],
        _: &serde_json::Value,
    ) -> Result<serde_json::Value, Issue> {
        Err(Issue::unsupported("runtime.hunt.model"))
    }
}

/// Attention comes from the clip the app captured; the hunt itself does not read the recorder.
struct NoRecorder;

impl RecorderPort for NoRecorder {
    fn snapshot(&self, _: Duration) -> AttentionClip {
        AttentionClip::default()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use contracts::{
        Confidence, EarlierFrame, EvidenceContent, FocusTarget, Frame, FrameTier, IssueKind,
        TailKind,
    };

    use super::*;

    fn packet() -> ContextPacket {
        ContextPacket {
            app_name: Some("Safari".into()),
            window_title: Some("Paper".into()),
            selected_text: Some("the fold".into()),
            screenshot_jpeg: Some(vec![9]),
            screenshot_width: 1512,
            screenshot_height: 982,
            ..Default::default()
        }
    }

    /// A packet with every always-on image: two earlier screens, the previous turn's tail screen
    /// and the current one, plus a selection at the capture's cap.
    fn rich_packet() -> ContextPacket {
        let at = SystemTime::UNIX_EPOCH;
        let later = |secs| at + Duration::from_secs(secs);
        ContextPacket {
            captured_at: later(3),
            app_name: Some("Safari".into()),
            selected_text: Some("x".repeat(ContextPacket::MAX_SELECTED_TEXT_CHARS)),
            earlier_frames: vec![
                EarlierFrame {
                    at,
                    display: 1,
                    label: "before switching".into(),
                    jpeg: vec![1],
                    width: 1512,
                    height: 982,
                },
                EarlierFrame {
                    at: later(1),
                    display: 2,
                    label: "before that".into(),
                    jpeg: vec![2],
                    width: 1280,
                    height: 800,
                },
            ],
            post_tail: Some(contracts::AttentionTail {
                kind: TailKind::Post,
                left_at: later(2),
                returned_to: Some(FocusTarget {
                    app: Some("Xcode".into()),
                    window_title: Some("main.rs".into()),
                    element: None,
                }),
                frames: vec![Frame {
                    at: later(2),
                    display: 1,
                    tier: FrameTier::Tail,
                    jpeg: vec![3],
                    width: 1512,
                    height: 982,
                    cursor_crop: None,
                }],
                events: Vec::new(),
                issues: Vec::new(),
            }),
            screenshot_jpeg: Some(vec![9]),
            ..Default::default()
        }
    }

    fn run(packet: &ContextPacket, supports_images: bool, recording: bool) -> HuntOutcome {
        run_with_clip(packet, AttentionClip::default(), supports_images, recording)
    }

    fn run_with_clip(
        packet: &ContextPacket,
        clip: AttentionClip,
        supports_images: bool,
        recording: bool,
    ) -> HuntOutcome {
        let cache = Arc::new(media_manager::api::EvidenceCache::new());
        let cache_session = cache.session();
        hunt(
            HuntInput {
                packet,
                clip: Arc::new(clip),
                question: "What is this?",
                lane: Lane::Quick,
                supports_images,
                recording,
                cache_session,
                previous: None,
                text_floor: contracts::DEFAULT_TEXT_FLOOR,
                readers: None,
                keep_screen: false,
                visual_app: false,
            },
            cache,
            Cancel::default(),
        )
    }

    #[test]
    fn a_quick_hunt_keeps_the_packets_text_and_its_screen() {
        let out = run(&packet(), true, false);
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        let tools: Vec<&str> = out
            .bundle
            .evidence
            .iter()
            .map(|e| e.provenance.tool.as_str())
            .collect();
        assert!(tools.contains(&"sensors"), "{tools:?}");
        assert!(tools.contains(&"selected_text"), "{tools:?}");
        assert_eq!(
            out.bundle
                .evidence
                .iter()
                .filter(|e| matches!(e.content, EvidenceContent::Image(_)))
                .count(),
            1,
            "the screen is gathered once, by the screenshot rung"
        );
        assert!(
            out.trace
                .iter()
                .any(|event| event.source == "hunter.executor"),
            "the executors trail reaches the outcome"
        );
    }

    /// A reader rung that serves one pre-read item and counts its calls.
    struct ReaderTools {
        item: Evidence,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ToolRegistryPort for ReaderTools {
        fn catalog(&self) -> Vec<ToolManifest> {
            vec![ToolManifest {
                name: "readers".into(),
                description: "the reader rung".into(),
                input_schema: serde_json::json!({"type": "object", "properties": {}}),
                tier: Tier::Text,
                side_effect: SideEffect::ReadsUserState,
            }]
        }

        fn invoke(
            &self,
            _: &str,
            _: &serde_json::Value,
            _: Budget,
            _: &Cancel,
        ) -> Result<ToolOutcome, ToolFailure> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ToolOutcome::one(self.item.clone()))
        }
    }

    /// The pre-read's rung for a long body, with the ask's image target. A body above the text
    /// floor must not cost the ask the screen it was on (F10).
    fn hunt_with_body(packet: &ContextPacket, supports_images: bool) -> HuntOutcome {
        hunt_with_body_and_class(packet, supports_images, true, false)
    }

    /// A reader rung with a body above the floor, for one keep-screen decision: the ask's
    /// `keep_screen`, and whether the `apps` rule classed the captured app as `Visual`.
    fn hunt_with_body_and_class(
        packet: &ContextPacket,
        supports_images: bool,
        keep_screen: bool,
        visual_app: bool,
    ) -> HuntOutcome {
        let mut item = v0_seed(packet).into_iter().next().expect("a seed item");
        item.content = EvidenceContent::Text("the page body says what the page said. ".repeat(40));
        let cache = Arc::new(media_manager::api::EvidenceCache::new());
        let cache_session = cache.session();
        hunt(
            HuntInput {
                packet,
                clip: Arc::new(AttentionClip::default()),
                question: "What does this show?",
                lane: Lane::Quick,
                supports_images,
                recording: false,
                cache_session,
                previous: None,
                text_floor: contracts::DEFAULT_TEXT_FLOOR,
                readers: Some(Arc::new(ReaderTools {
                    item,
                    calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                })),
                keep_screen,
                visual_app,
            },
            cache,
            Cancel::default(),
        )
    }

    #[test]
    fn a_long_pre_read_keeps_the_asks_screen() {
        let out = hunt_with_body(&packet(), true);
        let images: Vec<_> = out
            .bundle
            .evidence
            .iter()
            .filter(|item| matches!(item.content, EvidenceContent::Image(_)))
            .collect();
        assert_eq!(images.len(), 1, "the screen is still gathered once");
        assert_eq!(
            images[0].provenance.source.as_deref(),
            Some("Current screen"),
            "the pre-read adds text beside the screen, it does not replace it"
        );
        assert!(
            out.trace
                .iter()
                .any(|event| event.message.contains("the request keeps the screen")),
            "{:?}",
            out.trace.iter().map(|e| &e.message).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_visual_app_keeps_its_screen_even_when_the_body_is_long() {
        let text_only_look = hunt_with_body_and_class(&packet(), true, false, false);
        assert!(
            text_only_look
                .bundle
                .evidence
                .iter()
                .all(|item| !matches!(item.content, EvidenceContent::Image(_))),
            "a look that does not carry the screen takes the ladder's replacement rule"
        );
        let visual = hunt_with_body_and_class(&packet(), true, false, true);
        let images: Vec<_> = visual
            .bundle
            .evidence
            .iter()
            .filter(|item| matches!(item.content, EvidenceContent::Image(_)))
            .collect();
        assert_eq!(
            images.len(),
            1,
            "a `Visual` app keeps the screen whatever the body length"
        );
        assert_eq!(
            images[0].provenance.source.as_deref(),
            Some("Current screen")
        );
    }

    #[test]
    fn a_long_pre_read_adds_no_image_for_a_text_only_model() {
        let out = hunt_with_body(&packet(), false);
        assert!(
            out.bundle
                .evidence
                .iter()
                .all(|item| !matches!(item.content, EvidenceContent::Image(_))),
            "keep_screen never overrides the target's image support"
        );
    }

    #[test]
    fn a_reader_rung_joins_the_catalog_and_is_asked_once() {
        let packet = packet();
        let item = v0_seed(&packet).into_iter().next().expect("a seed item");
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let cache = Arc::new(media_manager::api::EvidenceCache::new());
        let cache_session = cache.session();
        let out = hunt(
            HuntInput {
                packet: &packet,
                clip: Arc::new(AttentionClip::default()),
                question: "What is this?",
                lane: Lane::Quick,
                supports_images: false,
                recording: false,
                cache_session,
                previous: None,
                text_floor: contracts::DEFAULT_TEXT_FLOOR,
                keep_screen: true,
                visual_app: false,
                readers: Some(Arc::new(ReaderTools {
                    item,
                    calls: Arc::clone(&calls),
                })),
            },
            cache,
            Cancel::default(),
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the composite rung runs once, not once per reader"
        );
        assert!(
            out.trace
                .iter()
                .any(|event| event.message.contains("readers")),
            "the plan names the reader rung: {:?}",
            out.trace.iter().map(|e| &e.message).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_capture_at_the_ask_ceiling_still_fits_beside_its_tail_reserve() {
        // The sensors capture scales its long edge to 1568 and the Recorder's frames to 1280
        // (`ScreenshotRequest::default`, `RecorderConfig::default`), so the largest production
        // prices are 2049 and 1366 tokens. One screen plus its tail reserve must stay inside
        // Quick's 10k even with text beside them (#404 F1/F2).
        let mut packet = packet();
        packet.screenshot_width = 1_568;
        packet.screenshot_height = 980;
        let clip = AttentionClip {
            frames: vec![Frame {
                at: SystemTime::UNIX_EPOCH,
                display: 1,
                tier: FrameTier::Keyframe,
                jpeg: vec![1],
                width: 1_280,
                height: 800,
                cursor_crop: None,
            }],
            ..Default::default()
        };
        let out = run_with_clip(&packet, clip, true, true);
        assert!(
            out.trace
                .iter()
                .any(|event| event.message.contains("of 8634 tokens")),
            "10k minus the 1366-token tail screen: {:?}",
            out.trace.iter().map(|e| &e.message).collect::<Vec<_>>()
        );
        assert!(
            out.bundle.evidence.iter().any(|item| matches!(
                &item.content,
                EvidenceContent::Image(image) if (image.width, image.height) == (1_568, 980)
            )),
            "the current screen survives the largest production capture: {:?}",
            out.issues
        );
        assert!(
            out.issues
                .iter()
                .all(|issue| !issue.message.contains("Current screen")),
            "no budget note drops or truncates the current screen: {:?}",
            out.issues
        );
    }

    #[test]
    fn the_tail_reserve_is_priced_from_the_clips_own_screens() {
        let clip = AttentionClip {
            frames: vec![Frame {
                at: SystemTime::UNIX_EPOCH,
                display: 1,
                tier: FrameTier::Dense,
                jpeg: vec![1],
                width: 1512,
                height: 982,
                cursor_crop: None,
            }],
            ..Default::default()
        };
        let out = run_with_clip(&packet(), clip, true, true);
        assert!(
            out.trace
                .iter()
                .any(|event| event.message.contains("of 8020 tokens")),
            "the 10k lane reserves a 1980-token tail screen: {:?}",
            out.trace.iter().map(|e| &e.message).collect::<Vec<_>>()
        );

        // With no sized screen the target's fixed fallback is still the reserve.
        let out = run(&packet(), true, true);
        assert!(
            out.trace
                .iter()
                .any(|event| event.message.contains("of 8400 tokens")),
            "an unsized clip reserves the target's 1600 tokens: {:?}",
            out.trace.iter().map(|e| &e.message).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_recorded_quick_hunt_keeps_the_current_screen() {
        let out = run(&rich_packet(), true, true);
        let screens: Vec<&contracts::Evidence> = out
            .bundle
            .evidence
            .iter()
            .filter(|e| matches!(e.content, EvidenceContent::Image(_)))
            .collect();
        assert!(
            screens
                .iter()
                .any(|e| e.provenance.source.as_deref() == Some("Current screen")),
            "the screen the user is on survives a bundle that cannot hold every image: {:?}",
            screens
                .iter()
                .map(|e| e.provenance.source.as_deref())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            screens.len(),
            3,
            "the budget drops a seed screen, never the screen the user is on"
        );
        let sources: Vec<Option<&str>> = screens
            .iter()
            .map(|e| e.provenance.source.as_deref())
            .collect();
        assert!(
            sources.contains(&Some("before that")),
            "the screen just before the ask survives: {sources:?}"
        );
        assert!(
            !sources.contains(&Some("before switching")),
            "the oldest screen is the one dropped: {sources:?}"
        );
        assert!(
            sources
                .iter()
                .any(|source| source.is_some_and(|s| s.starts_with("after_previous_question"))),
            "the previous tail's screen is newer than both visits: {sources:?}"
        );
    }

    #[test]
    fn a_text_only_hunt_keeps_its_whole_token_budget() {
        let mut packet = packet();
        // 40,000 Latin characters, ~10,000 tokens: more than either budget, so the kept length
        // shows how much the assembler was allowed to spend.
        packet.recent_activity = Some("a".repeat(40_000));
        let out = run(&packet, false, true);
        let activity = out
            .bundle
            .evidence
            .iter()
            .find(|e| e.provenance.tool == "recorder")
            .expect("the recent activity survives");
        let EvidenceContent::Text(text) = &activity.content else {
            panic!("the activity is text");
        };
        assert!(
            text.chars().count() > 36_000,
            "a text-only model gets no tail frame, so nothing is held back from its text: kept {}",
            text.chars().count()
        );
    }

    #[test]
    fn a_hunts_handle_expands_back_to_the_item_it_named() {
        let cache = Arc::new(media_manager::api::EvidenceCache::new());
        let cache_session = cache.session();
        let out = hunt(
            HuntInput {
                packet: &packet(),
                clip: Arc::new(AttentionClip::default()),
                question: "What is this?",
                lane: Lane::Quick,
                supports_images: true,
                recording: false,
                cache_session,
                previous: None,
                text_floor: contracts::DEFAULT_TEXT_FLOOR,
                readers: None,
                keep_screen: false,
                visual_app: false,
            },
            cache.clone(),
            Cancel::default(),
        );
        let screen = out
            .bundle
            .evidence
            .iter()
            .find(|item| matches!(item.content, EvidenceContent::Image(_)))
            .expect("the screen is in the bundle");
        let expanded = expand(
            cache,
            screen.handle.clone(),
            Budget::default(),
            TargetModel::default(),
        );
        assert!(expanded.issues.is_empty(), "{:?}", expanded.issues);
        assert_eq!(expanded.bundle.evidence.len(), 1);
        assert_eq!(expanded.bundle.evidence[0].handle, screen.handle);
        assert_eq!(expanded.bundle.evidence[0].content, screen.content);
    }

    #[test]
    fn a_hunt_from_a_cleared_session_writes_nothing() {
        let cache = Arc::new(media_manager::api::EvidenceCache::new());
        let stale = cache.session();
        cache.clear();
        let out = hunt(
            HuntInput {
                packet: &packet(),
                clip: Arc::new(AttentionClip::default()),
                question: "What is this?",
                lane: Lane::Quick,
                supports_images: true,
                recording: false,
                cache_session: stale,
                previous: None,
                text_floor: contracts::DEFAULT_TEXT_FLOOR,
                readers: None,
                keep_screen: false,
                visual_app: false,
            },
            cache.clone(),
            Cancel::default(),
        );
        assert!(!out.bundle.evidence.is_empty(), "the hunt still assembles");
        assert!(
            out.bundle
                .evidence
                .iter()
                .all(|item| cache.get(&item.handle).is_none()),
            "but nothing from the abandoned ask reached the new session"
        );
    }

    #[test]
    fn a_handle_from_before_a_session_switch_is_expired() {
        let cache = Arc::new(media_manager::api::EvidenceCache::new());
        let cache_session = cache.session();
        let out = hunt(
            HuntInput {
                packet: &packet(),
                clip: Arc::new(AttentionClip::default()),
                question: "What is this?",
                lane: Lane::Quick,
                supports_images: true,
                recording: false,
                cache_session,
                previous: None,
                text_floor: contracts::DEFAULT_TEXT_FLOOR,
                readers: None,
                keep_screen: false,
                visual_app: false,
            },
            cache.clone(),
            Cancel::default(),
        );
        let handle = out.bundle.evidence[0].handle.clone();
        // The app ends the session on a new conversation or a resume.
        cache.clear();
        let expired = expand(cache, handle, Budget::default(), TargetModel::default());
        assert_eq!(expired.issues[0].kind, IssueKind::Expired);
        assert!(expired.bundle.evidence.is_empty());
    }

    #[test]
    fn a_follow_up_sends_a_diff_instead_of_the_whole_text() {
        let at = SystemTime::UNIX_EPOCH;
        let selection = (1..=30)
            .map(|line| format!("line {line} of the paper"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut first_packet = packet();
        first_packet.captured_at = at;
        first_packet.selected_text = Some(selection.clone());
        let first = run(&first_packet, true, false);
        let full_chars: usize = first
            .bundle
            .evidence
            .iter()
            .map(|item| match &item.content {
                EvidenceContent::Text(text) => text.chars().count(),
                EvidenceContent::Image(_) => 0,
            })
            .sum();

        // The session sets this when the turn finishes.
        let baseline = DiffBaseline::of(&first_packet);

        let mut second_packet = first_packet.clone();
        second_packet.captured_at = at + Duration::from_secs(10);
        second_packet.selected_text = Some(format!("{selection}\nline 31, added later"));
        let cache = Arc::new(media_manager::api::EvidenceCache::new());
        let cache_session = cache.session();
        let second = hunt(
            HuntInput {
                packet: &second_packet,
                clip: Arc::new(AttentionClip::default()),
                question: "And now?",
                lane: Lane::Quick,
                supports_images: true,
                recording: false,
                cache_session,
                previous: Some(baseline),
                text_floor: contracts::DEFAULT_TEXT_FLOOR,
                readers: None,
                keep_screen: false,
                visual_app: false,
            },
            cache,
            Cancel::default(),
        );

        assert!(
            second
                .bundle
                .evidence
                .iter()
                .any(|item| item.provenance.tool == "diff"),
            "the description-backed text is a diff"
        );
        assert!(
            !second
                .bundle
                .evidence
                .iter()
                .any(|item| matches!(item.provenance.tool.as_str(), "sensors" | "selected_text")),
            "the full text items were replaced"
        );
        let diff_chars: usize = second
            .bundle
            .evidence
            .iter()
            .map(|item| match &item.content {
                EvidenceContent::Text(text) => text.chars().count(),
                EvidenceContent::Image(_) => 0,
            })
            .sum();
        assert!(
            diff_chars < full_chars,
            "the follow-up sends less text: {diff_chars} < {full_chars}"
        );
        assert!(
            second
                .trace
                .iter()
                .any(|event| event.source == "hunter.diff"),
            "the diff reaches the trace"
        );
    }

    #[test]
    fn a_failed_hunt_still_sends_the_captured_context() {
        let cache = media_manager::api::EvidenceCache::new();
        let out = fallback(
            &packet(),
            Issue::new(IssueKind::Failed, "the hunt did not finish"),
            &cache,
            cache.session(),
        );
        assert!(
            out.bundle
                .evidence
                .iter()
                .all(|item| cache.get(&item.handle).is_some()),
            "a fallback item is expandable too"
        );
        assert_eq!(out.issues.len(), 1);
        assert_eq!(out.issues[0].kind, IssueKind::Failed);
        assert!(
            out.bundle
                .evidence
                .iter()
                .any(|e| e.provenance.tool == "sensors"),
            "the metadata is still sent"
        );
        assert!(
            out.bundle
                .evidence
                .iter()
                .any(|e| matches!(e.content, EvidenceContent::Image(_))),
            "and the screen"
        );
    }

    #[test]
    fn a_capture_without_a_screen_still_sends_its_text() {
        let mut packet = packet();
        packet.screenshot_jpeg = None;
        let out = run(&packet, true, false);
        assert!(
            out.issues.is_empty(),
            "a seed is context, not a missing tool: {:?}",
            out.issues
        );
        assert!(out.bundle.evidence.iter().all(|e| e.tier == Tier::Text));
    }

    #[test]
    fn a_text_only_model_gets_no_screen() {
        let out = run(&packet(), false, false);
        assert!(out.bundle.evidence.iter().all(|e| e.tier == Tier::Text));
        assert!(
            out.trace
                .iter()
                .any(|event| event.message.contains("takes no images"))
        );
    }

    #[test]
    fn the_screen_keeps_its_capture_facts() {
        let packet = packet();
        let out = run(&packet, true, false);
        let screen = out
            .bundle
            .evidence
            .iter()
            .find(|e| matches!(e.content, EvidenceContent::Image(_)))
            .unwrap();
        assert_eq!(screen.tier, Tier::Screenshot);
        assert_eq!(
            screen.provenance.at, packet.captured_at,
            "the capture's own time, not the hunt's"
        );
        assert_eq!(screen.provenance.confidence, Confidence::High);
    }

    #[test]
    fn an_unknown_tool_is_an_unsupported_note() {
        let tools = PacketTools {
            screen: v0_screen(&packet()),
            readers: None,
        };
        let failure = tools
            .invoke(
                "ui_tree",
                &serde_json::json!({}),
                Budget::default(),
                &Cancel::default(),
            )
            .unwrap_err();
        assert_eq!(failure.issue.kind, IssueKind::Unsupported);
        assert_eq!(
            failure.spent,
            Budget::default(),
            "nothing ran, nothing spent"
        );
        assert_eq!(tools.catalog().len(), 1, "only the screen is offered");
    }
}
