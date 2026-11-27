//! The facade: everything other crates may use from `probe`.

use common::Cancel;
use contracts::{Budget, EvidenceHandle, HuntOutcome, HuntRequest, Issue, IssueKind, TargetModel};

use crate::assembler;
use crate::executor;
use crate::plan;

pub use crate::assembler::{assemble, text_tokens};
pub use crate::attention::{MAX_FRAMES, Visit, visits};
pub use crate::attention_extractor::{
    Candidate, ExtractorEvent, VideoAction, extract as extract_candidates,
    from_clip as extractor_events,
};
pub use crate::attention_packet::attach_attention;
pub use crate::connector::{
    COMPLETED_CAP, Connector, Decision, HighCost, InFlight, MAX_SCREENSHOT_AGE_MINS,
    MAX_VIDEO_DURATION_SECS, mint_observation_id,
};
pub use crate::context_extractor::{Extraction, extract as extract_context};
pub use crate::payload::{
    DIALOGUE_BODY_CHARS, LOOK_BODY_CHARS, SCREENSHOT_TTL, ask_sends_image, assemble_payload,
    dialogue_image_reason, first_body, image_part, limit_ask_images, reader_part,
};
pub use crate::ports::{
    CapturePolicy, EvidenceCachePort, MediaPort, MediaPriority, MediaPutPolicy, MediaRead,
    ModelPort, Ports, RecorderPort, ToolFailure, ToolOutcome, ToolRegistryPort,
};
pub use crate::readers::{
    READERS_TOOL, ReaderExtraction, ReaderToolPort, capture_readers, capture_readers_from,
};
pub use crate::sensing::{
    FREEZE_DEADLINE, LocalSense, ProbeSense, Scene, SensePort, capture_scene, capture_scene_traced,
};
pub use crate::server::{
    MAX_MEDIA_CHUNK_BYTES, ProbeDaemon, ProbeService, read_frame, write_frame,
};
pub use crate::text_sampler::{SampleGate, Sampled, SpanSink, TextSampler, TextSamplerHandle};
pub use crate::v0::bundle_from_packet as v0_bundle;
pub use crate::v0::screen_from_packet as v0_screen;
pub use crate::v0::seed_from_packet as v0_seed;

pub struct Hunter {
    ports: Ports,
}

impl Hunter {
    pub fn new(ports: Ports) -> Self {
        Self { ports }
    }

    /// Attention → Strategist → Executor → Assembler. There is no Strategist yet (#53): the plan
    /// is the deterministic ladder over the catalog (#4, slice C). The executor gathers what it
    /// can and explains what it could not; the assembler ranks, dedupes and fits the budget.
    pub fn hunt(&self, request: HuntRequest, budget: Budget, cancel: Cancel) -> HuntOutcome {
        let HuntRequest {
            target,
            seed,
            text_floor,
            keep_screen,
            ..
        } = request;
        let catalog = self.ports.tools.catalog();
        let planned = plan::build(&catalog, target);
        let execution = executor::run(
            &planned.plan,
            self.ports.tools.as_ref(),
            target,
            budget,
            &cancel,
            text_floor,
            keep_screen,
        );
        // The seed is not a rung: it is what the Runtime already had, ranked and fitted with the
        // hunted evidence under the same budget (#4, slice D). The hunted items come first: the
        // assembler's rank is stable within a tier, so the screen this hunt gathered outranks the
        // seed's older screens when the budget cannot hold them all.
        let seeded = !seed.is_empty();
        let mut evidence = execution.evidence;
        evidence.extend(seed);
        let mut outcome = assembler::assemble(
            evidence,
            budget,
            target,
            self.ports.cache.as_ref(),
            self.ports.cache_session,
        );

        let mut issues = execution.issues;
        if planned.plan.steps.is_empty() && !seeded {
            // Either nothing is installed, or what is installed cannot serve this target (only
            // image tools for a text-only model, only mutating tools). The trace says which. A
            // seed means the bundle still has context, so a missing rung is not an error.
            let message = if catalog.is_empty() {
                "no hunt tool in the catalog provides any tier of the ladder"
            } else {
                "no tier of the ladder is usable with this catalog and target model"
            };
            issues.insert(0, Issue::new(IssueKind::Unsupported, message));
        }
        issues.extend(outcome.issues);
        outcome.issues = issues;

        let mut trace = planned.trace;
        trace.extend(execution.trace);
        trace.extend(outcome.trace);
        outcome.trace = trace;
        outcome
    }

