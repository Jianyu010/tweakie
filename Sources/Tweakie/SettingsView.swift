import SwiftUI
import TweakieCore

/// "Connect your agent" + permission checklist. Shown on first launch when no agent is set.
struct SettingsView: View {
    @State private var choice = AgentChoice.current
    @State private var apiKey = Keychain.get(AnthropicProvider.keychainAccount) ?? ""
    @State private var saved = false
    @State private var claudeCodeStatus = "Checking…"
    @State private var accessibility = Permissions.accessibilityGranted
    @State private var screenRecording = Permissions.screenRecordingGranted
    @State private var hotKey = HotKeyPreset.current
    @State private var hotKeyAvailable = true
    let onAgentChange: () -> Void
    /// Re-registers the shortcut; returns false if another app already uses it.
    let onHotKeyChange: () -> Bool

    var body: some View {
        Form {
            Section("Agent") {
                Picker("Connect", selection: $choice) {
                    ForEach(AgentChoice.allCases) { Text($0.title).tag($0) }
                }
                .onChange(of: choice) { _, newValue in
                    AgentChoice.current = newValue
                    onAgentChange()
                }

                switch choice {
                case .claudeCode:
                    Text(claudeCodeStatus).foregroundStyle(.secondary)
                    Button("Re-check login") { Task { await checkClaudeCode() } }
                case .anthropicAPI:
                    SecureField("API key", text: $apiKey)
                    HStack {
                        Button("Save") {
                            Keychain.set(apiKey.trimmingCharacters(in: .whitespacesAndNewlines),
                                         for: AnthropicProvider.keychainAccount)
                            saved = true
                            onAgentChange()
                        }
                        .disabled(apiKey.isEmpty)
                        if saved { Text("Saved to Keychain").foregroundStyle(.secondary) }
                    }
                }
            }
            Section("Permissions") {
                permissionRow("Screen Recording — screenshots", granted: screenRecording) {
                    Permissions.requestScreenRecording()
                }
                permissionRow("Accessibility — window titles & selected text", granted: accessibility) {
                    Permissions.requestAccessibility()
                }
                Button("Re-check") {
                    accessibility = Permissions.accessibilityGranted
                    screenRecording = Permissions.screenRecordingGranted
                }
            }
            Section("Shortcut") {
                Picker("Ask Tweakie", selection: $hotKey) {
                    ForEach(HotKeyPreset.allCases) { Text($0.title).tag($0) }
                }
                .onChange(of: hotKey) { _, newValue in
                    HotKeyPreset.current = newValue
                    hotKeyAvailable = onHotKeyChange()
                }
                if !hotKeyAvailable {
                    Text("\(hotKey.title) is already used by another app. Pick a different one.")
                        .foregroundStyle(.orange)
                }
                Text("Press it again, press Esc, or click elsewhere to dismiss.").foregroundStyle(.secondary)
            }
        }
        .formStyle(.grouped)
        .frame(width: 460)
        .fixedSize()
        .task {
            AgentChoice.current = choice // persist the default on first open
            await checkClaudeCode()
        }
    }

    private func checkClaudeCode() async {
        guard let url = ClaudeCodeProvider.locate() else {
            claudeCodeStatus = "Claude Code CLI not found. Install it from claude.com/claude-code."
            return
        }
        claudeCodeStatus = await ClaudeCodeProvider(executable: url).isLoggedIn()
            ? "✓ Logged in (\(url.path))"
            : "Not logged in. Run `claude auth login` in Terminal, then re-check."
    }

    private func permissionRow(_ title: String, granted: Bool, request: @escaping () -> Void) -> some View {
        HStack {
            Image(systemName: granted ? "checkmark.circle.fill" : "exclamationmark.circle")
                .foregroundStyle(granted ? .green : .orange)
            Text(title)
            Spacer()
            if !granted { Button("Grant…", action: request) }
        }
    }
}
