//! Freshness rules and live handles (issue #226, part of #205).
//!
//! A locator is not the screen. A file path names the last saved bytes, an unsaved document has
//! no path at all, and an app-created handle is valid only while the app and its window live.
//! This module supplies the three checks the reader boundary needs to say which of those is true:
//!
//! - [`dirty_marker`] reads the unsaved marker editors put in a window title (`*`, `●`, `•`,
//!   `[Modified]`, `[Unsaved]`, `已修改`, `未保存`);
//! - [`freshness_for`] maps an opener's `Saved` flag and the content source to a [`Freshness`];
//! - [`LiveHandle`] names the process and window a live result came from, and [`LiveHandle::validate`]
//!   proves at expand time that the process still exists, its pid was not reused and the window
//!   is still open.
//!
//! Dirty-state detection is deliberately heuristic: a title marker means "the file may be
//! older", never "the content is current". A reader that cannot read the opener's dirty state
//! leaves it unknown instead of guessing.

use contracts::{Issue, IssueKind, LiveTarget};
use driver::{FocusedApp, OsDriver, ProcessIdentity, WindowId};

use super::report::Freshness;

/// Title markers that commonly mean "this document has unsaved changes". Matching is
/// case-insensitive and anywhere in the title, because the marker's position differs by app.
pub const DIRTY_MARKERS: [&str; 7] = ["*", "●", "•", "[Modified]", "[Unsaved]", "已修改", "未保存"];

/// The first unsaved marker in `title`, if any. `None` does not prove the document is saved:
/// most editors have no marker at all, so the caller must keep freshness `unknown`.
pub fn dirty_marker(title: &str) -> Option<&'static str> {
    let title = title.to_lowercase();
    DIRTY_MARKERS
        .iter()
        .copied()
        .find(|marker| title.contains(&marker.to_lowercase()))
}

/// Choose freshness from the opener's dirty state and where the content came from.
///
/// A live read wins: unsaved changes in a live buffer are still current. `saved = Some(true)`
/// means the opener says the file matches; `Some(false)` makes file content `Stale`; an
/// unreadable flag stays `Unknown`, never `Live`.
pub fn freshness_for(saved: Option<bool>, live: bool, from_file: bool) -> Freshness {
    if live {
        Freshness::Live
    } else if saved == Some(true) {
        Freshness::Saved
    } else if saved == Some(false) && from_file {
        Freshness::Stale
    } else {
        Freshness::Unknown
    }
}

/// The process and window a live result was read from. Values are opaque platform ids; the
/// handle is session-scoped and becomes useless when the process exits or the window closes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveHandle {
    /// Stable app id of the focused app when the registry knew it.
    pub app_id: Option<String>,
    pub pid: u32,
    /// The focused top-level window, where the platform names one and it belongs to `pid`. A UWP
    /// frame-host window is not kept, so such a handle validates by pid and creation stamp only.
    pub window: Option<WindowId>,
    /// The process creation stamp sampled when the handle was minted; a different stamp for the
    /// same pid at expand time means the pid was reused.
    pub process_started_at: Option<u64>,
}

impl LiveHandle {
    /// Capture a handle for `app`. `None` without a pid: a display name is not a live target.
    ///
    /// The creation stamp is best effort. When the OS cannot report it, the handle still names
    /// the pid and window, but validation reports `unverified`: without both stamps a reused pid
    /// cannot be ruled out, so the handle is never called live on pid existence alone.
    pub fn capture(driver: &dyn OsDriver, app: &FocusedApp) -> Option<Self> {
        let pid = app.pid?;
        let started_at = driver
            .process_identity(pid)
            .ok()
            .flatten()
            .and_then(|identity| identity.started_at);
        Some(Self {
            app_id: app.id.clone(),
            pid,
            window: app.window,
            process_started_at: started_at,
        })
    }

