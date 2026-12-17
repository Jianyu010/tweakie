//! The read-only desktop tools (P5): `desktop.snapshot` and `desktop.read`.
//!
//! One snapshot is current at a time, held in the driver's [`SnapshotStore`]. A node reference
//! is only accepted inside that snapshot, after the process, window and capture policy still
//! check out. Nothing here clicks, types, focuses, scrolls, moves a pointer or reads a pixel:
//! the only OS read is the accessibility tree through the driver's existing `ui_tree` seam.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::Cancel;
use contracts::{
    ActMode, Budget, CaptureMethod, Confidence, ContextBundle, Evidence, EvidenceContent,
    EvidenceHandle, Issue, IssueKind, NodeId, NodeRef, Provenance, Redaction, RedactionStatus,
    SideEffect, SnapshotId, SnapshotScope, Tier, ToolCall, ToolResult, Trust, TweakieTool,
};
use driver::{
    CapturePolicy, DriverError, Exclusion, NodeResolution, OsDriver, SnapshotResolver,
    SnapshotStore, UiNode, UiSnapshot, UiTreeRequest, WindowId,
};
use model_call::api::AgentToolSpec;

use crate::harness::tool_dispatch::ToolDispatchPort;

pub use contracts::{DESKTOP_ACT, DESKTOP_READ, DESKTOP_SNAPSHOT, DESKTOP_WINDOWS};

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

/// The provider-facing declaration of `desktop.snapshot`.
pub fn desktop_snapshot_spec() -> AgentToolSpec {
    AgentToolSpec {
        name: DESKTOP_SNAPSHOT.into(),
        description: "Read the captured window's accessibility tree. Returns one snapshot id \
                      and one line per element: a line starting with [id] can be read with \
                      desktop.read; (unaddressable) means the node has no usable identity. An \
                      actions= list names the semantic actions the node reports; no list means \
                      unknown, not unsupported. selected, unselected, expanded, collapsed, \
                      toggled= and value= facets show the state the node's platform reports; an \
                      absent facet is unknown. A background read reads the bound window while \
                      another window is in front, without raising or focusing it. Read-only: it \
                      never screenshots, focuses or moves the pointer. A fallback for apps \
                      without a content adapter: when this ask is bound to a document workspace, \
                      use content.read or content.edit for its text instead."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "scope": { "type": "string", "enum": ["foreground", "bound-window"] },
                "background": {
                    "type": "boolean",
                    "default": false,
                    "description": "Read the bound window even while another window is in front. Needs `scope: \"bound-window\"` and a live binding; the window, process and capture checks still apply. Default false."
                }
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
        description: "Read one node's role, name, value, bounds and known state (selected, \
                      expanded, toggled, value) from the snapshot that produced it; a state \
                      facet the node's platform does not report is omitted, never guessed. A \
                      reference from an earlier snapshot, or no current snapshot, is re-read \
                      once in a fresh snapshot and the result names its id; a node missing from \
                      the current snapshot, or an ambiguous one, is not re-snapshotted. A \
                      background read reads the bound window while another window is in front; \
                      an ordinary read keeps the foreground rule. Read-only. A fallback for apps \
                      without a content adapter: when this ask is bound to a document workspace, \
                      use content.read for its text instead."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "snapshot": { "type": "string" },
                "node": { "type": "string" },
                "background": {
                    "type": "boolean",
                    "default": false,
                    "description": "Read the bound window even while another window is in front, skipping the foreground rule but keeping every binding check. A refresh caused by an expired reference follows the same choice. Default false."
                }
            },
            "required": ["snapshot", "node"]
        }),
        side_effect: SideEffect::ReadsUserState,
    }
}

/// The provider-facing declaration of `desktop.windows`.
pub fn desktop_windows_spec() -> AgentToolSpec {
    AgentToolSpec {
        name: DESKTOP_WINDOWS.into(),
        description: "List the bound app's top-level windows: each one's id, title, whether it \
                      still exists and whether it is in front. The bound window stays listed \
                      even while hidden. Read-only: no raise, focus, pointer move or screenshot, \
                      and no other app's windows."
            .into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
        side_effect: SideEffect::ReadsUserState,
    }
}

