//! Windows implementation of [`driver::OsDriver`] (issue #5).
//!
//! Implemented today: the focused app and cursor, UI Automation selection, caret and browser
//! URL, the UI tree, Windows.Graphics.Capture screenshots, the global hotkey (`hotkey`), Credential
//! Manager secrets (`credential`), and the Recorder's `watch_input`/`capture_pause` (`input`,
//! `pause`). `perform` and `request_permission` still return [`DriverError::Unsupported`]; the
//! comments below name the Windows API to start from.
//!
//! Any thread may call any method. UI Automation runs on its own COM worker thread, WinRT is
//! initialized per capture call, and the process switches to per-monitor DPI awareness v2 once.
//! Capture never changes the user's state: no clipboard writes, no synthetic input, no focus
//! changes.
//!
//! The crate is empty on other platforms, so the workspace builds everywhere. Check it from
//! macOS or Linux with `cargo check -p driver-windows --target x86_64-pc-windows-msvc`.
#![cfg(windows)]

mod browser;
mod clipboard;
mod credential;
mod focus;
mod geometry;
mod hotkey;
mod idle;
mod input;
mod pause;
mod process;
mod proxy;
mod screen;
mod screenshot;
mod send_text;
mod uia;
mod winevent;

use std::sync::Arc;
use std::time::Duration;

use windows::Win32::Foundation::HWND;

use driver::{
    AppWindow, CapturePolicy, CaretRequest, CursorPosition, DisplayId, DocumentText,
    DocumentTextRequest, DriverError, FocusCallback, FocusedApp, GeometryCallback, HotKey,
    HotKeyCallback, HotKeyId, InputAction, InputEventCallback, MotionCallback, NodeActionRequest,
    NodeActionResult, OsDriver, PauseReason, Permission, PermissionStatus, Platform, PopupTree,
    PopupTreeRequest, PopupWindowRequest, ProcessIdentity, Rect, Result, Screenshot,
    ScreenshotRequest, SystemProxy, TextCaret, UiNode, UiTreeRequest, VisibleWindow, WatchId,
    WindowId,
};

#[derive(Debug)]
pub struct WindowsDriver {
    hotkeys: hotkey::Manager,
    uia: Arc<uia::Uia>,
    /// A second UI Automation client only for click hit-tests: a slow app clicked during
    /// recording cannot block the ask flow's worker or consume its abandoned-worker budget.
    hit_test: Arc<uia::Uia>,
    input: input::Manager,
    focus: focus::Manager,
    geometry: geometry::Manager,
    policy: CapturePolicy,
}

impl Default for WindowsDriver {
    fn default() -> Self {
        screen::init_dpi();
        Self {
            hotkeys: hotkey::Manager::default(),
            uia: Arc::new(uia::Uia::new()),
            hit_test: Arc::new(uia::Uia::new()),
            input: input::Manager::default(),
            focus: focus::Manager::default(),
            geometry: geometry::Manager::default(),
            policy: CapturePolicy::default(),
        }
    }
}

impl WindowsDriver {
    pub fn new() -> Self {
        Self::default()
    }
}

fn todo(operation: &'static str) -> DriverError {
    DriverError::unsupported(operation, Platform::Windows)
}

impl OsDriver for WindowsDriver {
    fn platform(&self) -> Platform {
        Platform::Windows
    }

    // Windows has no Accessibility/Screen Recording toggles like macOS. Report Granted for
    // what works without consent, and Denied only for a real block (e.g. Graphics Capture
    // disabled by policy), so capture_context skips it and shows a note.
    fn permissions(&self) -> Vec<PermissionStatus> {
        Vec::new()
    }

    // Open the matching Settings page with `ms-settings:` URIs (ShellExecuteW) if one exists.
    fn request_permission(&self, _permission: Permission) -> Result<()> {
        Err(todo("request_permission"))
    }

    fn focused_app(&self) -> Result<FocusedApp> {
        process::focused_app()
    }

    fn app_behind_own(&self) -> Result<FocusedApp> {
        process::app_behind_own()
    }

    // A reader's live handle is validated at expand time: the pid must still name a running
    // process (an exit time catches a process object another handle keeps alive, and the
    // creation stamp catches reuse) and the window must still exist and belong to that pid
    // (#226).
    fn process_identity(&self, pid: u32) -> Result<Option<ProcessIdentity>> {
        process::process_identity(pid)
    }

    fn window_exists(&self, window: WindowId, pid: u32) -> Result<bool> {
        Ok(process::window_alive(window, pid))
    }