    /// Capture a handle for `app` with a window the caller sampled separately (#418). A platform
    /// whose [`FocusedApp`] does not carry the window samples it with a second driver call; the
    /// caller must have sampled it at the same moment it read the app the packet describes, so
    /// the handle cannot name a window the packet does not.
    pub fn capture_with_window(
        driver: &dyn OsDriver,
        app: &FocusedApp,
        window: Option<WindowId>,
    ) -> Option<Self> {
        let mut handle = Self::capture(driver, app)?;
        handle.window = window;
        Some(handle)
    }

    /// The handle as wire data, for the Probe's freeze reply (#418).
    pub fn to_target(&self) -> LiveTarget {
        LiveTarget {
            app_id: self.app_id.clone(),
            pid: self.pid,
            window: self.window.map(|window| window.0),
            process_started_at: self.process_started_at,
        }
    }

    /// Rebuild a handle sampled by another process (#418).
    pub fn from_target(target: LiveTarget) -> Self {
        Self {
            app_id: target.app_id,
            pid: target.pid,
            window: target.window.map(WindowId),
            process_started_at: target.process_started_at,
        }
    }

    /// Check the handle at an expand boundary. Never runs in a hot loop: each call is one or two
    /// OS queries.
    ///
    /// A driver that cannot query processes or windows yields [`LiveState::Unverified`]; the
    /// caller must not present the cached content as current in that case.
    pub fn validate(&self, driver: &dyn OsDriver) -> LiveState {
        let identity = match driver.process_identity(self.pid) {
            Ok(identity) => identity,
            Err(_) => return LiveState::Unverified,
        };
        let Some(identity) = identity else {
            return LiveState::ProcessGone;
        };
        if self.pid_reused(&identity) {
            return LiveState::PidReused;
        }
        // Without both creation stamps a reused pid cannot be ruled out. The pid existing is
        // not enough to call the handle live, even when there is no window to check.
        if self.process_started_at.is_none() || identity.started_at.is_none() {
            return LiveState::Unverified;
        }
        let Some(window) = self.window else {
            return LiveState::Live;
        };
        match driver.window_exists(window, self.pid) {
            Ok(true) => LiveState::Live,
            Ok(false) => LiveState::WindowGone,
            Err(_) => LiveState::Unverified,
        }
    }

    fn pid_reused(&self, identity: &ProcessIdentity) -> bool {
        match (self.process_started_at, identity.started_at) {
            (Some(captured), Some(current)) => captured != current,
            // Without both stamps reuse cannot be proven; exit and window loss still can.
            _ => false,
        }
    }
}

/// The result of validating a [`LiveHandle`] at expand time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveState {
    /// The same process still runs and the window is still open.
    Live,
    /// No process has the handle's pid.
    ProcessGone,
    /// The pid now belongs to a different process, so the handle's content is not reachable.
    PidReused,
    /// The process runs but its window is closed (for example after a document tab moved).
    WindowGone,
    /// The platform or driver cannot answer. Never treat this as live.
    Unverified,
}

impl LiveState {
    pub const fn is_live(self) -> bool {
        matches!(self, Self::Live)
    }

