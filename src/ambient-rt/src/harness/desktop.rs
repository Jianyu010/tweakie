//! The read-only desktop tools (P5): `desktop.snapshot` and `desktop.read`.
//!
//! One snapshot is current at a time. A node reference is only accepted inside that snapshot,
//! after the process, window and capture policy still check out. Nothing here clicks, types,
//! focuses, scrolls, moves a pointer or reads a pixel: the only OS read is the accessibility
//! tree through the driver's existing `ui_tree` seam.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use common::Cancel;
use contracts::{
    Budget, CaptureMethod, Confidence, ContextBundle, Evidence, EvidenceContent, EvidenceHandle,
    Issue, IssueKind, NodeRef, Provenance, Redaction, RedactionStatus, SideEffect, SnapshotId,
    SnapshotScope, Tier, ToolCall, ToolResult, Trust, TweakieTool,
};
use driver::{CapturePolicy, DriverError, Exclusion, OsDriver, UiNode, UiTreeRequest, WindowId};
use model_call::api::AgentToolSpec;

use crate::harness::tool_dispatch::{CONTEXT_EXPAND, ContextExpand, ToolDispatchPort};

/// The process and window an ask captured. The tools never read another window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopBinding {
    /// Stable app id sampled with the capture; a display name is not a key.
    pub app_id: Option<String>,
    pub pid: u32,
    /// The top-level window, where the platform names one for this pid.
    pub window: Option<WindowId>,
    /// The process creation stamp sampled with the capture, where the platform reports one.
    pub started_at: Option<u64>,
}

/// One accessibility-tree read, cached until the next snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct UiSnapshot {
    pub id: SnapshotId,
    pub window: Option<WindowId>,
    pub pid: u32,
    pub started_at: Option<u64>,
    pub captured_at: SystemTime,
    pub root: UiNode,
    pub truncated: bool,
    pub issues: Vec<Issue>,
}

pub const DESKTOP_SNAPSHOT: &str = "desktop.snapshot";
pub const DESKTOP_READ: &str = "desktop.read";

/// The provider-facing declaration of `desktop.snapshot`.
pub fn desktop_snapshot_spec() -> AgentToolSpec {
    AgentToolSpec {
        name: DESKTOP_SNAPSHOT.into(),
        description: "Read the captured window's accessibility tree. Returns one snapshot id \
                      and one line per element: a line starting with [id] can be read with \
                      desktop.read; [-] means the node has no addressable identity. Read-only: \
                      it never screenshots, focuses or moves the pointer."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "scope": { "type": "string", "enum": ["foreground", "bound-window"] }
            },
            "required": ["scope"]
        }),
        side_effect: SideEffect::ReadsUserState,
    }
}

/// The provider-facing declaration of `desktop.read`.
pub fn desktop_read_spec() -> AgentToolSpec {
    AgentToolSpec {
        name: DESKTOP_READ.into(),
        description: "Read one node's role, name, value and bounds from the snapshot that \
                      produced it. Fails when the snapshot expired, the reference is from \
                      another snapshot, or the node has no stable identity. Read-only."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "snapshot": { "type": "string" },
                "node": { "type": "string" }
            },
            "required": ["snapshot", "node"]
        }),
        side_effect: SideEffect::ReadsUserState,
    }
}

/// The three tools an `AgentRun` offers: the P2 expand plus P5's two reads.
pub fn tool_specs() -> Vec<AgentToolSpec> {
    vec![
        crate::harness::tool_dispatch::context_expand_spec(),
        desktop_snapshot_spec(),
        desktop_read_spec(),
    ]
}

/// `context.expand`, `desktop.snapshot` and `desktop.read` over one ask.
pub struct DesktopTools {
    expand: ContextExpand,
    driver: Arc<dyn OsDriver>,
    policy: CapturePolicy,
    binding: Option<DesktopBinding>,
    /// Only this snapshot is resolvable. A new snapshot replaces it, so an older reference is
    /// expired rather than mapped onto the new tree. An `Arc` lets a read clone the pointer
    /// instead of the whole tree, and release the lock before validating the binding (P5 review
    /// F4).
    current: Mutex<Option<Arc<UiSnapshot>>>,
}

impl DesktopTools {
    pub fn new(
        expand: ContextExpand,
        driver: Arc<dyn OsDriver>,
        policy: CapturePolicy,
        binding: Option<DesktopBinding>,
    ) -> Self {
        Self {
            expand,
            driver,
            policy,
            binding,
            current: Mutex::new(None),
        }
    }

