use tweakie_driver::{DriverError, OsDriver, Permission, PermissionState, ScreenshotRequest};

use tweakie_contracts::ContextPacket;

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
    let mut packet = ContextPacket::default();
    let mut issues = Issues::default();

    trace("permissions");
    let permissions = driver.permissions();
    let denied = |p: Permission| {
        permissions
            .iter()
            .any(|s| s.permission == p && s.state == PermissionState::Denied)
    };
    let accessibility_off = denied(Permission::Accessibility);
    let screen_off = denied(Permission::ScreenCapture);

    // The app name and id need no permission; the window details do. The exclusion check comes
    // first: an excluded app contributes no text at all, not even its name (#164).
    let mut excluded = false;
    trace("focused_app");
    match driver.focused_app() {
        Ok(app) => {
            excluded = driver.is_excluded(&app);
            if excluded {
                issues.note("the focused app is excluded");
            } else {
                packet.app_name = app.name.clone();
                packet.app_id = app.id.clone();
                if !accessibility_off {
                    packet.window_title = app.window_title.clone();
                    packet.document_path = app.document_path.clone();
                }
                if app.id.is_some() {
                    trace("browser_url");
                    packet.url = issues.take(driver.browser_url(&app)).flatten();
                }
            }
        }
        Err(e) => issues.push(e),
    }

    if accessibility_off {
        issues.push(DriverError::PermissionDenied(Permission::Accessibility));
    } else if !excluded {
        trace("selected_text");
        packet.selected_text = issues.take(driver.selected_text()).flatten();
    }

    trace("cursor");
    let cursor = issues.take(driver.cursor());
    if let Some(c) = cursor
        && !excluded
    {
        // The position belongs to the excluded app's window, so it is not model text. The
        // screenshot below still uses its display, and the image is cleaned by the driver.
        packet.cursor_in_screenshot = Some((c.x, c.y));
    }
    if screen_off {
        issues.push(DriverError::PermissionDenied(Permission::ScreenCapture));
    } else {
        let request = ScreenshotRequest {
            display: cursor.map(|c| c.display),
            ..Default::default()
        };
        trace("screenshot");
        packet.screenshot_jpeg = issues.take(driver.screenshot(&request)).map(|s| s.jpeg);
    }

    packet.capture_issues = issues.0;
    packet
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
    use std::sync::Mutex;
    use tweakie_driver::*;

    /// Scriptable driver for testing shared code without an OS.
    struct FakeDriver {
        permissions: Vec<PermissionStatus>,
        app: Result<FocusedApp>,
        selection: Result<Option<String>>,
        url: Result<Option<String>>,
        screenshot: Result<Screenshot>,
        screenshot_requests: Mutex<Vec<ScreenshotRequest>>,
        excluded: ExcludedApps,
    }

    impl Default for FakeDriver {
        fn default() -> Self {
            Self {
                permissions: vec![],
                app: Ok(FocusedApp {
                    name: Some("Edge".into()),
                    id: Some("MSEdge".into()),
                    pid: Some(42),
                    window_title: Some("Tweakie - GitHub".into()),
                    document_path: None,
                    display: None,
                }),
                selection: Ok(Some("hello".into())),
                url: Ok(Some("https://github.com/x".into())),
                screenshot: Ok(Screenshot {
                    jpeg: vec![0xFF, 0xD8],
                    width: 2,
                    height: 1,
                    display: DisplayId(7),
                    cursor_crop: None,
                }),
                screenshot_requests: Mutex::new(vec![]),
                excluded: ExcludedApps::default(),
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
            self.app.clone()
        }
        fn selected_text(&self) -> Result<Option<String>> {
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
        fn set_excluded_apps(&self, apps: Vec<String>) {
            self.excluded.set(apps);
        }
        fn is_excluded(&self, app: &FocusedApp) -> bool {
            self.excluded.is_excluded(app)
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

    #[test]
    fn an_excluded_frontmost_app_leaves_no_text_but_keeps_the_screenshot() {
        let driver = FakeDriver::default();
        driver.set_excluded_apps(vec!["msedge".into()]);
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
                ..Default::default()
            }]
        );
    }

    #[test]
    fn an_excluded_app_skips_the_text_reads() {
        let driver = FakeDriver::default();
        driver.set_excluded_apps(vec!["Edge".into()]);
        let mut steps = Vec::new();
        capture_context_traced(&driver, &mut |step| steps.push(step));
        assert_eq!(
            steps,
            ["permissions", "focused_app", "cursor", "screenshot"]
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
            ["permissions", "focused_app", "browser_url", "cursor"]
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
