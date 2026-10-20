import AppKit
import SwiftUI
import TweakieCore

final class AppDelegate: NSObject, NSApplicationDelegate {
    private var statusItem: NSStatusItem!
    private var askMenuItem: NSMenuItem!
    private var hotKey: HotKey?
    private let askPanel = AskPanel()
    private var settingsWindow: NSWindow?
    private var provider: AgentProvider? = AgentChoice.current.makeProvider()

    func applicationDidFinishLaunching(_ notification: Notification) {
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.squareLength)
        statusItem.button?.image = NSImage(systemSymbolName: "sparkles", accessibilityDescription: "Tweakie")

        let menu = NSMenu()
        askMenuItem = menu.addItem(withTitle: "Ask Tweakie", action: #selector(ask), keyEquivalent: "")
        menu.addItem(withTitle: "Settings…", action: #selector(openSettings), keyEquivalent: ",")
        menu.addItem(.separator())
        menu.addItem(withTitle: "Quit Tweakie", action: #selector(NSApplication.terminate(_:)), keyEquivalent: "q")
        menu.items.forEach { if $0.action != #selector(NSApplication.terminate(_:)) { $0.target = self } }
        statusItem.menu = menu

        registerHotKey()

        // Step 1 of the experience: connect an agent.
        if provider == nil || !AgentChoice.isSaved { openSettings() }
    }

    /// Launching Tweakie again while it runs opens Settings, so it's reachable even when
    /// the menu bar icon is hidden (e.g. behind the notch).
    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        openSettings()
        return false
    }

    /// (Re-)registers the chosen shortcut. Returns false if another app owns it.
    @discardableResult
    private func registerHotKey() -> Bool {
        hotKey = nil
        let preset = HotKeyPreset.current
        let key = HotKey(preset) { [weak self] in self?.ask() }
        hotKey = key
        askMenuItem.title = key.isRegistered ? "Ask Tweakie  \(preset.title)" : "Ask Tweakie  (\(preset.title) unavailable)"
        return key.isRegistered
    }

    @objc private func ask() {
        // The hotkey toggles: pressing it again dismisses the panel. A panel that is still
        // answering, or that the user clicked away from, is brought back instead.
        if askPanel.isVisible {
            let busy = MainActor.assumeIsolated { askPanel.model.isBusy } // menu and hotkey run on main
            if askPanel.isKeyWindow && !busy {
                askPanel.dismiss()
            } else {
                askPanel.makeKeyAndOrderFront(nil)
            }
            return
        }
        Task { @MainActor in
            // Capture before any Tweakie UI appears, so we see what the user saw.
            let context = await ContextCapture.capture()
            askPanel.present(context: context, provider: provider)
        }
    }

    @objc private func openSettings() {
        if settingsWindow == nil {
            let view = SettingsView(
                onAgentChange: { [weak self] in self?.provider = AgentChoice.current.makeProvider() },
                onHotKeyChange: { [weak self] in self?.registerHotKey() ?? false }
            )
            let window = NSWindow(contentViewController: NSHostingController(rootView: view))
            window.title = "Tweakie Settings"
            window.styleMask = [.titled, .closable]
            window.isReleasedWhenClosed = false
            settingsWindow = window
        }
        NSApp.activate(ignoringOtherApps: true)
        settingsWindow?.center()
        settingsWindow?.makeKeyAndOrderFront(nil)
    }
}
