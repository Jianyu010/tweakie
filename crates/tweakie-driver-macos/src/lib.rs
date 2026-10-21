//! macOS implementation of [`tweakie_driver::OsDriver`].
//!
//! Stub until the v0 port: each method names the Swift code it replaces. The crate is empty on
//! other platforms, so the workspace builds everywhere.
#![cfg(target_os = "macos")]

use tweakie_driver::{
    CursorPosition, DriverError, FocusedApp, HotKey, HotKeyCallback, HotKeyId, InputAction,
    OsDriver, Permission, PermissionStatus, Platform, Result, Screenshot, ScreenshotRequest,
    UiNode, UiTreeRequest,
};

#[derive(Debug, Default)]
pub struct MacDriver {}

impl MacDriver {
    pub fn new() -> Self {
        Self::default()
    }
}

fn todo(operation: &'static str) -> DriverError {
    DriverError::unsupported(operation, Platform::MacOs)
}

impl OsDriver for MacDriver {
    fn platform(&self) -> Platform {
        Platform::MacOs
    }

    // Permissions.swift: AXIsProcessTrusted, CGPreflightScreenCaptureAccess.
    fn permissions(&self) -> Vec<PermissionStatus> {
        Vec::new()
    }

    // Permissions.swift: AXIsProcessTrustedWithOptions(prompt), CGRequestScreenCaptureAccess.
    fn request_permission(&self, _permission: Permission) -> Result<()> {
        Err(todo("request_permission"))
    }

    // ContextCapture.swift: NSWorkspace.frontmostApplication; AX focused window title and
    // AXDocument.
    fn focused_app(&self) -> Result<FocusedApp> {
        Err(todo("focused_app"))
    }

    // ContextCapture.swift: AX.selectedText.
    fn selected_text(&self) -> Result<Option<String>> {
        Err(todo("selected_text"))
    }

    // ContextCapture.swift: BrowserURL (AppleScript, needs Automation permission).
    fn browser_url(&self, _app: &FocusedApp) -> Result<Option<String>> {
        Err(todo("browser_url"))
    }

    // ContextCapture.swift: NSEvent.mouseLocation against the screen frame, flipped to top-left.
    fn cursor(&self) -> Result<CursorPosition> {
        Err(todo("cursor"))
    }

    // ContextCapture.swift: Screenshot.jpeg (ScreenCaptureKit, excluding own windows).
    fn screenshot(&self, _request: &ScreenshotRequest) -> Result<Screenshot> {
        Err(todo("screenshot"))
    }

    fn ui_tree(&self, _request: &UiTreeRequest) -> Result<UiNode> {
        Err(todo("ui_tree"))
    }

    fn perform(&self, _action: &InputAction) -> Result<()> {
        Err(todo("perform"))
    }

    // HotKey.swift: Carbon RegisterEventHotKey.
    fn register_hotkey(&self, _hotkey: HotKey, _on_press: HotKeyCallback) -> Result<HotKeyId> {
        Err(todo("register_hotkey"))
    }

    fn unregister_hotkey(&self, _id: HotKeyId) -> Result<()> {
        Ok(())
    }

    // Keychain.swift: generic password, service tweakie_driver::SECRET_SERVICE.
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