    fn app_windows(&self, pid: u32) -> Result<Vec<AppWindow>> {
        Ok(process::app_windows(pid))
    }

    fn selected_text(&self, app: Option<&FocusedApp>) -> Result<Option<String>> {
        // UI Automation only reads the element focused right now, so bind the read to the app
        // that was checked: the worker drops the selection when the element belongs to another
        // process. Without a pid there is nothing to bind to, so no selection.
        match app {
            Some(app) => match app.pid {
                Some(pid) => self.uia.selected_text(Some(pid)),
                None => Ok(None),
            },
            None => self.uia.selected_text(None),
        }
    }

    fn browser_url(&self, app: &FocusedApp) -> Result<Option<String>> {
        let Some(pid) = app.pid else {
            return Ok(None);
        };
        let exe = browser::exe_name(app).or_else(|| process::exe_name(pid));
        let Some(exe) = exe else {
            return Ok(None);
        };
        if !browser::is_browser(&exe) {
            return Ok(None);
        }
        let Some(window) = process::window_for_process(pid) else {
            return Ok(None);
        };
        self.uia.browser_url(window.0 as isize)
    }

    fn cursor(&self) -> Result<CursorPosition> {
        screen::cursor()
    }

    fn idle_time(&self) -> Result<Option<Duration>> {
        idle::idle_time()
    }

    fn screenshot(&self, request: &ScreenshotRequest) -> Result<Screenshot> {
        screenshot::screenshot(request, &self.policy)
    }

    fn set_allowed_apps(&self, apps: Vec<String>) {
        self.policy.set(apps);
    }

    fn capture_policy(&self) -> CapturePolicy {
        self.policy.clone()
    }

    fn running_apps(&self) -> Result<Vec<driver::RunningApp>> {
        Ok(process::running_apps())
    }

    fn displays(&self) -> Result<Vec<driver::DisplayId>> {
        screen::displays()
    }

    // The monitor's full rect in physical pixels divided by its per-monitor DPI scale, so callers
    // and Tauri's logical window positions share one coordinate space (including mixed DPI).
    fn display_bounds(&self, display: DisplayId) -> Result<Rect> {
        screen::display_bounds(display)
    }

    // EnumWindows in Z-order with the desktop/shell/tool/cloaked/minimized windows filtered out,
    // DWM extended frame bounds, and CapturePolicy redaction of app/title.
    fn visible_windows(&self) -> Result<Vec<VisibleWindow>> {
        screen::visible_windows(&self.policy)
    }

    fn modal_dialogs(&self, pid: Option<u32>) -> Result<usize> {
        screen::modal_dialogs(pid)
    }

    // UIA from the foreground window's element (ElementFromHandle), then the ControlView's direct
    // children per node; UIA control types map to UiRole. Runs on the shared MTA worker, so every
    // caller thread may use it.
    fn ui_tree(&self, request: &UiTreeRequest) -> Result<UiNode> {
        // Resolve and check the window once; reading that same window afterwards means a focus
        // change cannot swap in an excluded app's tree.
        let Some(window) = process::ui_tree_window(&self.policy, request)? else {
            return Ok(UiNode::default());
        };
        self.uia.ui_tree(*request, window.0 as isize)
    }

    // The menu window a bound window opened (P6 open-menu). The owner window must still exist,
    // still belong to the bound process with the same creation stamp, the app must pass the
    // capture policy, and the session must be usable; the worker then finds the one menu window
    // of the same process and reads its tree.
    fn popup_tree(&self, request: &PopupTreeRequest) -> Result<PopupTree> {
        let owner = HWND(request.owner.0 as usize as *mut std::ffi::c_void);
        process::verify_bound_window(
            request.owner,
            Some(request.expected_pid),
            request.expected_started_at,
            "popup_tree",
        )?;
        if let Some(reason) = pause::pause()? {
            return Err(DriverError::Skipped {
                operation: "popup_tree",
                message: format!("the session is paused ({reason:?})"),
            });
        }
        let (_, path) = process::window_app(owner);
        let id = path.map(|path| path.to_string_lossy().into_owned());
        if self
            .policy
            .exclusion_parts(id.as_deref(), Some(request.expected_pid))
            != driver::Exclusion::Allowed
        {
            return Err(DriverError::Os {
                operation: "popup_tree",
                message: "the app is not in the capture allowlist".into(),
            });
        }
        self.uia.popup_tree(request.clone(), owner.0 as isize)
    }

    fn supports_popup_tree(&self) -> bool {
        true
    }

    fn supports_input(&self) -> bool {
        true
    }

    fn supports_background_read(&self) -> bool {
        true
    }

