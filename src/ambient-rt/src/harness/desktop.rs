//! The read-only desktop tools (P5): `desktop.snapshot` and `desktop.read`.
//!
//! One snapshot is current at a time, held in the driver's [`SnapshotStore`]. A node reference
//! is only accepted inside that snapshot, after the process, window and capture policy still
//! check out. Nothing here clicks, types, focuses, scrolls, moves a pointer or reads a pixel:
//! the only OS read is the accessibility tree through the driver's existing `ui_tree` seam.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use common::Cancel;
use contracts::{
    ACT, Budget, CaptureMethod, Confidence, ContextBundle, Evidence, EvidenceContent,
    EvidenceHandle, Issue, IssueKind, NodeRef, Provenance, Redaction, RedactionStatus, SideEffect,
    SnapshotId, SnapshotScope, Tier, ToolCall, ToolResult, Trust, TweakieTool,
};
use driver::{
    CapturePolicy, DriverError, Exclusion, NodeResolution, OsDriver, SnapshotResolver,
    SnapshotStore, UiNode, UiSnapshot, UiTreeRequest, WindowId,
};
use model_call::api::AgentToolSpec;

use crate::harness::tool_dispatch::ToolDispatchPort;

pub use contracts::{CONTEXT_HUNT, DESKTOP_READ, DESKTOP_SNAPSHOT};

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

/// The provider-facing declaration of `context.hunt`.
pub fn context_hunt_spec() -> AgentToolSpec {
    AgentToolSpec {
        name: CONTEXT_HUNT.into(),
        description: "Search the captured window's accessibility tree for elements relevant to \
                      a goal, without a new screen capture. Returns one snapshot id and up to 8 \
                      matching element lines; a line starting with [id] can be read with \
                      desktop.read. Read-only: it never screenshots, focuses or moves the \
                      pointer."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "goal": {
                    "type": "string",
                    "description": "Words describing what to find, such as \"save button\"."
                }
            },
            "required": ["goal"]
        }),
        side_effect: SideEffect::ReadsUserState,
    }
}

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

/// The tools an `AgentRun` offers: the P2 expand and hunt, P5's two reads and P6's one write,
/// in the catalog's order.
pub fn tool_specs() -> Vec<AgentToolSpec> {
    vec![
        crate::harness::tool_dispatch::context_expand_spec(),
        context_hunt_spec(),
        desktop_snapshot_spec(),
        desktop_read_spec(),
        crate::harness::act::act_spec(),
    ]
}

/// `desktop.snapshot` and `desktop.read` over one ask.
///
/// It owns no expansion and no route table: [`crate::harness::tool_host::ToolHost`] dispatches
/// every call by its catalog name, so this handler sees only its own typed calls. The snapshot
/// store is shared with the host (P6's `act` resolves against the same store).
pub struct DesktopTools {
    driver: Arc<dyn OsDriver>,
    policy: CapturePolicy,
    binding: Option<DesktopBinding>,
    /// Only this snapshot is resolvable. A new snapshot replaces it, so an older reference is
    /// expired rather than mapped onto the new tree.
    snapshots: Arc<SnapshotStore>,
}