    fn snapshot(&self, call: &ToolCall, cancel: &Cancel, scope: SnapshotScope) -> ToolResult {
        if cancel.is_cancelled() {
            return cancelled(call);
        }
        let Some(binding) = &self.binding else {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::PermissionDenied,
                    "desktop.snapshot needs the app and window this ask captured; this \
                     conversation has no live binding",
                ),
            );
        };
        if scope == SnapshotScope::BoundWindow && binding.window.is_none() {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::PermissionDenied,
                    "this app exposes no bound top-level window to snapshot",
                ),
            );
        }
        if let Err(issue) = self.check_binding(binding, "desktop.snapshot") {
            return ToolResult::failed(call.id.clone(), issue);
        }
        let request = UiTreeRequest {
            expected_pid: Some(binding.pid),
            expected_window: binding.window,
            expected_started_at: binding.started_at,
            ..UiTreeRequest::default()
        };
        let root = match self.driver.ui_tree(&request) {
            Ok(root) => root,
            Err(error) => return ToolResult::failed(call.id.clone(), issue_from(error)),
        };
        let now = SystemTime::now();
        let id = next_snapshot_id(now);
        let (tree_text, text_truncated) = protocols::api::render_snapshot_tree(&root);
        let tree_truncated = text_truncated || any_truncated(&root);
        let mut issues = Vec::new();
        if tree_truncated {
            issues.push(Issue::new(
                IssueKind::Downgraded,
                "the accessibility tree was truncated; unlisted nodes cannot be read",
            ));
        }
        let text = format!("snapshot {}\n{tree_text}", id.0);
        let evidence = evidence(
            DESKTOP_SNAPSHOT,
            root.name.as_deref(),
            text,
            EvidenceHandle(format!("snapshot:{}", id.0)),
            tree_truncated,
        );
        let snapshot = UiSnapshot {
            id,
            window: binding.window,
            pid: binding.pid,
            started_at: binding.started_at,
            captured_at: now,
            root,
            truncated: tree_truncated,
            issues: issues.clone(),
        };
        *self
            .current
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(Arc::new(snapshot));
        ToolResult {
            id: call.id.clone(),
            bundle: ContextBundle {
                evidence: vec![evidence],
                return_tail: None,
            },
            issues,
            cached: false,
        }
    }

    fn read(&self, call: &ToolCall, cancel: &Cancel, reference: &NodeRef) -> ToolResult {
        if cancel.is_cancelled() {
            return cancelled(call);
        }
        let snapshot = self
            .current
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let Some(snapshot) = snapshot else {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Expired,
                    "no snapshot is current; take a new desktop.snapshot",
                ),
            );
        };
        if snapshot.id != reference.snapshot {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Expired,
                    "the reference belongs to an expired snapshot; take a new desktop.snapshot",
                ),
            );
        }
        let Some(binding) = &self.binding else {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::PermissionDenied,
                    "this conversation has no live capture binding",
                ),
            );
        };
        if let Err(issue) = self.check_binding(binding, "desktop.read") {
            return ToolResult::failed(call.id.clone(), issue);
        }
        if let Err(issue) = self.check_foreground(binding, "desktop.read") {
            return ToolResult::failed(call.id.clone(), issue);
        }
        let matches = matching_nodes(&snapshot.root, &reference.node.0);
        let node = match matches.as_slice() {
            [] => {
                return ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Expired,
                        "the node is not in the current snapshot; take a new desktop.snapshot",
                    ),
                );
            }
            [node] if !node.id_is_fallback => *node,
            _ => {
                return ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Ambiguous,
                        "the reference is ambiguous: it does not name one stable node, so it \
                         was not mapped by position",
                    ),
                );
            }
        };
        // The shared renderer escapes and caps provider text exactly like the tree renderer, so
        // a name or value can never break the line or fill the result (P5 review F1).
        let (text, text_truncated) = protocols::api::render_node_detail(node, MAX_NODE_TEXT_CHARS);
        let mut issues = Vec::new();
        if text_truncated {
            issues.push(Issue::new(
                IssueKind::Downgraded,
                "the node text was capped; read again after the content changes",
            ));
        }
        let evidence = evidence(
            DESKTOP_READ,
            snapshot.root.name.as_deref(),
            text,
            EvidenceHandle(format!("node:{}#{}", snapshot.id.0, reference.node.0)),
            text_truncated,
        );
        ToolResult {
            id: call.id.clone(),
            bundle: ContextBundle {
                evidence: vec![evidence],
                return_tail: None,
            },
            issues,
            cached: false,
        }
    }

    /// The policy, pause and process/window checks shared by both tools. The driver's own
    /// `ui_tree` applies the foreground/source rule at snapshot time; `desktop.read` adds it
    /// explicitly through [`Self::check_foreground`].
    fn check_binding(
        &self,
        binding: &DesktopBinding,
        operation: &'static str,
    ) -> Result<(), Issue> {
        let exclusion = self
            .policy
            .exclusion_parts(binding.app_id.as_deref(), Some(binding.pid));
        if exclusion != Exclusion::Allowed {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                format!("{operation}: capture policy does not allow this app"),
            ));
        }
        match self.driver.capture_pause() {
            Ok(None) => {}
            Ok(Some(_)) => {
                return Err(Issue::new(
                    IssueKind::PermissionDenied,
                    format!("{operation}: capture is paused"),
                ));
            }
            // A driver without a pause seam cannot answer; the other gates still run.
            Err(DriverError::Unsupported { .. }) => {}
            Err(error) => return Err(issue_from(error)),
        }
        match self.driver.process_identity(binding.pid) {
            Ok(Some(identity)) => {
                if let (Some(expected), Some(current)) = (binding.started_at, identity.started_at)
                    && expected != current
                {
                    return Err(Issue::new(
                        IssueKind::Expired,
                        format!("{operation}: the process id was reused"),
                    ));
                }
            }
            Ok(None) => {
                return Err(Issue::new(
                    IssueKind::Expired,
                    format!("{operation}: the captured process is gone"),
                ));
            }
            // A platform without process identity still validates the window below.
            Err(DriverError::Unsupported { .. }) => {}
            Err(error) => return Err(issue_from(error)),
        }
        if let Some(window) = binding.window {
            match self.driver.window_exists(window, binding.pid) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(Issue::new(
                        IssueKind::Expired,
                        format!("{operation}: the captured window was closed"),
                    ));
                }
                Err(DriverError::Unsupported { .. }) => {}
                Err(error) => return Err(issue_from(error)),
            }
        }
        Ok(())
    }

    /// The app in front must still be the captured one, or Tweakie's own panel with the binding
    /// that lets a read see what was in front before the panel appeared (#418).
    fn check_foreground(
        &self,
        binding: &DesktopBinding,
        operation: &'static str,
    ) -> Result<(), Issue> {
        let app = self.driver.focused_app().map_err(issue_from)?;
        let exclusion = self.policy.exclusion(&app);
        let foreground_pid = app.pid.unwrap_or_default();
        driver::read_source(
            exclusion,
            foreground_pid,
            Some(binding.pid),
            binding.window,
            operation,
        )
        .map(|_| ())
        .map_err(issue_from)
    }
}