/// The tools an `AgentRun` offers, in the catalog's order: the three content tools over the
/// bound workspace, P5's two reads, the app's window list and P6's one write as the desktop
/// fallback.
pub fn tool_specs() -> Vec<AgentToolSpec> {
    vec![
        crate::harness::content::workspace_current_spec(),
        crate::harness::content::content_read_spec(),
        crate::harness::content::content_edit_spec(),
        desktop_snapshot_spec(),
        desktop_read_spec(),
        desktop_windows_spec(),
        crate::harness::act::desktop_act_spec(),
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

    fn snapshot(
        &self,
        call: &ToolCall,
        cancel: &Cancel,
        scope: SnapshotScope,
        background: bool,
    ) -> ToolResult {
        if cancel.is_cancelled() {
            return cancelled(call);
        }
        // The parser refuses this pair for the model; a direct caller is refused here instead of
        // having a foreground scope quietly read some other window.
        if background && scope == SnapshotScope::Foreground {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Failed,
                    "a foreground snapshot cannot also ask for a background read",
                ),
            );
        }
        if background && !self.driver.supports_background_read() {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    "a background read is not supported on this platform",
                ),
            );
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
        // A background read is of the bound window; without one there is nothing to read while
        // another window is in front.
        if (background || scope == SnapshotScope::BoundWindow) && binding.window.is_none() {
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
            allow_background: background,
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

    fn read(
        &self,
        call: &ToolCall,
        cancel: &Cancel,
        reference: &NodeRef,
        background: bool,
    ) -> ToolResult {
        if cancel.is_cancelled() {
            return cancelled(call);
        }
        // A reference still in the store is served without calling `ui_tree`, so ask the driver
        // here as well; otherwise a platform without a background read would succeed on cache.
        if background && !self.driver.supports_background_read() {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    "a background read is not supported on this platform",
                ),
            );
        }
        // A background read is of the bound window; without one there is nothing to read while
        // another window is in front.
        if background
            && self
                .binding
                .as_ref()
                .is_some_and(|binding| binding.window.is_none())
        {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::PermissionDenied,
                    "this app exposes no bound top-level window to read",
                ),
            );
        }
        let mut refreshed = None;
        let (snapshot, node_id) = match self.snapshots.resolve(reference) {
            NodeResolution::Found { snapshot, node } => (snapshot, node),
            // An earlier or absent snapshot left the model holding a reference it cannot use.
            // One fresh read relocates the same stable identity there; a node missing from the
            // current snapshot, or an ambiguous one, is never re-snapshotted.
            NodeResolution::Expired(
                expiry @ (driver::Expiry::NoSnapshot | driver::Expiry::AnotherSnapshot),
            ) => {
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
                if !background && let Err(issue) = self.check_foreground(binding, DESKTOP_READ) {
                    return ToolResult::failed(call.id.clone(), issue);
                }
                match self.refresh(binding, call, reference, expiry, cancel, background) {
                    Ok((snapshot, node, id)) => {
                        refreshed = Some(id);
                        (snapshot, node)
                    }
                    Err(result) => return *result,
                }
            }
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
        // The refresh path already passed the capture and foreground checks before it read the
        // window; an ordinary read checks them now, after resolution, as P5 does.
        if refreshed.is_none() {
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
            if !background && let Err(issue) = self.check_foreground(binding, DESKTOP_READ) {
                return ToolResult::failed(call.id.clone(), issue);
            }
        }
        // The shared renderer escapes and caps provider text exactly like the tree renderer, so
        // a name or value can never break the line or fill the result (P5 review F1).
        let (detail, text_truncated) =
            protocols::api::render_node_detail(node, MAX_NODE_TEXT_CHARS);
        // A refreshed read names the new snapshot once and says the old reference is gone;
        // only this node's detail follows, never the tree.
        let text = match &refreshed {
            Some(id) => format!(
                "snapshot {} (the earlier reference expired; this node was re-read there)\n{detail}",
                id.0
            ),
            None => detail,
        };
        let mut issues = Vec::new();
        if text_truncated {
            issues.push(Issue::new(
                IssueKind::Downgraded,
                "the node text was capped; read again after the content changes",
            ));
        }
        // A refreshed tree that hit the driver's walk budget is partial; say so, as
        // `desktop.snapshot` does, instead of presenting the node as fully observed.
        let tree_truncated = refreshed.is_some() && snapshot.truncated;
        if tree_truncated {
            issues.push(Issue::new(
                IssueKind::Downgraded,
                "the accessibility tree was truncated; unlisted nodes cannot be read",
            ));
        }
        let evidence = evidence(
            DESKTOP_READ,
            snapshot.root.name.as_deref(),
            text,
            EvidenceHandle(format!("node:{}#{}", snapshot.id.0, reference.node.0)),
            text_truncated || tree_truncated,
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

    /// List the bound app's top-level windows. Only the app the ask captured is listed, and the
    /// read passes the same capture binding checks as a tree read; it never raises, focuses or
    /// screenshots a window. The bound window leads the list and stays listed while hidden, so a
    /// background action can still name it and see it is not in front.
    fn windows(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult {
        if cancel.is_cancelled() {
            return cancelled(call);
        }
        let Some(binding) = &self.binding else {
            return ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::PermissionDenied,
                    "desktop.windows needs the app this ask captured; this conversation has no \
                     live binding",
                ),
            );
        };
        if let Err(issue) = self.check_binding(binding, DESKTOP_WINDOWS) {
            return ToolResult::failed(call.id.clone(), issue);
        }
        let mut windows = match self.driver.app_windows(binding.pid) {
            Ok(windows) => windows,
            Err(error) => return ToolResult::failed(call.id.clone(), issue_from(error)),
        };
        // The enumeration skips hidden windows; the bound one is still the model's target and
        // must stay nameable.
        if let Some(bound) = binding.window
            && !windows.iter().any(|window| window.window == bound)
            && let Ok(exists) = self.driver.window_exists(bound, binding.pid)
        {
            windows.push(driver::AppWindow {
                window: bound,
                title: None,
                exists,
                foreground: false,
            });
        }
        // The bound window is the one the proof depends on, so it leads the list and is never
        // cut by the render cap.
        if let Some(bound) = binding.window
            && let Some(index) = windows.iter().position(|window| window.window == bound)
        {
            let bound_window = windows.remove(index);
            windows.insert(0, bound_window);
        }
        let text = render_windows(&windows);
        let evidence = evidence(
            DESKTOP_WINDOWS,
            binding.app_id.as_deref(),
            text,
            EvidenceHandle(format!("windows:{}", binding.pid)),
            false,
        );
        ToolResult {
            id: call.id.clone(),
            bundle: ContextBundle {
                evidence: vec![evidence],
                return_tail: None,
            },
            issues: Vec::new(),
            cached: false,
            action: None,
        }
    }

    /// Re-read the bound window once for a reference whose snapshot is gone. The read uses the
    /// same bounds as `desktop.snapshot`, becomes the one current snapshot, and only the same
    /// stable node identity is resolved in it; the caller renders that node, never the tree. A
    /// provider or budget failure returns at once: one refresh, no retry.
    fn refresh(
        &self,
        binding: &DesktopBinding,
        call: &ToolCall,
        reference: &NodeRef,
        expiry: driver::Expiry,
        cancel: &Cancel,
        background: bool,
    ) -> Result<(Arc<UiSnapshot>, NodeId, SnapshotId), Box<ToolResult>> {
        let request = UiTreeRequest {
            expected_pid: Some(binding.pid),
            expected_window: binding.window,
            expected_started_at: binding.started_at,
            allow_background: background,
            ..UiTreeRequest::default()
        };
        let root = match self.driver.ui_tree(&request) {
            Ok(root) => root,
            Err(error) => {
                return Err(Box::new(ToolResult::failed(
                    call.id.clone(),
                    issue_from(error),
                )));
            }
        };
        if cancel.is_cancelled() {
            return Err(Box::new(cancelled(call)));
        }
        let now = SystemTime::now();
        let id = next_snapshot_id(now);
        let truncated = any_truncated(&root);
        // Reason, ids, size and truncation only; the caller-supplied old id is flattened so it
        // cannot forge a log line, and the tree's text never reaches a log.
        let old = reference
            .snapshot
            .0
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(96)
            .collect::<String>();
        eprintln!(
            "tweakie: desktop.read refreshed an expired reference: {expiry:?}, old {old}, new {}, {} nodes, truncated {}",
            id.0,
            node_count(&root),
            truncated
        );
        self.snapshots.replace(UiSnapshot {
            id: id.clone(),
            window: binding.window,
            pid: binding.pid,
            started_at: binding.started_at,
            captured_at: now,
            root,
            truncated,
            issues: if truncated {
                vec![Issue::new(
                    IssueKind::Downgraded,
                    "the accessibility tree was truncated; unlisted nodes cannot be read",
                )]
            } else {
                Vec::new()
            },
            max_depth: request.max_depth,
            max_nodes: request.max_nodes,
        });
        let refreshed = NodeRef {
            snapshot: id.clone(),
            node: reference.node.clone(),
        };
        match self.snapshots.resolve(&refreshed) {
            NodeResolution::Found { snapshot, node } => Ok((snapshot, node, id)),
            NodeResolution::Expired(_) => Err(Box::new(ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Expired,
                    if truncated {
                        format!(
                            "the accessibility tree was truncated; the node is not among the \
                             listed nodes of snapshot {}",
                            id.0
                        )
                    } else {
                        format!(
                            "the node is not in the refreshed snapshot {}; the earlier reference \
                             expired",
                            id.0
                        )
                    },
                ),
            ))),
            NodeResolution::Ambiguous => Err(Box::new(ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Ambiguous,
                    "the node identity is ambiguous in the refreshed snapshot, so it was not \
                     mapped by position",
                ),
            ))),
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

