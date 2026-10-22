//! Windows implementation of [`tweakie_driver::OsDriver`] (issue #5).
//!
//! Every method is a stub that returns [`DriverError::Unsupported`]. Replace them one at a
//! time; each comment names the Windows API to start from and the macOS v0 behavior to match
//! (`Sources/TweakieCore/Context/ContextCapture.swift` and friends). The guide is
//! `docs/windows-driver.md`; the behavior contract is the `tweakie_driver` crate docs.
//!
//! The crate is empty on other platforms, so the workspace builds everywhere. Check it from
//! macOS or Linux with `cargo check -p tweakie-driver-windows --target x86_64-pc-windows-msvc`.
#![cfg(windows)]

mod hotkey;

use tweakie_driver::{
    CursorPosition, DriverError, FocusedApp, HotKey, HotKeyCallback, HotKeyId, InputAction,
    OsDriver, Permission, PermissionStatus, Platform, Result, Screenshot, ScreenshotRequest,
    UiNode, UiTreeRequest,
};

#[derive(Debug, Default)]
pub struct WindowsDriver {
    hotkeys: hotkey::Manager,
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

    // GetForegroundWindow -> GetWindowThreadProcessId -> OpenProcess +
    // QueryFullProcessImageNameW for the exe; display name from the exe's version info
    // (FileDescription); id = AppUserModelID (SHGetPropertyStoreForWindow,
    // PKEY_AppUserModel_ID) or the exe path; window_title = GetWindowTextW.
    // document_path: no general API; leave None or read it from UIA for known apps.
    fn focused_app(&self) -> Result<FocusedApp> {
        Err(todo("focused_app"))
    }

    // UI Automation: IUIAutomation::GetFocusedElement -> TextPattern (UIA_TextPatternId) ->
    // GetSelection -> GetText(-1). Ok(None) when there is no TextPattern or no selection.
    // Never fall back to sending Ctrl+C: it clobbers the clipboard and the user's app state.
    fn selected_text(&self) -> Result<Option<String>> {
        Err(todo("selected_text"))
    }

    // Chromium browsers (Chrome, Edge, Brave, Vivaldi, Arc) and Firefox: UIA, find the address
    // bar edit control in the browser window and read its ValuePattern. Ok(None) for
    // non-browsers. macOS v0 matches browsers by bundle id; match by exe name here.
    fn browser_url(&self, _app: &FocusedApp) -> Result<Option<String>> {
        Err(todo("browser_url"))
    }

    // GetCursorPos (physical pixels; make the process per-monitor DPI aware v2) ->
    // MonitorFromPoint -> GetMonitorInfoW; normalize against the monitor rect.
    // DisplayId = the HMONITOR value.
    fn cursor(&self) -> Result<CursorPosition> {
        Err(todo("cursor"))
    }

    // Windows.Graphics.Capture: IGraphicsCaptureItemInterop::CreateForMonitor ->
    // Direct3D11CaptureFramePool, one frame. Exclude Tweakie's windows by calling
    // SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) on them when they are created.
    // Fallback: DXGI Desktop Duplication. Scale to max_dimension, encode JPEG (quality ~0.8,
    // as v0) with WIC or an image crate.
    fn screenshot(&self, _request: &ScreenshotRequest) -> Result<Screenshot> {
        Err(todo("screenshot"))
    }

    // UIA from the foreground window's element (ElementFromHandle) with a cache request and
    // the ControlView walker; map UIA control types to UiRole. Run UIA on a dedicated
    // MTA thread so calls from any thread work.
    fn ui_tree(&self, _request: &UiTreeRequest) -> Result<UiNode> {
        Err(todo("ui_tree"))
    }

    // SendInput for mouse and keyboard (KEYEVENTF_UNICODE for TypeText). Not needed for the
    // v0 ask flow; can stay unsupported until the action ladder (issue #17).
    fn perform(&self, _action: &InputAction) -> Result<()> {
        Err(todo("perform"))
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

    // Credential Manager: CredReadW / CredWriteW / CredDeleteW with CRED_TYPE_GENERIC and
    // target name "app.tweakie/<account>" (tweakie_driver::SECRET_SERVICE). Value is the
    // UTF-8 bytes; persist CRED_PERSIST_LOCAL_MACHINE. ERROR_NOT_FOUND -> Ok(None).
    fn secret_get(&self, _account: &str) -> Result<Option<String>> {
        Err(todo("secret_get"))
    }

    fn secret_set(&self, _account: &str, _value: &str) -> Result<()> {
        Err(todo("secret_set"))
    }

    fn secret_delete(&self, _account: &str) -> Result<()> {
        Err(todo("secret_delete"))
    }
}
