use tweakie_driver::{
    DriverError, FocusedApp, OsDriver, Permission, PermissionState, ScreenshotRequest,
};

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
    let mut excluded;
    let mut identified = true;
    // The app the reads are bound to, kept even when it has no identity to compare by.
    let mut read_from = None;
    trace("focused_app");
    let focus = driver.focused_app();
    // Read the policy after the focus read, so a Settings change that lands during that (possibly
    // slow) read still applies to the app it returned. With no entries there is nothing to rule
    // out, so an app without an identity is captured normally (#164).
    let excludes_any = driver.has_excluded_apps();
    match focus {
        Ok(app) if excludes_any && !has_identity(&app) => {
            // The list can only match an identity. Without one the app cannot be ruled out.
            identified = false;
            excluded = true;
            issues.note("the focused app could not be identified");
        }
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
                read_from = Some(app);
            }
        }
        Err(e) => {
            // The app cannot be checked against the list without an identity. Fail closed only
            // when the list has entries: with no policy there is nothing to rule out, so keep
            // the rest of the capture, as before #164.
            excluded = excludes_any;
            identified = !excludes_any;
            issues.push(e);
            if excludes_any {
                issues.note("the focused app could not be identified");
            }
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
                match driver.focused_app() {
                    Ok(now) if same_identity(before, &now) => {
                        if driver.is_excluded(&now) {
                            excluded = true;
                            identified = false;
                            drop_text(&mut packet);
                            issues.note("the focused app is excluded");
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
                    // With no policy a failed second read rules nothing out, so keep what was read.
                    Err(e) => {
                        issues.push(e);
                        if driver.has_excluded_apps() {
                            identified = false;
                            excluded = true;
                            drop_text(&mut packet);
                            issues.note("the focused app could not be identified");
                        }
                    }
                }
            }
            // The first read left no app to compare by, so the selection read is unbound. If the
            // list gained entries while the reads ran, that text cannot be ruled out: fail closed.
            None => {
                if driver.has_excluded_apps() {
                    identified = false;
                    excluded = true;
                    drop_text(&mut packet);
                    issues.note("the focused app could not be identified");
                }
            }
        }
    }

    trace("cursor");
    let cursor = issues.take(driver.cursor());
    if let Some(c) = cursor
        && !excluded
        && identified
    {
        // The position belongs to the excluded app's window, so it is not model text. The
        // screenshot below still uses its display; masking that app out of the image is the
        // next slice of #164.
        packet.cursor_in_screenshot = Some((c.x, c.y));
    }
    if screen_off {
        issues.push(DriverError::PermissionDenied(Permission::ScreenCapture));
    } else {
        let request = ScreenshotRequest {
            display: cursor.map(|c| c.display),
            // The cursor may be over the excluded app: do not draw it into a model-bound image.
            include_cursor: !excluded && identified,
            ..Default::default()
        };
        trace("screenshot");
        packet.screenshot_jpeg = issues.take(driver.screenshot(&request)).map(|s| s.jpeg);
    }

    packet.capture_issues = issues.0;
    packet
}

