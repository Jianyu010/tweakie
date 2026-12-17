//! macOS implementation of [`driver::OsDriver`], ported from the Swift v0
//! (`Sources/TweakieCore/Context/ContextCapture.swift`, `Support/Permissions.swift`,
//! `Support/Keychain.swift`, `Sources/Tweakie/HotKey.swift`).
//!
//! Every method may be called from any thread. Capture uses AX, CoreGraphics, ScreenCaptureKit
//! and NSWorkspace, which need no particular thread; only hotkey registration hops to the main
//! thread (see [`hotkey`]). The crate is empty on other platforms, so the workspace builds
//! everywhere.
#![cfg(target_os = "macos")]

mod ax;
mod browser;
mod focus;
mod geometry;
mod hotkey;
mod idle;
mod input;
mod keychain;
mod proxy;
mod screen;

use std::time::Duration;

use driver::{
    CapturePolicy, CursorPosition, DisplayId, DocumentText, DocumentTextRequest, DriverError,
    Exclusion, FocusCallback, FocusedApp, GeometryCallback, HotKey, HotKeyCallback, HotKeyId,
    InputAction, InputEventCallback, MotionCallback, NodeActionRequest, NodeActionResult, OsDriver,
    PauseReason, Permission, PermissionState, PermissionStatus, Platform, ReadSource, Result,
    RunningApp, Screenshot, ScreenshotRequest, SystemProxy, UiNode, UiTreeRequest, VisibleWindow,
    WatchId, WindowId, read_source,
};
use objc2::rc::autoreleasepool;
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace};
use objc2_application_services::{AXIsProcessTrustedWithOptions, kAXTrustedCheckOptionPrompt};
use objc2_core_foundation::{CFBoolean, CFDictionary, CFString};
use objc2_core_graphics::CGRequestScreenCaptureAccess;
use objc2_foundation::{NSString, NSURL};

#[derive(Debug, Default)]
pub struct MacDriver {
    policy: CapturePolicy,
}

impl MacDriver {
    pub fn new() -> Self {
        Self::default()
    }
}

fn todo(operation: &'static str) -> DriverError {
    DriverError::unsupported(operation, Platform::MacOs)
}

/// The app fields shared by `focused_app` and `app_behind_own`. Window details need
/// Accessibility; `fallback_title` is the CG window name to keep when AX gives none.
fn app_details(app: &NSRunningApplication, fallback_title: Option<String>) -> FocusedApp {
    let pid = app.processIdentifier();
    let trusted = ax::trusted();
    let mut focused = FocusedApp {
        name: app.localizedName().map(|s| s.to_string()),
        id: app.bundleIdentifier().map(|s| s.to_string()),
        pid: u32::try_from(pid).ok(),
        window_title: fallback_title,
        // Without Accessibility the window's display is unknown; the cursor is the best
        // available approximation. With it, a failed geometry read leaves it None rather
        // than recording the cursor's monitor as the window's.
        display: if trusted {
            None
        } else {
            screen::cursor().ok().map(|c| c.display)
        },
        ..Default::default()
    };
    if trusted {
        // A window that does not answer leaves the details empty; the app is still known.
        if let Ok(Some(window)) = ax::focused_window(&ax::application(pid)) {
            if let Some(title) = ax::title(&window).ok().flatten() {
                focused.window_title = Some(title);
            }
            focused.document_path = ax::document_path(&window).ok().flatten();
            focused.display = ax::window_display(&window).map(DisplayId);
        }
    }
    // `window` stays empty here: the capture binding samples it with `front_window`,
    // so the recorder's and the return-tail watcher's frequent focus polls do not pay
    // for a CGWindowList enumeration (#418 review).
    focused
}

fn granted(on: bool) -> PermissionState {
    if on {
        PermissionState::Granted
    } else {
        PermissionState::Denied
    }
}

impl OsDriver for MacDriver {
    fn platform(&self) -> Platform {
        Platform::MacOs
    }

