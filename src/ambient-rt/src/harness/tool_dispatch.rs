//! The first Tweakie tool and its execution seam (#430): `context.expand`.
//!
//! Read-only by construction: the tool resolves a handle in the ask's evidence cache, re-fits
//! the cached item to the budget and never captures again or touches the network. A policy
//! port runs before dispatch, so a refused call becomes a result with a note the model can
//! read — no panic and no silently empty result.

use std::sync::Arc;

use common::Cancel;
use contracts::{
    Budget, Issue, IssueKind, SideEffect, TargetModel, ToolCall, ToolResult, TweakieTool,
};
use media_manager::api::EvidenceCachePort;
use model_call::api::AgentToolSpec;

/// Executes one typed tool call. Synchronous and bounded: the first tool reads the in-memory
/// cache; the Job lane wraps it in a thread later (P4).
pub trait ToolDispatchPort: Send + Sync {
    fn call(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult;
}

/// The Workflow's budget and permission check (#210), kept beside the run's own limits: the
/// run bounds rounds and repeats, this decides whether one call may touch user state at all.
pub trait ToolPolicyPort: Send + Sync {
    fn allow(&self, call: &ToolCall, budget: Budget) -> Result<(), Issue>;
}

/// The name the model sees for the one tool Tweakie offers today (#430).
pub const CONTEXT_EXPAND: &str = "context.expand";

/// The provider-facing declaration of `context.expand`.
pub fn context_expand_spec() -> AgentToolSpec {
    AgentToolSpec {
        name: CONTEXT_EXPAND.into(),
        description: "Return the full cached item behind an evidence handle, re-fitted to the \
                      current budget. Read-only: it never captures the screen again."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": { "handle": { "type": "string" } },
            "required": ["handle"]
        }),
        side_effect: SideEffect::ReadsUserState,
    }
}

/// `context.expand` over the ask's evidence cache.
pub struct ContextExpand {
    pub cache: Arc<dyn EvidenceCachePort>,
    pub budget: Budget,
    pub target: TargetModel,
    pub supports_images: bool,
}