/// Whether a focus read carries a key the excluded list can match: a non-blank id or name.
fn has_identity(app: &FocusedApp) -> bool {
    app.id
        .iter()
        .chain(app.name.iter())
        .any(|value| !value.trim().is_empty())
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
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tweakie_driver::*;

    /// Scriptable driver for testing shared code without an OS.
    struct FakeDriver {
        permissions: Vec<PermissionStatus>,
        app: Result<FocusedApp>,
        /// Returned by every focus read after the first, to model a switch during the capture.
        focus_after: Mutex<Option<FocusedApp>>,
        focus_reads: AtomicUsize,
        selection: Result<Option<String>>,
        /// Every app the selection was asked for (`None` for the frontmost read).
        selected_for: Mutex<Vec<Option<FocusedApp>>>,
        /// Added to `excluded` during the next selection read, as a Settings change would.
        exclude_during_selection: Mutex<Option<Vec<String>>>,
        url: Result<Option<String>>,
        screenshot: Result<Screenshot>,
        screenshot_requests: Mutex<Vec<ScreenshotRequest>>,
        excluded: ExcludedApps,
        /// Added to `excluded` during the next focus read, as a Settings change would.
        exclude_during_focus: Mutex<Option<Vec<String>>>,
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
                focus_after: Mutex::new(None),
                focus_reads: AtomicUsize::new(0),
                selection: Ok(Some("hello".into())),
                selected_for: Mutex::new(vec![]),
                exclude_during_selection: Mutex::new(None),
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
                exclude_during_focus: Mutex::new(None),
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
            if let Some(apps) = self.exclude_during_focus.lock().unwrap().take() {
                self.excluded.set(apps);
            }
            if self.focus_reads.fetch_add(1, Ordering::SeqCst) > 0
                && let Some(next) = self.focus_after.lock().unwrap().take()
            {
                return Ok(next);
            }
            self.app.clone()
        }
        fn selected_text(&self, app: Option<&FocusedApp>) -> Result<Option<String>> {
            self.selected_for.lock().unwrap().push(app.cloned());
            if let Some(apps) = self.exclude_during_selection.lock().unwrap().take() {
                self.excluded.set(apps);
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
        fn set_excluded_apps(&self, apps: Vec<String>) {
            self.excluded.set(apps);
        }
        fn is_excluded(&self, app: &FocusedApp) -> bool {
            self.excluded.is_excluded(app)
        }
        fn has_excluded_apps(&self) -> bool {
            !self.excluded.is_empty()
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
                include_cursor: false,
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
    fn an_unreadable_focus_leaves_no_text() {
        let driver = FakeDriver {
            app: Err(DriverError::Os {
                operation: "focused_app",
                message: "unreadable".into(),
            }),
            ..Default::default()
        };
        driver.set_excluded_apps(vec!["msedge".into()]);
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
            driver.set_excluded_apps(vec!["bank".into()]);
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
    fn an_unidentifiable_app_keeps_its_text_without_a_policy() {
        // Nothing is excluded, so there is nothing to rule out: an app the driver cannot name
        // still contributes its title, its selection and the cursor, as it did before #164.
        let driver = FakeDriver {
            app: Ok(FocusedApp {
                pid: Some(9),
                window_title: Some("Tweakie - GitHub".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let p = capture_context(&driver);

        assert_eq!(p.window_title.as_deref(), Some("Tweakie - GitHub"));
        assert_eq!(p.selected_text.as_deref(), Some("hello"));
        // The selection is read from the app's process even though it has no name or id to match.
        let asked = driver.selected_for.lock().unwrap();
        assert_eq!(asked[0].as_ref().and_then(|app| app.pid), Some(9));
        assert_eq!(p.cursor_in_screenshot, Some((0.25, 0.5)));
        assert!(driver.screenshot_requests.lock().unwrap()[0].include_cursor);
        assert!(p.capture_issues.is_empty());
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
    fn an_unreadable_focus_without_a_policy_keeps_the_rest_of_the_capture() {
        // Nothing is excluded, so a transient focus error rules nothing out: the selection, the
        // cursor and the drawn cursor stay, as they did before #164.
        let driver = FakeDriver {
            app: Err(DriverError::Os {
                operation: "focused_app",
                message: "unreadable".into(),
            }),
            ..Default::default()
        };
        let p = capture_context(&driver);

        assert_eq!(p.selected_text.as_deref(), Some("hello"));
        assert_eq!(p.cursor_in_screenshot, Some((0.25, 0.5)));
        assert!(driver.screenshot_requests.lock().unwrap()[0].include_cursor);
        assert!(
            p.capture_issues
                .iter()
                .any(|note| note.contains("focused_app failed"))
        );
        assert!(
            !p.capture_issues
                .iter()
                .any(|note| note == "the focused app could not be identified")
        );
        // There is no app to bind to, so the read is the frontmost one.
        assert_eq!(*driver.selected_for.lock().unwrap(), [None]);
    }

    #[test]
    fn a_policy_added_during_the_selection_read_drops_the_text() {
        // The user excludes the app while the selection is being read and focus stays put. The
        // capture must not send text from an app that is excluded by the time it is sent.
        let driver = FakeDriver {
            exclude_during_selection: Mutex::new(Some(vec!["msedge".into()])),
            ..Default::default()
        };
        let p = capture_context(&driver);

        assert_eq!(p.app_name, None);
        assert_eq!(p.window_title, None);
        assert_eq!(p.url, None);
        assert_eq!(p.selected_text, None);
        assert_eq!(p.cursor_in_screenshot, None);
        assert_eq!(p.capture_issues, ["the focused app is excluded"]);
    }

    #[test]
    fn a_policy_added_during_the_reads_fails_closed_for_an_unidentified_app() {
        // The app could not be identified and the list was empty, so its text was read. The list
        // gained entries while the reads ran, and there is no identity to check them against:
        // drop the text rather than send something that may be excluded.
        let driver = FakeDriver {
            app: Ok(FocusedApp {
                window_title: Some("Bank - transfer".into()),
                ..Default::default()
            }),
            exclude_during_selection: Mutex::new(Some(vec!["bank".into()])),
            ..Default::default()
        };
        let p = capture_context(&driver);

        assert_eq!(p.window_title, None);
        assert_eq!(p.selected_text, None);
        assert_eq!(p.cursor_in_screenshot, None);
        assert_eq!(
            p.capture_issues,
            ["the focused app could not be identified"]
        );
    }

    #[test]
    fn a_policy_added_during_the_focus_read_still_applies() {
        // The user adds an app to the excluded list while the focus read runs. The app read just
        // before it must still be checked against the new list, not the empty one.
        let driver = FakeDriver {
            app: Ok(FocusedApp {
                window_title: Some("Bank - transfer".into()),
                ..Default::default()
            }),
            exclude_during_focus: Mutex::new(Some(vec!["bank".into()])),
            ..Default::default()
        };
        let p = capture_context(&driver);

        assert_eq!(p.window_title, None);
        assert_eq!(p.selected_text, None);
        assert_eq!(p.cursor_in_screenshot, None);
        assert_eq!(
            p.capture_issues,
            ["the focused app could not be identified"]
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
        driver.set_excluded_apps(vec!["bank".into()]);
        let p = capture_context(&driver);

        assert_eq!(p.app_name, None);
        assert_eq!(p.app_id, None);
        assert_eq!(p.window_title, None);
        assert_eq!(p.url, None);
        assert_eq!(p.selected_text, None);
        assert_eq!(p.cursor_in_screenshot, None);
        // The image is still captured; the excluded window is masked in the next slice of #164.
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
