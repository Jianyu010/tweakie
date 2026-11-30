//! Generic accessible-text reader (issue #240, part of #205).
//!
//! The dedicated readers cover known content kinds and openers. When none of them has evidence,
//! an app without an adapter still exposes its window's accessibility tree: this reader turns
//! that tree into one bounded reader block with the same [`crate::ui_tree`] renderer the #4
//! context compiler uses. It never screenshots, focuses, scrolls, clicks, types or touches the
//! clipboard; it is one read-only driver call behind the reader budget and panic boundary.
//!
//! It is a registry fallback: `ReaderRegistry::capture` runs it unless a specific reader produced
//! a document body, or a body long enough to be the content itself (#418; #240's rule was "any
//! content"), and records a `Downgraded` note when it skips.

use std::sync::Arc;
use std::time::Instant;

use common::Cancel;
use contracts::{Budget, Confidence, Issue, IssueKind, SideEffect, Tier, ToolManifest};
use driver::{OsDriver, UiNode, UiTreeRequest};

use crate::readers::context::ReaderContext;
use crate::readers::registry::{Reader, ReaderFailure};
use crate::readers::report::{
    ContentOrigin, Freshness, PositionAlignment, ReaderKind, ReaderLocator, ReaderReport,
};
use crate::ui_tree::{MAX_TEXT_CHARS, issue_from, render_text};

/// The reader and `provenance.tool` name for the generic accessibility read.
pub const SCREEN_TEXT_TOOL: &str = "screen_text_reader";

/// Reads the focused window's accessibility tree through the driver it was constructed with.
pub struct AccessibleTextReader {
    driver: Arc<dyn OsDriver>,
}

impl AccessibleTextReader {
    /// Take the same default-deny driver the Probe uses. `Reader::read` receives no driver, so
    /// the reader holds it for the tree read.
    pub fn new(driver: Arc<dyn OsDriver>) -> Self {
        Self { driver }
    }
}

impl Reader for AccessibleTextReader {
    fn manifest(&self) -> ToolManifest {
        ToolManifest {
            name: SCREEN_TEXT_TOOL.into(),
            description: "Reads the focused window's bounded accessibility text (UI Automation \
                          or Accessibility) as a read-only fallback when no dedicated reader \
                          applies."
                .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            tier: Tier::Text,
            side_effect: SideEffect::ReadsUserState,
        }
    }

    fn kind(&self) -> ReaderKind {
        ReaderKind::ScreenText
    }

    /// The generic read needs an identified app; an empty context has no window to walk.
    fn applies(&self, context: &ReaderContext) -> bool {
        context.app.is_some()
    }

    fn fallback(&self) -> bool {
        true
    }