impl DesktopTools {
    pub fn new(
        driver: Arc<dyn OsDriver>,
        policy: CapturePolicy,
        binding: Option<DesktopBinding>,
        snapshots: Arc<SnapshotStore>,
    ) -> Self {
        Self {
            driver,
            policy,
            binding,
            snapshots,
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
        if let Err(issue) = self.check_binding(binding, DESKTOP_SNAPSHOT) {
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
            max_depth: request.max_depth,
            max_nodes: request.max_nodes,
        };
        self.snapshots.replace(snapshot);
        ToolResult {
            id: call.id.clone(),
            bundle: ContextBundle {
                evidence: vec![evidence],
                return_tail: None,
            },
            issues,
            cached: false,
            action: None,
        }
    }

    fn read(&self, call: &ToolCall, cancel: &Cancel, reference: &NodeRef) -> ToolResult {
        if cancel.is_cancelled() {
            return cancelled(call);
        }
        let (snapshot, node_id) = match self.snapshots.resolve(reference) {
            NodeResolution::Found { snapshot, node } => (snapshot, node),
            NodeResolution::Expired(expiry) => {
                return ToolResult::failed(
                    call.id.clone(),
                    Issue::new(IssueKind::Expired, expiry_note(expiry)),
                );
            }
            NodeResolution::Ambiguous => {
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
        let Some(node) = snapshot.node(&node_id) else {
            // `resolve` guarantees the node exists; fail closed if that rule ever changes.
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Expired,
                    "the node is not in the current snapshot; take a new desktop.snapshot",
                ),
            );
        };
        let Some(binding) = &self.binding else {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::PermissionDenied,
                    "this conversation has no live capture binding",
                ),
            );
        };
        if let Err(issue) = self.check_binding(binding, DESKTOP_READ) {
            return ToolResult::failed(call.id.clone(), issue);
        }
        if let Err(issue) = self.check_foreground(binding, DESKTOP_READ) {
            return ToolResult::failed(call.id.clone(), issue);
        }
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
            action: None,
        }
    }

    /// `context.hunt(goal)`: one accessibility read of the bound window, filtered by the goal.
    /// The matching nodes replace the current snapshot, so the references it returns resolve with
    /// `desktop.read` and an older snapshot expires. No screenshot, no reader, no second window.
    fn hunt(&self, call: &ToolCall, cancel: &Cancel, goal: &str) -> ToolResult {
        if cancel.is_cancelled() {
            return cancelled(call);
        }
        if goal.trim().is_empty() {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(IssueKind::Failed, "context.hunt needs a goal to look for"),
            );
        }
        let Some(binding) = &self.binding else {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::PermissionDenied,
                    "context.hunt needs the app and window this ask captured; this conversation \
                     has no live binding",
                ),
            );
        };
        if let Err(issue) = self.check_binding(binding, CONTEXT_HUNT) {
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
        let tree_truncated = any_truncated(&root);
        let (matches, total) = hunt_matches(&root, goal);
        let mut issues = Vec::new();
        if tree_truncated {
            issues.push(Issue::new(
                IssueKind::Downgraded,
                "the accessibility tree was truncated; unlisted nodes cannot be read",
            ));
        }
        if total > matches.len() {
            issues.push(Issue::new(
                IssueKind::Downgraded,
                format!(
                    "context.hunt shows the first {} of {total} matching nodes",
                    matches.len()
                ),
            ));
        }
        let mut text = format!("snapshot {}\n", id.0);
        if matches.is_empty() {
            text.push_str("no accessible node matched the goal\n");
        } else {
            text.push_str(&format!("matches {}/{total}\n", matches.len()));
            for line in &matches {
                text.push_str(line);
                text.push('\n');
            }
        }
        let evidence = evidence(
            CONTEXT_HUNT,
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
            max_depth: request.max_depth,
            max_nodes: request.max_nodes,
        };
        self.snapshots.replace(snapshot);
        ToolResult {
            id: call.id.clone(),
            bundle: ContextBundle {
                evidence: vec![evidence],
                return_tail: None,
            },
            issues,
            cached: false,
            action: None,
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
        check_binding(&*self.driver, &self.policy, binding, operation)
    }

    /// The app in front must still be the captured one, or Tweakie's own panel with the binding
    /// that lets a read see what was in front before the panel appeared (#418).
    fn check_foreground(
        &self,
        binding: &DesktopBinding,
        operation: &'static str,
    ) -> Result<(), Issue> {
        check_foreground(&*self.driver, &self.policy, binding, operation)
    }
}

/// The capture gates one action must pass, reusable outside a live run. A confirmation may age on
/// screen while the user is elsewhere, so the panel re-runs the same checks before handing the
/// ticket to the engine registry: a revoked allowance, a paused capture, a closed window, a
/// reused pid or another app in front refuses the action at click time too.
#[derive(Clone)]
pub struct ActionGate {
    driver: Arc<dyn OsDriver>,
    policy: CapturePolicy,
    binding: Option<DesktopBinding>,
}

impl ActionGate {
    pub fn new(
        driver: Arc<dyn OsDriver>,
        policy: CapturePolicy,
        binding: Option<DesktopBinding>,
    ) -> Self {
        Self {
            driver,
            policy,
            binding,
        }
    }

    /// The stable app id the ask captured, when there is one.
    pub fn app_id(&self) -> Option<&str> {
        self.binding
            .as_ref()
            .and_then(|binding| binding.app_id.as_deref())
    }

