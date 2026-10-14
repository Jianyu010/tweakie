import ApplicationServices
import CoreGraphics

/// macOS privacy permissions Tweakie relies on. All are optional: capture degrades
/// gracefully (e.g. no screenshot) when one is missing.
public enum Permissions {
    /// Window titles and selected text (System Settings › Privacy › Accessibility).
    public static var accessibilityGranted: Bool { AXIsProcessTrusted() }

    /// Screenshots (System Settings › Privacy › Screen & System Audio Recording).
    public static var screenRecordingGranted: Bool { CGPreflightScreenCaptureAccess() }

    public static func requestAccessibility() {
        let key = kAXTrustedCheckOptionPrompt.takeUnretainedValue() as String
        _ = AXIsProcessTrustedWithOptions([key: true] as CFDictionary)
    }

    public static func requestScreenRecording() {
        _ = CGRequestScreenCaptureAccess()
    }
}