impl ToolDispatchPort for ContextExpand {
    fn call(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult {
        // A new variant forces its dispatch to be written here. The desktop reads are offered by
        // `DesktopTools`, which routes `context.expand` to this type, so they are never a valid
        // call here. An unknown call is answered, not run: the model gets an error result it can
        // correct.
        let handle = match &call.tool {
            TweakieTool::Expand { handle } => handle,
            TweakieTool::DesktopSnapshot { .. } | TweakieTool::DesktopRead { .. } => {
                return ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Unsupported,
                        "the desktop read tools are not run by the context-expand dispatcher",
                    ),
                );
            }
            // An offered tool with unusable arguments is a different mistake from a tool that
            // does not exist, and the note says which: the model can retry the first (#431
            // review F1). `Unknown` is never executed either way.
            TweakieTool::Unknown { name, .. } if name == CONTEXT_EXPAND => {
                return ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Failed,
                        format!(
                            "the call to `{CONTEXT_EXPAND}` was not run: its arguments did not \
                             parse or did not contain a string `handle`"
                        ),
                    ),
                );
            }
            TweakieTool::Unknown { name, .. } => {
                return ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Unsupported,
                        format!("the tool `{name}` is not one Tweakie offers"),
                    ),
                );
            }
        };
        if cancel.is_cancelled() {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Cancelled,
                    "the run was cancelled before the tool ran",
                ),
            );
        }
        if handle.0.trim().is_empty() {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(IssueKind::Failed, "context.expand needs an evidence handle"),
            );
        }
        let outcome = crate::hunt::expand(
            Arc::clone(&self.cache),
            handle.clone(),
            self.budget,
            self.target,
        );
        let mut bundle = outcome.bundle;
        // A text-only model is sent no image, whatever the cache holds (#430).
        probe::api::limit_ask_images(&mut bundle, self.supports_images);
        ToolResult {
            id: call.id.clone(),
            bundle,
            issues: outcome.issues,
            cached: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    use contracts::{
        CaptureMethod, Confidence, Evidence, EvidenceContent, EvidenceHandle, Image, ImageRegion,
        Provenance, Redaction, RedactionStatus, Tier, ToolCallId, Trust,
    };
    use media_manager::api::EvidenceCache;

    fn text_item(body: &str) -> Evidence {
        Evidence {
            handle: EvidenceHandle("h-0".into()),
            tier: Tier::Text,
            content: EvidenceContent::Text(body.into()),
            provenance: Provenance {
                tool: "page".into(),
                source: Some("Safari".into()),
                at: SystemTime::UNIX_EPOCH,
                method: CaptureMethod::Sensor,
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

    fn image_item() -> Evidence {
        Evidence {
            handle: EvidenceHandle("h-0".into()),
            tier: Tier::Screenshot,
            content: EvidenceContent::Image(Image {
                jpeg: vec![1, 2, 3],
                width: 4,
                height: 3,
                display: None,
                region: ImageRegion::FullDisplay,
                cursor: None,
            }),
            ..text_item("")
        }
    }

    fn expander(cache: Arc<EvidenceCache>, supports_images: bool) -> ContextExpand {
        ContextExpand {
            cache,
            budget: Budget {
                tokens: Some(4_000),
                time: Some(Duration::from_secs(2)),
                ..Budget::default()
            },
            target: TargetModel {
                supports_images,
                image_tokens: 1_600,
            },
            supports_images,
        }
    }

    fn call(handle: &str) -> ToolCall {
        ToolCall {
            id: ToolCallId("call-1".into()),
            tool: TweakieTool::Expand {
                handle: EvidenceHandle(handle.into()),
            },
        }
    }

    #[test]
    fn expand_returns_the_cached_item_under_the_requested_handle() {
        let cache = Arc::new(EvidenceCache::new());
        let handle = cache
            .insert(cache.session(), &text_item("full page text"))
            .unwrap();
        let outcome = expander(Arc::clone(&cache), true).call(&call(&handle.0), &Cancel::default());
        assert_eq!(outcome.id, ToolCallId("call-1".into()));
        assert!(outcome.cached);
        assert!(outcome.issues.is_empty(), "{:?}", outcome.issues);
        assert_eq!(outcome.bundle.evidence.len(), 1);
        assert_eq!(outcome.bundle.evidence[0].handle, handle);
    }

    #[test]
    fn expand_reads_only_the_cache_and_never_captures() {
        let cache = Arc::new(EvidenceCache::new());
        let handle = cache.insert(cache.session(), &text_item("body")).unwrap();
        let expander = expander(Arc::clone(&cache), true);
        let first = expander.call(&call(&handle.0), &Cancel::default());
        let second = expander.call(&call(&handle.0), &Cancel::default());
        assert!(first.cached && second.cached);
        assert_eq!(
            first.bundle, second.bundle,
            "the same cached item, byte for byte"
        );
    }

    #[test]
    fn an_unknown_handle_is_a_note_not_a_panic_or_an_empty_answer() {
        let cache = Arc::new(EvidenceCache::new());
        let outcome = expander(cache, true).call(&call("h-missing"), &Cancel::default());
        assert!(outcome.bundle.evidence.is_empty());
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].kind, IssueKind::Expired);
        assert_eq!(
            outcome.issues[0].handle.as_ref().map(|h| h.0.as_str()),
            Some("h-missing")
        );
    }

    #[test]
    fn an_empty_handle_is_refused_without_touching_the_cache() {
        let cache = Arc::new(EvidenceCache::new());
        let outcome = expander(cache, true).call(&call("  "), &Cancel::default());
        assert!(outcome.bundle.evidence.is_empty());
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].kind, IssueKind::Failed);
        assert!(!outcome.cached);
    }

    #[test]
    fn a_cancelled_run_runs_no_tool() {
        let cache = Arc::new(EvidenceCache::new());
        let handle = cache.insert(cache.session(), &text_item("body")).unwrap();
        let cancel = Cancel::default();
        cancel.cancel();
        let outcome = expander(cache, true).call(&call(&handle.0), &cancel);
        assert_eq!(outcome.issues[0].kind, IssueKind::Cancelled);
        assert!(outcome.bundle.evidence.is_empty());
    }

    #[test]
    fn a_text_only_model_gets_no_image_from_the_cache() {
        let cache = Arc::new(EvidenceCache::new());
        let handle = cache.insert(cache.session(), &image_item()).unwrap();
        let outcome = expander(cache, false).call(&call(&handle.0), &Cancel::default());
        assert!(
            !outcome
                .bundle
                .evidence
                .iter()
                .any(|item| matches!(item.content, EvidenceContent::Image(_))),
            "a text-only model is sent no image"
        );
    }

    #[test]
    fn an_unknown_tool_is_answered_and_never_runs() {
        // A name parse_tool could not turn into a typed tool: the dispatcher reports it and
        // still answers with a result the model can correct (#431).
        let cache = Arc::new(EvidenceCache::new());
        let call = ToolCall {
            id: ToolCallId("call-2".into()),
            tool: TweakieTool::Unknown {
                name: "web.search".into(),
                input: r#"{"q":"x"}"#.into(),
            },
        };
        let outcome = expander(cache, true).call(&call, &Cancel::default());
        assert_eq!(outcome.id, ToolCallId("call-2".into()));
        assert!(outcome.bundle.evidence.is_empty());
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].kind, IssueKind::Unsupported);
        assert!(outcome.issues[0].message.contains("web.search"));
        assert!(!outcome.cached);
    }

    #[test]
    fn an_offered_tool_with_bad_arguments_is_told_what_was_wrong() {
        // `context.expand` with a non-string handle parses to `Unknown`, but the note must not
        // claim the tool does not exist (#431 review F1).
        let cache = Arc::new(EvidenceCache::new());
        let call = ToolCall {
            id: ToolCallId("call-3".into()),
            tool: TweakieTool::Unknown {
                name: CONTEXT_EXPAND.into(),
                input: r#"{"h":1}"#.into(),
            },
        };
        let outcome = expander(cache, true).call(&call, &Cancel::default());
        assert!(outcome.bundle.evidence.is_empty());
        assert_eq!(outcome.issues.len(), 1);
        assert_eq!(outcome.issues[0].kind, IssueKind::Failed);
        assert!(outcome.issues[0].message.contains("handle"));
        assert!(!outcome.issues[0].message.contains("not one Tweakie offers"));
        assert!(!outcome.cached);
    }

    #[test]
    fn the_spec_declares_the_typed_handle_schema() {
        let spec = context_expand_spec();
        assert_eq!(spec.name, CONTEXT_EXPAND);
        assert_eq!(spec.side_effect, SideEffect::ReadsUserState);
        assert_eq!(spec.input_schema["required"][0], "handle");
    }
}
