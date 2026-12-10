//! The read-only snapshot a reader is allowed to see (issue #225).
//!
//! It is deliberately narrower than `ContextPacket`: no screenshot, cursor or clip, because a
//! reader must not take a second capture. Only the focused app's identity, window title, browser
//! URL, document path and selection are copied, and only after the existing default-deny policy
//! and the Probe request's privacy policy allow them.

use std::time::Instant;

use common::Cancel;
use contracts::{Budget, ContextPacket, Issue, IssueKind, PrivacyPolicy};
use driver::{
    DriverError, FocusedApp, OsDriver, PauseReason, Permission, PermissionState, PermissionStatus,
    Platform,
};

use crate::readers::capabilities::ManifestPlatform;
use crate::readers::freshness::LiveHandle;

/// The focused app, as much as a reader may know about it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReaderApp {
    pub id: Option<String>,
    pub name: Option<String>,
    pub pid: Option<u32>,
    pub window_title: Option<String>,
}

/// What one read may use. There is no screenshot here by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderContext {
    pub app: Option<ReaderApp>,
    pub url: Option<String>,
    pub document_path: Option<String>,
    pub selection: Option<String>,
    pub platform: Platform,
    /// The process/window this context describes: sampled with the capture when the context is
    /// built from one (#418), or at read time on the older path (#226). A reader that reads live
    /// content attaches it to its report; a later expand revalidates it.
    pub live: Option<LiveHandle>,
}

impl Default for ReaderContext {
    fn default() -> Self {
        Self {
            app: None,
            url: None,
            document_path: None,
            selection: None,
            platform: Platform::current(),
            live: None,
        }
    }
}

impl ReaderContext {
    /// Whether there is enough context for a reader to have a source to inspect.
    pub fn has_source(&self) -> bool {
        self.app.is_some() || self.url.is_some() || self.document_path.is_some()
    }

    /// The app name a capability lookup should use, falling back to its stable id.
    pub fn app_name(&self) -> Option<&str> {
        self.app.as_ref().and_then(|app| {
            app.name
                .as_deref()
                .filter(|name| !name.trim().is_empty())
                .or_else(|| app.id.as_deref().filter(|id| !id.trim().is_empty()))
        })
    }

    pub fn app_id(&self) -> Option<&str> {
        self.app
            .as_ref()
            .and_then(|app| app.id.as_deref())
            .filter(|id| !id.trim().is_empty())
    }

    /// The manifest's platform vocabulary.
    pub fn manifest_platform(&self) -> ManifestPlatform {
        match self.platform {
            Platform::Windows => ManifestPlatform::Windows,
            Platform::MacOs => ManifestPlatform::Macos,
            Platform::Linux => ManifestPlatform::Linux,
            Platform::Other => ManifestPlatform::Other,
        }
    }
}

/// The readers' snapshot for a capture that already happened (#418).
///
/// Every text field comes from the packet the pre-panel capture produced, and the identity
/// comes from the binding it sampled, so the readers never repeat the focus, URL or selection
/// reads. The binding lets a reader keep reading the captured window while Tweakie's own panel
/// is frontmost. A packet with no app (denied, unidentified, or a refused capture) yields an
/// empty context, as the old second sample did.
pub fn context_from_capture(packet: &ContextPacket, live: Option<LiveHandle>) -> ReaderContext {
    let app = match (packet.app_id.as_deref(), packet.app_name.as_deref()) {
        (None, None) => None,
        (id, name) => Some(ReaderApp {
            id: id.map(str::to_owned),
            name: name.map(str::to_owned),
            pid: live.as_ref().map(|live| live.pid),
            window_title: packet.window_title.clone(),
        }),
    };
    ReaderContext {
        app,
        url: packet.url.clone(),
        document_path: packet.document_path.clone(),
        selection: packet.selected_text.clone(),
        platform: Platform::current(),
        live,
    }
}

/// The capture pause gate for the pre-panel path (#418): one cheap driver call, no app read.
/// `Some(issue)` means no reader may run; the caller starts the look with an empty context.
/// The same gate and wording the second context sample applied before this change.
pub fn capture_pause_issue(driver: &dyn OsDriver) -> Option<Issue> {
    match driver.capture_pause() {
        Ok(None) => None,
        Ok(Some(reason)) => Some(paused_issue(match reason {
            PauseReason::SecureInput => "a password field is active",
            PauseReason::ScreenLocked => "the screen is locked",
        })),
        Err(error) => Some(unreadable_pause_issue(&error)),
    }
}

