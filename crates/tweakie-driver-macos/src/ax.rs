//! Accessibility (AX) reads: focused window title, AXDocument, selected text.
//! Port of the `AX` enum in `Sources/TweakieCore/Context/ContextCapture.swift`.
//!
//! AX calls are thread-safe; each reads from another process, so they get a short messaging
//! timeout instead of the 6 s default, so a hung app cannot stall capture.

use std::ptr::{self, NonNull};

use objc2_application_services::{AXError, AXIsProcessTrusted, AXUIElement};
use objc2_core_foundation::{CFRetained, CFString, CFType, CFURL};
use tweakie_driver::{DriverError, Permission, Result};

const MESSAGING_TIMEOUT_SECS: f32 = 1.0;

pub fn trusted() -> bool {
    // SAFETY: no arguments; reads this process's TCC state.
    unsafe { AXIsProcessTrusted() }
}

pub fn application(pid: i32) -> CFRetained<AXUIElement> {
    // SAFETY: any pid is accepted; a dead pid yields an element whose reads fail.
    let app = unsafe { AXUIElement::new_application(pid) };
    // SAFETY: valid element; failure only means the default timeout stays.
    unsafe { app.set_messaging_timeout(MESSAGING_TIMEOUT_SECS) };
    app
}

/// One attribute value. "The element has no such value" is `Ok(None)`; Accessibility being
/// off is `PermissionDenied`; an app that does not answer is an OS error.
fn attribute(element: &AXUIElement, name: &'static str) -> Result<Option<CFRetained<CFType>>> {
    let name = CFString::from_static_str(name);
    let mut value: *const CFType = ptr::null();
    // SAFETY: `value` is a valid out-pointer; on success it holds a +1 reference we adopt.
    let err = unsafe { element.copy_attribute_value(&name, NonNull::from(&mut value)) };
    match err {
        AXError::Success => Ok(NonNull::new(value.cast_mut())
            // SAFETY: Copy rule: we own the returned reference.
            .map(|v| unsafe { CFRetained::from_raw(v) })),
        AXError::APIDisabled => Err(DriverError::PermissionDenied(Permission::Accessibility)),
        AXError::CannotComplete => Err(DriverError::Os {
            operation: "accessibility",
            message: "the app did not respond".into(),
        }),
        _ => Ok(None),
    }
}

fn element(parent: &AXUIElement, name: &'static str) -> Result<Option<CFRetained<AXUIElement>>> {
    Ok(attribute(parent, name)?.and_then(|v| v.downcast::<AXUIElement>().ok()))
}

fn string(element: &AXUIElement, name: &'static str) -> Result<Option<String>> {
    Ok(attribute(element, name)?
        .and_then(|v| v.downcast::<CFString>().ok())
        .map(|s| s.to_string()))
}

pub fn focused_window(app: &AXUIElement) -> Result<Option<CFRetained<AXUIElement>>> {
    element(app, "AXFocusedWindow")
}

pub fn title(window: &AXUIElement) -> Result<Option<String>> {
    Ok(string(window, "AXTitle")?.filter(|t| !t.is_empty()))
}

/// AXDocument is a file URL string on document-based apps' windows.
pub fn document_path(window: &AXUIElement) -> Result<Option<String>> {
    let Some(raw) = string(window, "AXDocument")? else {
        return Ok(None);
    };
    let Some(url) = CFURL::from_string(None, &CFString::from_str(&raw), None) else {
        return Ok(None);
    };
    if url.scheme().map(|s| s.to_string()).as_deref() != Some("file") {
        return Ok(None);
    }
    Ok(url.to_file_path().map(|p| p.to_string_lossy().into_owned()))
}

pub fn selected_text(root: &AXUIElement) -> Result<Option<String>> {
    let Some(focused) = element(root, "AXFocusedUIElement")? else {
        return Ok(None);
    };
    Ok(string(&focused, "AXSelectedText")?.filter(|t| !t.is_empty()))
}