    /// Why the handle is not live, or `None` when it still is. A dead handle is `Expired`; an
    /// unverifiable one is `Downgraded` so it explains the gap without failing a capture.
    pub fn issue(self) -> Option<Issue> {
        let (kind, message) = match self {
            Self::Live => return None,
            Self::ProcessGone => (
                IssueKind::Expired,
                "the live handle's process is gone; read the source again",
            ),
            Self::PidReused => (
                IssueKind::Expired,
                "the live handle's pid now belongs to another process; read the source again",
            ),
            Self::WindowGone => (
                IssueKind::Expired,
                "the live handle's window was closed; read the source again",
            ),
            Self::Unverified => (
                IssueKind::Downgraded,
                "the live handle could not be verified; read the source again",
            ),
        };
        Some(Issue::new(kind, message))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use driver::{
        CursorPosition, DisplayId, DriverError, HotKey, HotKeyCallback, HotKeyId, InputAction,
        Permission, PermissionStatus, Platform, Result as DriverResult, Screenshot,
        ScreenshotRequest, UiNode, UiTreeRequest,
    };

    use super::*;

    #[test]
    fn each_common_dirty_marker_is_recognized_case_insensitively() {
        for title in [
            "report.docx * - Writer",
            "*report.txt - Notepad",
            "● notes.md - Code",
            "• deck.pptx",
            "budget.xlsx [Modified] - Excel",
            "plan.docx [Unsaved]",
            "文稿1 已修改",
            "文稿1 未保存",
        ] {
            assert!(dirty_marker(title).is_some(), "{title:?}");
        }
        assert_eq!(dirty_marker("REPORT.DOCX * - WRITER"), Some("*"));
    }

    #[test]
    fn a_clean_title_is_not_dirty_but_leaves_freshness_unknown() {
        assert_eq!(dirty_marker("report.docx - Writer"), None);
        assert_eq!(dirty_marker(""), None);
        // No marker is not proof: the file reader may still be looking at saved bytes.
        assert_eq!(freshness_for(None, false, true), Freshness::Unknown);
    }

    #[test]
    fn freshness_prefers_live_and_never_defaults_to_it() {
        assert_eq!(freshness_for(None, true, false), Freshness::Live);
        assert_eq!(freshness_for(Some(false), true, true), Freshness::Live);
        assert_eq!(freshness_for(Some(true), false, true), Freshness::Saved);
        assert_eq!(freshness_for(Some(false), false, true), Freshness::Stale);
        assert_eq!(freshness_for(Some(false), false, false), Freshness::Unknown);
        assert_eq!(freshness_for(None, false, false), Freshness::Unknown);
    }

    #[test]
    fn a_handle_round_trips_through_the_wire_target() {
        // #418: the Probe's freeze reply carries the binding as plain wire data.
        let handle = handle();
        assert_eq!(LiveHandle::from_target(handle.to_target()), handle);
    }

    #[test]
    fn a_handle_without_a_pid_cannot_be_captured() {
        let driver = FakeDriver::default();
        let app = FocusedApp {
            window: Some(WindowId(9)),
            ..Default::default()
        };
        assert_eq!(LiveHandle::capture(&driver, &app), None);
    }

    #[test]
    fn a_live_handle_carries_the_pid_window_and_creation_stamp() {
        let driver = FakeDriver::default();
        let app = FocusedApp {
            id: Some("app.example".into()),
            pid: Some(7),
            window: Some(WindowId(9)),
            ..Default::default()
        };
        let handle = LiveHandle::capture(&driver, &app).expect("a handle");
        assert_eq!(handle.app_id.as_deref(), Some("app.example"));
        assert_eq!(handle.pid, 7);
        assert_eq!(handle.window, Some(WindowId(9)));
        assert_eq!(handle.process_started_at, Some(100));
    }

    #[test]
    fn validation_detects_exit_pid_reuse_and_window_loss() {
        let driver = FakeDriver::default();
        let handle = handle();

        assert_eq!(handle.validate(&driver), LiveState::Live);

        *driver.identity.lock().unwrap() = Ok(None);
        assert_eq!(handle.validate(&driver), LiveState::ProcessGone);

        *driver.identity.lock().unwrap() = Ok(Some(ProcessIdentity {
            pid: 7,
            started_at: Some(101),
        }));
        assert_eq!(handle.validate(&driver), LiveState::PidReused);

        *driver.identity.lock().unwrap() = Ok(Some(ProcessIdentity {
            pid: 7,
            started_at: Some(100),
        }));
        *driver.window_alive.lock().unwrap() = Ok(false);
        assert_eq!(handle.validate(&driver), LiveState::WindowGone);
    }

    #[test]
    fn an_unqueryable_platform_is_unverified_not_live() {
        let driver = FakeDriver::default();
        *driver.identity.lock().unwrap() = Err(DriverError::unsupported(
            "process_identity",
            Platform::MacOs,
        ));
        let state = handle().validate(&driver);
        assert_eq!(state, LiveState::Unverified);
        assert!(!state.is_live());
        assert_eq!(state.issue().expect("a note").kind, IssueKind::Downgraded);

        *driver.identity.lock().unwrap() = Ok(Some(ProcessIdentity {
            pid: 7,
            started_at: Some(100),
        }));
        *driver.window_alive.lock().unwrap() =
            Err(DriverError::unsupported("window_exists", Platform::MacOs));
        assert_eq!(handle().validate(&driver), LiveState::Unverified);
    }

    #[test]
    fn a_handle_without_a_creation_stamp_is_unverified_but_a_missing_process_is_gone() {
        let driver = FakeDriver::default();
        let handle = LiveHandle {
            app_id: None,
            pid: 7,
            window: Some(WindowId(9)),
            process_started_at: None,
        };
        *driver.identity.lock().unwrap() = Ok(Some(ProcessIdentity {
            pid: 7,
            started_at: Some(999),
        }));
        // Without both stamps PID reuse cannot be ruled out, so the handle is not called live.
        assert_eq!(handle.validate(&driver), LiveState::Unverified);
        *driver.identity.lock().unwrap() = Ok(None);
        assert_eq!(handle.validate(&driver), LiveState::ProcessGone);
    }

    #[test]
    fn a_handle_without_a_window_validates_by_pid_and_stamp() {
        // UWP frame-host windows are not kept; the handle still has a live pid and stamp.
        let driver = FakeDriver::default();
        let handle = LiveHandle {
            window: None,
            ..handle()
        };
        assert_eq!(handle.validate(&driver), LiveState::Live);
    }

    #[test]
    fn a_current_identity_without_a_stamp_is_unverified() {
        let driver = FakeDriver::default();
        *driver.identity.lock().unwrap() = Ok(Some(ProcessIdentity {
            pid: 7,
            started_at: None,
        }));
        assert_eq!(handle().validate(&driver), LiveState::Unverified);
    }

    #[test]
    fn a_dead_handle_has_an_expired_issue_and_a_live_one_has_none() {
        assert!(LiveState::Live.issue().is_none());
        for state in [
            LiveState::ProcessGone,
            LiveState::PidReused,
            LiveState::WindowGone,
        ] {
            assert_eq!(state.issue().expect("a note").kind, IssueKind::Expired);
        }
    }

    fn handle() -> LiveHandle {
        LiveHandle {
            app_id: Some("app.example".into()),
            pid: 7,
            window: Some(WindowId(9)),
            process_started_at: Some(100),
        }
    }

    struct FakeDriver {
        identity: Mutex<DriverResult<Option<ProcessIdentity>>>,
        window_alive: Mutex<DriverResult<bool>>,
    }

    impl Default for FakeDriver {
        fn default() -> Self {
            Self {
                identity: Mutex::new(Ok(Some(ProcessIdentity {
                    pid: 7,
                    started_at: Some(100),
                }))),
                window_alive: Mutex::new(Ok(true)),
            }
        }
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
        fn process_identity(&self, _: u32) -> DriverResult<Option<ProcessIdentity>> {
            self.identity.lock().unwrap().clone()
        }
        fn window_exists(&self, _: WindowId, _: u32) -> DriverResult<bool> {
            self.window_alive.lock().unwrap().clone()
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
        fn ui_tree(&self, _: &UiTreeRequest) -> DriverResult<UiNode> {
            Err(DriverError::unsupported("ui_tree", Platform::Windows))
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
        fn is_excluded(&self, _: &FocusedApp) -> bool {
            false
        }
        fn capture_pause(&self) -> DriverResult<Option<driver::PauseReason>> {
            Ok(None)
        }
    }
}