    /// More of one piece of evidence, for `context.expand` (#4, slice E): the full item the
    /// cache stored before the hunt's fit, re-trimmed to `budget` for `target`. The handle is not
    /// minted again, so expanding the same handle twice works. A handle the session no longer
    /// holds — cleared at a session switch, evicted, or from another session — is `Expired`.
    pub fn expand(
        &self,
        handle: EvidenceHandle,
        budget: Budget,
        target: TargetModel,
    ) -> HuntOutcome {
        let Some(item) = self.ports.cache.get(&handle) else {
            return HuntOutcome {
                issues: vec![
                    Issue::new(
                        IssueKind::Expired,
                        format!("{} is no longer in this session's evidence cache", handle.0),
                    )
                    .with_handle(handle),
                ],
                ..HuntOutcome::default()
            };
        };
        assembler::expand(item, budget, target)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use contracts::{
        AttentionClip, Budget, CaptureMethod, Confidence, Evidence, EvidenceContent,
        EvidenceHandle, Image, ImageRegion, Provenance, Redaction, RedactionStatus, SideEffect,
        TargetModel, Tier, ToolManifest, Trust,
    };

    use media_manager::api::EvidenceCache;

    use super::*;

    /// Fake L2s (spec §6 rule 13): no catalog, every tool call unsupported.
    struct Fake;

    impl ModelPort for Fake {
        fn infer(
            &self,
            _: &str,
            _: &[Vec<u8>],
            _: &serde_json::Value,
        ) -> Result<serde_json::Value, Issue> {
            Err(Issue::unsupported("fake.infer"))
        }
    }

    impl ToolRegistryPort for Fake {
        fn catalog(&self) -> Vec<ToolManifest> {
            vec![]
        }
        fn invoke(
            &self,
            _: &str,
            _: &serde_json::Value,
            _: Budget,
            _: &Cancel,
        ) -> Result<ToolOutcome, ToolFailure> {
            Err(Issue::unsupported("fake.invoke").into())
        }
    }

    impl RecorderPort for Fake {
        fn snapshot(&self, _: Duration) -> AttentionClip {
            AttentionClip::default()
        }
    }

    fn hunter_with(tools: Arc<dyn ToolRegistryPort>) -> (Hunter, Arc<EvidenceCache>) {
        let cache = Arc::new(EvidenceCache::new());
        let session = cache.session();
        let fake = Arc::new(Fake);
        let hunter = Hunter::new(Ports {
            model: fake.clone(),
            tools,
            recorder: fake,
            cache: cache.clone(),
            cache_session: session,
        });
        (hunter, cache)
    }

    fn hunter(tools: Arc<dyn ToolRegistryPort>) -> Hunter {
        hunter_with(tools).0
    }

    fn tree_manifest() -> ToolManifest {
        ToolManifest {
            name: "ui_tree".into(),
            description: "the accessibility tree".into(),
            input_schema: serde_json::json!({}),
            tier: Tier::UiTree,
            side_effect: SideEffect::ReadsUserState,
        }
    }

    /// A registry with one UI-tree tool that returns `answer`.
    struct OneTool {
        answer: Result<Evidence, ToolFailure>,
    }

    impl ToolRegistryPort for OneTool {
        fn catalog(&self) -> Vec<ToolManifest> {
            vec![tree_manifest()]
        }
        fn invoke(
            &self,
            tool: &str,
            _: &serde_json::Value,
            _: Budget,
            _: &Cancel,
        ) -> Result<ToolOutcome, ToolFailure> {
            assert_eq!(tool, "ui_tree");
            self.answer.clone().map(ToolOutcome::one)
        }
    }

    fn tree() -> Evidence {
        Evidence {
            handle: EvidenceHandle("h-1".into()),
            tier: Tier::UiTree,
            content: EvidenceContent::Text("Window \"Notepad\"\n".into()),
            provenance: Provenance {
                tool: "ui_tree".into(),
                source: Some("Notepad".into()),
                at: SystemTime::UNIX_EPOCH,
                method: CaptureMethod::UiTree,
                confidence: Confidence::High,
            },
            trust: Trust::Untrusted,
            redaction: Redaction {
                status: RedactionStatus::None,
            },
            cost: Budget::default(),
            estimate_tokens: None,
        }
    }

    #[test]
    fn hunt_assembles_the_executors_evidence() {
        let (h, cache) = hunter_with(Arc::new(OneTool { answer: Ok(tree()) }));
        let out = h.hunt(HuntRequest::default(), Budget::default(), Cancel::default());
        assert_eq!(out.bundle.evidence.len(), 1);
        assert_eq!(
            cache.get(&out.bundle.evidence[0].handle).unwrap().content,
            tree().content,
            "the handle names the full item in the cache, not the producer's placeholder"
        );
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert!(
            out.bundle.return_tail.is_none(),
            "the runtime sets the tail"
        );
        assert!(
            out.trace
                .iter()
                .any(|event| event.source == "hunter.executor")
        );
        assert!(
            out.trace
                .iter()
                .any(|event| event.source == "hunter.assembler")
        );
    }

    fn shot(handle: &str, jpeg: u8) -> Evidence {
        Evidence {
            handle: EvidenceHandle(handle.into()),
            tier: Tier::Screenshot,
            content: EvidenceContent::Image(Image {
                jpeg: vec![jpeg],
                width: 1512,
                height: 982,
                display: None,
                region: ImageRegion::FullDisplay,
                cursor: None,
            }),
            provenance: Provenance {
                tool: "screenshot".into(),
                source: None,
                at: SystemTime::UNIX_EPOCH,
                method: CaptureMethod::Screenshot,
                confidence: Confidence::High,
            },
            trust: Trust::Untrusted,
            redaction: Redaction {
                status: RedactionStatus::None,
            },
            cost: Budget::default(),
            estimate_tokens: None,
        }
    }

    /// A registry offering one screenshot tool, for the seed-vs-hunted ordering.
    struct ScreenTool;

    impl ToolRegistryPort for ScreenTool {
        fn catalog(&self) -> Vec<ToolManifest> {
            vec![ToolManifest {
                name: "screenshot".into(),
                description: "the screen".into(),
                input_schema: serde_json::json!({}),
                tier: Tier::Screenshot,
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
            Ok(ToolOutcome::one(shot("h-screen", 3)))
        }
    }

    #[test]
    fn the_hunted_screen_outranks_the_seeds_screens() {
        let request = HuntRequest {
            seed: vec![shot("h-0-1", 1), shot("h-0-2", 2)],
            ..HuntRequest::default()
        };
        let budget = Budget {
            tokens: Some(2 * common::tokens::image_tokens(1512, 982).unwrap()),
            ..Budget::default()
        };
        let out = hunter(Arc::new(ScreenTool)).hunt(request, budget, Cancel::default());
        let jpegs: Vec<u8> = out
            .bundle
            .evidence
            .iter()
            .map(|item| match &item.content {
                EvidenceContent::Image(image) => image.jpeg[0],
                EvidenceContent::Text(_) => panic!("a screenshot was expected"),
            })
            .collect();
        assert_eq!(jpegs.len(), 2, "two images fit: {jpegs:?}");
        assert!(
            jpegs.contains(&3),
            "the screen this hunt gathered survives a tight budget: {jpegs:?}"
        );
        assert_eq!(
            jpegs.iter().filter(|&&jpeg| jpeg == 1 || jpeg == 2).count(),
            1,
            "one of the seed's screens is the one dropped: {jpegs:?}"
        );
    }

    #[test]
    fn hunt_explains_a_tier_it_could_not_use() {
        let h = hunter(Arc::new(OneTool {
            answer: Err(Issue::new(
                contracts::IssueKind::PermissionDenied,
                "Accessibility is off",
            )
            .into()),
        }));
        let out = h.hunt(HuntRequest::default(), Budget::default(), Cancel::default());
        assert!(out.bundle.evidence.is_empty());
        assert_eq!(
            out.issues[0].kind,
            contracts::IssueKind::PermissionDenied,
            "the tool's own issue survives"
        );
    }

    #[test]
    fn a_catalog_with_no_tier_is_a_noted_unsupported() {
        let fake = Arc::new(Fake);
        let h = hunter(fake);
        let out = h.hunt(HuntRequest::default(), Budget::default(), Cancel::default());
        assert!(out.bundle.evidence.is_empty());
        assert_eq!(out.issues[0].kind, IssueKind::Unsupported);
        assert!(
            out.issues[0]
                .message
                .contains("no hunt tool in the catalog provides any tier"),
            "{:?}",
            out.issues
        );
        assert_eq!(
            out.trace
                .iter()
                .filter(|event| event.source == "hunter.plan")
                .count(),
            5,
            "each rung says why it is absent"
        );
    }

    /// A catalog with only an image tool, for a target that takes no images.
    struct ImageOnly;

    impl ToolRegistryPort for ImageOnly {
        fn catalog(&self) -> Vec<ToolManifest> {
            vec![ToolManifest {
                name: "screenshot".into(),
                description: "the display".into(),
                input_schema: serde_json::json!({}),
                tier: Tier::Screenshot,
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
            panic!("no step must run");
        }
    }

    #[test]
    fn a_text_only_target_is_told_the_catalog_cannot_serve_it() {
        let h = hunter(Arc::new(ImageOnly));
        let request = HuntRequest {
            target: TargetModel {
                supports_images: false,
                ..TargetModel::default()
            },
            ..HuntRequest::default()
        };
        let out = h.hunt(request, Budget::default(), Cancel::default());
        assert!(out.bundle.evidence.is_empty());
        assert_eq!(out.issues[0].kind, IssueKind::Unsupported);
        assert!(
            out.issues[0]
                .message
                .contains("no tier of the ladder is usable with this catalog and target model"),
            "{:?}",
            out.issues
        );
        assert!(
            out.trace
                .iter()
                .any(|event| event.message.contains("the target model takes no images"))
        );
    }

    fn long_tree() -> Evidence {
        let mut item = tree();
        item.content = EvidenceContent::Text("a".repeat(400));
        item
    }

    #[test]
    fn expand_returns_the_full_item_a_budget_cut() {
        let (h, cache) = hunter_with(Arc::new(Fake));
        let full = long_tree();
        let handle = cache.insert(cache.session(), &full).unwrap();

        let tight = h.expand(handle.clone(), Budget::default(), TargetModel::default());
        assert_eq!(tight.bundle.evidence.len(), 1);
        assert_eq!(tight.bundle.evidence[0].handle, handle);
        assert_eq!(
            tight.bundle.evidence[0].content, full.content,
            "a large budget returns the item as it was cached"
        );

        let small = Budget {
            tokens: Some(5),
            ..Budget::default()
        };
        let trimmed = h.expand(handle.clone(), small, TargetModel::default());
        assert_eq!(trimmed.issues[0].kind, IssueKind::OverBudget);
        assert!(
            trimmed.bundle.evidence[0].handle == handle,
            "the handle is not minted again"
        );
        assert_eq!(
            cache.get(&handle).unwrap().content,
            full.content,
            "a trim does not overwrite the cached item, so a second expand still has it whole"
        );
        assert!(
            trimmed
                .trace
                .iter()
                .any(|event| event.source == "hunter.expand")
        );
    }

    #[test]
    fn an_unknown_or_cleared_handle_is_expired() {
        let (h, cache) = hunter_with(Arc::new(Fake));
        let unknown = h.expand(
            EvidenceHandle("h-0-404".into()),
            Budget::default(),
            TargetModel::default(),
        );
        assert_eq!(unknown.issues[0].kind, IssueKind::Expired);
        assert!(unknown.bundle.evidence.is_empty());

        let handle = cache.insert(cache.session(), &tree()).unwrap();
        cache.clear();
        let cleared = h.expand(handle, Budget::default(), TargetModel::default());
        assert_eq!(cleared.issues[0].kind, IssueKind::Expired);
        assert!(cleared.bundle.evidence.is_empty());
    }

    #[test]
    fn a_hunt_abandoned_by_a_session_switch_stores_nothing() {
        let cache = Arc::new(EvidenceCache::new());
        let stale = cache.session();
        cache.clear();
        let fake = Arc::new(Fake);
        let h = Hunter::new(Ports {
            model: fake.clone(),
            tools: Arc::new(OneTool { answer: Ok(tree()) }),
            recorder: fake,
            cache: cache.clone(),
            cache_session: stale,
        });
        let out = h.hunt(HuntRequest::default(), Budget::default(), Cancel::default());
        assert_eq!(out.bundle.evidence.len(), 1, "the hunt still assembles");
        let handle = out.bundle.evidence[0].handle.clone();
        assert!(
            cache.get(&handle).is_none(),
            "but the item was not written into the new session"
        );
        let expired = h.expand(handle, Budget::default(), TargetModel::default());
        assert_eq!(expired.issues[0].kind, IssueKind::Expired);
    }

    #[test]
    fn expand_honours_a_text_only_target() {
        let (h, cache) = hunter_with(Arc::new(Fake));
        let handle = cache.insert(cache.session(), &shot("h-screen", 3)).unwrap();
        let out = h.expand(
            handle,
            Budget::default(),
            TargetModel {
                supports_images: false,
                ..TargetModel::default()
            },
        );
        assert!(out.bundle.evidence.is_empty());
        assert_eq!(out.issues[0].kind, IssueKind::Unsupported);
    }

    /// The D-group shape (spec §2.4.1②): a reader rung whose body is empty, a UI tree that
    /// answers with confidence, and a screen rung the ladder would otherwise never reach.
    struct LoginWall;

    fn short_reader() -> Evidence {
        Evidence {
            handle: EvidenceHandle("h-reader".into()),
            tier: Tier::Text,
            content: EvidenceContent::Text(format!(
                "schema: {}\nkind: webpage\nlocator.type: url\n\
                 locator.value: https://example.com/login\ncontent.freshness: live\n\
                 content.origin: live\ncontent.chars: 0\ncontent.included_chars: 0\n\
                 content.truncated: false\n---\n",
                protocols::api::READER_BLOCK_SCHEMA
            )),
            provenance: Provenance {
                tool: "readers".into(),
                source: Some("https://example.com/login".into()),
                at: SystemTime::UNIX_EPOCH,
                method: CaptureMethod::Adapter,
                confidence: Confidence::Low,
            },
            trust: Trust::Untrusted,
            redaction: Redaction {
                status: RedactionStatus::None,
            },
            cost: Budget::default(),
            estimate_tokens: None,
        }
    }

    impl ToolRegistryPort for LoginWall {
        fn catalog(&self) -> Vec<ToolManifest> {
            vec![
                ToolManifest {
                    name: "readers".into(),
                    description: "every reader".into(),
                    input_schema: serde_json::json!({}),
                    tier: Tier::Text,
                    side_effect: SideEffect::ReadsUserState,
                },
                tree_manifest(),
                ToolManifest {
                    name: "screenshot".into(),
                    description: "the display".into(),
                    input_schema: serde_json::json!({}),
                    tier: Tier::Screenshot,
                    side_effect: SideEffect::ReadsUserState,
                },
            ]
        }

        fn invoke(
            &self,
            tool: &str,
            _: &serde_json::Value,
            _: Budget,
            _: &Cancel,
        ) -> Result<ToolOutcome, ToolFailure> {
            match tool {
                "readers" => Ok(ToolOutcome::one(short_reader())),
                "ui_tree" => Ok(ToolOutcome::one(tree())),
                "screenshot" => Ok(ToolOutcome::one(shot("h-forced", 7))),
                other => panic!("{other} must not run"),
            }
        }
    }

    #[test]
    fn a_short_body_still_puts_the_screen_in_the_bundle() {
        // The acceptance is the bundle, not the trace: the forced rung's image must survive
        // assembly beside the reader's item and the answering tree.
        let h = hunter(Arc::new(LoginWall));
        let out = h.hunt(HuntRequest::default(), Budget::default(), Cancel::default());
        assert!(
            out.bundle
                .evidence
                .iter()
                .any(|item| matches!(&item.content, EvidenceContent::Image(_))),
            "the screen a short body needs reaches the bundle: {:?}",
            out.bundle.evidence
        );
        assert!(
            out.bundle
                .evidence
                .iter()
                .any(|item| item.tier == Tier::Text),
            "the reader's item is kept beside it: {:?}",
            out.bundle.evidence
        );
    }
}