fn paused_issue(why: &str) -> Issue {
    Issue::new(
        IssueKind::PermissionDenied,
        format!("reader context skipped: {why}"),
    )
}

fn unreadable_pause_issue(error: &DriverError) -> Issue {
    Issue::new(
        IssueKind::PermissionDenied,
        format!("reader context skipped: the capture pause state could not be read ({error})"),
    )
}

/// Read the focused app's reader-visible context without taking a screenshot.
///
/// `policy` is the Probe request's privacy policy; the driver's own allowlist is applied first.
/// A denied, excluded or unidentifiable app returns an empty context plus the note that explains
/// it. `budget` and `cancel` bound the read between driver calls: once the remaining time is
/// spent or the capture is cancelled, no further driver call runs and the context is emptied.
/// The function never fails: every read error becomes an [`Issue`].
pub fn read_context(
    driver: &dyn OsDriver,
    policy: &PrivacyPolicy,
    budget: Budget,
    cancel: &Cancel,
) -> (ReaderContext, Vec<Issue>) {
    let mut context = ReaderContext {
        platform: driver.platform(),
        ..ReaderContext::default()
    };
    let mut issues = Vec::new();
    let bound = Bound::new(budget, cancel);

    if policy.respect_pause {
        match bound.call(|| driver.capture_pause()) {
            Ok(Ok(None)) => {}
            Ok(Ok(Some(reason))) => {
                issues.push(paused_issue(match reason {
                    PauseReason::SecureInput => "a password field is active",
                    PauseReason::ScreenLocked => "the screen is locked",
                }));
                return (context, issues);
            }
            // The Recorder fails closed here too: if the pause state cannot be read, no
            // reader may see text that might be behind a lock or a password field.
            Ok(Err(error)) => {
                issues.push(unreadable_pause_issue(&error));
                return (context, issues);
            }
            Err(issue) => return stopped(context, issues, issue),
        }
    }

    let revision = driver.capture_policy_revision();
    let app = match bound.call(|| driver.focused_app()) {
        Ok(Ok(app)) => app,
        Ok(Err(error)) => {
            issues.push(issue_from(error));
            return (context, issues);
        }
        Err(issue) => return stopped(context, issues, issue),
    };
    if !has_identity(&app) {
        issues.push(Issue::new(
            IssueKind::PermissionDenied,
            "reader context skipped: the focused app could not be identified",
        ));
        return (context, issues);
    }
    let excluded = match bound.call(|| driver.is_excluded(&app)) {
        Ok(excluded) => excluded,
        Err(issue) => return stopped(context, issues, issue),
    };
    if excluded {
        issues.push(Issue::new(
            IssueKind::PermissionDenied,
            "reader context skipped: the focused app is excluded",
        ));
        return (context, issues);
    }

    let permissions = match bound.call(|| driver.permissions()) {
        Ok(permissions) => permissions,
        Err(issue) => return stopped(context, issues, issue),
    };
    let accessibility_off = permission_is_off(&permissions, Permission::Accessibility);
    if accessibility_off {
        issues.push(Issue::new(
            IssueKind::PermissionDenied,
            format!(
                "{} off: window title, document path and selection are not read",
                Permission::Accessibility.label()
            ),
        ));
    }

    // Sample the process/window identity now, while the app is the one the context describes.
    // A reader attaches it only when it produces live content; validation happens at expand.
    context.live = match bound.call(|| LiveHandle::capture(driver, &app)) {
        Ok(handle) => handle,
        Err(issue) => return stopped(context, issues, issue),
    };
    context.app = Some(ReaderApp {
        id: app.id.clone(),
        name: app.name.clone(),
        pid: app.pid,
        window_title: (!accessibility_off)
            .then(|| app.window_title.clone())
            .flatten(),
    });
    if !accessibility_off {
        context.document_path = app
            .document_path
            .clone()
            .filter(|path| !path.trim().is_empty());
    }

    if policy.include_urls {
        match bound.call(|| driver.browser_url(&app)) {
            Ok(Ok(url)) => {
                context.url = url.filter(|url| !url.trim().is_empty());
            }
            Ok(Err(error)) => issues.push(issue_from(error)),
            Err(issue) => return stopped(context, issues, issue),
        }
    }
    if policy.include_selection && !accessibility_off {
        match bound.call(|| driver.selected_text(Some(&app))) {
            Ok(Ok(selection)) => {
                context.selection = selection.filter(|text| !text.is_empty());
            }
            Ok(Err(error)) => issues.push(issue_from(error)),
            Err(issue) => return stopped(context, issues, issue),
        }
    }

    if driver.capture_policy_revision() != revision {
        context = ReaderContext {
            platform: driver.platform(),
            ..ReaderContext::default()
        };
        issues.push(Issue::new(
            IssueKind::PermissionDenied,
            "app access changed during the reader context capture; ask again",
        ));
    }
    (context, issues)
}

