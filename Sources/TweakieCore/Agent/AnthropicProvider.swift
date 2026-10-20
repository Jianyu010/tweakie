import Foundation

/// Claude via the Messages API over raw HTTP + SSE (there is no official Swift SDK).
public struct AnthropicProvider: AgentProvider {
    public static let keychainAccount = "anthropic-api-key"
    static let endpoint = URL(string: "https://api.anthropic.com/v1/messages")!

    public let apiKey: String
    public var model: String
    /// low | medium | high | xhigh | max. Thinking is always on for Opus 5.5; effort is the dial.
    public var effort: String
    public var maxTokens: Int

    public var displayName: String { "Claude (\(model))" }

    public init(apiKey: String, model: String = "claude-opus-5-5", effort: String = "medium", maxTokens: Int = 16_000) {
        self.apiKey = apiKey
        self.model = model
        self.effort = effort
        self.maxTokens = maxTokens
    }

    /// Keychain first, then `ANTHROPIC_API_KEY` for local development.
    public static func fromStoredCredentials() -> AnthropicProvider? {
        let key = Keychain.get(keychainAccount) ?? ProcessInfo.processInfo.environment["ANTHROPIC_API_KEY"]
        guard let key, !key.isEmpty else { return nil }
        return AnthropicProvider(apiKey: key)
    }

    public func makeRequest(question: String, context: ContextPacket, history: [ConversationTurn] = []) throws -> URLRequest {
        var content: [[String: Any]] = []
        if let jpeg = context.screenshotJPEG {
            content.append([
                "type": "image",
                "source": ["type": "base64", "media_type": "image/jpeg", "data": jpeg.base64EncodedString()],
            ])
        }
        content.append(["type": "text", "text": TweakiePrompt.userText(question: question, context: context)])

        let body: [String: Any] = [
            "model": model,
            "max_tokens": maxTokens,
            "stream": true,
            "system": TweakiePrompt.system(webAccess: false),
            "output_config": ["effort": effort],
            // On a safety-classifier refusal, let the API re-route to a suitable model.
            "fallbacks": "default",
            "messages": Self.messages(history: history) + [["role": "user", "content": content]],
        ]

        var request = URLRequest(url: Self.endpoint)
        request.httpMethod = "POST"
        request.setValue("application/json", forHTTPHeaderField: "content-type")
        request.setValue(apiKey, forHTTPHeaderField: "x-api-key")
        request.setValue("2023-06-01", forHTTPHeaderField: "anthropic-version")
        request.setValue("server-side-fallback-2026-07-01", forHTTPHeaderField: "anthropic-beta")
        request.httpBody = try JSONSerialization.data(withJSONObject: body)
        request.timeoutInterval = 600
        return request
    }

    /// Earlier turns as alternating text-only user/assistant messages.
    static func messages(history: [ConversationTurn]) -> [[String: Any]] {
        history.flatMap { turn -> [[String: Any]] in
            [
                ["role": "user", "content": TweakiePrompt.userText(question: turn.question, contextDescription: turn.contextDescription)],
                ["role": "assistant", "content": turn.answer],
            ]
        }
    }

    public func ask(question: String, context: ContextPacket, history: [ConversationTurn]) -> AsyncThrowingStream<AgentOutput, Error> {
        AsyncThrowingStream { continuation in
            let task = Task {
                do {
                    let request = try makeRequest(question: question, context: context, history: history)
                    let (bytes, response) = try await URLSession.shared.bytes(for: request)
                    let status = (response as? HTTPURLResponse)?.statusCode ?? 0
                    guard status == 200 else {
                        var raw = ""
                        for try await line in bytes.lines { raw += line }
                        throw AgentError.http(status: status, message: SSE.errorMessage(fromBody: raw) ?? raw)
                    }
                    for try await line in bytes.lines {
                        guard let event = SSE.parse(line: line) else { continue }
                        switch event {
                        case let .text(chunk): continuation.yield(.text(chunk))
                        case let .stop(reason) where reason == "refusal": throw AgentError.refusal
                        case let .error(message): throw AgentError.api(message: message)
                        case .stop, .other: break
                        }
                    }
                    continuation.finish()
                } catch {
                    continuation.finish(throwing: error)
                }
            }
            continuation.onTermination = { _ in task.cancel() }
        }
    }
}

/// Parses Messages API server-sent events. Each `data:` line carries a complete JSON
/// event, so lines are handled independently (blank separator lines are ignored).
enum SSE {
    enum Event: Equatable {
        case text(String)
        case stop(reason: String)
        case error(String)
        case other
    }

    private struct Payload: Decodable {
        struct Delta: Decodable {
            let type: String?
            let text: String?
            let stop_reason: String?
        }
        struct APIError: Decodable {
            let type: String?
            let message: String
        }
        let type: String
        let delta: Delta?
        let error: APIError?
    }

    static func parse(line: String) -> Event? {
        guard line.hasPrefix("data:") else { return nil }
        let json = line.dropFirst(5).trimmingCharacters(in: .whitespaces)
        guard let payload = try? JSONDecoder().decode(Payload.self, from: Data(json.utf8)) else { return nil }
        switch payload.type {
        case "content_block_delta":
            if payload.delta?.type == "text_delta", let text = payload.delta?.text { return .text(text) }
            return .other
        case "message_delta":
            if let reason = payload.delta?.stop_reason { return .stop(reason: reason) }
            return .other
        case "error":
            return .error(payload.error?.message ?? "unknown error")
        default:
            return .other
        }
    }

    /// Extracts `error.message` from a non-streaming JSON error body.
    static func errorMessage(fromBody body: String) -> String? {
        try? JSONDecoder().decode(Payload.self, from: Data(body.utf8)).error?.message
    }
}
