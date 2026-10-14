import AppKit
import ApplicationServices
import ScreenCaptureKit

/// On-demand capture of the user's current context. Call this *before* showing any
/// Tweakie UI so the frontmost app is still the one the user was looking at.
@MainActor
public enum ContextCapture {
    public static func capture() async -> ContextPacket {
        var packet = ContextPacket()
        let app = NSWorkspace.shared.frontmostApplication
        packet.appName = app?.localizedName
        packet.bundleID = app?.bundleIdentifier

        if !Permissions.accessibilityGranted {
            packet.captureIssues.append("Accessibility off")
        } else if let pid = app?.processIdentifier {
            let axApp = AXUIElementCreateApplication(pid)
            packet.windowTitle = AX.focusedWindowTitle(axApp)
            packet.documentPath = AX.focusedDocumentPath(axApp)
            packet.selectedText = AX.selectedText(axApp)
        }
        if let bundleID = packet.bundleID {
            packet.url = BrowserURL.current(bundleID: bundleID)
        }

        let mouse = NSEvent.mouseLocation
        let screen = NSScreen.screens.first { NSMouseInRect(mouse, $0.frame, false) } ?? NSScreen.main
        if let screen {
            let f = screen.frame
            packet.cursorInScreenshot = CGPoint(
                x: (mouse.x - f.minX) / f.width,
                y: 1 - (mouse.y - f.minY) / f.height
            )
            if !Permissions.screenRecordingGranted {
                packet.captureIssues.append("Screen Recording off")
            } else {
                do {
                    packet.screenshotJPEG = try await Screenshot.jpeg(of: screen)
                    if packet.screenshotJPEG == nil { packet.captureIssues.append("no display found") }
                } catch {
                    packet.captureIssues.append("screenshot failed: \(error.localizedDescription)")
                }
            }
        }
        return packet
    }
}

enum AX {
    static func attribute(_ element: AXUIElement, _ name: String) -> CFTypeRef? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(element, name as CFString, &value) == .success else { return nil }
        return value
    }

    static func element(_ element: AXUIElement, _ name: String) -> AXUIElement? {
        guard let value = attribute(element, name),
              CFGetTypeID(value) == AXUIElementGetTypeID() else { return nil }
        return (value as! AXUIElement)
    }

    static func focusedWindowTitle(_ app: AXUIElement) -> String? {
        guard let window = element(app, kAXFocusedWindowAttribute) else { return nil }
        return attribute(window, kAXTitleAttribute) as? String
    }

    /// AXDocument is a file URL string on document-based apps' windows.
    static func focusedDocumentPath(_ app: AXUIElement) -> String? {
        guard let window = element(app, kAXFocusedWindowAttribute),
              let raw = attribute(window, kAXDocumentAttribute) as? String,
              let url = URL(string: raw), url.isFileURL else { return nil }
        return url.path
    }

    static func selectedText(_ app: AXUIElement) -> String? {
        guard let focused = element(app, kAXFocusedUIElementAttribute) else { return nil }
        return attribute(focused, kAXSelectedTextAttribute) as? String
    }
}

enum BrowserURL {
    /// Bundle IDs of Chromium-family browsers that share Chrome's AppleScript dictionary.
    static let chromiumFamily: Set<String> = [
        "com.google.Chrome", "com.google.Chrome.canary", "com.brave.Browser",
        "com.microsoft.edgemac", "company.thebrowser.Browser", "com.vivaldi.Vivaldi",
    ]

    static func script(for bundleID: String) -> String? {
        if bundleID == "com.apple.Safari" {
            return "tell application id \"com.apple.Safari\" to return URL of front document"
        }
        if chromiumFamily.contains(bundleID) {
            return "tell application id \"\(bundleID)\" to return URL of active tab of front window"
        }
        return nil
    }

    /// Requires Automation permission for the browser (macOS prompts on first use).
    static func current(bundleID: String) -> String? {
        guard let source = script(for: bundleID) else { return nil }
        var error: NSDictionary?
        let result = NSAppleScript(source: source)?.executeAndReturnError(&error)
        return error == nil ? result?.stringValue : nil
    }
}

enum Screenshot {
    /// Long edge in pixels; large enough for detail, small enough to keep vision cost sane.
    static let maxDimension = 1568

    @MainActor
    static func jpeg(of screen: NSScreen) async throws -> Data? {
        let content = try await SCShareableContent.excludingDesktopWindows(false, onScreenWindowsOnly: true)
        let displayID = screen.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? CGDirectDisplayID
        guard let display = content.displays.first(where: { $0.displayID == displayID }) ?? content.displays.first
        else { return nil }

        // Never capture Tweakie's own windows.
        let ownPID = ProcessInfo.processInfo.processIdentifier
        let ownWindows = content.windows.filter { $0.owningApplication?.processID == ownPID }
        let filter = SCContentFilter(display: display, excludingWindows: ownWindows)

        let config = SCStreamConfiguration()
        let scale = screen.backingScaleFactor
        let pixelW = Double(display.width) * scale, pixelH = Double(display.height) * scale
        let fit = min(1.0, Double(maxDimension) / max(pixelW, pixelH))
        config.width = Int(pixelW * fit)
        config.height = Int(pixelH * fit)
        config.showsCursor = true

        let image = try await SCScreenshotManager.captureImage(contentFilter: filter, configuration: config)
        return NSBitmapImageRep(cgImage: image)
            .representation(using: .jpeg, properties: [.compressionFactor: 0.8])
    }
}