    // Permissions.swift. Automation is granted per target app, so it cannot be read up front.
    fn permissions(&self) -> Vec<PermissionStatus> {
        vec![
            PermissionStatus {
                permission: Permission::Accessibility,
                state: granted(ax::trusted()),
            },
            PermissionStatus {
                permission: Permission::ScreenCapture,
                state: granted(screen::screen_capture_granted()),
            },
            PermissionStatus {
                permission: Permission::Automation,
                state: PermissionState::Unknown,
            },
        ]
    }

    fn request_permission(&self, permission: Permission) -> Result<()> {
        match permission {
            Permission::Accessibility => {
                // SAFETY: reading an immutable framework constant.
                let key: &CFString = unsafe { kAXTrustedCheckOptionPrompt };
                let options = CFDictionary::<CFString, CFBoolean>::from_slices(
                    &[key],
                    &[CFBoolean::new(true)],
                );
                // SAFETY: the documented options dictionary.
                unsafe { AXIsProcessTrustedWithOptions(Some(options.as_opaque())) };
            }
            Permission::ScreenCapture => {
                CGRequestScreenCaptureAccess();
            }
            // There is no prompt API without a target app; open the settings page instead.
            Permission::Automation => autoreleasepool(|_| {
                let url = NSURL::URLWithString(&NSString::from_str(
                    "x-apple.systempreferences:com.apple.preference.security?Privacy_Automation",
                ));
                let opened = url.is_some_and(|u| NSWorkspace::sharedWorkspace().openURL(&u));
                if !opened {
                    return Err(DriverError::Os {
                        operation: "request_permission",
                        message: "could not open System Settings".into(),
                    });
                }
                Ok(())
            })?,
        }
        Ok(())
    }

    // App activation, read from the same NSWorkspace the focus watch observes. Switching
    // between windows of one app does not activate it; the Recorder's fallback covers that.
    fn watch_focus(&self, on_change: FocusCallback) -> Result<WatchId> {
        focus::watch(on_change)
    }

    fn unwatch_focus(&self, id: WatchId) -> Result<()> {
        focus::unwatch(id)
    }

    // Space switches and app activation/hide/unhide come from the same NSWorkspace; a window
    // moved inside one Space is left to the caller's fallback.
    fn watch_geometry(&self, on_change: GeometryCallback) -> Result<WatchId> {
        geometry::watch(on_change)
    }

    fn unwatch_geometry(&self, id: WatchId) -> Result<()> {
        geometry::unwatch(id)
    }

    // NSWorkspace needs the host's main run loop to notice app switches; Tweakie's app runs
    // one. Window details need Accessibility and are left empty without it.
    fn focused_app(&self) -> Result<FocusedApp> {
        autoreleasepool(|_| {
            let Some(app) = NSWorkspace::sharedWorkspace().frontmostApplication() else {
                return Err(DriverError::Os {
                    operation: "focused_app",
                    message: "no frontmost app".into(),
                });
            };
            Ok(app_details(&app, None))
        })
    }

    // The app the user was in before focus returned to Tweakie's panel (#605): the frontmost
    // regular window that is not Tweakie's, resolved to its app.
    fn app_behind_own(&self) -> Result<FocusedApp> {
        autoreleasepool(|_| {
            let Some((pid, title)) = screen::app_behind_own() else {
                return Err(DriverError::Os {
                    operation: "app_behind_own",
                    message: "no app window behind Tweakie".into(),
                });
            };
            let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
            else {
                return Err(DriverError::Os {
                    operation: "app_behind_own",
                    message: "the app behind Tweakie is gone".into(),
                });
            };
            Ok(app_details(&app, title))
        })
    }

    // The window a capture binds to (#418). CGWindowList names it without the accessibility
    // permission, and the app's first layer-0 window is its front window.
    fn front_window(&self, pid: u32) -> Result<Option<WindowId>> {
        Ok(screen::front_window(pid).map(WindowId))
    }