/// How long the session must be idle before a background action may run. The idle clock is
/// session-wide: any input anywhere resets it, so this can only ever be conservative.
const BACKGROUND_IDLE: Duration = Duration::from_secs(1);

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

    /// The window binding the ask captured, for a scroll's later re-read.
    pub(crate) fn binding(&self) -> Option<&DesktopBinding> {
        self.binding.as_ref()
    }

    /// The driver the gate checks, so a renewal reads the same bound window.
    pub(crate) fn driver(&self) -> Arc<dyn OsDriver> {
        Arc::clone(&self.driver)
    }

    /// The model-facing preflight for one action in `mode`. Inline keeps its foreground rule;
    /// background skips only that rule and keeps the allowlist, pause, process and window checks.
    /// A background action also needs a bound top-level window, a platform that can make it, and
    /// an idle session: input in the last [`BACKGROUND_IDLE`] may belong to the user, and an
    /// action racing it is refused.
    pub fn check(&self, mode: ActMode) -> Result<(), Issue> {
        self.check_capture(mode)?;
        if mode == ActMode::Background {
            match self.driver.idle_time() {
                Ok(Some(idle)) if idle < BACKGROUND_IDLE => {
                    return Err(Issue::new(
                        IssueKind::Failed,
                        "the user was active in the last second; the background action was not run",
                    ));
                }
                Ok(_) | Err(DriverError::Unsupported { .. }) => {}
                Err(error) => return Err(issue_from(error)),
            }
        }
        Ok(())
    }

    /// The re-check when the user answers a card. The click itself is the newest session input,
    /// so the idle wait is not repeated here; it was enforced on the model's request before the
    /// card appeared. Every other gate still runs.
    pub fn check_authorized(&self, mode: ActMode) -> Result<(), Issue> {
        self.check_capture(mode)
    }

    fn check_capture(&self, mode: ActMode) -> Result<(), Issue> {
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
        check_binding(&*self.driver, &self.policy, binding, DESKTOP_ACT)?;
        match mode {
            ActMode::Inline => check_foreground(&*self.driver, &self.policy, binding, DESKTOP_ACT),
            ActMode::Background => {
                // A card for an action this platform cannot run would ask the user to
                // authorize nothing, so the capability answers first.
                if !self.driver.supports_background_act() {
                    return Err(Issue::new(
                        IssueKind::Unsupported,
                        "this platform cannot act on a window without bringing it forward",
                    ));
                }
                if binding.window.is_none() {
                    return Err(Issue::new(
                        IssueKind::PermissionDenied,
                        "this app exposes no bound top-level window to act in",
                    ));
                }
                Ok(())
            }
        }
    }
}

