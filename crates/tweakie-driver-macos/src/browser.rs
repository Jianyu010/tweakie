//! Active-tab URL of a supported browser via AppleScript. Port of `BrowserURL` in
//! `Sources/TweakieCore/Context/ContextCapture.swift`. Needs Automation permission for the
//! browser; macOS prompts on first use.

use std::sync::Mutex;

use objc2::AnyThread;
use objc2::rc::autoreleasepool;
use objc2_foundation::{NSAppleScript, NSAppleScriptErrorNumber, NSNumber, NSString};
use tweakie_driver::{DriverError, Permission, Result};

/// Bundle IDs of Chromium-family browsers that share Chrome's AppleScript dictionary.
const CHROMIUM_FAMILY: &[&str] = &[
    "com.google.Chrome",
    "com.google.Chrome.canary",
    "com.brave.Browser",
    "com.microsoft.edgemac",
    "company.thebrowser.Browser",
    "com.vivaldi.Vivaldi",
];

/// NSAppleScript is not documented as thread-safe; run one script at a time.
static SCRIPT_LOCK: Mutex<()> = Mutex::new(());

pub fn script_for(bundle_id: &str) -> Option<String> {
    if bundle_id == "com.apple.Safari" {
        return Some(
            r#"tell application id "com.apple.Safari" to return URL of front document"#.into(),
        );
    }
    CHROMIUM_FAMILY.contains(&bundle_id).then(|| {
        format!(r#"tell application id "{bundle_id}" to return URL of active tab of front window"#)
    })
}

pub fn current(bundle_id: &str) -> Result<Option<String>> {
    let Some(source) = script_for(bundle_id) else {
        return Ok(None);
    };
    let _guard = SCRIPT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    autoreleasepool(|_| {
        let script =
            NSAppleScript::initWithSource(NSAppleScript::alloc(), &NSString::from_str(&source))
                .ok_or_else(|| os("could not compile the script"))?;
        let mut error = None;
        // SAFETY: `error` receives an NSDictionary<NSString, id> as declared.
        let result = unsafe { script.executeAndReturnError(Some(&mut error)) };
        if let Some(error) = error {
            let code = error
                .objectForKey(unsafe { NSAppleScriptErrorNumber })
                .and_then(|n| n.downcast::<NSNumber>().ok())
                .map(|n| n.intValue());
            return match code {
                // errAEEventNotPermitted, errAEEventWouldRequireUserConsent.
                Some(-1743 | -1744) => Err(DriverError::PermissionDenied(Permission::Automation)),
                // Not running, no window or tab, no such object: nothing to read.
                Some(-600 | -1728 | -1719 | -1700) => Ok(None),
                Some(code) => Err(os(&format!("AppleScript error {code}"))),
                None => Err(os("AppleScript failed")),
            };
        }
        Ok(result
            .stringValue()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty()))
    })
}

fn os(message: &str) -> DriverError {
    DriverError::Os {
        operation: "browser_url",
        message: message.into(),
    }
}
