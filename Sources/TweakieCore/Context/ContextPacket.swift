import Foundation

/// Everything Tweakie knows about "what the user is looking at" at the moment they asked.
public struct ContextPacket: Sendable {
    public var capturedAt: Date
    public var appName: String?
    public var bundleID: String?
    public var windowTitle: String?
    /// File backing the focused window (Preview, TextEdit, Pages, Xcode, …) via AXDocument.
    public var documentPath: String?
    /// Current page URL when the frontmost app is a known browser.
    public var url: String?
    public var selectedText: String?
    /// Cursor position as fractions (0...1) of the screenshot, origin top-left.
    public var cursorInScreenshot: CGPoint?
    public var screenshotJPEG: Data?
    /// Why parts of the context are missing (permissions off, capture errors). Shown to the user.
    public var captureIssues: [String] = []

    public init(
        capturedAt: Date = Date(),
        appName: String? = nil,
        bundleID: String? = nil,
        windowTitle: String? = nil,
        documentPath: String? = nil,
        url: String? = nil,
        selectedText: String? = nil,
        cursorInScreenshot: CGPoint? = nil,
        screenshotJPEG: Data? = nil
    ) {
        self.capturedAt = capturedAt
        self.appName = appName
        self.bundleID = bundleID
        self.windowTitle = windowTitle
        self.documentPath = documentPath
        self.url = url
        self.selectedText = selectedText
        self.cursorInScreenshot = cursorInScreenshot
        self.screenshotJPEG = screenshotJPEG
    }

    static let maxSelectedTextLength = 8_000

    /// Structured, model-readable description of the non-image context.
    public func describe() -> String {
        var lines: [String] = []
        lines.append("captured_at: \(ISO8601DateFormatter().string(from: capturedAt))")
        if let appName {
            lines.append("app: \(appName)" + (bundleID.map { " (\($0))" } ?? ""))
        }
        if let windowTitle, !windowTitle.isEmpty {
            lines.append("window_title: \(windowTitle)")
        }
        if let documentPath {
            lines.append("document: \(documentPath)")
        }
        if let url {
            lines.append("url: \(url)")
        }
        if let cursor = cursorInScreenshot {
            lines.append(String(
                format: "cursor: %.0f%% from left, %.0f%% from top of the screenshot",
                cursor.x * 100, cursor.y * 100
            ))
        }
        if let selectedText, !selectedText.isEmpty {
            let clipped = String(selectedText.prefix(Self.maxSelectedTextLength))
            lines.append("selected_text: |\n" + clipped)
        }
        lines.append("screenshot: \(screenshotJPEG == nil ? "unavailable" : "attached")")
        return lines.joined(separator: "\n")
    }

    /// Short human-readable summary for the ask panel's context chip.
    public var chipSummary: String {
        var parts: [String] = []
        if let appName { parts.append(appName) }
        if let documentPath { parts.append((documentPath as NSString).lastPathComponent) }
        if let url, let host = URL(string: url)?.host { parts.append(host) }
        if let selectedText, !selectedText.isEmpty { parts.append("selection") }
        parts.append(screenshotJPEG == nil ? "no screenshot" : "screenshot")
        var summary = parts.joined(separator: " · ")
        if !captureIssues.isEmpty { summary += " (" + captureIssues.joined(separator: "; ") + ")" }
        return summary
    }
}