/// The capture policy, pause and process/window checks `desktop.snapshot`, `desktop.read` and
/// `desktop.act` all run before touching the bound window. Shared so a write can never reach a window a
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
            TweakieTool::DesktopSnapshot { scope, background } => {
                self.snapshot(call, cancel, *scope, *background)
            }
            TweakieTool::DesktopRead {
                reference,
                background,
            } => self.read(call, cancel, reference, *background),
            TweakieTool::DesktopWindows => self.windows(call, cancel),
            // `ToolHost` routes by the catalog name before dispatch, so this handler never
            // receives another tool (or a malformed one) in production. A direct caller gets a
            // note instead of an untyped run.
            _ => ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Unsupported,
                    "the desktop read dispatcher runs only desktop.snapshot, desktop.read and \
                     desktop.windows",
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

pub(crate) fn next_snapshot_id(now: SystemTime) -> SnapshotId {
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

pub(crate) fn any_truncated(node: &UiNode) -> bool {
    node.truncated || node.children.iter().any(any_truncated)
}

fn node_count(node: &UiNode) -> usize {
    1 + node.children.iter().map(node_count).sum::<usize>()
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

pub(crate) fn evidence(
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

/// The listing is model-facing evidence, so a misbehaving app cannot make it arbitrarily large.
const MAX_LISTED_WINDOWS: usize = 32;

/// One line per window, escaped so a title can never break the line. The id is the window's
/// opaque handle; the model passes it to no tool today, it only names the window in a summary.
fn render_windows(windows: &[driver::AppWindow]) -> String {
    if windows.is_empty() {
        return "the bound app has no top-level windows".into();
    }
    let listed = windows.len().min(MAX_LISTED_WINDOWS);
    let mut lines: Vec<String> = windows[..listed]
        .iter()
        .map(|window| {
            let title = window
                .title
                .as_deref()
                .map(|title| format!("{title:?}"))
                .unwrap_or_else(|| "(untitled)".into());
            format!(
                "window {}: {title}, {}, {}",
                window.window.0,
                if window.exists { "exists" } else { "gone" },
                if window.foreground {
                    "foreground"
                } else {
                    "not foreground"
                }
            )
        })
        .collect();
    if windows.len() > listed {
        lines.push(format!("and {} more windows", windows.len() - listed));
    }
    lines.join("\n")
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
        tree_fails: bool,
        alive: bool,
        window_open: bool,
        paused: bool,
        current_started_at: Option<u64>,
        foreground_pid: u32,
        foreground_id: Option<String>,
        background_read: bool,
        background_act: bool,
        idle: Option<Duration>,
        app_windows: Vec<driver::AppWindow>,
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
                    tree_fails: false,
                    alive: true,
                    window_open: true,
                    paused: false,
                    current_started_at: Some(1_000),
                    foreground_pid: PID,
                    foreground_id: Some(APP.into()),
                    background_read: true,
                    background_act: true,
                    idle: None,
                    app_windows: Vec::new(),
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

        fn supports_background_read(&self) -> bool {
            self.state.lock().unwrap().background_read
        }

        fn supports_background_act(&self) -> bool {
            self.state.lock().unwrap().background_act
        }

        fn idle_time(&self) -> driver::Result<Option<Duration>> {
            Ok(self.state.lock().unwrap().idle)
        }

        fn app_windows(&self, pid: u32) -> driver::Result<Vec<driver::AppWindow>> {
            if pid != PID {
                return Ok(Vec::new());
            }
            Ok(self.state.lock().unwrap().app_windows.clone())
        }

        fn ui_tree(&self, request: &UiTreeRequest) -> driver::Result<UiNode> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.requests.lock().unwrap().push(*request);
            let state = self.state.lock().unwrap();
            if state.tree_fails {
                return Err(DriverError::Os {
                    operation: "ui_tree",
                    message: "timed out".into(),
                });
            }
            Ok(state.tree.clone())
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
                background: false,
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
                background: false,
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
            text(&taken).contains("(unaddressable) StaticText \"Line 1\""),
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

    /// The id a refreshed read names on its first line.
    fn refreshed_id(result: &ToolResult) -> SnapshotId {
        let header = text(result).lines().next().expect("a header");
        let id = header
            .strip_prefix("snapshot ")
            .and_then(|rest| rest.split_whitespace().next())
            .expect("the refreshed snapshot id");
        SnapshotId(id.into())
    }

    #[test]
    fn a_missing_or_ambiguous_node_takes_no_snapshot() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let id = snapshot_id(&snapshot(&tools));

        let missing = read(&tools, &id, "uia-rt:9.9");
        assert_eq!(missing.issues[0].kind, IssueKind::Expired);
        let ambiguous = read(&tools, &id, "position:r/1");
        assert_eq!(ambiguous.issues[0].kind, IssueKind::Ambiguous);
        assert_eq!(
            fake.reads.load(Ordering::Relaxed),
            1,
            "neither branch re-reads the tree"
        );
    }

    #[test]
    fn a_stale_reference_is_reread_once_and_names_the_new_snapshot() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let first = snapshot_id(&snapshot(&tools));
        let second = snapshot_id(&snapshot(&tools));

        let recovered = read(&tools, &first, "uia-rt:1.1");
        assert!(recovered.issues.is_empty(), "{:?}", recovered.issues);
        assert_eq!(fake.reads.load(Ordering::Relaxed), 3);
        let new = refreshed_id(&recovered);
        assert_ne!(new, first);
        assert_ne!(new, second);
        assert!(
            text(&recovered).contains("the earlier reference expired"),
            "{}",
            text(&recovered)
        );
        assert!(text(&recovered).contains("name: \"Save\""));
        assert!(
            !text(&recovered).contains("Line 1"),
            "only the node is returned, never the tree: {}",
            text(&recovered)
        );

        // The refresh is now the current snapshot: naming it reads again without another read.
        let again = read(&tools, &new, "uia-rt:1.1");
        assert!(again.issues.is_empty(), "{:?}", again.issues);
        assert_eq!(fake.reads.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn a_read_without_a_current_snapshot_takes_exactly_one() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let unknown = SnapshotId("snap-gone".into());

        let read = read(&tools, &unknown, "uia-rt:1.1");
        assert!(read.issues.is_empty(), "{:?}", read.issues);
        assert_eq!(fake.reads.load(Ordering::Relaxed), 1);
        assert!(!refreshed_id(&read).0.is_empty());
    }

    #[test]
    fn a_target_missing_from_the_refreshed_tree_fails_without_a_retry() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let stale = snapshot_id(&snapshot(&tools));
        let _current = snapshot_id(&snapshot(&tools));
        fake.set(|state| {
            let mut root = node(UiRole::Window, "Notes", "uia-rt:1.0", false);
            root.children = vec![node(UiRole::StaticText, "Line 1", "position:r/1", true)];
            state.tree = root;
        });

        let missing = read(&tools, &stale, "uia-rt:1.1");
        assert_eq!(missing.issues[0].kind, IssueKind::Expired);
        assert!(missing.issues[0].message.contains("refreshed snapshot"));
        assert_eq!(
            fake.reads.load(Ordering::Relaxed),
            3,
            "one refresh, no retry"
        );
    }

    #[test]
    fn an_ambiguous_target_in_the_refreshed_tree_is_not_mapped() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let stale = snapshot_id(&snapshot(&tools));
        let _current = snapshot_id(&snapshot(&tools));
        fake.set(|state| {
            let mut root = node(UiRole::Window, "Notes", "uia-rt:1.0", false);
            root.children = vec![
                node(UiRole::Button, "Save", "uia-rt:1.1", false),
                node(UiRole::Button, "Save again", "uia-rt:1.1", false),
            ];
            state.tree = root;
        });

        let ambiguous = read(&tools, &stale, "uia-rt:1.1");
        assert_eq!(ambiguous.issues[0].kind, IssueKind::Ambiguous);
        assert_eq!(fake.reads.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn a_refresh_that_fails_is_not_retried() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let stale = snapshot_id(&snapshot(&tools));
        let _current = snapshot_id(&snapshot(&tools));
        fake.set(|state| state.tree_fails = true);

        let failed = read(&tools, &stale, "uia-rt:1.1");
        assert_eq!(failed.issues[0].kind, IssueKind::Failed);
        assert_eq!(
            fake.reads.load(Ordering::Relaxed),
            3,
            "the timed-out refresh is not attempted again"
        );
    }

    #[test]
    fn a_truncated_refreshed_tree_is_reported_as_partial() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let stale = snapshot_id(&snapshot(&tools));
        let _current = snapshot_id(&snapshot(&tools));
        fake.set(|state| state.tree.truncated = true);

        let read = read(&tools, &stale, "uia-rt:1.1");
        assert_eq!(read.issues.len(), 1, "{:?}", read.issues);
        assert_eq!(read.issues[0].kind, IssueKind::Downgraded);
        assert_eq!(
            read.bundle.evidence[0].provenance.confidence,
            Confidence::Low,
            "a node read from a partial tree is not high confidence"
        );
    }

    #[test]
    fn a_truncated_refreshed_tree_explains_a_missing_node() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let stale = snapshot_id(&snapshot(&tools));
        let _current = snapshot_id(&snapshot(&tools));
        fake.set(|state| {
            let mut root = node(UiRole::Window, "Notes", "uia-rt:1.0", false);
            root.truncated = true;
            root.children = vec![node(UiRole::StaticText, "Line 1", "position:r/1", true)];
            state.tree = root;
        });

        let missing = read(&tools, &stale, "uia-rt:1.1");
        assert_eq!(missing.issues[0].kind, IssueKind::Expired);
        assert!(
            missing.issues[0].message.contains("truncated"),
            "the walk budget, not the node's absence, may explain it: {}",
            missing.issues[0].message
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
                background: false,
            },
        );
        assert_eq!(bounded.issues[0].kind, IssueKind::PermissionDenied);
    }

    #[test]
    fn desktop_windows_lists_the_bound_app_and_keeps_the_bound_window_listed() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        fake.set(|state| {
            state.app_windows = vec![driver::AppWindow {
                window: WindowId(8),
                title: Some("Editor".into()),
                exists: true,
                foreground: true,
            }];
        });
        let tools = tools(&fake);
        let result = call(&tools, TweakieTool::DesktopWindows);
        assert!(result.issues.is_empty(), "{:?}", result.issues);
        let EvidenceContent::Text(text) = &result.bundle.evidence[0].content else {
            panic!("windows evidence is text");
        };
        assert!(
            text.contains("window 8: \"Editor\", exists, foreground"),
            "{text}"
        );
        // The bound window was not in the enumeration (it is hidden) but stays nameable.
        assert!(
            text.contains("window 7: (untitled), exists, not foreground"),
            "{text}"
        );
        assert_eq!(result.bundle.evidence[0].provenance.tool, DESKTOP_WINDOWS);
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
                    background: false,
                },
            },
            &cancel,
        );
        assert_eq!(result.issues[0].kind, IssueKind::Cancelled);
        assert_eq!(fake.reads.load(Ordering::Relaxed), 0);
    }

    fn gate(fake: &std::sync::Arc<Fake>) -> ActionGate {
        fake.policy.set(vec![APP.into()]);
        ActionGate::new(fake.clone(), fake.policy.clone(), Some(binding()))
    }

    #[test]
    fn background_mode_skips_only_the_foreground_rule_and_needs_an_idle_session() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let gate = gate(&fake);
        assert!(gate.check(ActMode::Inline).is_ok());
        assert!(gate.check(ActMode::Background).is_ok());

        // Another app in front refuses an inline action; background never reads focus.
        fake.set(|state| {
            state.foreground_id = Some("other.app".into());
            state.foreground_pid = 99;
            state.idle = Some(Duration::from_secs(30));
        });
        let inline = gate.check(ActMode::Inline).unwrap_err();
        assert!(
            !inline.message.contains("background mode"),
            "{}",
            inline.message
        );
        assert!(gate.check(ActMode::Background).is_ok());

        // Input within the idle window may be the user's; the action is refused unresolved.
        fake.set(|state| state.idle = Some(Duration::from_millis(10)));
        let active = gate.check(ActMode::Background).unwrap_err();
        assert_eq!(active.kind, IssueKind::Failed);
        assert!(active.message.contains("active"), "{}", active.message);

        // A background action needs a bound top-level window.
        fake.set(|state| state.idle = None);
        let unbound_window = ActionGate::new(
            fake.clone(),
            fake.policy.clone(),
            Some(DesktopBinding {
                window: None,
                ..binding()
            }),
        );
        let unbound = unbound_window.check(ActMode::Background).unwrap_err();
        assert_eq!(unbound.kind, IssueKind::PermissionDenied);
        assert!(
            unbound.message.contains("top-level window"),
            "{}",
            unbound.message
        );

        // The card's click is itself the newest input, so the idle wait is read on the model's
        // request only; the click-time re-check still enforces every other gate.
        fake.set(|state| state.idle = Some(Duration::from_millis(10)));
        assert_eq!(
            gate.check(ActMode::Background).unwrap_err().kind,
            IssueKind::Failed
        );
        assert!(gate.check_authorized(ActMode::Background).is_ok());

        // A platform that cannot act in the background answers before any card.
        fake.set(|state| {
            state.idle = None;
            state.background_act = false;
        });
        let unsupported = gate.check(ActMode::Background).unwrap_err();
        assert_eq!(unsupported.kind, IssueKind::Unsupported);

        fake.set(|state| state.background_act = true);
        fake.policy.set(Vec::new());
        let revoked = gate.check_authorized(ActMode::Background).unwrap_err();
        assert_eq!(revoked.kind, IssueKind::PermissionDenied);
    }

    #[test]
    fn desktop_windows_keeps_the_bound_window_when_the_list_is_capped() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        fake.set(|state| {
            state.app_windows = (0..MAX_LISTED_WINDOWS + 8)
                .map(|index| driver::AppWindow {
                    window: WindowId(index as u64 + 10),
                    title: Some(format!("window {index}")),
                    exists: true,
                    foreground: false,
                })
                .collect();
            state.app_windows.push(driver::AppWindow {
                window: WINDOW,
                title: Some("Bound".into()),
                exists: true,
                foreground: false,
            });
        });
        let tools = tools(&fake);
        let result = call(&tools, TweakieTool::DesktopWindows);
        let EvidenceContent::Text(text) = &result.bundle.evidence[0].content else {
            panic!("windows evidence is text");
        };
        assert!(
            text.starts_with("window 7: \"Bound\", exists, not foreground"),
            "{text}"
        );
        assert!(text.contains("more windows"), "{text}");
        assert_eq!(text.lines().count(), MAX_LISTED_WINDOWS + 1);
    }

    #[test]
    fn desktop_windows_caps_a_large_listing() {
        let windows: Vec<_> = (0..MAX_LISTED_WINDOWS + 5)
            .map(|index| driver::AppWindow {
                window: WindowId(index as u64 + 1),
                title: Some(format!("window {index}")),
                exists: true,
                foreground: false,
            })
            .collect();
        let text = render_windows(&windows);
        assert!(text.contains("and 5 more windows"), "{text}");
        assert_eq!(text.lines().count(), MAX_LISTED_WINDOWS + 1);
    }

    #[test]
    fn background_mode_still_refuses_a_revoked_allowance_a_pause_or_a_closed_window() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let gate = gate(&fake);

        fake.policy.set(Vec::new());
        let revoked = gate.check(ActMode::Background).unwrap_err();
        assert_eq!(revoked.kind, IssueKind::PermissionDenied);
        assert!(
            revoked.message.contains("does not allow"),
            "{}",
            revoked.message
        );

        fake.policy.set(vec![APP.into()]);
        fake.set(|state| state.paused = true);
        let paused = gate.check(ActMode::Background).unwrap_err();
        assert_eq!(paused.kind, IssueKind::PermissionDenied);
        assert!(paused.message.contains("paused"), "{}", paused.message);

        fake.set(|state| {
            state.paused = false;
            state.window_open = false;
        });
        let closed = gate.check(ActMode::Background).unwrap_err();
        assert_eq!(closed.kind, IssueKind::Expired);
        assert!(closed.message.contains("closed"), "{}", closed.message);

        // A missing binding has no app to act in, in either mode.
        let unbound = ActionGate::new(fake.clone(), fake.policy.clone(), None);
        assert_eq!(
            unbound.check(ActMode::Background).unwrap_err().kind,
            IssueKind::PermissionDenied
        );
    }

    fn background_snapshot(tools: &DesktopTools) -> ToolResult {
        call(
            tools,
            TweakieTool::DesktopSnapshot {
                scope: SnapshotScope::BoundWindow,
                background: true,
            },
        )
    }

    fn background_read(tools: &DesktopTools, snapshot: &SnapshotId, node: &str) -> ToolResult {
        call(
            tools,
            TweakieTool::DesktopRead {
                reference: NodeRef {
                    snapshot: snapshot.clone(),
                    node: contracts::NodeId(node.into()),
                },
                background: true,
            },
        )
    }

    fn another_app_in_front(fake: &Fake) {
        fake.set(|state| {
            state.foreground_id = Some("other.app".into());
            state.foreground_pid = 99;
        });
    }

    #[test]
    fn a_background_snapshot_and_read_the_bound_window_while_another_app_is_in_front() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        another_app_in_front(&fake);

        let taken = background_snapshot(&tools);
        assert!(taken.issues.is_empty(), "{:?}", taken.issues);
        {
            let requests = fake.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(requests[0].allow_background);
            assert_eq!(requests[0].expected_window, Some(WINDOW));
            assert_eq!(requests[0].expected_pid, Some(PID));
        }
        let id = snapshot_id(&taken);

        // The ordinary read keeps its foreground rule and is refused while another app is in
        // front, even though the reference itself is current.
        let ordinary = read(&tools, &id, "uia-rt:1.1");
        assert_eq!(ordinary.issues[0].kind, IssueKind::Failed);
        assert_eq!(fake.performed.load(Ordering::Relaxed), 0);

        // The background read skips only that rule: the same reference, the same binding.
        let read = background_read(&tools, &id, "uia-rt:1.1");
        assert!(read.issues.is_empty(), "{:?}", read.issues);
        assert!(text(&read).contains("name: \"Save\""), "{}", text(&read));
        assert_eq!(fake.performed.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_background_reference_refresh_reads_the_bound_window() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let first = snapshot_id(&snapshot(&tools));
        another_app_in_front(&fake);
        // A second read replaces the store, so the first reference is expired and its read must
        // go back to the driver; the refresh has to carry the background choice too.
        let second = background_snapshot(&tools);
        assert!(second.issues.is_empty(), "{:?}", second.issues);

        let recovered = background_read(&tools, &first, "uia-rt:1.1");
        assert!(recovered.issues.is_empty(), "{:?}", recovered.issues);
        assert!(
            text(&recovered).contains("the earlier reference expired"),
            "{}",
            text(&recovered)
        );
        let requests = fake.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            3,
            "snapshot, background snapshot and refresh"
        );
        assert!(!requests[0].allow_background);
        assert!(requests[1].allow_background);
        assert!(
            requests[2].allow_background,
            "the refresh carries the choice"
        );
    }

    #[test]
    fn a_background_read_refuses_without_a_binding_or_a_bound_window() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        fake.policy.set(vec![APP.into()]);
        let unbound = DesktopTools::new(
            fake.clone(),
            fake.policy.clone(),
            None,
            std::sync::Arc::new(SnapshotStore::new()),
        );
        let result = background_snapshot(&unbound);
        assert_eq!(result.issues[0].kind, IssueKind::PermissionDenied);
        assert!(result.issues[0].message.contains("no live binding"));

        let windowless = DesktopTools::new(
            fake.clone(),
            fake.policy.clone(),
            Some(DesktopBinding {
                window: None,
                ..binding()
            }),
            std::sync::Arc::new(SnapshotStore::new()),
        );
        let result = background_snapshot(&windowless);
        assert_eq!(result.issues[0].kind, IssueKind::PermissionDenied);
        assert!(
            result.issues[0]
                .message
                .contains("no bound top-level window")
        );
        let result = background_read(&windowless, &SnapshotId("s-1".into()), "n-1");
        assert_eq!(result.issues[0].kind, IssueKind::PermissionDenied);
        assert!(
            result.issues[0]
                .message
                .contains("no bound top-level window")
        );
        assert_eq!(fake.reads.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_background_read_still_refuses_a_closed_window_a_reused_pid_or_a_pause() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        another_app_in_front(&fake);

        fake.set(|state| state.window_open = false);
        let closed = background_snapshot(&tools);
        assert_eq!(closed.issues[0].kind, IssueKind::Expired);
        assert!(closed.issues[0].message.contains("closed"));

        fake.set(|state| {
            state.window_open = true;
            state.current_started_at = Some(2_000);
        });
        let reused = background_snapshot(&tools);
        assert_eq!(reused.issues[0].kind, IssueKind::Expired);
        assert!(reused.issues[0].message.contains("reused"));

        fake.set(|state| {
            state.current_started_at = Some(1_000);
            state.paused = true;
        });
        let paused = background_snapshot(&tools);
        assert_eq!(paused.issues[0].kind, IssueKind::PermissionDenied);
        assert!(paused.issues[0].message.contains("paused"));
        assert_eq!(fake.reads.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_platform_without_a_background_read_refuses_the_snapshot_and_the_cached_read() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        fake.set(|state| state.background_read = false);
        let tools = tools(&fake);
        let id = snapshot_id(&snapshot(&tools));

        let refused = background_snapshot(&tools);
        assert_eq!(refused.issues[0].kind, IssueKind::Unsupported);
        // A current reference never reaches `ui_tree`, so the read path asks the driver itself.
        let cached = background_read(&tools, &id, "uia-rt:1.1");
        assert_eq!(cached.issues[0].kind, IssueKind::Unsupported);
        assert_eq!(fake.reads.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_direct_foreground_snapshot_asking_for_background_is_refused() {
        let fake = std::sync::Arc::new(Fake::new(tree()));
        let tools = tools(&fake);
        let refused = call(
            &tools,
            TweakieTool::DesktopSnapshot {
                scope: SnapshotScope::Foreground,
                background: true,
            },
        );
        assert_eq!(refused.issues[0].kind, IssueKind::Failed);
        assert!(refused.issues[0].message.contains("foreground snapshot"));
        assert_eq!(fake.reads.load(Ordering::Relaxed), 0);
    }
}