    fn read(
        &self,
        context: &ReaderContext,
        _budget: Budget,
        cancel: &Cancel,
    ) -> Result<ReaderReport, ReaderFailure> {
        let started = Instant::now();
        // The driver reads the frontmost window, so name the app this read belongs to: the
        // context was sampled before the read, and a focus change in between must not return
        // another app's text under this app's id (#240 review).
        let Some(pid) = context
            .live
            .as_ref()
            .map(|live| live.pid)
            .or_else(|| context.app.as_ref().and_then(|app| app.pid))
        else {
            return Err(ReaderFailure::spent(
                Issue::new(
                    IssueKind::Downgraded,
                    format!(
                        "{SCREEN_TEXT_TOOL} skipped: the focused app has no process id, so the \
                         read cannot be bound"
                    ),
                ),
                spent(started),
            ));
        };
        // A capture binding lets the read continue after Tweakie's own panel takes focus (#418):
        // the driver verifies the captured window and process before reading it, and refuses a
        // foreground app the user switched to. Without one the read stays foreground-only, and
        // the panel being frontmost becomes a `Skipped` note instead of a failure.
        let mut request = UiTreeRequest {
            expected_pid: Some(pid),
            ..UiTreeRequest::default()
        };
        if let Some(live) = &context.live {
            request.expected_window = live.window;
            request.expected_started_at = live.process_started_at;
        }
        // One blocking driver call; the registry checks the budget and cancel before and after.
        // A platform without a tree returns `Unsupported`, which becomes a reader issue.
        let tree = match self.driver.ui_tree(&request) {
            Ok(tree) => tree,
            Err(error) => return Err(ReaderFailure::spent(issue_from(error), spent(started))),
        };
        if cancel.is_cancelled() {
            return Err(ReaderFailure::spent(
                Issue::new(
                    IssueKind::Cancelled,
                    format!("{SCREEN_TEXT_TOOL} was cancelled; its partial result was dropped"),
                ),
                spent(started),
            ));
        }

        let (text, rendered_truncated) = render_text(&tree);
        // An empty tree is not a live window with nothing to say: the driver may have found no
        // focused window at all. Publishing it would let a failed read look like a successful
        // one, so it becomes a note instead (#240 review).
        if text.trim().is_empty() {
            return Err(ReaderFailure::spent(
                Issue::new(
                    IssueKind::Downgraded,
                    format!("{SCREEN_TEXT_TOOL} found no accessible text"),
                ),
                spent(started),
            ));
        }
        // The renderer reports its own character cap; the driver marks a walk stopped by the
        // depth, node or time bound. Either one means this block is partial.
        let truncated = rendered_truncated || tree_truncated(&tree);
        // The window name is the only locator this read has; the content itself is app-live.
        let window = tree
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                context
                    .app
                    .as_ref()
                    .and_then(|app| app.window_title.clone())
            })
            .unwrap_or_else(|| "unknown".into());
        let report = ReaderReport::new(ReaderKind::ScreenText, ReaderLocator::none())
            .position("window", window)
            .freshness(Freshness::Live)
            .origin(ContentOrigin::AppLive)
            .position_alignment(PositionAlignment::SameSource)
            .content_window(text, MAX_TEXT_CHARS)
            .content_already_truncated(truncated)
            // A capped tree is partial: say so instead of presenting it as a complete read.
            .confidence(if truncated {
                Confidence::Low
            } else {
                Confidence::High
            });
        Ok(report)
    }
}

/// Whether any node in the tree was cut by the driver's walk bounds.
fn tree_truncated(node: &UiNode) -> bool {
    node.truncated || node.children.iter().any(tree_truncated)
}