    fn supports_background_act(&self) -> bool {
        true
    }

    // The popup windows visible now, sampled before an open-menu press. The same binding,
    // policy and pause checks as the read, but no tree walk: it only lists the candidates the
    // read must exclude.
    fn popup_windows(&self, request: &PopupWindowRequest) -> Result<Vec<WindowId>> {
        let owner = HWND(request.owner.0 as usize as *mut std::ffi::c_void);
        process::verify_bound_window(
            request.owner,
            Some(request.expected_pid),
            request.expected_started_at,
            "popup_windows",
        )?;
        if let Some(reason) = pause::pause()? {
            return Err(DriverError::Skipped {
                operation: "popup_windows",
                message: format!("the session is paused ({reason:?})"),
            });
        }
        let (_, path) = process::window_app(owner);
        let id = path.map(|path| path.to_string_lossy().into_owned());
        if self
            .policy
            .exclusion_parts(id.as_deref(), Some(request.expected_pid))
            != driver::Exclusion::Allowed
        {
            return Err(DriverError::Os {
                operation: "popup_windows",
                message: "the app is not in the capture allowlist".into(),
            });
        }
        Ok(process::popup_windows(request.expected_pid, owner))
    }

    // UI Automation TextPattern on the focused element (GetCaretRange, or a collapsed selection
    // as the insertion point). A read without an expected pid is unbound and refused: another app
    // may be focused by the time the worker runs. The foreground window is checked against the
    // policy first, like ui_tree, and the worker then checks the element's pid and that it still
    // sits inside that window, so a focus change cannot return another app's (or dialog's) caret.
    // Only reads run: no focus, selection, scroll or clipboard change (#236).
    fn text_caret(&self, request: &CaretRequest) -> Result<Option<TextCaret>> {
        let Some(pid) = request.expected_pid else {
            return Ok(None);
        };
        let Some(window) =
            process::foreground_checked_window(&self.policy, Some(pid), None, None, "text_caret")?
        else {
            return Ok(None);
        };
        self.uia.text_caret(*request, window.0 as isize)
    }

    // UI Automation TextPattern on the captured window's document: the selection and a bounded
    // document prefix. The captured window and creation stamp let the read continue while
    // Tweakie's panel is frontmost (#418); the worker finds the document inside that window
    // instead of reading global keyboard focus, so the panel's own control or an address bar is
    // never returned as the document, and a password field focused in that window refuses the
    // read (#562). No focus, selection, scroll or clipboard change.
    fn document_text(&self, request: &DocumentTextRequest) -> Result<Option<DocumentText>> {
        let Some(window) = process::foreground_checked_window(
            &self.policy,
            Some(request.expected_pid),
            request.expected_window,
            request.expected_started_at,
            "document_text",
        )?
        else {
            return Ok(None);
        };
        self.uia.document_text(*request, window.0 as isize)
    }

    // SendInput for mouse and keyboard (KEYEVENTF_UNICODE for TypeText). Not needed for the
    // v0 ask flow; can stay unsupported until the action ladder (issue #17).
    fn perform(&self, _action: &InputAction) -> Result<()> {
        Err(todo("perform"))
    }

    // Quiet UIA action on a node from the snapshot (P6). The window must still exist and still
    // belong to the app the snapshot was read under, the app must still pass the capture policy,
    // and the session must be usable; the worker then finds the element by the identity the
    // snapshot emitted and uses InvokePattern / ValuePattern, so nothing focuses, clicks or
    // types. A node action needs the snapshot's window binding.
    fn act_on_node(&self, request: &NodeActionRequest) -> Result<NodeActionResult> {
        let Some(window) = request.expected_window else {
            return Err(DriverError::Expired {
                operation: "act_on_node",
                message: "the snapshot was not bound to a window".into(),
            });
        };
        if !process::window_alive(window, request.expected_pid) {
            return Err(DriverError::Expired {
                operation: "act_on_node",
                message: "the window the snapshot was read under is gone".into(),
            });
        }
        // A background action is decided without the window in front, so the process could have
        // exited and the pid been reused since the capture. Re-read the creation stamp here,
        // after the longest possible gap, before the target is located.
        if request.background
            && let Some(expected) = request.expected_started_at
            && let Ok(Some(identity)) = process::process_identity(request.expected_pid)
            && identity
                .started_at
                .is_some_and(|current| current != expected)
        {
            return Err(DriverError::Expired {
                operation: "act_on_node",
                message: "the process id was reused since the snapshot".into(),
            });
        }
        if let Some(reason) = pause::pause()? {
            return Err(DriverError::Skipped {
                operation: "act_on_node",
                message: format!("the session is paused ({reason:?})"),
            });
        }
        let (_, path) = process::window_app(windows::Win32::Foundation::HWND(
            window.0 as usize as *mut core::ffi::c_void,
        ));
        let id = path.map(|path| path.to_string_lossy().into_owned());
        if self
            .policy
            .exclusion_parts(id.as_deref(), Some(request.expected_pid))
            != driver::Exclusion::Allowed
        {
            return Err(DriverError::Os {
                operation: "act_on_node",
                message: "the app is not in the capture allowlist".into(),
            });
        }
        self.uia.act_on_node(
            request.reference.clone(),
            request.expected_pid,
            window.0 as isize,
            request.action.clone(),
            request.max_depth,
            request.max_nodes,
            request.expected.clone(),
        )
    }

