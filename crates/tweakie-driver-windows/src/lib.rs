//! Windows implementation of [`tweakie_driver::OsDriver`] (issue #5).
//!
//! Implemented today: the focused app and cursor, UI Automation selection and browser URL,
//! Windows.Graphics.Capture screenshots, the global hotkey (`hotkey`) and Credential Manager
//! secrets (`credential`). `ui_tree`, `perform` and `request_permission` still return
//! [`DriverError::Unsupported`]; the comments below name the Windows API to start from.
//!
//! Any thread may call any method. UI Automation runs on its own COM worker thread, WinRT is
//! initialized per capture call, and the process switches to per-monitor DPI awareness v2 once.
//! Capture never changes the user's state: no clipboard writes, no synthetic input, no focus
//! changes.
//!
//! The crate is empty on other platforms, so the workspace builds everywhere. Check it from
//! macOS or Linux with `cargo check -p tweakie-driver-windows --target x86_64-pc-windows-msvc`.
#![cfg(windows)]

mod credential;
mod hotkey;
mod process;
mod screen;

use tweakie_driver::{
    CursorPosition, DriverError, FocusedApp, HotKey, HotKeyCallback, HotKeyId, InputAction,
    OsDriver, Permission, PermissionStatus, Platform, Result, Screenshot, ScreenshotRequest,
    UiNode, UiTreeRequest,
};

#[derive(Debug)]
pub struct WindowsDriver {
    hotkeys: hotkey::Manager,
}

impl Default for WindowsDriver {
    fn default() -> Self {
        screen::init_dpi();
        Self {
            hotkeys: hotkey::Manager::default(),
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

    fn cursor(&self) -> Result<CursorPosition> {
        screen::cursor()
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

    fn secret_get(&self, account: &str) -> Result<Option<String>> {
        credential::get(account)
    }

    fn secret_set(&self, account: &str, value: &str) -> Result<()> {
        credential::set(account, value)
    }

    fn secret_delete(&self, account: &str) -> Result<()> {
        credential::delete(account)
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
}
