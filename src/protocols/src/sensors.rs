use driver::{DriverError, FocusedApp, OsDriver, Permission, PermissionState, ScreenshotRequest};

use contracts::ContextPacket;

use crate::readers::LiveHandle;

/// Capture the user's current context through `driver`. Call this *before* showing any
/// Tweakie UI so the foreground app is still the one the user was looking at.
///
/// Port of `ContextCapture.capture()`. Never fails: each piece that cannot be read becomes a
/// note in [`ContextPacket::capture_issues`] and the rest is still captured.
pub fn capture_context(driver: &dyn OsDriver) -> ContextPacket {
    capture_context_traced(driver, &mut |_| {})
}

/// [`capture_context`], reporting each step to `trace` *before* it runs. A native crash inside
/// one driver call cannot be reported as a note, so a caller that prints the step first leaves
/// the last line naming where a running process died (#149).
pub fn capture_context_traced(
    driver: &dyn OsDriver,
    trace: &mut dyn FnMut(&'static str),
) -> ContextPacket {
    capture_context_with_binding_traced(driver, trace).0
}

/// [`capture_context_traced`] plus the process/window binding the capture sampled (#418).
///
/// The packet keeps only text fields; the readers need the pid, window and creation stamp to
/// read the captured window after Tweakie's own panel has become frontmost. Sampling the
/// binding here means the readers never repeat the focus reads that produced the packet.
pub fn capture_context_with_binding_traced(
    driver: &dyn OsDriver,
    trace: &mut dyn FnMut(&'static str),
) -> (ContextPacket, Option<LiveHandle>) {
    capture_with_binding(driver, trace, true, FocusSource::Foreground)
}

/// [`capture_context_with_binding_traced`] without the screenshot step (#605): the sensors, the
/// cursor and the display under it are recorded and a missing screen permission is still noted,
/// but no pixels are taken. `screenshot_display` names the display a submit-time capture should
/// use.
pub fn capture_context_deferred_with_binding_traced(
    driver: &dyn OsDriver,
    trace: &mut dyn FnMut(&'static str),
) -> (ContextPacket, Option<LiveHandle>) {
    capture_with_binding(driver, trace, false, FocusSource::Foreground)
}

/// [`capture_context_deferred_with_binding_traced`] reading the app behind Tweakie's own
/// frontmost window (#605): used when focus returns to the open panel, which is excluded from
/// capture. Policy, permission and focus-stability checks are the same.
pub fn capture_context_behind_own_traced(
    driver: &dyn OsDriver,
    trace: &mut dyn FnMut(&'static str),
) -> (ContextPacket, Option<LiveHandle>) {
    capture_with_binding(driver, trace, false, FocusSource::BehindOwn)
}

/// Which focus read names the app a capture describes.
#[derive(Clone, Copy)]
enum FocusSource {
    /// Whatever app is in front.
    Foreground,
    /// The frontmost app that is not Tweakie's own.
    BehindOwn,
}

fn read_focus(driver: &dyn OsDriver, source: FocusSource) -> driver::Result<FocusedApp> {
    match source {
        FocusSource::Foreground => driver.focused_app(),
        FocusSource::BehindOwn => driver.app_behind_own(),
    }
}

fn capture_with_binding(
    driver: &dyn OsDriver,
    trace: &mut dyn FnMut(&'static str),
    take_screenshot: bool,
    focus_source: FocusSource,
) -> (ContextPacket, Option<LiveHandle>) {
    let mut packet = ContextPacket::default();
    let mut issues = Issues::default();
    let policy_revision = driver.capture_policy_revision();

    trace("permissions");
    let permissions = driver.permissions();
    let denied = |p: Permission| {
        permissions
            .iter()
            .any(|s| s.permission == p && s.state == PermissionState::Denied)
    };
    let accessibility_off = denied(Permission::Accessibility);
    let screen_off = denied(Permission::ScreenCapture);

    // The app name and id need no permission; the window details do. The allow check comes
    // first: an unlisted or unidentified app contributes no text at all (#177).
    let mut excluded;
    let mut identified = true;
    // The app the reads are bound to, kept only after its stable id is allowed.
    let mut read_from = None;
    // The process/window a reader may bind to (#418); kept only for the app confirmed in front
    // after the reads, so a focus change cannot leave a handle that names another app.
    let mut binding = None;
    // The window sampled with the packet's own focus read. Platforms whose `FocusedApp` does
    // not carry it (macOS) name it with one extra call here, not in every focus poll (#418).
    let mut window_at_read = None;
    trace("focused_app");
    let focus = read_focus(driver, focus_source);
    match focus {
        Ok(app) if !has_identity(&app) => {
            identified = false;
            excluded = true;
            issues.note("the focused app could not be identified");
        }
        Ok(app) => {
            excluded = driver.is_excluded(&app);
            if excluded {
                issues.note("the focused app is excluded");
            } else {
                // The window this packet describes, sampled right where the focus read was made
                // (#418): a platform that names it in `FocusedApp` already has it, and the
                // others name it here so the hot focus polls stay cheap. It must not come after
                // a slower read such as `browser_url`, or a switch during that read would pair
                // the packet with the new window.
                window_at_read = app.window.or_else(|| {
                    app.pid
                        .and_then(|pid| driver.front_window(pid).ok().flatten())
                });
                packet.app_name = app.name.clone();
                packet.app_id = app.id.clone();
                if !accessibility_off {
                    packet.window_title = app.window_title.clone();
                    packet.document_path = app.document_path.clone();
                }
                trace("browser_url");
                packet.url = issues.take(driver.browser_url(&app)).flatten();
                read_from = Some(app);
            }
        }
        Err(e) => {
            excluded = true;
            identified = false;
            issues.push(e);
            issues.note("the focused app could not be identified");
        }
    }

    if accessibility_off {
        issues.push(DriverError::PermissionDenied(Permission::Accessibility));
    } else if !excluded {
        trace("selected_text");
        // Read the selection from the app that was checked, not from whichever app is in front
        // now, so a focus change during the read cannot return another app's text. With no app
        // there is nothing to bind to; with no policy, the frontmost read is harmless.
        packet.selected_text = issues
            .take(driver.selected_text(read_from.as_ref()))
            .flatten();
    }

    // The reads above take time. If the app in front changed, drop the text rather than keep a
    // packet that describes an app the user has left, as the Recorder does for frames. If it did
    // not, the policy may still have gained the app while the reads ran: drop the text too.
    if !excluded {
        match read_from.as_ref().filter(|app| has_identity(app)) {
            Some(before) => {
                trace("focused_app");
                match read_focus(driver, focus_source) {
                    Ok(now) if same_identity(before, &now) => {
                        if driver.is_excluded(&now) {
                            excluded = true;
                            identified = false;
                            drop_text(&mut packet);
                            issues.note("the focused app is excluded");
                        } else {
                            let window_now = now.window.or_else(|| {
                                now.pid
                                    .and_then(|pid| driver.front_window(pid).ok().flatten())
                            });
                            match (window_at_read, window_now) {
                                // The confirmed app in front still shows the window the packet
                                // was read from, so that window is the binding a reader may use
                                // after the panel takes focus (#418).
                                (Some(read), Some(now_window)) if read == now_window => {
                                    binding =
                                        LiveHandle::capture_with_window(driver, before, Some(read));
                                }
                                // One of the reads named a window and they disagree: the app
                                // is still the packet's, but another of its windows is being
                                // read now, so no reader may bind to a window (#418 review).
                                // The process is still the packet's, so it is kept: the
                                // readers' pid-based paths stay available, and a window-less
                                // read is refused while Tweakie's panel is frontmost.
                                (Some(_), _) | (_, Some(_)) => {
                                    issues.note(
                                        "the focused window changed during capture; the readers \
                                         cannot bind it",
                                    );
                                    binding = LiveHandle::capture_with_window(driver, before, None);
                                }
                                // No window can be named (a UWP/frame-hosted app, or a platform
                                // that cannot name one): the process is still the packet's and
                                // must reach the readers, so it is bound without a window.
                                (None, None) => {
                                    binding = LiveHandle::capture_with_window(driver, before, None);
                                }
                            }
                        }
                    }
                    Ok(now) => {
                        if driver.is_excluded(&now) {
                            excluded = true;
                            issues.note("the focused app is excluded");
                        }
                        identified = false;
                        drop_text(&mut packet);
                        issues.note("the focused app changed during capture");
                    }
                    // A failed second read cannot confirm that the allowed app is still in front.
                    Err(e) => {
                        issues.push(e);
                        identified = false;
                        excluded = true;
                        drop_text(&mut packet);
                        issues.note("the focused app could not be identified");
                    }
                }
            }
            // The first read left no allowed app whose selection could be bound.
            None => {
                identified = false;
                excluded = true;
                drop_text(&mut packet);
                issues.note("the focused app could not be identified");
            }
        }
    }

    // The user's idle time is about the desktop, not the focused app's text: read it even when
    // the app is excluded, so the payload always has the distance to the last input (#297 §2.1).
    trace("idle_time");
    packet.idle_ms = issues.take(driver.idle_time()).flatten().map_or(0, |idle| {
        u64::try_from(idle.as_millis()).unwrap_or(u64::MAX)
    });

    trace("cursor");
    let cursor = issues.take(driver.cursor());
    if let Some(c) = cursor
        && !excluded
        && identified
    {
        // The position belongs to the excluded app's window, so it is not model text. The
        // screenshot below still uses its display, and the driver masks that app's pixels.
        packet.cursor_in_screenshot = Some((c.x, c.y));
    }
    if screen_off {
        issues.push(DriverError::PermissionDenied(Permission::ScreenCapture));
    } else if take_screenshot {
        let request = ScreenshotRequest {
            display: cursor.map(|c| c.display),
            // The cursor may be over the excluded app: do not draw it into a model-bound image.
            include_cursor: !excluded && identified,
            ..Default::default()
        };
        trace("screenshot");
        if let Some(screenshot) = issues.take(driver.screenshot(&request)) {
            packet.screenshot_width = screenshot.width;
            packet.screenshot_height = screenshot.height;
            packet.screenshot_display = Some(screenshot.display.0);
            packet.screenshot_jpeg = Some(screenshot.jpeg);
        }
    } else if let Some(c) = cursor {
        // Deferred (#605): name the display the submit-time capture will use.
        packet.screenshot_display = Some(c.display.0);
    }

    if driver.capture_policy_revision() != policy_revision {
        return (
            ContextPacket {
                capture_issues: vec!["app access changed during capture; ask again".into()],
                ..Default::default()
            },
            None,
        );
    }

    packet.capture_issues = issues.0;
    (packet, binding)
}

/// Whether a focus read carries the stable id required for an allow decision.
fn has_identity(app: &FocusedApp) -> bool {
    app.id
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
}

/// Whether two focus reads name the same app. The pid is the strongest key; ids and names are
/// fallbacks for drivers that cannot read it. Two reads with no shared key are never the same:
/// an unidentified app could be any app, including an excluded one.
fn same_identity(before: &FocusedApp, now: &FocusedApp) -> bool {
    match (before.pid, now.pid) {
        (Some(before), Some(now)) => before == now,
        _ => match (key(&before.id), key(&now.id)) {
            (Some(before), Some(now)) => before == now,
            _ => match (key(&before.name), key(&now.name)) {
                (Some(before), Some(now)) => before == now,
                _ => false,
            },
        },
    }
}

/// A non-blank identity value; blank values are as useless as a missing one.
fn key(value: &Option<String>) -> Option<&str> {
    value.as_deref().filter(|value| !value.trim().is_empty())
}

/// Drops every field that describes the focused app, after its identity stopped being certain.
fn drop_text(packet: &mut ContextPacket) {
    packet.app_name = None;
    packet.app_id = None;
    packet.window_title = None;
    packet.document_path = None;
    packet.url = None;
    packet.selected_text = None;
}

/// Capture notes, deduplicated, in the order they happened.
#[derive(Default)]
struct Issues(Vec<String>);

impl Issues {
    fn push(&mut self, error: DriverError) {
        self.note(&error.to_string());
    }

    fn note(&mut self, note: &str) {
        if !self.0.iter().any(|n| n == note) {
            self.0.push(note.to_owned());
        }
    }

    fn take<T>(&mut self, result: Result<T, DriverError>) -> Option<T> {
        result.map_err(|e| self.push(e)).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use driver::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Scriptable driver for testing shared code without an OS.
    struct FakeDriver {
        permissions: Vec<PermissionStatus>,
        app: Result<FocusedApp>,
        /// Returned by every focus read after the first, to model a switch during the capture.
        focus_after: Mutex<Option<FocusedApp>>,
        focus_reads: AtomicUsize,
        /// What `front_window` answers, for platforms whose `FocusedApp` has no window (#418).
        front_window: Mutex<Result<Option<WindowId>>>,
        selection: Result<Option<String>>,
        /// Every app the selection was asked for (`None` for the frontmost read).
        selected_for: Mutex<Vec<Option<FocusedApp>>>,
        /// Replaces the allowlist during the next selection read, as a Settings change would.
        allow_during_selection: Mutex<Option<Vec<String>>>,
        url: Result<Option<String>>,
        screenshot: Result<Screenshot>,
        screenshot_requests: Mutex<Vec<ScreenshotRequest>>,
        policy: CapturePolicy,
        /// Replaces the allowlist during the next focus read, as a Settings change would.
        allow_during_focus: Mutex<Option<Vec<String>>>,
        /// What `app_behind_own` answers.
        behind: Result<FocusedApp>,
    }

    impl Default for FakeDriver {
        fn default() -> Self {
            let policy = CapturePolicy::default();
            policy.set(vec!["msedge".into()]);
            Self {
                permissions: vec![],
                app: Ok(FocusedApp {
                    name: Some("Edge".into()),
                    id: Some("MSEdge".into()),
                    pid: Some(42),
                    window_title: Some("Tweakie - GitHub".into()),
                    document_path: None,
                    display: None,
                    window: None,
                }),
                focus_after: Mutex::new(None),
                focus_reads: AtomicUsize::new(0),
                front_window: Mutex::new(Ok(None)),
                selection: Ok(Some("hello".into())),
                selected_for: Mutex::new(vec![]),
                allow_during_selection: Mutex::new(None),
                url: Ok(Some("https://github.com/x".into())),
                screenshot: Ok(Screenshot {
                    jpeg: vec![0xFF, 0xD8],
                    width: 2,
                    height: 1,
                    display: DisplayId(7),
                    cursor_crop: None,
                }),
                screenshot_requests: Mutex::new(vec![]),
                policy,
                allow_during_focus: Mutex::new(None),
                behind: Err(DriverError::unsupported(
                    "app_behind_own",
                    Platform::Windows,
                )),
            }
        }
    }

    impl OsDriver for FakeDriver {
        fn platform(&self) -> Platform {
            Platform::Windows
        }
        fn permissions(&self) -> Vec<PermissionStatus> {
            self.permissions.clone()
        }
        fn request_permission(&self, _: Permission) -> Result<()> {
            Ok(())
        }
        fn focused_app(&self) -> Result<FocusedApp> {
            if let Some(apps) = self.allow_during_focus.lock().unwrap().take() {
                self.policy.set(apps);
            }
            if self.focus_reads.fetch_add(1, Ordering::SeqCst) > 0
                && let Some(next) = self.focus_after.lock().unwrap().take()
            {
                return Ok(next);
            }
            self.app.clone()
        }
        fn app_behind_own(&self) -> Result<FocusedApp> {
            self.behind.clone()
        }
        fn front_window(&self, _pid: u32) -> Result<Option<WindowId>> {
            self.front_window.lock().unwrap().clone()
        }
        fn selected_text(&self, app: Option<&FocusedApp>) -> Result<Option<String>> {
            self.selected_for.lock().unwrap().push(app.cloned());
            if let Some(apps) = self.allow_during_selection.lock().unwrap().take() {
                self.policy.set(apps);
            }
            self.selection.clone()
        }
        fn browser_url(&self, _: &FocusedApp) -> Result<Option<String>> {
            self.url.clone()
        }
        fn cursor(&self) -> Result<CursorPosition> {
            Ok(CursorPosition {
                display: DisplayId(7),
                x: 0.25,
                y: 0.5,
            })
        }
        fn screenshot(&self, request: &ScreenshotRequest) -> Result<Screenshot> {
            self.screenshot_requests.lock().unwrap().push(*request);
            self.screenshot.clone()
        }
        fn set_allowed_apps(&self, apps: Vec<String>) {
            self.policy.set(apps);
        }
        fn capture_policy(&self) -> CapturePolicy {
            self.policy.clone()
        }
        fn ui_tree(&self, _: &UiTreeRequest) -> Result<UiNode> {
            Ok(UiNode::default())
        }
        fn perform(&self, _: &InputAction) -> Result<()> {
            Ok(())
        }
        fn register_hotkey(&self, _: HotKey, _: HotKeyCallback) -> Result<HotKeyId> {
            Ok(HotKeyId(1))
        }
        fn unregister_hotkey(&self, _: HotKeyId) -> Result<()> {
            Ok(())
        }
        fn secret_get(&self, _: &str) -> Result<Option<String>> {
            Ok(None)
        }
        fn secret_set(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn secret_delete(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }

    fn denied(p: Permission) -> PermissionStatus {
        PermissionStatus {
            permission: p,
            state: PermissionState::Denied,
        }
    }

    #[test]
    fn full_capture() {
        let driver = FakeDriver::default();
        let p = capture_context(&driver);
        assert_eq!(p.app_name.as_deref(), Some("Edge"));
        assert_eq!(p.window_title.as_deref(), Some("Tweakie - GitHub"));
        assert_eq!(p.url.as_deref(), Some("https://github.com/x"));
        assert_eq!(p.selected_text.as_deref(), Some("hello"));
        assert_eq!(p.cursor_in_screenshot, Some((0.25, 0.5)));
        assert_eq!(p.screenshot_jpeg, Some(vec![0xFF, 0xD8]));
        assert!(p.capture_issues.is_empty());
        // The screenshot is of the display under the cursor.
        assert_eq!(
            driver.screenshot_requests.lock().unwrap()[0].display,
            Some(DisplayId(7))
        );
    }

    /// #605: a deferred capture reads the sensors and the display under the cursor but takes no
    /// pixels, so the ask can capture only when it sends an image.
    #[test]
    fn a_deferred_capture_records_the_display_without_taking_a_screenshot() {
        let driver = FakeDriver::default();
        let (packet, _) = capture_context_deferred_with_binding_traced(&driver, &mut |_| {});
        assert_eq!(packet.app_id.as_deref(), Some("MSEdge"));
        assert_eq!(packet.selected_text.as_deref(), Some("hello"));
        assert_eq!(packet.cursor_in_screenshot, Some((0.25, 0.5)));
        assert_eq!(packet.screenshot_display, Some(7));
        assert_eq!(packet.screenshot_jpeg, None);
        assert!(packet.capture_issues.is_empty());
        assert!(driver.screenshot_requests.lock().unwrap().is_empty());
    }

    #[test]
    fn a_behind_own_capture_reads_the_app_under_tweakies_panel() {
        let own = std::process::id();
        let driver = FakeDriver {
            app: Ok(FocusedApp {
                name: Some("Tweakie".into()),
                id: Some("tweakie".into()),
                pid: Some(own),
                ..Default::default()
            }),
            behind: Ok(FocusedApp {
                name: Some("Edge".into()),
                id: Some("MSEdge".into()),
                pid: Some(42),
                window_title: Some("Tweakie - GitHub".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (packet, live) = capture_context_behind_own_traced(&driver, &mut |_| {});
        assert_eq!(packet.app_name.as_deref(), Some("Edge"));
        assert_eq!(packet.window_title.as_deref(), Some("Tweakie - GitHub"));
        assert_eq!(packet.selected_text.as_deref(), Some("hello"));
        assert!(packet.screenshot_jpeg.is_none());
        assert!(packet.screenshot_display.is_some());
        assert!(live.is_some());
        assert!(driver.screenshot_requests.lock().unwrap().is_empty());
    }

    #[test]
    fn a_deferred_capture_still_notes_a_missing_screen_permission() {
        let driver = FakeDriver {
            permissions: vec![denied(Permission::ScreenCapture)],
            ..Default::default()
        };
        let (packet, _) = capture_context_deferred_with_binding_traced(&driver, &mut |_| {});
        assert_eq!(packet.screenshot_jpeg, None);
        assert_eq!(packet.screenshot_display, None);
        assert_eq!(packet.capture_issues, ["Screen Recording off"]);
    }

    #[test]
    fn the_capture_returns_the_binding_a_reader_can_use() {
        // #418: the same focus read that fills the packet names the pid and window a reader binds
        // to, so opening the panel needs no second context sample.
        let driver = FakeDriver {
            app: Ok(FocusedApp {
                name: Some("Edge".into()),
                id: Some("MSEdge".into()),
                pid: Some(42),
                window_title: Some("Tweakie - GitHub".into()),
                document_path: None,
                display: None,
                window: Some(WindowId(9)),
            }),
            ..Default::default()
        };
        driver.set_allowed_apps(vec!["msedge".into()]);
        let (packet, live) = capture_context_with_binding_traced(&driver, &mut |_| {});
        assert_eq!(packet.app_id.as_deref(), Some("MSEdge"));
        let live = live.expect("the allowed app's binding");
        assert_eq!(live.app_id.as_deref(), Some("MSEdge"));
        assert_eq!(live.pid, 42);
        assert_eq!(live.window, Some(WindowId(9)));
        // The fake has no process identity; the handle still names the pid and window.
        assert_eq!(live.process_started_at, None);
    }

    #[test]
    fn a_platform_named_window_becomes_the_binding() {
        // A platform whose focus read carries no window names it with one separate call; the
        // binding must still carry it (#418).
        let driver = FakeDriver::default();
        driver.set_allowed_apps(vec!["msedge".into()]);
        *driver.front_window.lock().unwrap() = Ok(Some(WindowId(9)));
        let (_, live) = capture_context_with_binding_traced(&driver, &mut |_| {});
        assert_eq!(live.expect("a binding").window, Some(WindowId(9)));
    }

    #[test]
    fn a_window_switch_during_capture_keeps_only_the_process() {
        // The packet describes the first read's window; if the app moves to another of its
        // windows before the confirming read, no reader may bind to either window, but the
        // packet's process still reaches the readers (#418).
        let window = |window| {
            Ok(FocusedApp {
                name: Some("Edge".into()),
                id: Some("MSEdge".into()),
                pid: Some(42),
                window_title: Some("Tweakie - GitHub".into()),
                document_path: None,
                display: None,
                window: Some(WindowId(window)),
            })
        };
        let driver = FakeDriver {
            app: window(9),
            focus_after: Mutex::new(window(10).ok()),
            ..Default::default()
        };
        driver.set_allowed_apps(vec!["msedge".into()]);
        let (packet, live) = capture_context_with_binding_traced(&driver, &mut |_| {});
        let live = live.expect("the process binding");
        assert_eq!(live.pid, 42);
        assert_eq!(live.window, None);
        // The text is still the captured app's; only the window is dropped.
        assert_eq!(packet.app_id.as_deref(), Some("MSEdge"));
        assert!(
            packet
                .capture_issues
                .iter()
                .any(|note| note.contains("focused window changed")),
            "{:?}",
            packet.capture_issues
        );
    }

    #[test]
    fn a_window_less_app_still_binds_its_process() {
        // A UWP/frame-hosted app has no window the driver can name. The generic reader and the
        // pid-based adapters still need the process, so the handle is kept without a window
        // (a window-less read is refused while Tweakie's panel is frontmost) (#418).
        let driver = FakeDriver::default();
        driver.set_allowed_apps(vec!["msedge".into()]);
        let (_, live) = capture_context_with_binding_traced(&driver, &mut |_| {});
        let live = live.expect("the process binding");
        assert_eq!(live.pid, 42);
        assert_eq!(live.window, None);
    }

    #[test]
    fn an_excluded_capture_has_no_binding() {
        let driver = FakeDriver::default();
        driver.set_allowed_apps(vec![]);
        let (_, live) = capture_context_with_binding_traced(&driver, &mut |_| {});
        assert_eq!(live, None);
    }

    #[test]
    fn an_excluded_frontmost_app_leaves_no_text_but_keeps_the_screenshot() {
        let driver = FakeDriver::default();
        driver.set_allowed_apps(vec![]);
        let p = capture_context(&driver);

        assert_eq!(p.app_name, None);
        assert_eq!(p.app_id, None);
        assert_eq!(p.window_title, None);
        assert_eq!(p.document_path, None);
        assert_eq!(p.url, None);
        assert_eq!(p.selected_text, None);
        assert_eq!(p.cursor_in_screenshot, None);
        // Only the excluded app's pixels are a problem; the rest of the screen is still useful.
        assert_eq!(p.screenshot_jpeg, Some(vec![0xFF, 0xD8]));
        assert_eq!(p.capture_issues, ["the focused app is excluded"]);
        assert_eq!(
            driver.screenshot_requests.lock().unwrap().as_slice(),
            [ScreenshotRequest {
                display: Some(DisplayId(7)),
                include_cursor: false,
                ..Default::default()
            }]
        );
    }

    #[test]
    fn an_excluded_app_skips_the_text_reads() {
        let driver = FakeDriver::default();
        driver.set_allowed_apps(vec![]);
        let mut steps = Vec::new();
        capture_context_traced(&driver, &mut |step| steps.push(step));
        assert_eq!(
            steps,
            [
                "permissions",
                "focused_app",
                "idle_time",
                "cursor",
                "screenshot"
            ]
        );
    }

    #[test]
    fn an_unreadable_focus_leaves_no_text() {
        let driver = FakeDriver {
            app: Err(DriverError::Os {
                operation: "focused_app",
                message: "unreadable".into(),
            }),
            ..Default::default()
        };
        driver.set_allowed_apps(vec!["msedge".into()]);
        let p = capture_context(&driver);

        assert_eq!(p.app_name, None);
        assert_eq!(p.app_id, None);
        assert_eq!(p.window_title, None);
        assert_eq!(p.url, None);
        assert_eq!(p.selected_text, None);
        assert_eq!(p.cursor_in_screenshot, None);
        assert_eq!(p.screenshot_jpeg, Some(vec![0xFF, 0xD8]));
        assert!(
            p.capture_issues
                .iter()
                .any(|note| note == "the focused app could not be identified")
        );
        assert!(
            p.capture_issues
                .iter()
                .any(|note| note.contains("focused_app failed"))
        );
    }

    #[test]
    fn an_app_without_an_identity_leaves_no_text() {
        for app in [
            FocusedApp {
                window_title: Some("Bank - transfer".into()),
                document_path: Some(r"C:\statements.pdf".into()),
                ..Default::default()
            },
            FocusedApp {
                name: Some("   ".into()),
                window_title: Some("Bank - transfer".into()),
                ..Default::default()
            },
        ] {
            let driver = FakeDriver {
                app: Ok(app),
                ..Default::default()
            };
            driver.set_allowed_apps(vec![]);
            let p = capture_context(&driver);

            assert_eq!(p.app_name, None);
            assert_eq!(p.app_id, None);
            assert_eq!(p.window_title, None);
            assert_eq!(p.document_path, None);
            assert_eq!(p.url, None);
            assert_eq!(p.selected_text, None);
            assert_eq!(p.cursor_in_screenshot, None);
            assert_eq!(p.screenshot_jpeg, Some(vec![0xFF, 0xD8]));
            assert_eq!(
                p.capture_issues,
                ["the focused app could not be identified"]
            );
        }
    }

    #[test]
    fn an_unidentifiable_app_is_denied_even_with_an_empty_allowlist() {
        let driver = FakeDriver {
            app: Ok(FocusedApp {
                pid: Some(9),
                window_title: Some("Tweakie - GitHub".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        driver.set_allowed_apps(vec![]);
        let p = capture_context(&driver);

        assert_eq!(p.window_title, None);
        assert_eq!(p.selected_text, None);
        assert!(driver.selected_for.lock().unwrap().is_empty());
        assert_eq!(p.cursor_in_screenshot, None);
        assert!(!driver.screenshot_requests.lock().unwrap()[0].include_cursor);
        assert_eq!(
            p.capture_issues,
            ["the focused app could not be identified"]
        );
    }

    #[test]
    fn the_selection_is_read_from_the_app_that_was_checked() {
        // Focus can visit an excluded app and come back while the selection is read. Asking the
        // checked app for its own selection means the read cannot return the other app's text.
        let driver = FakeDriver::default();
        let p = capture_context(&driver);

        assert_eq!(p.selected_text.as_deref(), Some("hello"));
        let asked = driver.selected_for.lock().unwrap();
        assert_eq!(asked.len(), 1);
        let app = asked[0]
            .as_ref()
            .expect("the checked app, not the frontmost");
        assert_eq!(app.pid, Some(42));
        assert_eq!(app.id.as_deref(), Some("MSEdge"));
    }

    #[test]
    fn an_unreadable_focus_never_falls_back_to_an_unbound_selection() {
        let driver = FakeDriver {
            app: Err(DriverError::Os {
                operation: "focused_app",
                message: "unreadable".into(),
            }),
            ..Default::default()
        };
        let p = capture_context(&driver);

        assert_eq!(p.selected_text, None);
        assert_eq!(p.cursor_in_screenshot, None);
        assert!(!driver.screenshot_requests.lock().unwrap()[0].include_cursor);
        assert!(
            p.capture_issues
                .iter()
                .any(|note| note.contains("focused_app failed"))
        );
        assert!(
            p.capture_issues
                .iter()
                .any(|note| note == "the focused app could not be identified")
        );
        assert!(driver.selected_for.lock().unwrap().is_empty());
    }

    #[test]
    fn a_policy_change_during_the_selection_read_discards_the_packet() {
        let driver = FakeDriver {
            allow_during_selection: Mutex::new(Some(vec![])),
            ..Default::default()
        };
        let p = capture_context(&driver);

        assert_eq!(p.app_name, None);
        assert_eq!(p.window_title, None);
        assert_eq!(p.url, None);
        assert_eq!(p.selected_text, None);
        assert_eq!(p.cursor_in_screenshot, None);
        assert_eq!(p.screenshot_jpeg, None);
        assert_eq!(
            p.capture_issues,
            ["app access changed during capture; ask again"]
        );
    }

    #[test]
    fn a_policy_change_during_the_focus_read_discards_the_packet() {
        let driver = FakeDriver {
            allow_during_focus: Mutex::new(Some(vec![])),
            ..Default::default()
        };
        let p = capture_context(&driver);

        assert_eq!(p.window_title, None);
        assert_eq!(p.selected_text, None);
        assert_eq!(p.cursor_in_screenshot, None);
        assert_eq!(p.screenshot_jpeg, None);
        assert_eq!(
            p.capture_issues,
            ["app access changed during capture; ask again"]
        );
    }

    #[test]
    fn two_unidentified_apps_are_not_the_same() {
        assert!(!same_identity(
            &FocusedApp::default(),
            &FocusedApp::default()
        ));

        let named = |name: &str| FocusedApp {
            name: Some(name.into()),
            ..Default::default()
        };
        assert!(same_identity(&named("Mail"), &named("Mail")));
        assert!(!same_identity(&named("Mail"), &FocusedApp::default()));
        assert!(!same_identity(&named(" "), &named(" ")));
    }

    #[test]
    fn a_focus_change_during_the_reads_drops_the_text() {
        let driver = FakeDriver {
            focus_after: Mutex::new(Some(FocusedApp {
                name: Some("Bank".into()),
                id: Some("bank".into()),
                pid: Some(7),
                ..Default::default()
            })),
            ..Default::default()
        };
        let p = capture_context(&driver);

        assert_eq!(p.app_name, None);
        assert_eq!(p.app_id, None);
        assert_eq!(p.window_title, None);
        assert_eq!(p.url, None);
        assert_eq!(p.selected_text, None);
        assert_eq!(p.cursor_in_screenshot, None);
        // The image is still captured; the driver masks the excluded window.
        assert_eq!(p.screenshot_jpeg, Some(vec![0xFF, 0xD8]));
        assert!(
            p.capture_issues
                .iter()
                .any(|note| note == "the focused app changed during capture")
        );
    }

    #[test]
    fn each_capture_step_is_reported_before_it_runs() {
        let driver = FakeDriver::default();
        let mut steps = Vec::new();
        let packet = capture_context_traced(&driver, &mut |step| steps.push(step));
        assert_eq!(packet.app_name.as_deref(), Some("Edge"));
        assert_eq!(
            steps,
            [
                "permissions",
                "focused_app",
                "browser_url",
                "selected_text",
                "focused_app",
                "idle_time",
                "cursor",
                "screenshot"
            ]
        );
    }

    #[test]
    fn steps_that_are_skipped_are_not_reported() {
        let driver = FakeDriver {
            permissions: vec![
                denied(Permission::Accessibility),
                denied(Permission::ScreenCapture),
            ],
            ..Default::default()
        };
        let mut steps = Vec::new();
        capture_context_traced(&driver, &mut |step| steps.push(step));
        assert_eq!(
            steps,
            [
                "permissions",
                "focused_app",
                "browser_url",
                "focused_app",
                "idle_time",
                "cursor"
            ]
        );
    }

    #[test]
    fn permissions_off_skip_reads_and_leave_notes() {
        let driver = FakeDriver {
            permissions: vec![
                denied(Permission::Accessibility),
                denied(Permission::ScreenCapture),
            ],
            ..Default::default()
        };
        let p = capture_context(&driver);
        assert_eq!(p.app_name.as_deref(), Some("Edge"));
        assert_eq!(p.window_title, None);
        assert_eq!(p.selected_text, None);
        assert_eq!(p.screenshot_jpeg, None);
        assert!(driver.screenshot_requests.lock().unwrap().is_empty());
        assert_eq!(
            p.capture_issues,
            ["Accessibility off", "Screen Recording off"]
        );
    }

    #[test]
    fn errors_become_notes_and_capture_continues() {
        let driver = FakeDriver {
            selection: Err(DriverError::PermissionDenied(Permission::Accessibility)),
            url: Err(DriverError::PermissionDenied(Permission::Automation)),
            screenshot: Err(DriverError::Os {
                operation: "screenshot",
                message: "no display".into(),
            }),
            ..Default::default()
        };
        let p = capture_context(&driver);
        assert_eq!(p.window_title.as_deref(), Some("Tweakie - GitHub"));
        assert_eq!(
            p.capture_issues,
            [
                "Automation off",
                "Accessibility off",
                "screenshot failed: no display"
            ]
        );
    }

    #[test]
    fn unsupported_driver_still_yields_a_packet() {
        let p = capture_context(&UnsupportedDriver);
        assert_eq!(p.app_name, None);
        assert!(
            p.capture_issues
                .iter()
                .any(|i| i.starts_with("focused_app is not supported"))
        );
        assert!(p.describe().ends_with("screenshot: unavailable"));
    }
}