impl ToolDispatchPort for DesktopTools {
    fn call(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult {
        match &call.tool {
            TweakieTool::Expand { .. } => self.expand.call(call, cancel),
            TweakieTool::DesktopSnapshot { scope } => self.snapshot(call, cancel, *scope),
            TweakieTool::DesktopRead { reference } => self.read(call, cancel, reference),
            // A malformed `context.expand` is still a context-expand call: its dispatcher has the
            // tailored "arguments did not parse" note, which must not be replaced by the generic
            // "not one Tweakie offers" (P5 review F2).
            TweakieTool::Unknown { name, .. } if name == CONTEXT_EXPAND => {
                self.expand.call(call, cancel)
            }
            TweakieTool::Unknown { name, .. }
                if name == DESKTOP_SNAPSHOT || name == DESKTOP_READ =>
            {
                ToolResult::failed(
                    call.id.clone(),
                    Issue::new(
                        IssueKind::Failed,
                        format!(
                            "the call to `{name}` was not run: its arguments did not parse or \
                             were incomplete"
                        ),
                    ),
                )
            }
            TweakieTool::Unknown { name, .. } => ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    format!("the tool `{name}` is not one Tweakie offers"),
                ),
            ),
        }
    }
}

fn cancelled(call: &ToolCall) -> ToolResult {
    ToolResult::failed(
        call.id.clone(),
        Issue::new(
            IssueKind::Cancelled,
            "the run was cancelled before the tool ran",
        ),
    )
}