    pub fn check(&self) -> Result<(), Issue> {
        let Some(binding) = &self.binding else {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "this conversation captured no app to act in",
            ));
        };
        if binding.app_id.is_none() {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "this conversation captured no app to act in",
            ));
        }
        check_binding(&*self.driver, &self.policy, binding, ACT)?;
        check_foreground(&*self.driver, &self.policy, binding, ACT)
    }
}

/// The capture policy, pause and process/window checks `desktop.snapshot`, `desktop.read` and
/// `act` all run before touching the bound window. Shared so a write can never reach a window a
/// read would refuse: a changed allowlist, a paused capture, a closed window or a reused pid
/// refuses both.
pub(crate) fn check_binding(
    driver: &dyn OsDriver,
    policy: &CapturePolicy,
    binding: &DesktopBinding,
    operation: &'static str,
) -> Result<(), Issue> {
    let exclusion = policy.exclusion_parts(binding.app_id.as_deref(), Some(binding.pid));
    if exclusion != Exclusion::Allowed {
        return Err(Issue::new(
            IssueKind::PermissionDenied,
            format!("{operation}: capture policy does not allow this app"),
        ));
    }
    match driver.capture_pause() {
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
    match driver.process_identity(binding.pid) {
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
        match driver.window_exists(window, binding.pid) {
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

/// The foreground rule `desktop.read` and `act` share: the app in front must still be the
/// captured one, or Tweakie's own panel with the binding that lets a tool reach what was in
/// front before the panel appeared (#418).
pub(crate) fn check_foreground(
    driver: &dyn OsDriver,
    policy: &CapturePolicy,
    binding: &DesktopBinding,
    operation: &'static str,
) -> Result<(), Issue> {
    let app = driver.focused_app().map_err(issue_from)?;
    let exclusion = policy.exclusion(&app);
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

impl ToolDispatchPort for DesktopTools {
    fn call(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult {
        match &call.tool {
            TweakieTool::Hunt { goal } => self.hunt(call, cancel, goal),
            TweakieTool::DesktopSnapshot { scope } => self.snapshot(call, cancel, *scope),
            TweakieTool::DesktopRead { reference } => self.read(call, cancel, reference),
            // `ToolHost` routes by the catalog name before dispatch, so this handler never
            // receives another tool (or a malformed one) in production. A direct caller gets a
            // note instead of an untyped run.
            _ => ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    "the desktop read dispatcher runs only context.hunt, desktop.snapshot and \
                     desktop.read",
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

/// The most matches `context.hunt` returns in one answer; the cap is what keeps the result
/// bounded when a goal word appears on every row of a table.
const MAX_HUNT_MATCHES: usize = 8;

struct HuntMatch {
    line: String,
    /// How many distinct goal words this node contains.
    score: usize,
    depth: usize,
    /// Depth-first order, so equal matches rank the same way on every run.
    order: usize,
}

/// The goal words, lower-cased and split on anything that is not a letter or digit. Matching is
/// a case-insensitive substring test, so `save` finds `Save`, `Save as` and `Unsaved`.
fn goal_tokens(goal: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for token in goal.to_lowercase().split(|c: char| !c.is_alphanumeric()) {
        if !token.is_empty() && !tokens.iter().any(|seen: &String| seen == token) {
            tokens.push(token.to_owned());
        }
    }
    tokens
}

/// The addressable nodes whose role, platform role, name or value contain a goal word, best
/// match first. A node with no printable identity cannot be referenced by `desktop.read`, so it
/// is neither listed nor counted.
fn hunt_matches(root: &UiNode, goal: &str) -> (Vec<String>, usize) {
    let tokens = goal_tokens(goal);
    if tokens.is_empty() {
        return (Vec::new(), 0);
    }
    let mut found = Vec::new();
    let mut order = 0;
    collect_hunt_matches(root, 0, &tokens, &mut order, &mut found);
    let total = found.len();
    found.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then(a.depth.cmp(&b.depth))
            .then(a.order.cmp(&b.order))
    });
    found.truncate(MAX_HUNT_MATCHES);
    (found.into_iter().map(|m| m.line).collect(), total)
}

fn collect_hunt_matches(
    node: &UiNode,
    depth: usize,
    tokens: &[String],
    order: &mut usize,
    out: &mut Vec<HuntMatch>,
) {
    let index = *order;
    *order += 1;
    let score = hunt_score(node, tokens);
    if score > 0
        && let Some(line) = protocols::api::render_snapshot_line(node)
        && !line.starts_with("[-] ")
    {
        out.push(HuntMatch {
            line,
            score,
            depth,
            order: index,
        });
    }
    for child in &node.children {
        collect_hunt_matches(child, depth + 1, tokens, order, out);
    }
}

fn hunt_score(node: &UiNode, tokens: &[String]) -> usize {
    let haystack = format!(
        "{:?} {} {} {}",
        node.role,
        node.platform_role,
        node.name.as_deref().unwrap_or_default(),
        node.value.as_deref().unwrap_or_default(),
    )
    .to_lowercase();
    tokens
        .iter()
        .filter(|token| haystack.contains(token.as_str()))
        .count()
}

/// The note for a reference that no longer resolves, keeping the P5 wording per reason.
fn expiry_note(expiry: driver::Expiry) -> &'static str {
    match expiry {
        driver::Expiry::NoSnapshot => "no snapshot is current; take a new desktop.snapshot",
        driver::Expiry::AnotherSnapshot => {
            "the reference belongs to an expired snapshot; take a new desktop.snapshot"
        }
        driver::Expiry::MissingNode => {
            "the node is not in the current snapshot; take a new desktop.snapshot"
        }
    }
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
    error.issue()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use contracts::ToolCallId;
    use driver::{
        CursorPosition, FocusedApp, HotKey, HotKeyCallback, HotKeyId, InputAction, PauseReason,
        Permission, PermissionStatus, Platform, ProcessIdentity, Screenshot, ScreenshotRequest,
        UiRole,
    };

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
        DesktopTools::new(
            fake.clone(),
            fake.policy.clone(),
            Some(binding()),
            std::sync::Arc::new(SnapshotStore::new()),
        )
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

    fn hunt_call(tools: &DesktopTools, goal: &str) -> ToolResult {
        call(tools, TweakieTool::Hunt { goal: goal.into() })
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
        let unbound = DesktopTools::new(
            fake.clone(),
            fake.policy.clone(),
            None,
            std::sync::Arc::new(SnapshotStore::new()),
        );
        assert_eq!(
            snapshot(&unbound).issues[0].kind,
            IssueKind::PermissionDenied
        );

        let denied_fake = std::sync::Arc::new(Fake::new(tree()));
        let denied = DesktopTools::new(
            denied_fake.clone(),
            denied_fake.policy.clone(),
            Some(binding()),
            std::sync::Arc::new(SnapshotStore::new()),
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
            fake.clone(),
            fake.policy.clone(),
            Some(unbound_window),
            std::sync::Arc::new(SnapshotStore::new()),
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

    #[test]
    fn a_hunt_lists_addressable_matches_and_the_references_read_back() {
        let mut root = node(UiRole::Window, "Notes", "uia-rt:1.0", false);
        let mut save = node(UiRole::Button, "Save", "uia-rt:1.1", false);
        save.value = Some("primary".into());
        root.children = vec![
            node(UiRole::StaticText, "Line 1", "uia-rt:1.4", false),
            node(UiRole::StaticText, "Save line", "position:r/1", true),
            save,
            node(UiRole::Button, "Save as…", "uia-rt:1.2", false),
        ];
        let fake = std::sync::Arc::new(Fake::new(root));
        let tools = tools(&fake);

        let hunted = hunt_call(&tools, "SAVE");
        assert!(hunted.issues.is_empty(), "{:?}", hunted.issues);
        assert_eq!(fake.reads.load(Ordering::Relaxed), 1);
        let request = fake.requests.lock().unwrap()[0];
        assert_eq!(request.expected_pid, Some(PID));
        assert_eq!(request.expected_window, Some(WINDOW));
        assert_eq!(request.expected_started_at, Some(1_000));
        let body = text(&hunted);
        assert!(body.starts_with("snapshot "), "{body}");
        assert!(body.contains("matches 2/2"), "{body}");
        assert!(body.contains("[uia-rt:1.1] Button \"Save\""), "{body}");
        assert!(body.contains("[uia-rt:1.2] Button \"Save as…\""), "{body}");
        // A node without a printable identity is not offered as a reference.
        assert!(!body.contains("Save line"), "{body}");

        let id = snapshot_id(&hunted);
        let read = read(&tools, &id, "uia-rt:1.1");
        assert!(read.issues.is_empty(), "{:?}", read.issues);
        assert!(text(&read).contains("name: \"Save\""), "{}", text(&read));
        assert_eq!(fake.performed.load(Ordering::Relaxed), 0);
        assert_eq!(fake.reads.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_hunt_ranks_the_node_with_the_most_goal_words_first() {
        let mut root = node(UiRole::Window, "Editor", "uia-rt:1.0", false);
        root.children = vec![
            node(UiRole::Button, "Document", "uia-rt:1.1", false),
            node(UiRole::Button, "Save document", "uia-rt:1.2", false),
            node(UiRole::Button, "Save", "uia-rt:1.3", false),
        ];
        let fake = std::sync::Arc::new(Fake::new(root));
        let tools = tools(&fake);

        let body = text(&hunt_call(&tools, "save document")).to_owned();
        let lines: Vec<&str> = body.lines().filter(|line| line.starts_with('[')).collect();
        assert_eq!(lines.len(), 3, "{body}");
        assert!(lines[0].contains("Save document"), "{body}");
    }

    #[test]
    fn a_hunt_with_no_match_says_so_and_replaces_the_snapshot() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let first = snapshot_id(&snapshot(&tools));

        let hunted = hunt_call(&tools, "unfindable");
        assert!(hunted.issues.is_empty(), "{:?}", hunted.issues);
        assert!(
            text(&hunted).contains("no accessible node matched the goal"),
            "{}",
            text(&hunted)
        );
        let id = snapshot_id(&hunted);
        assert_ne!(first, id, "a hunt takes a fresh snapshot");
        // Like `desktop.snapshot`, a new snapshot expires the older references.
        assert_eq!(
            read(&tools, &first, "uia-rt:1.1").issues[0].kind,
            IssueKind::Expired
        );
    }

    #[test]
    fn a_hunt_caps_the_match_list_and_says_how_many_were_left_out() {
        let mut root = node(UiRole::Window, "Table", "uia-rt:1.0", false);
        root.children = (0..12)
            .map(|i| {
                node(
                    UiRole::Button,
                    &format!("Row {i}"),
                    &format!("uia-rt:2.{i}"),
                    false,
                )
            })
            .collect();
        let fake = std::sync::Arc::new(Fake::new(root));
        let tools = tools(&fake);

        let hunted = hunt_call(&tools, "row");
        let text = text(&hunted);
        assert!(text.contains("matches 8/12"), "{text}");
        assert_eq!(text.lines().filter(|line| line.starts_with('[')).count(), 8);
        assert_eq!(hunted.issues.len(), 1);
        assert_eq!(hunted.issues[0].kind, IssueKind::Downgraded);
        assert!(
            hunted.issues[0].message.contains("first 8 of 12"),
            "{:?}",
            hunted.issues[0]
        );
    }

    #[test]
    fn a_hunt_without_a_binding_an_empty_goal_or_a_cancelled_run_reads_nothing() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        fake.policy.set(vec![APP.into()]);
        let unbound = DesktopTools::new(
            fake.clone(),
            fake.policy.clone(),
            None,
            std::sync::Arc::new(SnapshotStore::new()),
        );
        let hunted = hunt_call(&unbound, "save");
        assert_eq!(hunted.issues[0].kind, IssueKind::PermissionDenied);
        assert!(hunted.issues[0].message.contains("binding"));
        assert_eq!(fake.reads.load(Ordering::Relaxed), 0);

        let tools = tools(&fake);
        let empty = hunt_call(&tools, "  ");
        assert_eq!(empty.issues[0].kind, IssueKind::Failed);
        assert_eq!(fake.reads.load(Ordering::Relaxed), 0);

        let cancel = Cancel::default();
        cancel.cancel();
        let cancelled = tools.call(
            &ToolCall {
                id: ToolCallId("call-1".into()),
                tool: TweakieTool::Hunt {
                    goal: "save".into(),
                },
            },
            &cancel,
        );
        assert_eq!(cancelled.issues[0].kind, IssueKind::Cancelled);
        assert_eq!(fake.reads.load(Ordering::Relaxed), 0);
    }
}