    // A bound accessibility read may revisit the captured window after Tweakie's panel becomes
    // frontmost; the window number in the CG window list is enough to tell it is still open
    // (#418). Read-only and never focuses anything.
    fn window_exists(&self, window: WindowId, pid: u32) -> Result<bool> {
        Ok(screen::window_exists(window, pid))
    }

    fn selected_text(&self, app: Option<&FocusedApp>) -> Result<Option<String>> {
        if !ax::trusted() {
            return Err(DriverError::PermissionDenied(Permission::Accessibility));
        }
        // The app's focused element, as in the Swift app. (The system-wide element's
        // AXFocusedUIElement often answers kAXErrorCannotComplete.) Reading the app's own tree
        // binds the selection to the app that was checked: a focus change while this runs cannot
        // return another app's text. Without a pid there is nothing to bind to, so no selection.
        let pid = match app {
            Some(app) => app.pid.and_then(|pid| i32::try_from(pid).ok()),
            None => autoreleasepool(|_| {
                NSWorkspace::sharedWorkspace()
                    .frontmostApplication()
                    .map(|app| app.processIdentifier())
            }),
        };
        match pid {
            Some(pid) => ax::selected_text(&ax::application(pid)),
            None => Ok(None),
        }
    }

    fn browser_url(&self, app: &FocusedApp) -> Result<Option<String>> {
        match &app.id {
            Some(id) => browser::current(id),
            None => Ok(None),
        }
    }

    // AX document text of the expected app: the selection and up to `max_chars` of the document
    // body (a web area's static text, or a focused native text area's value), never the UI tree.
    // The read is bound to the pid, so another app coming forward mid-read cannot return its
    // text, and a focused password field refuses the whole read (#577). The capture policy and
    // window binding are enforced like `ui_tree`: a stale or foreign binding must not read.
    fn document_text(&self, request: &DocumentTextRequest) -> Result<Option<DocumentText>> {
        autoreleasepool(|_| {
            if !ax::trusted() {
                return Err(DriverError::PermissionDenied(Permission::Accessibility));
            }
            let Some(pid) = i32::try_from(request.expected_pid).ok() else {
                return Ok(None);
            };
            // A deny that arrived after capture stops the read; an unknown bundle id fails
            // closed, as on the action path.
            let id = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
                .and_then(|app| app.bundleIdentifier())
                .map(|id| id.to_string())
                .filter(|id| !id.trim().is_empty());
            if self
                .policy
                .exclusion_parts(id.as_deref(), Some(request.expected_pid))
                != Exclusion::Allowed
            {
                return Err(DriverError::Os {
                    operation: "document_text",
                    message: "the app is not in the capture allowlist".into(),
                });
            }
            let Some(app) = NSWorkspace::sharedWorkspace().frontmostApplication() else {
                return Err(DriverError::Os {
                    operation: "document_text",
                    message: "no frontmost app".into(),
                });
            };
            let foreground_id = app
                .bundleIdentifier()
                .map(|id| id.to_string())
                .filter(|id| !id.trim().is_empty());
            let foreground_pid =
                u32::try_from(app.processIdentifier()).map_err(|_| DriverError::Os {
                    operation: "document_text",
                    message: "the foreground app has no process id".into(),
                })?;
            let exclusion = self
                .policy
                .exclusion_parts(foreground_id.as_deref(), Some(foreground_pid));
            if exclusion == Exclusion::Denied && foreground_id.is_none() {
                return Err(DriverError::Os {
                    operation: "document_text",
                    message: "the foreground app could not be identified".into(),
                });
            }
            match read_source(
                exclusion,
                foreground_pid,
                Some(request.expected_pid),
                request.expected_window,
                "document_text",
            )? {
                ReadSource::Foreground => ax::document_text(pid, request),
                // Tweakie's panel is frontmost. The AX read follows the app's AX-focused
                // window, so require the bound window to still be that app's front window.
                // macOS has no process creation stamp, so this is the binding proof available.
                ReadSource::Bound(expected_window) => {
                    if screen::front_window(request.expected_pid) == Some(expected_window.0) {
                        return ax::document_text(pid, request);
                    }
                    Err(
                        if screen::window_exists(expected_window, request.expected_pid) {
                            DriverError::Skipped {
                                operation: "document_text",
                                message: "the app's front window changed after the capture".into(),
                            }
                        } else {
                            DriverError::Expired {
                                operation: "document_text",
                                message:
                                    "the bound window was closed before the accessibility read"
                                        .into(),
                            }
                        },
                    )
                }
            }
        })
    }