fn next_snapshot_id(now: SystemTime) -> SnapshotId {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let millis = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    SnapshotId(format!(
        "snap-{millis}-{}",
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ))
}

fn any_truncated(node: &UiNode) -> bool {
    node.truncated || node.children.iter().any(any_truncated)
}

fn matching_nodes<'a>(root: &'a UiNode, id: &str) -> Vec<&'a UiNode> {
    let mut found = Vec::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.id.as_ref().is_some_and(|own| own.0 == id) {
            found.push(node);
        }
        stack.extend(node.children.iter());
    }
    found
}

/// The bounded value an open-ended control may expose.
const MAX_NODE_TEXT_CHARS: usize = 4_096;

fn evidence(
    tool: &'static str,
    source: Option<&str>,
    text: String,
    handle: EvidenceHandle,
    low_confidence: bool,
) -> Evidence {
    Evidence {
        handle,
        tier: Tier::UiTree,
        content: EvidenceContent::Text(text),
        provenance: Provenance {
            tool: tool.into(),
            source: source
                .map(str::trim)
                .filter(|source| !source.is_empty())
                .map(str::to_owned),
            at: SystemTime::now(),
            method: CaptureMethod::UiTree,
            confidence: if low_confidence {
                Confidence::Low
            } else {
                Confidence::High
            },
        },
        trust: Trust::Untrusted,
        redaction: Redaction {
            status: RedactionStatus::None,
        },
        cost: Budget::default(),
        estimate_tokens: None,
    }
}

