//! The one dispatch entry point for the tools an `AgentRun` offers (P6 prep).
//!
//! A call is routed by its catalog name ([`contracts::ToolName`]) to the handler that owns it.
//! Handlers see only their own typed calls, and every malformed or unoffered name is answered
//! here in one place, so adding a tool means adding a handler beside these — not another route
//! string in every layer. Nothing in the host acts: `desktop.act` joins it behind Guard.

use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use common::Cancel;
use contracts::{Issue, IssueKind, ToolCall, ToolName, ToolResult, TweakieTool};
use driver::{CapturePolicy, OsDriver, SnapshotStore};
use engines::api::{Engines, QuietNodeEngine, quiet_rung};
use guard::api::Guard;

use crate::harness::act::{ActTools, ActionOffer, ActionRenewal};
use crate::harness::content::{
    ContentOffer, ContentReadPort, ContentTools, ContentWritePort, WorkspaceReadPort,
};
use crate::harness::desktop::{ActionGate, DesktopBinding, DesktopTools};
use crate::harness::tool_dispatch::ToolDispatchPort;
use crate::tool_eval::{CallNote, ToolMetrics, outcome_of};

/// Every handler one run can reach, behind one [`ToolDispatchPort`].
pub struct ToolHost {
    content: ContentTools,
    desktop: DesktopTools,
    act: ActTools,
    gate: ActionGate,
    /// The same write port the content tools use, so a click reruns the held request.
    content_write: Arc<dyn ContentWritePort>,
    /// The evaluation timeline, when the app records one. Metadata only; recording never changes
    /// a call's answer.
    metrics: Option<Arc<Mutex<ToolMetrics>>>,
}

impl ToolHost {
    pub fn new(
        driver: Arc<dyn OsDriver>,
        policy: CapturePolicy,
        binding: Option<DesktopBinding>,
        workspace: Arc<dyn WorkspaceReadPort>,
        content: Arc<dyn ContentReadPort>,
        content_write: Arc<dyn ContentWritePort>,
        guard: Arc<Guard>,
    ) -> Self {
        // One snapshot store per run: `desktop.snapshot` writes it, `desktop.read` resolves
        // against it, and `act` resolves its `ActionTarget::Node` against the same one, so a
        // reference the model read is the one the action re-checks.
        let snapshots = Arc::new(SnapshotStore::new());
        let resolver: Arc<dyn driver::SnapshotResolver> = snapshots.clone();
        let engines = Arc::new(Engines::new(
            guard,
            vec![Box::new(QuietNodeEngine::new(
                Arc::clone(&driver),
                resolver,
                quiet_rung(),
            ))],
        ));
        let gate = ActionGate::new(Arc::clone(&driver), policy.clone(), binding.clone());
        let act = ActTools::new(
            engines,
            gate.clone(),
            snapshots.clone(),
            Arc::new(Mutex::new(None)),
        );
        Self {
            content: ContentTools::new(workspace, content, Arc::clone(&content_write)),
            desktop: DesktopTools::new(driver, policy, binding, snapshots),
            act,
            gate,
            content_write,
            metrics: None,
        }
    }

