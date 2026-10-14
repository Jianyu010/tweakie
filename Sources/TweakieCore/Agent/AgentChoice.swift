import Foundation

/// Which agent the user connected. Persisted in UserDefaults.
public enum AgentChoice: String, CaseIterable, Identifiable, Sendable {
    case claudeCode = "claude-code"
    case anthropicAPI = "anthropic-api"

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .claudeCode: "Claude subscription (via Claude Code)"
        case .anthropicAPI: "Anthropic API key"
        }
    }

    static let defaultsKey = "agentChoice"

    /// False until the user has picked an agent in Settings (first launch).
    public static var isSaved: Bool { UserDefaults.standard.string(forKey: defaultsKey) != nil }

    /// Saved choice, or Claude Code when it's installed.
    public static var current: AgentChoice {
        get {
            if let raw = UserDefaults.standard.string(forKey: defaultsKey), let choice = AgentChoice(rawValue: raw) {
                return choice
            }
            return ClaudeCodeProvider.locate() != nil ? .claudeCode : .anthropicAPI
        }
        set { UserDefaults.standard.set(newValue.rawValue, forKey: defaultsKey) }
    }

    /// A ready provider for this choice, or nil if it isn't configured.
    public func makeProvider() -> AgentProvider? {
        switch self {
        case .claudeCode: ClaudeCodeProvider.locate().map(ClaudeCodeProvider.init(executable:))
        case .anthropicAPI: AnthropicProvider.fromStoredCredentials()
        }
    }
}
