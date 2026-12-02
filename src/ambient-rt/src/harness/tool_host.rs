//! The one dispatch entry point for the tools an `AgentRun` offers (P6 prep).
//!
//! A call is routed by its catalog name ([`contracts::ToolName`]) to the handler that owns it.
//! Handlers see only their own typed calls, and every malformed or unoffered name is answered
//! here in one place, so adding a tool means adding a handler beside these — not another route
//! string in every layer. Nothing in the host acts: P6's `act` joins it behind Guard.

use std::sync::Arc;

use common::Cancel;
use contracts::{Issue, IssueKind, ToolCall, ToolName, ToolResult, TweakieTool};
use driver::{CapturePolicy, OsDriver, SnapshotStore};

use crate::harness::desktop::{DesktopBinding, DesktopTools};
use crate::harness::tool_dispatch::{ContextExpand, ToolDispatchPort};

/// Every handler one run can reach, behind one [`ToolDispatchPort`].
pub struct ToolHost {
    expand: ContextExpand,
    desktop: DesktopTools,
}

impl ToolHost {
    pub fn new(
        expand: ContextExpand,
        driver: Arc<dyn OsDriver>,
        policy: CapturePolicy,
        binding: Option<DesktopBinding>,
    ) -> Self {
        // One snapshot store per run: `desktop.snapshot` writes it, `desktop.read` resolves
        // against it, and P6's `act` will resolve its `ActionTarget::Node` against the same one.
        let snapshots = Arc::new(SnapshotStore::new());
        Self {
            expand,
            desktop: DesktopTools::new(driver, policy, binding, snapshots),
        }
    }
}

impl ToolDispatchPort for ToolHost {
    fn call(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult {
        let name = call.tool.name();
        let Some(tool) = ToolName::parse(name) else {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    format!("the tool `{name}` is not one Tweakie offers"),
                ),
            );
        };
        // An offered tool with unusable arguments is a different mistake from a tool that does
        // not exist, and the note says which so the model can retry the first (#431 review F1).
        if matches!(call.tool, TweakieTool::Unknown { .. }) {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Failed,
                    format!(
                        "the call to `{name}` was not run: its arguments did not parse or were \
                         incomplete"
                    ),
                ),
            );
        }
        match tool {
            ToolName::ContextExpand => self.expand.call(call, cancel),
            ToolName::DesktopSnapshot | ToolName::DesktopRead => self.desktop.call(call, cancel),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use contracts::{
        Budget, EvidenceHandle, IssueKind, SnapshotScope, TargetModel, ToolCallId, TweakieTool,
    };
    use media_manager::api::EvidenceCache;

    use super::*;

    fn host() -> ToolHost {
        ToolHost::new(
            ContextExpand {
                cache: Arc::new(EvidenceCache::new()),
                budget: Budget::default(),
                target: TargetModel::default(),
                supports_images: false,
            },
            Arc::new(driver::UnsupportedDriver),
            CapturePolicy::default(),
            None,
        )
    }

    fn call(host: &ToolHost, tool: TweakieTool) -> ToolResult {
        host.call(
            &ToolCall {
                id: ToolCallId("call-1".into()),
                tool,
            },
            &Cancel::default(),
        )
    }

    #[test]
    fn a_catalog_tool_with_bad_arguments_is_told_what_was_wrong() {
        for name in [contracts::CONTEXT_EXPAND, contracts::DESKTOP_READ] {
            let result = call(
                &host(),
                TweakieTool::Unknown {
                    name: name.into(),
                    input: r#"{"h":1}"#.into(),
                },
            );
            assert_eq!(result.issues[0].kind, IssueKind::Failed, "{name}");
            assert!(
                result.issues[0].message.contains("did not parse"),
                "{name}: {}",
                result.issues[0].message
            );
            assert!(
                !result.issues[0].message.contains("not one Tweakie offers"),
                "{name}: {}",
                result.issues[0].message
            );
        }
    }

    #[test]
    fn an_unoffered_name_is_refused_and_echoed() {
        let result = call(
            &host(),
            TweakieTool::Unknown {
                name: "web.search".into(),
                input: "{}".into(),
            },
        );
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(result.issues[0].message.contains("web.search"));
    }

    #[test]
    fn each_catalog_tool_reaches_its_own_handler() {
        let host = host();
        // `context.expand` reaches the cache: a missing handle is an expired item, not an
        // unoffered tool.
        let expand = call(
            &host,
            TweakieTool::Expand {
                handle: EvidenceHandle("h-missing".into()),
            },
        );
        assert_eq!(expand.issues[0].kind, IssueKind::Expired);

        // `desktop.snapshot` reaches the desktop handler: with no binding it is refused for
        // that reason, not as an unoffered tool.
        let snapshot = call(
            &host,
            TweakieTool::DesktopSnapshot {
                scope: SnapshotScope::Foreground,
            },
        );
        assert_eq!(snapshot.issues[0].kind, IssueKind::PermissionDenied);
        assert!(snapshot.issues[0].message.contains("binding"));
    }

    #[test]
    fn the_declared_specs_are_exactly_the_catalog() {
        let names: Vec<_> = crate::harness::desktop::tool_specs()
            .into_iter()
            .map(|spec| spec.name)
            .collect();
        let expected: Vec<_> = ToolName::ALL
            .into_iter()
            .map(|tool| tool.as_str().to_owned())
            .collect();
        assert_eq!(names, expected);
    }
}