    /// Records every call this host dispatches into `metrics` for the evaluation. The calls'
    /// answers are unaffected.
    pub fn with_metrics(mut self, metrics: Arc<Mutex<ToolMetrics>>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// The engine ladder of this run, so the panel can run a confirmed ticket through the same
    /// registry (and the same snapshot store) that offered it.
    pub fn engines(&self) -> Arc<Engines> {
        self.act.engines()
    }

    /// The capture gates of this run, so the panel can re-check them at confirmation time.
    pub fn action_gate(&self) -> ActionGate {
        self.gate.clone()
    }

    /// The store and gates a renewal needs, so a confirmed or authorized scroll or open-menu —
    /// which the panel dispatches through the registry directly — still renews the same store.
    pub fn action_renewal(&self) -> ActionRenewal {
        self.act.action_renewal()
    }

    /// The action report waiting for the user's confirmation, for the panel only.
    pub fn take_action_offer(&self) -> Option<ActionOffer> {
        self.act.take_offer()
    }

    /// The content write waiting for the user's authorization, for the panel only.
    pub fn take_content_offer(&self) -> Option<ContentOffer> {
        self.content.take_offer()
    }

    /// The write port the content tools delegate to, so the panel's authorization click runs the
    /// held request through the same adapter.
    pub fn content_write(&self) -> Arc<dyn ContentWritePort> {
        Arc::clone(&self.content_write)
    }
}

impl ToolHost {
    /// Routes one call to its handler, with what the handler classified beyond the tool result.
    fn route(&self, call: &ToolCall, cancel: &Cancel) -> (ToolResult, Option<CallNote>) {
        let name = call.tool.name();
        let Some(tool) = ToolName::parse(name) else {
            return (
                ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Unsupported,
                        format!("the tool `{name}` is not one Tweakie offers"),
                    ),
                ),
                None,
            );
        };
        // An offered tool with unusable arguments is a different mistake from a tool that does
        // not exist, and the note names the argument to correct so the model can retry it
        // instead of repeating the same call (#431 review F1, #579).
        if let TweakieTool::Unknown { problem, .. } = &call.tool {
            return (
                ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Failed,
                        format!("the call to `{name}` was not run: {problem}"),
                    ),
                ),
                None,
            );
        }
        match tool {
            ToolName::WorkspaceCurrent | ToolName::ContentRead | ToolName::ContentEdit => {
                self.content.call_noted(call, cancel)
            }
            ToolName::DesktopSnapshot | ToolName::DesktopRead | ToolName::DesktopWindows => {
                (self.desktop.call(call, cancel), None)
            }
            ToolName::DesktopAct => (self.act.call(call, cancel), None),
        }
    }

    /// Records one dispatched call into the evaluation timeline, when the app keeps one.
    fn record(
        &self,
        call: &ToolCall,
        result: &ToolResult,
        note: Option<CallNote>,
        started: Instant,
    ) {
        let Some(metrics) = &self.metrics else {
            return;
        };
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let outcome = note
            .and_then(|note| note.outcome)
            .unwrap_or_else(|| outcome_of(result));
        metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .record_call(
                SystemTime::now(),
                call.tool.name(),
                note.and_then(|note| note.detail),
                outcome,
                latency_ms,
                note.and_then(|note| note.undo_closed),
            );
    }
}