    fn cursor(&self) -> Result<CursorPosition> {
        screen::cursor()
    }

    fn idle_time(&self) -> Result<Option<Duration>> {
        idle::idle_time()
    }

    fn screenshot(&self, request: &ScreenshotRequest) -> Result<Screenshot> {
        screen::screenshot(request, &self.policy)
    }

    fn set_allowed_apps(&self, apps: Vec<String>) {
        self.policy.set(apps);
    }

    fn capture_policy(&self) -> CapturePolicy {
        self.policy.clone()
    }

    // NSWorkspace's list, filtered to ordinary and menu-bar apps and deduplicated by bundle id:
    // one app can have several processes. Window counts are not read here, which would need
    // Screen Recording or Accessibility; Settings shows the label and id instead.
    fn running_apps(&self) -> Result<Vec<RunningApp>> {
        autoreleasepool(|_| {
            let apps = NSWorkspace::sharedWorkspace().runningApplications();
            let own = i64::from(std::process::id());
            let mut out: Vec<RunningApp> = Vec::new();
            for index in 0..apps.count() {
                // SAFETY: `index` is below `apps.count()`.
                let app = unsafe { apps.objectAtIndex_unchecked(index) };
                if i64::from(app.processIdentifier()) == own
                    || !matches!(
                        app.activationPolicy(),
                        NSApplicationActivationPolicy::Regular
                            | NSApplicationActivationPolicy::Accessory
                    )
                {
                    continue;
                }
                // The stable id on macOS is the bundle id; an app without one is not offered
                // for the picker, since a path id would never match `focused_app`, which
                // reports bundle ids (#164).
                let Some(id) = app.bundleIdentifier().map(|value| value.to_string()) else {
                    continue;
                };
                if out.iter().any(|seen| seen.id == id) {
                    continue;
                }
                let label = app
                    .localizedName()
                    .map(|value| value.to_string())
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| id.clone());
                out.push(RunningApp {
                    id,
                    label,
                    windows: None,
                });
            }
            out.sort_by(|a, b| {
                a.label
                    .to_lowercase()
                    .cmp(&b.label.to_lowercase())
                    .then_with(|| a.id.cmp(&b.id))
            });
            Ok(out)
        })
    }

    fn displays(&self) -> Result<Vec<DisplayId>> {
        screen::displays()
    }

    fn display_bounds(&self, display: DisplayId) -> Result<driver::Rect> {
        screen::display_bounds(display)
    }

    fn visible_windows(&self) -> Result<Vec<VisibleWindow>> {
        let (frontmost, regular_apps) = autoreleasepool(|_| {
            let workspace = NSWorkspace::sharedWorkspace();
            let frontmost = workspace.frontmostApplication().map(|app| {
                (
                    app.processIdentifier(),
                    app.bundleIdentifier().map(|s| s.to_string()),
                )
            });
            let apps = workspace.runningApplications();
            let own = std::process::id() as i32;
            let mut regular = std::collections::HashMap::new();
            for index in 0..apps.count() {
                // SAFETY: `index` is below `apps.count()`.
                let app = unsafe { apps.objectAtIndex_unchecked(index) };
                let pid = app.processIdentifier();
                if pid == own
                    || !matches!(
                        app.activationPolicy(),
                        NSApplicationActivationPolicy::Regular
                    )
                {
                    continue;
                }
                if let Some(id) = app.bundleIdentifier().map(|s| s.to_string()) {
                    regular.insert(pid, id);
                }
            }
            if let Some((pid, Some(ref id))) = frontmost
                && pid != own
            {
                regular.entry(pid).or_insert_with(|| id.clone());
            }
            (frontmost, regular)
        });
        let frontmost_pid = frontmost.as_ref().map(|(pid, _)| *pid);
        if let Ok(list) = screen::visible_windows(&self.policy, frontmost_pid, &regular_apps)
            && !list.is_empty()
        {
            return Ok(list);
        }
        // Fallback when CGWindowList found nothing but Accessibility is granted: return the
        // frontmost window's geometry so single-window docking still works.
        if ax::trusted()
            && let Some((pid, bundle_id)) = frontmost
            && pid != std::process::id() as i32
            && let Ok(Some(window)) = ax::focused_window(&ax::application(pid))
            && let Some((_, cg_rect)) = ax::window_cg_rect(&window)
        {
            let app_check = FocusedApp {
                id: bundle_id.clone(),
                pid: u32::try_from(pid).ok(),
                ..Default::default()
            };
            let allowed = !self.policy.is_excluded(&app_check);
            let (display, rect) = screen::normalize_rect(
                cg_rect.origin.x,
                cg_rect.origin.y,
                cg_rect.size.width,
                cg_rect.size.height,
            );
            let title = if allowed {
                ax::title(&window).ok().flatten()
            } else {
                None
            };
            return Ok(vec![VisibleWindow {
                window_id: pid.max(0) as u64,
                app: allowed.then_some(bundle_id).flatten(),
                title,
                display,
                rect,
                focused: true,
            }]);
        }
        Ok(Vec::new())
    }

    // AX tree of the frontmost window. Accessibility must be granted, the app must have a stable
    // identity, and the driver's default-deny policy must allow it before any element is read
    // (#240). The walk is bounded by depth and node count and never changes the user's state.
    fn ui_tree(&self, request: &UiTreeRequest) -> Result<UiNode> {
        autoreleasepool(|_| {
            // The AX walk follows the app's AX-focused window, which is only the bound one while
            // the app is frontmost. A background read is not open on this platform yet.
            if request.allow_background {
                return Err(DriverError::unsupported("ui_tree", Platform::MacOs));
            }
            if !ax::trusted() {
                return Err(DriverError::PermissionDenied(Permission::Accessibility));
            }
            let Some(app) = NSWorkspace::sharedWorkspace().frontmostApplication() else {
                return Err(DriverError::Os {
                    operation: "ui_tree",
                    message: "no frontmost app".into(),
                });
            };
            let id = app
                .bundleIdentifier()
                .map(|id| id.to_string())
                .filter(|id| !id.trim().is_empty());
            let pid = u32::try_from(app.processIdentifier()).map_err(|_| DriverError::Os {
                operation: "ui_tree",
                message: "the foreground app has no process id".into(),
            })?;
            let exclusion = self.policy.exclusion_parts(id.as_deref(), Some(pid));
            if exclusion == Exclusion::Denied && id.is_none() {
                return Err(DriverError::Os {
                    operation: "ui_tree",
                    message: "the foreground app could not be identified".into(),
                });
            }
            match read_source(
                exclusion,
                pid,
                request.expected_pid,
                request.expected_window,
                "ui_tree",
            )? {
                ReadSource::Foreground => ax::ui_tree(pid, *request),
                // Tweakie's panel is frontmost. The AX walk follows the app's AX-focused window,
                // so the captured window is pinned by requiring it to still be that app's front
                // window: otherwise the app moved focus itself (a popup, an OAuth window) and
                // the read would describe a window the packet never named (#418 review).
                // macOS has no process creation stamp, so the owner check is the longest-lived
                // proof available.
                ReadSource::Bound(expected_window) => {
                    let expected_pid = request.expected_pid.ok_or(DriverError::Skipped {
                        operation: "ui_tree",
                        message: "the read has no bound process".into(),
                    })?;
                    if screen::front_window(expected_pid) == Some(expected_window.0) {
                        return ax::ui_tree(expected_pid, *request);
                    }
                    // Distinguish a closed window from one the app left in the background, so
                    // the note tells the user which happened.
                    Err(if screen::window_exists(expected_window, expected_pid) {
                        DriverError::Skipped {
                            operation: "ui_tree",
                            message: "the app's front window changed after the capture".into(),
                        }
                    } else {
                        DriverError::Expired {
                            operation: "ui_tree",
                            message: "the bound window was closed before the accessibility read"
                                .into(),
                        }
                    })
                }
            }
        })
    }

    fn perform(&self, _action: &InputAction) -> Result<()> {
        Err(todo("perform"))
    }

    // Quiet AX action on a node from the snapshot (P6). Accessibility must be granted, the
    // snapshot's window must still be open and still be the app's front window (the AX walk
    // follows AXFocusedWindow, like a bound ui_tree read), and the node is then found by the
    // identity the snapshot emitted. AXPress / AXValue do not focus or click.
    fn act_on_node(&self, request: &NodeActionRequest) -> Result<NodeActionResult> {
        // Input synthesis is Windows-only for now; the interface stays and answers Unsupported
        // before any accessibility check or focus change.
        if matches!(
            request.action,
            driver::NodeAction::Type(_) | driver::NodeAction::Paste(_) | driver::NodeAction::Key(_)
        ) {
            return Err(DriverError::unsupported("input", Platform::MacOs));
        }
        // macOS has no background action adapter yet; the interface stays and answers Unsupported
        // before any accessibility check.
        if request.background {
            return Err(DriverError::unsupported("act_on_node", Platform::MacOs));
        }
        autoreleasepool(|_| {
            if !ax::trusted() {
                return Err(DriverError::PermissionDenied(Permission::Accessibility));
            }
            let Some(window) = request.expected_window else {
                return Err(DriverError::Expired {
                    operation: "act_on_node",
                    message: "the snapshot was not bound to a window".into(),
                });
            };
            if !screen::window_exists(window, request.expected_pid) {
                return Err(DriverError::Expired {
                    operation: "act_on_node",
                    message: "the window the snapshot was read under was closed".into(),
                });
            }
            if screen::front_window(request.expected_pid) != Some(window.0) {
                return Err(DriverError::Expired {
                    operation: "act_on_node",
                    message: "the app's front window changed after the snapshot; take a fresh one"
                        .into(),
                });
            }
            if let Some(reason) = input::pause()? {
                return Err(DriverError::Skipped {
                    operation: "act_on_node",
                    message: format!("the session is paused ({reason:?})"),
                });
            }
            // The app the snapshot was read under must still pass the capture policy; a deny
            // that arrived after the snapshot stops the action, and an unknown bundle id fails
            // closed like the read path.
            let id = NSRunningApplication::runningApplicationWithProcessIdentifier(
                request.expected_pid as i32,
            )
            .and_then(|app| app.bundleIdentifier())
            .map(|id| id.to_string())
            .filter(|id| !id.trim().is_empty());
            if self
                .policy
                .exclusion_parts(id.as_deref(), Some(request.expected_pid))
                != Exclusion::Allowed
            {
                return Err(DriverError::Os {
                    operation: "act_on_node",
                    message: "the app is not in the capture allowlist".into(),
                });
            }
            ax::act_on_node(
                request.expected_pid,
                &request.reference.node.0,
                &request.action,
                request.max_depth,
                request.max_nodes,
            )
        })
    }

    fn register_hotkey(&self, hotkey: HotKey, on_press: HotKeyCallback) -> Result<HotKeyId> {
        hotkey::register(hotkey, on_press)
    }

    fn unregister_hotkey(&self, id: HotKeyId) -> Result<()> {
        hotkey::unregister(id)
    }

    fn secret_get(&self, account: &str) -> Result<Option<String>> {
        keychain::get(account)
    }

    fn secret_set(&self, account: &str, value: &str) -> Result<()> {
        keychain::set(account, value)
    }

    fn secret_delete(&self, account: &str) -> Result<()> {
        keychain::delete(account)
    }

    fn watch_input(&self, on_event: InputEventCallback) -> Result<WatchId> {
        input::watch(on_event)
    }

    fn unwatch_input(&self, id: WatchId) -> Result<()> {
        input::unwatch(id)
    }

    // The same listen-only tap carries moves; the caller is woken at most once per 50 ms.
    fn watch_motion(&self, on_move: MotionCallback) -> Result<WatchId> {
        input::watch_motion(on_move)
    }

    fn unwatch_motion(&self, id: WatchId) -> Result<()> {
        input::unwatch_motion(id)
    }

    fn capture_pause(&self) -> Result<Option<PauseReason>> {
        input::pause()
    }

    // CFNetworkCopySystemProxySettings, the dictionary `scutil --proxy` prints.
    fn system_proxy(&self) -> Result<SystemProxy> {
        proxy::system_proxy()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_scripts_match_the_swift_app() {
        assert_eq!(
            browser::script_for("com.apple.Safari").as_deref(),
            Some(r#"tell application id "com.apple.Safari" to return URL of front document"#)
        );
        assert!(
            browser::script_for("com.google.Chrome")
                .unwrap()
                .ends_with("URL of active tab of front window")
        );
        assert_eq!(browser::script_for("com.apple.TextEdit"), None);
    }

    #[test]
    fn non_browsers_have_no_url() {
        let app = FocusedApp {
            id: Some("com.apple.TextEdit".into()),
            ..Default::default()
        };
        assert_eq!(MacDriver::new().browser_url(&app), Ok(None));
    }

    #[test]
    fn cursor_is_normalized() {
        // CoreGraphics answers without any permission.
        let c = MacDriver::new().cursor().expect("cursor");
        assert!((0.0..=1.0).contains(&c.x) && (0.0..=1.0).contains(&c.y));
    }

    #[test]
    fn permissions_cover_capture() {
        let perms = MacDriver::new().permissions();
        for p in [Permission::Accessibility, Permission::ScreenCapture] {
            assert!(perms.iter().any(|s| s.permission == p));
        }
    }

    #[test]
    fn visible_windows_returns_normalized_layer_zero_windows() {
        let windows = MacDriver::new()
            .visible_windows()
            .expect("visible_windows succeeds without Screen Recording permission");
        for w in &windows {
            assert!(w.window_id > 0);
            assert!((0.0..=1.0).contains(&w.rect.x));
            assert!((0.0..=1.0).contains(&w.rect.y));
            assert!(w.rect.width > 0.0 && w.rect.width <= 1.0);
            assert!(w.rect.height > 0.0 && w.rect.height <= 1.0);
            assert!(
                w.app.is_none(),
                "default empty CapturePolicy must redact app identity"
            );
        }
    }

    /// Writes to the login Keychain, so it only runs when asked:
    /// `cargo test -p driver-macos -- --ignored`.
    #[test]
    #[ignore]
    fn keychain_round_trip() {
        let d = MacDriver::new();
        let account = "driver-macos-test";
        d.secret_delete(account).unwrap();
        assert_eq!(d.secret_get(account), Ok(None));
        d.secret_set(account, "one").unwrap();
        d.secret_set(account, "two").unwrap();
        assert_eq!(d.secret_get(account).unwrap().as_deref(), Some("two"));
        d.secret_delete(account).unwrap();
        d.secret_delete(account).unwrap();
        assert_eq!(d.secret_get(account), Ok(None));
    }
}