fn spent(started: Instant) -> Budget {
    Budget {
        time: Some(started.elapsed()),
        ..Budget::default()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use contracts::EvidenceContent;
    use driver::{
        CursorPosition, DisplayId, DriverError, FocusedApp, HotKey, HotKeyCallback, HotKeyId,
        InputAction, Permission, PermissionStatus, Platform, Result as DriverResult, Screenshot,
        ScreenshotRequest, UiNode, UiRole,
    };

    use super::*;
    use crate::readers::freshness::LiveHandle;
    use crate::readers::registry::ReaderRegistry;
    use crate::readers::report::{READER_BLOCK_SCHEMA, STALE_NOTE};
    use contracts::EvidenceHandle;

    #[test]
    fn the_manifest_is_a_read_only_text_fallback() {
        let reader = reader(Ok(tree()));
        let manifest = reader.manifest();
        assert_eq!(manifest.name, SCREEN_TEXT_TOOL);
        assert_eq!(manifest.tier, Tier::Text);
        assert_eq!(manifest.side_effect, SideEffect::ReadsUserState);
        assert!(reader.fallback());
        assert_eq!(reader.kind(), ReaderKind::ScreenText);
    }

    #[test]
    fn a_tree_becomes_one_live_reader_block() {
        let report = reader(Ok(tree())).read(&context(), Budget::default(), &Cancel::default());
        let evidence = report
            .expect("a report")
            .into_evidence(EvidenceHandle("h".into()), Duration::ZERO);
        let EvidenceContent::Text(text) = &evidence.content else {
            panic!("expected text evidence");
        };
        assert!(text.contains(&format!("schema: {READER_BLOCK_SCHEMA}")));
        assert!(text.contains("kind: screen-text"), "{text}");
        assert!(text.contains("locator.type: none"), "{text}");
        assert!(text.contains("position.window: Notes"), "{text}");
        assert!(text.contains("content.freshness: live"), "{text}");
        assert!(text.contains("content.origin: app-live"), "{text}");
        assert!(
            text.contains("content.position_alignment: same-source"),
            "{text}"
        );
        assert!(text.contains("Window \"Notes\""), "{text}");
        assert!(text.contains("Button \"Save\""), "{text}");
        assert!(!text.contains(STALE_NOTE), "{text}");
        assert_eq!(evidence.provenance.tool, SCREEN_TEXT_TOOL);
    }

    #[test]
    fn a_window_name_falls_back_to_the_context_title() {
        let mut empty = tree();
        empty.name = None;
        let report = reader(Ok(empty))
            .read(&context(), Budget::default(), &Cancel::default())
            .expect("a report");
        let text = report.render();
        assert!(text.contains("position.window: Untitled"), "{text}");
    }

    #[test]
    fn an_empty_tree_is_a_downgraded_note() {
        let failure = reader(Ok(UiNode::default()))
            .read(&context(), Budget::default(), &Cancel::default())
            .expect_err("an empty read is not evidence");
        assert_eq!(failure.issue.kind, IssueKind::Downgraded);
        assert!(failure.issue.message.contains("no accessible text"));
        assert!(failure.spent.time.is_some());
    }

    #[test]
    fn a_truncated_walk_marks_the_block_and_lowers_confidence() {
        let mut cut = tree();
        cut.children[0].truncated = true;
        let report = reader(Ok(cut))
            .read(&context(), Budget::default(), &Cancel::default())
            .expect("a report");
        assert!(report.render().contains("content.truncated: true"));
        let evidence = report.into_evidence(EvidenceHandle("h".into()), Duration::ZERO);
        assert_eq!(evidence.provenance.confidence, Confidence::Low);
        let EvidenceContent::Text(text) = &evidence.content else {
            panic!("expected text evidence");
        };
        assert!(text.contains("content.truncated: true"), "{text}");
    }

    #[test]
    fn a_driver_error_is_a_reader_issue() {
        let failure = reader(Err(DriverError::unsupported("ui_tree", Platform::MacOs)))
            .read(&context(), Budget::default(), &Cancel::default())
            .expect_err("no report");
        assert_eq!(failure.issue.kind, IssueKind::Unsupported);
        assert!(failure.issue.message.contains("ui_tree"), "{:?}", failure);
        assert!(failure.spent.time.is_some());
    }

    #[test]
    fn the_read_is_bound_to_the_context_app() {
        let driver = Arc::new(FakeDriver {
            tree: Mutex::new(Ok(tree())),
            request: Mutex::new(None),
        });
        AccessibleTextReader::new(driver.clone())
            .read(&context(), Budget::default(), &Cancel::default())
            .expect("a report");
        let request = driver.request.lock().unwrap().expect("a request");
        assert_eq!(request.expected_pid, Some(42));
        // #418: the capture binding rides along, so the driver can read the captured window
        // while Tweakie's own panel is frontmost and revalidate it first.
        assert_eq!(request.expected_window, Some(driver::WindowId(7)));
        assert_eq!(request.expected_started_at, Some(900));
    }

    #[test]
    fn an_app_without_a_pid_is_not_read() {
        // No pid in the app and no capture binding either: nothing names a process to read.
        let mut context = context();
        context.app.as_mut().unwrap().pid = None;
        context.live = None;
        let failure = reader(Ok(tree()))
            .read(&context, Budget::default(), &Cancel::default())
            .expect_err("an unbound read is refused");
        assert_eq!(failure.issue.kind, IssueKind::Downgraded);
        assert!(failure.spent.time.is_some());
    }

    #[test]
    fn a_permission_error_keeps_its_kind() {
        let failure = reader(Err(DriverError::PermissionDenied(
            Permission::Accessibility,
        )))
        .read(&context(), Budget::default(), &Cancel::default())
        .expect_err("no report");
        assert_eq!(failure.issue.kind, IssueKind::PermissionDenied);
    }

    #[test]
    fn the_registry_runs_the_fallback_only_without_specific_evidence() {
        let fallback = Arc::new(reader(Ok(tree())));
        let registry = ReaderRegistry::new(vec![fallback]);
        let context = context();
        let captured =
            registry.capture(&context, Budget::default(), &Cancel::default(), true, None);
        assert_eq!(captured.evidence.len(), 1);

        // With a specific reader that succeeds, the generic read is skipped with a note.
        let specific = Arc::new(FixedReader {
            name: "pdf_reader",
            kind: ReaderKind::Pdf,
            fallback: false,
            outcome: Ok(report()),
        });
        let fallback = Arc::new(reader(Ok(tree())));
        let registry = ReaderRegistry::new(vec![fallback, specific]);
        let captured =
            registry.capture(&context, Budget::default(), &Cancel::default(), true, None);
        assert_eq!(captured.evidence.len(), 1);
        assert!(
            captured
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Downgraded
                    && issue.message.contains("a document reader produced content")),
            "{:?}",
            captured.issues
        );

        // A failing specific reader does not suppress the fallback.
        let specific = Arc::new(FixedReader {
            name: "pdf_reader",
            kind: ReaderKind::Pdf,
            fallback: false,
            outcome: Err(Issue::new(IssueKind::Failed, "specific failed")),
        });
        let fallback = Arc::new(reader(Ok(tree())));
        let registry = ReaderRegistry::new(vec![fallback, specific]);
        let captured =
            registry.capture(&context, Budget::default(), &Cancel::default(), true, None);
        assert_eq!(captured.evidence.len(), 1);
        assert!(captured.evidence[0].provenance.tool == SCREEN_TEXT_TOOL);
    }

    #[test]
    fn the_capability_view_keeps_the_linux_refusal() {
        use crate::readers::capabilities::{ManifestPlatform, SupportStatus};

        let registry = ReaderRegistry::new(vec![Arc::new(reader(Ok(tree())))]);
        let view = registry.capabilities(ManifestPlatform::Linux).unwrap();
        assert_eq!(view.readers.len(), 1);
        assert_eq!(view.readers[0].tool, SCREEN_TEXT_TOOL);
        assert_eq!(view.readers[0].statuses, vec![SupportStatus::Unsupported]);
    }

    #[test]
    fn the_reader_takes_the_context_live_handle() {
        let report = reader(Ok(tree()))
            .read(&context(), Budget::default(), &Cancel::default())
            .expect("a report");
        let text = report.live_from_context(&context()).render();
        assert!(text.contains("handle.live.pid: 42"), "{text}");
    }

    fn context() -> ReaderContext {
        ReaderContext {
            app: Some(crate::readers::context::ReaderApp {
                id: Some("test.exe".into()),
                name: Some("Test".into()),
                pid: Some(42),
                window_title: Some("Untitled".into()),
            }),
            live: Some(LiveHandle {
                app_id: Some("test.exe".into()),
                pid: 42,
                window: Some(driver::WindowId(7)),
                process_started_at: Some(900),
            }),
            ..ReaderContext::default()
        }
    }

    fn tree() -> UiNode {
        let mut root = UiNode {
            role: UiRole::Window,
            platform_role: "Window".into(),
            name: Some("Notes".into()),
            enabled: true,
            ..UiNode::default()
        };
        root.children.push(UiNode {
            role: UiRole::Button,
            platform_role: "Button".into(),
            name: Some("Save".into()),
            enabled: true,
            ..UiNode::default()
        });
        root
    }

    fn report() -> ReaderReport {
        // A body over the fallback threshold (#418), so the generic read is skipped.
        ReaderReport::new(ReaderKind::Pdf, ReaderLocator::file("C:\\docs\\paper.pdf"))
            .origin(ContentOrigin::File)
            .source_state(Some(true), "test.Saved")
            .content_window("saved bytes".repeat(40), 1024)
    }

    fn reader(result: DriverResult<UiNode>) -> AccessibleTextReader {
        AccessibleTextReader::new(Arc::new(FakeDriver {
            tree: Mutex::new(result),
            request: Mutex::new(None),
        }))
    }

    struct FakeDriver {
        tree: Mutex<DriverResult<UiNode>>,
        request: Mutex<Option<UiTreeRequest>>,
    }

    impl OsDriver for FakeDriver {
        fn platform(&self) -> Platform {
            Platform::Windows
        }
        fn permissions(&self) -> Vec<PermissionStatus> {
            Vec::new()
        }
        fn request_permission(&self, _: Permission) -> DriverResult<()> {
            Ok(())
        }
        fn focused_app(&self) -> DriverResult<FocusedApp> {
            Err(DriverError::unsupported("focused_app", Platform::Windows))
        }
        fn selected_text(&self, _: Option<&FocusedApp>) -> DriverResult<Option<String>> {
            Ok(None)
        }
        fn browser_url(&self, _: &FocusedApp) -> DriverResult<Option<String>> {
            Ok(None)
        }
        fn cursor(&self) -> DriverResult<CursorPosition> {
            Ok(CursorPosition {
                display: DisplayId(1),
                x: 0.0,
                y: 0.0,
            })
        }
        fn screenshot(&self, _: &ScreenshotRequest) -> DriverResult<Screenshot> {
            Err(DriverError::unsupported("screenshot", Platform::Windows))
        }
        fn ui_tree(&self, request: &UiTreeRequest) -> DriverResult<UiNode> {
            *self.request.lock().unwrap() = Some(*request);
            self.tree.lock().unwrap().clone()
        }
        fn perform(&self, _: &InputAction) -> DriverResult<()> {
            Ok(())
        }
        fn register_hotkey(&self, _: HotKey, _: HotKeyCallback) -> DriverResult<HotKeyId> {
            Ok(HotKeyId(1))
        }
        fn unregister_hotkey(&self, _: HotKeyId) -> DriverResult<()> {
            Ok(())
        }
        fn secret_get(&self, _: &str) -> DriverResult<Option<String>> {
            Ok(None)
        }
        fn secret_set(&self, _: &str, _: &str) -> DriverResult<()> {
            Ok(())
        }
        fn secret_delete(&self, _: &str) -> DriverResult<()> {
            Ok(())
        }
        fn capture_pause(&self) -> DriverResult<Option<driver::PauseReason>> {
            Ok(None)
        }
    }

    struct FixedReader {
        name: &'static str,
        kind: ReaderKind,
        fallback: bool,
        outcome: Result<ReaderReport, Issue>,
    }

    impl Reader for FixedReader {
        fn manifest(&self) -> ToolManifest {
            ToolManifest {
                name: self.name.into(),
                description: "a test reader".into(),
                input_schema: serde_json::json!({"type": "object"}),
                tier: Tier::Text,
                side_effect: SideEffect::ReadsUserState,
            }
        }
        fn kind(&self) -> ReaderKind {
            self.kind
        }
        fn fallback(&self) -> bool {
            self.fallback
        }
        fn read(
            &self,
            _: &ReaderContext,
            _: Budget,
            _: &Cancel,
        ) -> Result<ReaderReport, ReaderFailure> {
            self.outcome.clone().map_err(ReaderFailure::new)
        }
    }
}