fn issue_from(error: DriverError) -> Issue {
    let kind = match &error {
        DriverError::Unsupported { .. } => IssueKind::Unsupported,
        DriverError::PermissionDenied(_) => IssueKind::PermissionDenied,
        DriverError::Expired { .. } => IssueKind::Expired,
        DriverError::Skipped { .. } => IssueKind::Downgraded,
        DriverError::HotKeyTaken(_) | DriverError::Os { .. } => IssueKind::Failed,
    };
    Issue::new(kind, error.to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use contracts::{TargetModel, ToolCallId};
    use driver::{
        CursorPosition, FocusedApp, HotKey, HotKeyCallback, HotKeyId, InputAction, PauseReason,
        Permission, PermissionStatus, Platform, ProcessIdentity, Screenshot, ScreenshotRequest,
        UiRole,
    };
    use media_manager::api::EvidenceCache;

    use super::*;

    const APP: &str = "app.test";
    const PID: u32 = 42;
    const WINDOW: WindowId = WindowId(7);

    struct Fixture {
        tree: UiNode,
        alive: bool,
        window_open: bool,
        paused: bool,
        current_started_at: Option<u64>,
        foreground_pid: u32,
        foreground_id: Option<String>,
    }

    struct Fake {
        state: Mutex<Fixture>,
        policy: CapturePolicy,
        performed: AtomicUsize,
        reads: AtomicUsize,
        requests: Mutex<Vec<UiTreeRequest>>,
    }

    impl Fake {
        fn new(tree: UiNode) -> Self {
            Self {
                state: Mutex::new(Fixture {
                    tree,
                    alive: true,
                    window_open: true,
                    paused: false,
                    current_started_at: Some(1_000),
                    foreground_pid: PID,
                    foreground_id: Some(APP.into()),
                }),
                policy: CapturePolicy::default(),
                performed: AtomicUsize::new(0),
                reads: AtomicUsize::new(0),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn set(&self, change: impl FnOnce(&mut Fixture)) {
            change(&mut self.state.lock().unwrap());
        }
    }

    impl OsDriver for Fake {
        fn platform(&self) -> Platform {
            Platform::Other
        }

        fn permissions(&self) -> Vec<PermissionStatus> {
            Vec::new()
        }

        fn request_permission(&self, _: Permission) -> driver::Result<()> {
            Err(DriverError::unsupported(
                "request_permission",
                Platform::Other,
            ))
        }

        fn focused_app(&self) -> driver::Result<FocusedApp> {
            let state = self.state.lock().unwrap();
            Ok(FocusedApp {
                id: state.foreground_id.clone(),
                pid: Some(state.foreground_pid),
                window: Some(WINDOW),
                ..FocusedApp::default()
            })
        }

        fn process_identity(&self, pid: u32) -> driver::Result<Option<ProcessIdentity>> {
            let state = self.state.lock().unwrap();
            if !state.alive || pid != PID {
                return Ok(None);
            }
            Ok(Some(ProcessIdentity {
                pid,
                started_at: state.current_started_at,
            }))
        }

        fn window_exists(&self, window: WindowId, pid: u32) -> driver::Result<bool> {
            let state = self.state.lock().unwrap();
            Ok(window == WINDOW && pid == PID && state.window_open)
        }

        fn selected_text(&self, _: Option<&FocusedApp>) -> driver::Result<Option<String>> {
            Ok(None)
        }

        fn browser_url(&self, _: &FocusedApp) -> driver::Result<Option<String>> {
            Ok(None)
        }

        fn cursor(&self) -> driver::Result<CursorPosition> {
            Err(DriverError::unsupported("cursor", Platform::Other))
        }

        fn screenshot(&self, _: &ScreenshotRequest) -> driver::Result<Screenshot> {
            Err(DriverError::unsupported("screenshot", Platform::Other))
        }

        fn ui_tree(&self, request: &UiTreeRequest) -> driver::Result<UiNode> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.requests.lock().unwrap().push(*request);
            Ok(self.state.lock().unwrap().tree.clone())
        }

        fn perform(&self, _: &InputAction) -> driver::Result<()> {
            self.performed.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn register_hotkey(&self, _: HotKey, _: HotKeyCallback) -> driver::Result<HotKeyId> {
            Err(DriverError::unsupported("register_hotkey", Platform::Other))
        }

        fn unregister_hotkey(&self, _: HotKeyId) -> driver::Result<()> {
            Ok(())
        }

        fn secret_get(&self, _: &str) -> driver::Result<Option<String>> {
            Ok(None)
        }

        fn secret_set(&self, _: &str, _: &str) -> driver::Result<()> {
            Ok(())
        }

        fn secret_delete(&self, _: &str) -> driver::Result<()> {
            Ok(())
        }

        fn capture_pause(&self) -> driver::Result<Option<PauseReason>> {
            Ok(self
                .state
                .lock()
                .unwrap()
                .paused
                .then_some(PauseReason::SecureInput))
        }
    }

    fn node(role: UiRole, name: &str, id: &str, fallback: bool) -> UiNode {
        UiNode {
            role,
            platform_role: "Test".into(),
            name: Some(name.into()),
            id: Some(contracts::NodeId(id.into())),
            id_is_fallback: fallback,
            enabled: true,
            ..UiNode::default()
        }
    }

    fn tree() -> UiNode {
        let mut root = node(UiRole::Window, "Notes", "uia-rt:1.0", false);
        root.children = vec![
            node(UiRole::Button, "Save", "uia-rt:1.1", false),
            node(UiRole::StaticText, "Line 1", "position:r/1", true),
        ];
        root
    }

    fn binding() -> DesktopBinding {
        DesktopBinding {
            app_id: Some(APP.into()),
            pid: PID,
            window: Some(WINDOW),
            started_at: Some(1_000),
        }
    }

    fn tools(fake: &std::sync::Arc<Fake>) -> DesktopTools {
        fake.policy.set(vec![APP.into()]);
        let expand = ContextExpand {
            cache: std::sync::Arc::new(EvidenceCache::new()),
            budget: Budget::default(),
            target: TargetModel::default(),
            supports_images: false,
        };
        DesktopTools::new(expand, fake.clone(), fake.policy.clone(), Some(binding()))
    }

    fn call(tools: &DesktopTools, tool: TweakieTool) -> ToolResult {
        tools.call(
            &ToolCall {
                id: ToolCallId("call-1".into()),
                tool,
            },
            &Cancel::default(),
        )
    }

    fn snapshot(tools: &DesktopTools) -> ToolResult {
        call(
            tools,
            TweakieTool::DesktopSnapshot {
                scope: SnapshotScope::Foreground,
            },
        )
    }

    fn snapshot_id(result: &ToolResult) -> SnapshotId {
        let EvidenceContent::Text(text) = &result.bundle.evidence[0].content else {
            panic!("snapshot evidence is text");
        };
        let id = text
            .lines()
            .next()
            .and_then(|line| line.strip_prefix("snapshot "))
            .expect("snapshot header");
        SnapshotId(id.into())
    }

    fn read(tools: &DesktopTools, snapshot: &SnapshotId, node: &str) -> ToolResult {
        call(
            tools,
            TweakieTool::DesktopRead {
                reference: NodeRef {
                    snapshot: snapshot.clone(),
                    node: contracts::NodeId(node.into()),
                },
            },
        )
    }

    fn text(result: &ToolResult) -> &str {
        match &result.bundle.evidence[0].content {
            EvidenceContent::Text(text) => text,
            _ => panic!("expected text evidence"),
        }
    }

    #[test]
    fn a_snapshot_addresses_stable_nodes_and_a_read_resolves_them() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);

        let taken = snapshot(&tools);
        assert!(taken.issues.is_empty(), "{:?}", taken.issues);
        assert_eq!(fake.reads.load(Ordering::Relaxed), 1);
        let request = fake.requests.lock().unwrap()[0];
        assert_eq!(request.expected_pid, Some(PID));
        assert_eq!(request.expected_window, Some(WINDOW));
        assert_eq!(request.expected_started_at, Some(1_000));
        assert!(
            text(&taken).contains("[uia-rt:1.1] Button \"Save\""),
            "{}",
            text(&taken)
        );
        assert!(
            text(&taken).contains("[-] StaticText \"Line 1\""),
            "{}",
            text(&taken)
        );

        let id = snapshot_id(&taken);
        let read = read(&tools, &id, "uia-rt:1.1");
        assert!(read.issues.is_empty(), "{:?}", read.issues);
        assert!(text(&read).contains("role: Button"), "{}", text(&read));
        assert!(
            text(&read).contains("platform: \"Test\""),
            "{}",
            text(&read)
        );
        assert!(text(&read).contains("name: \"Save\""), "{}", text(&read));
        // Read-only: no action and no second tree walk.
        assert_eq!(fake.performed.load(Ordering::Relaxed), 0);
        assert_eq!(fake.reads.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_read_escapes_and_caps_provider_text() {
        let mut root = node(UiRole::Window, "Notes", "uia-rt:1.0", false);
        let mut button = node(UiRole::Button, "line\nbreak", "uia-rt:9.9", false);
        button.platform_role = "P".repeat(400);
        button.value = Some("v".repeat(MAX_NODE_TEXT_CHARS + 100));
        root.children = vec![button];
        let fake = std::sync::Arc::new(Fake::new(root));
        let tools = tools(&fake);

        let id = snapshot_id(&snapshot(&tools));
        let read = read(&tools, &id, "uia-rt:9.9");
        let text = text(&read);

        // The name is escaped, so it stays on its own line and cannot forge another field.
        assert!(text.contains("name: \"line\\nbreak\""), "{text}");
        assert!(
            text.lines().any(|line| line.starts_with("platform: \"")),
            "{text}"
        );
        assert!(text.contains('…'), "long fields are clipped: {text}");
        let value_line = text
            .lines()
            .find(|line| line.starts_with("value: "))
            .expect("value line");
        assert!(value_line.ends_with("…\""), "{value_line}");
        assert!(
            value_line.chars().count() <= MAX_NODE_TEXT_CHARS + 10,
            "the value is bounded: {} chars",
            value_line.chars().count()
        );
        assert_eq!(read.issues[0].kind, IssueKind::Downgraded);
    }

    #[test]
    fn a_malformed_context_expand_keeps_its_tailored_note() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);

        let result = call(
            &tools,
            TweakieTool::Unknown {
                name: CONTEXT_EXPAND.into(),
                input: "{not json".into(),
            },
        );

        assert_eq!(result.issues[0].kind, IssueKind::Failed);
        assert!(
            result.issues[0].message.contains("did not parse"),
            "{:?}",
            result.issues[0]
        );
    }

    #[test]
    fn an_older_or_unknown_reference_is_expired_not_remapped() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let first = snapshot_id(&snapshot(&tools));
        let second = snapshot_id(&snapshot(&tools));

        assert_ne!(first, second);
        assert_eq!(
            read(&tools, &first, "uia-rt:1.1").issues[0].kind,
            IssueKind::Expired
        );
        assert_eq!(
            read(&tools, &second, "uia-rt:9.9").issues[0].kind,
            IssueKind::Expired
        );
    }

    #[test]
    fn a_fallback_or_duplicate_identity_is_ambiguous() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let id = snapshot_id(&snapshot(&tools));

        let fallback = read(&tools, &id, "position:r/1");
        assert_eq!(fallback.issues[0].kind, IssueKind::Ambiguous);
        assert!(fallback.issues[0].message.contains("stable node"));
    }

    #[test]
    fn a_closed_window_paused_capture_or_reused_pid_expires_the_snapshot() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let id = snapshot_id(&snapshot(&tools));

        fake.set(|state| state.window_open = false);
        assert_eq!(
            read(&tools, &id, "uia-rt:1.1").issues[0].kind,
            IssueKind::Expired
        );

        fake.set(|state| {
            state.window_open = true;
            state.current_started_at = Some(2_000);
        });
        assert_eq!(
            read(&tools, &id, "uia-rt:1.1").issues[0].kind,
            IssueKind::Expired
        );

        fake.set(|state| {
            state.current_started_at = Some(1_000);
            state.paused = true;
        });
        assert_eq!(
            read(&tools, &id, "uia-rt:1.1").issues[0].kind,
            IssueKind::PermissionDenied
        );
    }

    #[test]
    fn the_policy_and_a_missing_binding_refuse_the_tools() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        fake.policy.set(vec![APP.into()]);
        let expand = ContextExpand {
            cache: std::sync::Arc::new(EvidenceCache::new()),
            budget: Budget::default(),
            target: TargetModel::default(),
            supports_images: false,
        };
        let unbound = DesktopTools::new(expand, fake.clone(), fake.policy.clone(), None);
        assert_eq!(
            snapshot(&unbound).issues[0].kind,
            IssueKind::PermissionDenied
        );

        let denied_fake = std::sync::Arc::new(Fake::new(tree()));
        let denied = DesktopTools::new(
            ContextExpand {
                cache: std::sync::Arc::new(EvidenceCache::new()),
                budget: Budget::default(),
                target: TargetModel::default(),
                supports_images: false,
            },
            denied_fake.clone(),
            denied_fake.policy.clone(),
            Some(binding()),
        );
        assert_eq!(
            snapshot(&denied).issues[0].kind,
            IssueKind::PermissionDenied
        );
        assert_eq!(denied_fake.reads.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_foreground_change_or_a_non_initialized_window_is_refused() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let id = snapshot_id(&snapshot(&tools));

        fake.set(|state| state.foreground_pid = PID + 1);
        let moved = read(&tools, &id, "uia-rt:1.1");
        assert_eq!(moved.issues[0].kind, IssueKind::Failed);
        assert!(
            moved.issues[0].message.contains("foreground"),
            "{}",
            moved.issues[0].message
        );

        // Tweakie's own panel in front is accepted only through the captured window binding.
        fake.set(|state| state.foreground_pid = std::process::id());
        assert!(read(&tools, &id, "uia-rt:1.1").issues.is_empty());

        let unbound_window = DesktopBinding {
            window: None,
            ..binding()
        };
        let fake = std::sync::Arc::new(Fake::new(tree()));
        fake.policy.set(vec![APP.into()]);
        let tools = DesktopTools::new(
            ContextExpand {
                cache: std::sync::Arc::new(EvidenceCache::new()),
                budget: Budget::default(),
                target: TargetModel::default(),
                supports_images: false,
            },
            fake.clone(),
            fake.policy.clone(),
            Some(unbound_window),
        );
        let bounded = call(
            &tools,
            TweakieTool::DesktopSnapshot {
                scope: SnapshotScope::BoundWindow,
            },
        );
        assert_eq!(bounded.issues[0].kind, IssueKind::PermissionDenied);
    }

    #[test]
    fn a_truncated_tree_is_reported_and_marked_low_confidence() {
        let mut truncated = tree();
        truncated.truncated = true;
        let fake = std::sync::Arc::new(Fake::new(truncated));
        let tools = tools(&fake);

        let taken = snapshot(&tools);
        assert_eq!(taken.issues.len(), 1);
        assert_eq!(taken.issues[0].kind, IssueKind::Downgraded);
        assert_eq!(
            taken.bundle.evidence[0].provenance.confidence,
            contracts::Confidence::Low
        );
    }

    #[test]
    fn a_cancelled_call_runs_nothing() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let cancel = Cancel::default();
        cancel.cancel();
        let result = tools.call(
            &ToolCall {
                id: ToolCallId("call-1".into()),
                tool: TweakieTool::DesktopSnapshot {
                    scope: SnapshotScope::Foreground,
                },
            },
            &cancel,
        );
        assert_eq!(result.issues[0].kind, IssueKind::Cancelled);
        assert_eq!(fake.reads.load(Ordering::Relaxed), 0);
    }
}