    // RegisterHotKey on a hidden message-only window owned by a driver thread that pumps
    // GetMessageW; WM_HOTKEY -> on_press(). ERROR_HOTKEY_ALREADY_REGISTERED ->
    // DriverError::HotKeyTaken. Default chord is Ctrl+Alt+T (v0 uses ⌃⌥T).
    fn register_hotkey(&self, hotkey: HotKey, on_press: HotKeyCallback) -> Result<HotKeyId> {
        self.hotkeys.register(hotkey, on_press)
    }

    // UnregisterHotKey on the same thread that registered it (post a message to it).
    fn unregister_hotkey(&self, id: HotKeyId) -> Result<()> {
        self.hotkeys.unregister(id)
    }

    fn secret_get(&self, account: &str) -> Result<Option<String>> {
        credential::get(account)
    }

    fn secret_set(&self, account: &str, value: &str) -> Result<()> {
        credential::set(account, value)
    }

    fn secret_delete(&self, account: &str) -> Result<()> {
        credential::delete(account)
    }

    // The process's one WH_MOUSE_LL (shared with the motion watch below) on its own
    // message-loop thread; raw points go to a worker that names the element under a click
    // through UI Automation. Keys are never seen. Injected events are forwarded: they may be the
    // user's on-screen keyboard, automation or remote desktop; when `perform` lands (#17) it must
    // suppress Tweakie's own synthetic events.
    fn watch_input(&self, on_event: InputEventCallback) -> Result<WatchId> {
        self.input.watch(on_event, self.hit_test.clone())
    }

    // Drops this watch from the shared hook; the hook is unhooked and its thread stopped once no
    // watch of either kind remains.
    fn unwatch_input(&self, id: WatchId) -> Result<()> {
        self.input.unwatch(id)
    }

    // Registers on the same hook: only moves reach this listener, coalesced to one call per
    // 50 ms; the click/scroll queue and worker are never in its path.
    fn watch_motion(&self, on_move: MotionCallback) -> Result<WatchId> {
        self.input.watch_motion(on_move)
    }

    fn unwatch_motion(&self, id: WatchId) -> Result<()> {
        self.input.unwatch_motion(id)
    }

    // An out-of-context EVENT_SYSTEM_FOREGROUND hook on its own thread; it names the window's
    // owner but reads nothing else.
    fn watch_focus(&self, on_change: FocusCallback) -> Result<WatchId> {
        self.focus.watch(on_change)
    }

    // Posts WM_QUIT to that thread, which unhooks and exits.
    fn unwatch_focus(&self, id: WatchId) -> Result<()> {
        self.focus.unwatch(id)
    }

    // An out-of-context hook over SHOW..LOCATIONCHANGE on its own thread, coalesced to one wake
    // per 50 ms; it never builds a window list itself.
    fn watch_geometry(&self, on_change: GeometryCallback) -> Result<WatchId> {
        self.geometry.watch(on_change)
    }

    fn unwatch_geometry(&self, id: WatchId) -> Result<()> {
        self.geometry.unwatch(id)
    }

    // The current session's lock state from WTS; Windows has no Secure Input equivalent.
    fn capture_pause(&self) -> Result<Option<PauseReason>> {
        pause::pause()
    }

    // WinHttpGetIEProxyConfigForCurrentUser: the manual proxy of Internet Options.
    fn system_proxy(&self) -> Result<SystemProxy> {
        proxy::system_proxy()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<WindowsDriver>();
    }

    #[test]
    fn an_unbound_caret_read_is_refused() {
        let driver = WindowsDriver::new();
        let request = CaretRequest {
            expected_pid: None,
            ..CaretRequest::default()
        };
        let caret = driver
            .text_caret(&request)
            .expect("a refused read is not an error");
        assert_eq!(caret, None);
    }
}