/// The request budget and cancel token applied to one context read. It gates every driver call,
/// so a read that has used its time or whose capture was cancelled stops before the next call
/// instead of gathering more text. A single wedged driver call still has to return; like a
/// reader, the Probe's own deadline drops a result that completes too late.
struct Bound<'a> {
    cancel: &'a Cancel,
    deadline: Option<Instant>,
}

impl<'a> Bound<'a> {
    fn new(budget: Budget, cancel: &'a Cancel) -> Self {
        let started = Instant::now();
        Self {
            cancel,
            deadline: budget
                .time
                .and_then(|remaining| started.checked_add(remaining)),
        }
    }

    fn check(&self) -> Result<(), Issue> {
        if self.cancel.is_cancelled() {
            return Err(Issue::new(
                IssueKind::Cancelled,
                "the reader context read was cancelled",
            ));
        }
        if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(Issue::new(
                IssueKind::OverBudget,
                "the reader context read used its time budget",
            ));
        }
        Ok(())
    }

    /// Run one driver call between two checks.
    fn call<T>(&self, call: impl FnOnce() -> T) -> Result<T, Issue> {
        self.check()?;
        let value = call();
        self.check()?;
        Ok(value)
    }
}

/// End a context read that hit its budget or cancel: the partial context is dropped so no
/// already-read text can be used, and the reason is the only note returned.
fn stopped(
    context: ReaderContext,
    mut issues: Vec<Issue>,
    issue: Issue,
) -> (ReaderContext, Vec<Issue>) {
    let context = ReaderContext {
        platform: context.platform,
        ..ReaderContext::default()
    };
    issues.push(issue);
    (context, issues)
}

fn has_identity(app: &FocusedApp) -> bool {
    app.id.as_deref().is_some_and(|id| !id.trim().is_empty())
}

fn permission_is_off(permissions: &[PermissionStatus], permission: Permission) -> bool {
    permissions
        .iter()
        .any(|status| status.permission == permission && status.state == PermissionState::Denied)
}