impl ToolDispatchPort for ToolHost {
    fn call(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult {
        let started = Instant::now();
        let (result, note) = self.route(call, cancel);
        self.record(call, &result, note, started);
        result
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use contracts::{
        ContentEditRequest, ContentRef, ContentSource, DocumentId, EditMode, EditOp,
        InsertPosition, IssueKind, SnapshotScope, TargetAnchor, TargetHash, TargetVersion,
        ToolCallId, TweakieTool, WorkspaceId,
    };

    use super::*;
    use crate::harness::content::{
        ContentApplied, ContentApply, ContentApplyEffects, ContentApplyRequest,
    };

    /// The default policy grants nothing, which is what a host with no configured grant has.
    struct NoPolicy;

    impl guard::api::ActionPolicyPort for NoPolicy {
        fn policy(&self) -> contracts::ActionPolicy {
            contracts::ActionPolicy::default()
        }

        fn set_stopped(&self, _: bool) -> Result<(), Issue> {
            Ok(())
        }
    }

    struct NoAudit;

    impl guard::api::AuditPort for NoAudit {
        fn append(&self, _: contracts::TraceEvent) -> Result<(), Issue> {
            Ok(())
        }
    }

    fn guard() -> Arc<Guard> {
        Arc::new(Guard::new(Arc::new(NoPolicy), Arc::new(NoAudit)))
    }

    /// No workspace adapter: `workspace.current` answers that this ask has none.
    struct NoWorkspace;

    impl WorkspaceReadPort for NoWorkspace {
        fn current(&self, _: &Cancel) -> crate::harness::content::WorkspaceRead {
            crate::harness::content::WorkspaceRead::NotWorkspace
        }
    }

    /// No content adapter: `content.read` answers that this ask has none.
    struct NoContent;

    impl ContentReadPort for NoContent {
        fn read(
            &self,
            _: &crate::harness::content::ContentReadRequest,
            _: &Cancel,
        ) -> crate::harness::content::ContentRead {
            crate::harness::content::ContentRead::NotWorkspace
        }
    }

    /// No write adapter: `content.edit(mode=apply)` answers that this ask has none.
    struct NoWrite;

    impl ContentWritePort for NoWrite {
        fn apply(
            &self,
            _: &crate::harness::content::ContentApplyRequest,
            _: &Cancel,
        ) -> crate::harness::content::ContentApply {
            crate::harness::content::ContentApply::NotWorkspace
        }
    }

    fn host() -> ToolHost {
        ToolHost::new(
            Arc::new(driver::UnsupportedDriver),
            CapturePolicy::default(),
            None,
            Arc::new(NoWorkspace),
            Arc::new(NoContent),
            Arc::new(NoWrite),
            guard(),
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
        for name in [contracts::CONTENT_READ, contracts::DESKTOP_READ] {
            let result = call(
                &host(),
                TweakieTool::Unknown {
                    name: name.into(),
                    input: r#"{"h":1}"#.into(),
                    problem: "missing required argument `ref`".into(),
                },
            );
            assert_eq!(result.issues[0].kind, IssueKind::Failed, "{name}");
            assert!(
                result.issues[0]
                    .message
                    .contains("missing required argument `ref`"),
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
                problem: "`web.search` is not a tool this run offers".into(),
            },
        );
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(result.issues[0].message.contains("web.search"));
    }

    #[test]
    fn each_catalog_tool_reaches_its_own_handler() {
        let host = host();
        // The content handler answers a read as unsupported until an adapter is wired, naming
        // the tool — not the pre-dispatch "not one Tweakie offers".
        let current = call(&host, TweakieTool::WorkspaceCurrent);
        assert_eq!(current.issues[0].kind, IssueKind::Unsupported);
        assert!(current.issues[0].message.contains("document workspace"));

        let read = call(
            &host,
            TweakieTool::ContentRead {
                target: None,
                range: None,
                workspace: None,
                reference: None,
                cursor: None,
            },
        );
        assert_eq!(read.issues[0].kind, IssueKind::Unsupported);
        assert!(read.issues[0].message.contains("document workspace"));

        // `desktop.snapshot` reaches the desktop handler: with no binding it is refused for
        // that reason, not as an unoffered tool.
        let snapshot = call(
            &host,
            TweakieTool::DesktopSnapshot {
                scope: SnapshotScope::Foreground,
                background: false,
            },
        );
        assert_eq!(snapshot.issues[0].kind, IssueKind::PermissionDenied);
        assert!(snapshot.issues[0].message.contains("binding"));
    }

    #[test]
    fn desktop_act_reaches_its_own_handler_and_explains_its_target() {
        let act = |target| TweakieTool::DesktopAct {
            request: contracts::ActionRequest {
                verb: "invoke".into(),
                target,
                args: serde_json::json!({}),
            },
            mode: contracts::ActMode::Inline,
        };
        // A missing target is the act handler's answer, not "not one Tweakie offers".
        let result = call(&host(), act(None));
        assert_eq!(result.issues[0].kind, IssueKind::Unsupported);
        assert!(result.issues[0].message.contains("node target"));
        assert!(result.action.is_some(), "an act result carries a summary");

        // A node reference with no snapshot expires before Guard is asked.
        let result = call(
            &host(),
            act(Some(contracts::ActionTarget::Node(contracts::NodeRef {
                snapshot: contracts::SnapshotId("s-1".into()),
                node: contracts::NodeId("uia-rt:1.2".into()),
            }))),
        );
        assert_eq!(result.issues[0].kind, IssueKind::Expired);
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

    struct FakeWrite(ContentApply);

    impl ContentWritePort for FakeWrite {
        fn apply(&self, _: &ContentApplyRequest, _: &Cancel) -> ContentApply {
            self.0.clone()
        }
    }

    fn metrics_host(
        content: Arc<dyn ContentReadPort>,
        write: Arc<dyn ContentWritePort>,
    ) -> (ToolHost, Arc<Mutex<ToolMetrics>>) {
        let metrics = Arc::new(Mutex::new(ToolMetrics::new()));
        let host = ToolHost::new(
            Arc::new(driver::UnsupportedDriver),
            CapturePolicy::default(),
            None,
            Arc::new(NoWorkspace),
            content,
            write,
            guard(),
        )
        .with_metrics(Arc::clone(&metrics));
        (host, metrics)
    }

    fn apply_request() -> ContentEditRequest {
        ContentEditRequest {
            reference: ContentRef("word:ref:selection:120".into()),
            op: EditOp::Replace,
            value: "shorter".into(),
            mode: EditMode::Apply,
            position: InsertPosition::Before,
            expected_version: Some(TargetVersion {
                workspace_id: WorkspaceId("word".into()),
                document_id: DocumentId("C:/docs/report.docx".into()),
                target_anchor: TargetAnchor("text_range:120".into()),
                target_hash: TargetHash("sha1:raw".into()),
            }),
            proposal_id: None,
        }
    }

    #[test]
    fn every_dispatched_tool_records_a_line_with_its_catalog_name() {
        let (host, metrics) = metrics_host(Arc::new(NoContent), Arc::new(NoWrite));
        call(&host, TweakieTool::WorkspaceCurrent);
        call(
            &host,
            TweakieTool::ContentRead {
                workspace: None,
                target: None,
                range: None,
                reference: None,
                cursor: None,
            },
        );
        call(
            &host,
            TweakieTool::ContentEdit {
                request: ContentEditRequest {
                    reference: ContentRef("word:ref:selection:120".into()),
                    op: EditOp::Replace,
                    value: "shorter".into(),
                    mode: EditMode::Propose,
                    position: InsertPosition::Before,
                    expected_version: None,
                    proposal_id: None,
                },
            },
        );
        call(
            &host,
            TweakieTool::DesktopSnapshot {
                scope: SnapshotScope::Foreground,
                background: false,
            },
        );
        call(
            &host,
            TweakieTool::DesktopRead {
                reference: contracts::NodeRef {
                    snapshot: contracts::SnapshotId("s-1".into()),
                    node: contracts::NodeId("uia-rt:1.2".into()),
                },
                background: false,
            },
        );
        call(&host, TweakieTool::DesktopWindows);
        call(
            &host,
            TweakieTool::DesktopAct {
                request: contracts::ActionRequest {
                    verb: "invoke".into(),
                    target: None,
                    args: serde_json::json!({}),
                },
                mode: contracts::ActMode::Inline,
            },
        );

        let summary = metrics.lock().unwrap().summary();
        let rows: Vec<_> = summary
            .tools
            .iter()
            .map(|row| (row.tool.as_str(), row.detail.as_deref()))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("content.edit", Some("propose")),
                ("content.read", None),
                ("desktop.act", None),
                ("desktop.read", None),
                ("desktop.snapshot", None),
                ("desktop.windows", None),
                ("workspace.current", None),
            ],
            "one line for every catalog tool, with no per-tool metrics code"
        );
        let row = |tool: &str| summary.tools.iter().find(|row| row.tool == tool).unwrap();
        assert_eq!(row("workspace.current").stats.unsupported, 1);
        assert_eq!(row("workspace.current").stats.tries, 1);
        assert_eq!(row("content.edit").stats.unsupported, 1);
        assert_eq!(row("desktop.act").stats.unsupported, 1);
    }

    #[test]
    fn a_content_apply_keeps_conflict_and_undo_coverage() {
        let (host, metrics) = metrics_host(
            Arc::new(NoContent),
            Arc::new(FakeWrite(ContentApply::Conflict(Issue::new(
                IssueKind::Failed,
                "the target changed since it was read; it was not written",
            )))),
        );
        call(
            &host,
            TweakieTool::ContentEdit {
                request: apply_request(),
            },
        );
        let summary = metrics.lock().unwrap().summary();
        let row = &summary.tools[0];
        assert_eq!(
            (row.tool.as_str(), row.detail.as_deref()),
            ("content.edit", Some("apply"))
        );
        assert_eq!(row.stats.tries, 1);
        assert_eq!(row.stats.conflict, 1);
        assert_eq!(row.stats.failed, 0);
        assert_eq!(row.stats.not_done, 0);
        assert_eq!(summary.conflicts(), 1);

        let applied = ContentApply::Applied(ContentApplied {
            reference: ContentRef("r-1".into()),
            version: None,
            source: ContentSource::Com,
            rung: "word-range".into(),
            verified: true,
            undo_record_closed: false,
            effects: ContentApplyEffects {
                focus_changed: false,
                selection_known: false,
                selection_start: 0,
                selection_end: 0,
            },
        });
        let (host, metrics) = metrics_host(Arc::new(NoContent), Arc::new(FakeWrite(applied)));
        call(
            &host,
            TweakieTool::ContentEdit {
                request: apply_request(),
            },
        );
        let summary = metrics.lock().unwrap().summary();
        assert_eq!(summary.tools[0].stats.ok, 1);
        // The applied line carried that the undo record stayed open.
        assert_eq!(summary.undo_coverage(), Some(0.0));
    }
}