fn issue_from(error: DriverError) -> Issue {
    let kind = match &error {
        DriverError::Unsupported { .. } => IssueKind::Unsupported,
        DriverError::PermissionDenied(_) => IssueKind::PermissionDenied,
        // A stale binding is not a platform failure (#418): the capture it names is gone.
        DriverError::Expired { .. } => IssueKind::Expired,
        DriverError::Skipped { .. } => IssueKind::Downgraded,
        DriverError::Ambiguous { .. } => IssueKind::Ambiguous,
        DriverError::HotKeyTaken(_) | DriverError::Os { .. } => IssueKind::Failed,
    };
    Issue::new(kind, error.to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    use driver::{
        DisplayId, HotKey, HotKeyCallback, HotKeyId, InputAction, ProcessIdentity, Screenshot,
        ScreenshotRequest, UiNode, UiTreeRequest, WindowId,
    };

    use super::*;

    struct FakeDriver {
        app: driver::Result<FocusedApp>,
        permissions: Vec<driver::PermissionStatus>,
        selection: driver::Result<Option<String>>,
        url: driver::Result<Option<String>>,
        excluded: bool,
        pause: driver::Result<Option<PauseReason>>,
        policy_revision: AtomicU64,
        bump_revision_after_url: bool,
        cancel_after_url: Option<Cancel>,
        focused_requests: Mutex<usize>,
        selection_requests: Mutex<usize>,
    }

    impl Default for FakeDriver {
        fn default() -> Self {
            Self {
                app: Ok(FocusedApp {
                    name: Some("Chrome".into()),
                    id: Some("chrome.exe".into()),
                    pid: Some(42),
                    window_title: Some("paper.pdf".into()),
                    document_path: Some("C:\\docs\\paper.pdf".into()),
                    display: Some(DisplayId(1)),
                    window: Some(WindowId(7)),
                }),
                permissions: vec![],
                selection: Ok(Some("highlighted".into())),
                url: Ok(Some("https://example.test/paper.pdf".into())),
                excluded: false,
                pause: Ok(None),
                policy_revision: AtomicU64::new(1),
                bump_revision_after_url: false,
                cancel_after_url: None,
                focused_requests: Mutex::new(0),
                selection_requests: Mutex::new(0),
            }
        }
    }

    impl OsDriver for FakeDriver {
        fn platform(&self) -> Platform {
            Platform::Windows
        }
        fn permissions(&self) -> Vec<driver::PermissionStatus> {
            self.permissions.clone()
        }
        fn request_permission(&self, _: Permission) -> driver::Result<()> {
            Ok(())
        }
        fn focused_app(&self) -> driver::Result<FocusedApp> {
            *self.focused_requests.lock().unwrap() += 1;
            self.app.clone()
        }
        fn process_identity(&self, pid: u32) -> driver::Result<Option<ProcessIdentity>> {
            Ok(Some(ProcessIdentity {
                pid,
                started_at: Some(900),
            }))
        }
        fn selected_text(&self, _: Option<&FocusedApp>) -> driver::Result<Option<String>> {
            *self.selection_requests.lock().unwrap() += 1;
            self.selection.clone()
        }
        fn browser_url(&self, _: &FocusedApp) -> driver::Result<Option<String>> {
            if self.bump_revision_after_url {
                // The policy changed while the read ran; the caller must drop every text field.
                self.policy_revision.fetch_add(1, Ordering::SeqCst);
            }
            if let Some(cancel) = &self.cancel_after_url {
                // The capture was cancelled while this call ran.
                cancel.cancel();
            }
            self.url.clone()
        }
        fn cursor(&self) -> driver::Result<driver::CursorPosition> {
            Ok(driver::CursorPosition {
                display: DisplayId(1),
                x: 0.0,
                y: 0.0,
            })
        }
        fn screenshot(&self, _: &ScreenshotRequest) -> driver::Result<Screenshot> {
            Err(DriverError::unsupported("screenshot", Platform::Windows))
        }
        fn ui_tree(&self, _: &UiTreeRequest) -> driver::Result<UiNode> {
            Err(DriverError::unsupported("ui_tree", Platform::Windows))
        }
        fn perform(&self, _: &InputAction) -> driver::Result<()> {
            Ok(())
        }
        fn register_hotkey(&self, _: HotKey, _: HotKeyCallback) -> driver::Result<HotKeyId> {
            Ok(HotKeyId(1))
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
        fn is_excluded(&self, _: &FocusedApp) -> bool {
            self.excluded
        }
        fn capture_policy_revision(&self) -> u64 {
            self.policy_revision.load(Ordering::SeqCst)
        }
        fn capture_pause(&self) -> driver::Result<Option<PauseReason>> {
            self.pause.clone()
        }
    }

    fn policy() -> PrivacyPolicy {
        PrivacyPolicy::default()
    }

    /// The common test call: no time limit and no cancellation.
    fn read(driver: &FakeDriver, policy: &PrivacyPolicy) -> (ReaderContext, Vec<Issue>) {
        read_context(driver, policy, Budget::default(), &Cancel::default())
    }

    #[test]
    fn the_context_has_the_focused_app_and_url_but_no_screenshot() {
        let driver = FakeDriver::default();
        let (context, issues) = read(&driver, &policy());
        assert!(issues.is_empty(), "{issues:?}");
        let app = context.app.as_ref().expect("app");
        assert_eq!(app.id.as_deref(), Some("chrome.exe"));
        assert_eq!(app.name.as_deref(), Some("Chrome"));
        assert_eq!(app.pid, Some(42));
        assert_eq!(app.window_title.as_deref(), Some("paper.pdf"));
        assert_eq!(
            context.document_path.as_deref(),
            Some("C:\\docs\\paper.pdf")
        );
        assert_eq!(
            context.url.as_deref(),
            Some("https://example.test/paper.pdf")
        );
        assert_eq!(context.selection.as_deref(), Some("highlighted"));
        assert_eq!(context.manifest_platform(), ManifestPlatform::Windows);
        let live = context.live.as_ref().expect("a live handle");
        assert_eq!(live.pid, 42);
        assert_eq!(live.window, Some(WindowId(7)));
        assert_eq!(live.process_started_at, Some(900));
        assert_eq!(live.app_id.as_deref(), Some("chrome.exe"));
    }

    #[test]
    fn an_app_without_a_pid_has_no_live_handle() {
        let mut app = FakeDriver::default().app.unwrap();
        app.pid = None;
        let driver = FakeDriver {
            app: Ok(app),
            ..FakeDriver::default()
        };
        let (context, issues) = read(&driver, &policy());
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(context.live, None);
    }

    #[test]
    fn the_privacy_policy_drops_url_and_selection() {
        let driver = FakeDriver::default();
        let policy = PrivacyPolicy {
            include_urls: false,
            include_selection: false,
            ..PrivacyPolicy::default()
        };
        let (context, issues) = read(&driver, &policy);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(context.url, None);
        assert_eq!(context.selection, None);
        assert_eq!(*driver.selection_requests.lock().unwrap(), 0);
    }

    #[test]
    fn a_denied_app_contributes_nothing() {
        let driver = FakeDriver {
            excluded: true,
            ..FakeDriver::default()
        };
        let (context, issues) = read(&driver, &policy());
        assert!(!context.has_source());
        assert_eq!(issues[0].kind, IssueKind::PermissionDenied);
        assert_eq!(*driver.selection_requests.lock().unwrap(), 0);
    }

    #[test]
    fn an_unidentified_app_contributes_nothing() {
        let driver = FakeDriver {
            app: Ok(FocusedApp {
                name: Some("Mystery".into()),
                ..FocusedApp::default()
            }),
            ..FakeDriver::default()
        };
        let (context, issues) = read(&driver, &policy());
        assert!(!context.has_source());
        assert!(issues[0].message.contains("identified"));
    }

    #[test]
    fn accessibility_off_keeps_identity_but_not_title_path_or_selection() {
        let driver = FakeDriver {
            permissions: vec![driver::PermissionStatus {
                permission: Permission::Accessibility,
                state: PermissionState::Denied,
            }],
            ..FakeDriver::default()
        };
        let (context, issues) = read(&driver, &policy());
        let app = context.app.expect("identity still allowed");
        assert_eq!(app.id.as_deref(), Some("chrome.exe"));
        assert_eq!(app.window_title, None);
        assert_eq!(context.document_path, None);
        assert_eq!(context.selection, None);
        assert_eq!(
            context.url.as_deref(),
            Some("https://example.test/paper.pdf")
        );
        assert!(
            issues
                .iter()
                .any(|issue| issue.message.contains("Accessibility"))
        );
    }

    #[test]
    fn a_policy_change_during_the_read_drops_everything() {
        let driver = FakeDriver {
            bump_revision_after_url: true,
            ..FakeDriver::default()
        };
        let (context, issues) = read(&driver, &policy());
        assert!(!context.has_source());
        assert!(issues.iter().any(|issue| issue.message.contains("changed")));
    }

    #[test]
    fn a_pause_skips_the_context_without_reading_the_app() {
        let driver = FakeDriver {
            pause: Ok(Some(PauseReason::SecureInput)),
            ..FakeDriver::default()
        };
        let (context, issues) = read(&driver, &policy());
        assert!(!context.has_source());
        assert!(issues[0].message.contains("password field"));
    }

    #[test]
    fn an_unreadable_pause_state_fails_closed() {
        let driver = FakeDriver {
            pause: Err(DriverError::Os {
                operation: "capture_pause",
                message: "no answer".into(),
            }),
            ..FakeDriver::default()
        };
        let (context, issues) = read(&driver, &policy());
        assert!(!context.has_source());
        assert_eq!(issues[0].kind, IssueKind::PermissionDenied);
        assert!(issues[0].message.contains("could not be read"));
        assert_eq!(*driver.selection_requests.lock().unwrap(), 0);
    }

    #[test]
    fn a_spent_context_budget_runs_no_driver_call_and_returns_no_text() {
        let driver = FakeDriver::default();
        let budget = Budget {
            time: Some(std::time::Duration::ZERO),
            ..Budget::default()
        };
        let (context, issues) = read_context(&driver, &policy(), budget, &Cancel::default());
        assert!(!context.has_source());
        assert_eq!(issues[0].kind, IssueKind::OverBudget);
        assert_eq!(*driver.focused_requests.lock().unwrap(), 0);
        assert_eq!(*driver.selection_requests.lock().unwrap(), 0);
    }

    #[test]
    fn a_capture_builds_the_reader_context_without_another_driver_read() {
        // #418: every text field comes from the pre-panel packet, every identity field from the
        // binding it sampled. The driver is not asked for focus, URL or selection again.
        let driver = FakeDriver::default();
        let packet = ContextPacket {
            app_id: Some("chrome.exe".into()),
            app_name: Some("Chrome".into()),
            window_title: Some("paper.pdf".into()),
            document_path: Some("C:\\docs\\paper.pdf".into()),
            url: Some("https://example.test/paper.pdf".into()),
            selected_text: Some("highlighted".into()),
            ..ContextPacket::default()
        };
        let live = LiveHandle {
            app_id: Some("chrome.exe".into()),
            pid: 42,
            window: Some(WindowId(7)),
            process_started_at: Some(900),
        };
        let context = context_from_capture(&packet, Some(live.clone()));
        let app = context.app.as_ref().expect("app");
        assert_eq!(app.id.as_deref(), Some("chrome.exe"));
        assert_eq!(app.name.as_deref(), Some("Chrome"));
        assert_eq!(app.pid, Some(42));
        assert_eq!(app.window_title.as_deref(), Some("paper.pdf"));
        assert_eq!(
            context.document_path.as_deref(),
            Some("C:\\docs\\paper.pdf")
        );
        assert_eq!(
            context.url.as_deref(),
            Some("https://example.test/paper.pdf")
        );
        assert_eq!(context.selection.as_deref(), Some("highlighted"));
        assert_eq!(context.live, Some(live));
        assert_eq!(*driver.focused_requests.lock().unwrap(), 0);
        assert_eq!(*driver.selection_requests.lock().unwrap(), 0);
    }

    #[test]
    fn a_refused_capture_builds_an_empty_reader_context() {
        let context = context_from_capture(&ContextPacket::default(), None);
        assert!(!context.has_source());
        assert!(context.app.is_none());
        assert!(context.live.is_none());
    }

    #[test]
    fn the_pre_panel_pause_gate_is_one_cheap_check() {
        let driver = FakeDriver::default();
        assert_eq!(capture_pause_issue(&driver), None);

        let paused = FakeDriver {
            pause: Ok(Some(PauseReason::SecureInput)),
            ..FakeDriver::default()
        };
        let issue = capture_pause_issue(&paused).expect("a pause");
        assert_eq!(issue.kind, IssueKind::PermissionDenied);
        assert!(
            issue.message.contains("password field"),
            "{}",
            issue.message
        );

        let unreadable = FakeDriver {
            pause: Err(DriverError::Os {
                operation: "capture_pause",
                message: "no answer".into(),
            }),
            ..FakeDriver::default()
        };
        let issue = capture_pause_issue(&unreadable).expect("an unreadable pause");
        assert_eq!(issue.kind, IssueKind::PermissionDenied);
        assert!(issue.message.contains("could not be read"));
        assert_eq!(*paused.focused_requests.lock().unwrap(), 0);
    }

    #[test]
    fn a_cancel_during_the_context_read_drops_what_was_read() {
        let cancel = Cancel::default();
        let driver = FakeDriver {
            cancel_after_url: Some(cancel.clone()),
            ..FakeDriver::default()
        };
        let (context, issues) = read_context(&driver, &policy(), Budget::default(), &cancel);
        assert!(!context.has_source(), "the partial context must be dropped");
        assert_eq!(issues[0].kind, IssueKind::Cancelled);
        assert_eq!(*driver.selection_requests.lock().unwrap(), 0);
    }
}
