import CFNetwork
import Foundation

/// Claude via the local Claude Code CLI in headless mode (`claude -p`), which uses the
/// user's Claude subscription login instead of an API key.
///
/// The screenshot goes in as an image block over `--input-format stream-json`, and all
/// tools are disabled, so this is a pure question → answer call.
public struct ClaudeCodeProvider: AgentProvider {
    public let executable: URL
    public var displayName: String { "Claude Code (subscription)" }

    public init(executable: URL) {
        self.executable = executable
    }

    /// GUI apps don't inherit the shell PATH, so look in the usual install locations.
    public static func locate() -> URL? {
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        let candidates = [
            "\(home)/.local/bin/claude",
            "\(home)/.claude/local/claude",
            "/opt/homebrew/bin/claude",
            "/usr/local/bin/claude",
        ]
        return candidates
            .map { URL(fileURLWithPath: $0) }
            .first { FileManager.default.isExecutableFile(atPath: $0.path) }
    }

    /// GUI apps don't inherit shell proxy variables, and the CLI doesn't read macOS
    /// system proxy settings, so pass the system HTTP(S) proxy through explicitly.
    static func environment(
        base: [String: String] = ProcessInfo.processInfo.environment,
        systemProxy: [String: Any]? = CFNetworkCopySystemProxySettings()?.takeRetainedValue() as? [String: Any]
    ) -> [String: String] {
        var env = base
        let hasProxy = ["HTTPS_PROXY", "https_proxy"].contains { env[$0]?.isEmpty == false }
        if !hasProxy, let proxy = systemProxy, let url = proxyURL(from: proxy) {
            env["HTTPS_PROXY"] = url
            env["HTTP_PROXY"] = env["HTTP_PROXY"] ?? url
            env["NO_PROXY"] = env["NO_PROXY"] ?? "localhost,127.0.0.1,::1,.local"
        }
        return env
    }

    static func proxyURL(from settings: [String: Any]) -> String? {
        let pairs = [
            (kCFNetworkProxiesHTTPSEnable, kCFNetworkProxiesHTTPSProxy, kCFNetworkProxiesHTTPSPort),
            (kCFNetworkProxiesHTTPEnable, kCFNetworkProxiesHTTPProxy, kCFNetworkProxiesHTTPPort),
        ]
        for (enable, host, port) in pairs {
            guard (settings[enable as String] as? Int) == 1,
                  let h = settings[host as String] as? String, !h.isEmpty,
                  let p = settings[port as String] as? Int else { continue }
            return "http://\(h):\(p)"
        }
        return nil
    }

    static let webTools = "WebSearch,WebFetch"

    static func arguments() -> [String] {
        [
            "-p",
            "--input-format", "stream-json",
            "--output-format", "stream-json",
            "--verbose",
            "--include-partial-messages",
            // Read-only web access; nothing that touches files or runs commands.
            "--tools", webTools,
            "--allowedTools", webTools,
            // Don't load the user's settings (hooks, plugins): Tweakie asks are standalone.
            "--setting-sources", "",
            "--no-session-persistence",
            "--system-prompt", TweakiePrompt.system(webAccess: true),
        ]
    }

    /// One stream-json user message carrying the screenshot, earlier turns and the question.
    /// Headless input takes user messages only, so earlier turns go in as a text block.
    static func inputLine(question: String, context: ContextPacket, history: [ConversationTurn] = []) throws -> Data {
        var content: [[String: Any]] = []
        if let jpeg = context.screenshotJPEG {
            content.append([
                "type": "image",
                "source": ["type": "base64", "media_type": "image/jpeg", "data": jpeg.base64EncodedString()],
            ])
        }
        if let past = TweakiePrompt.historyText(history) {
            content.append(["type": "text", "text": past])
        }
        content.append(["type": "text", "text": TweakiePrompt.userText(question: question, context: context)])
        let message: [String: Any] = ["type": "user", "message": ["role": "user", "content": content]]
        var data = try JSONSerialization.data(withJSONObject: message)
        data.append(0x0A)
        return data
    }

    public func ask(question: String, context: ContextPacket, history: [ConversationTurn]) -> AsyncThrowingStream<AgentOutput, Error> {
        AsyncThrowingStream { continuation in
            let process = Process()
            process.executableURL = executable
            process.arguments = Self.arguments()
            // Neutral working directory so no project CLAUDE.md is picked up.
            process.currentDirectoryURL = FileManager.default.temporaryDirectory
            process.environment = Self.environment()
            let stdin = Pipe(), stdout = Pipe(), stderr = Pipe()
            process.standardInput = stdin
            process.standardOutput = stdout
            process.standardError = stderr

            let task = Task {
                do {
                    try process.run()
                    try stdin.fileHandleForWriting.write(contentsOf: Self.inputLine(question: question, context: context, history: history))
                    try stdin.fileHandleForWriting.close()

                    var streamedText = false
                    var needsSeparator = false
                    for try await line in stdout.fileHandleForReading.bytes.lines {
                        switch ClaudeCodeStream.parse(line: line) {
                        case let .text(chunk):
                            if needsSeparator { continuation.yield(.text("\n\n")) }
                            needsSeparator = false
                            streamedText = true
                            continuation.yield(.text(chunk))
                        case let .toolUse(name):
                            continuation.yield(.status(ClaudeCodeStream.status(forTool: name)))
                        case .messageStart:
                            // A new turn after a tool call: keep its text apart from earlier text.
                            needsSeparator = streamedText
                        case let .result(text, isError):
                            if isError { throw AgentError.api(message: text) }
                            if !streamedText { continuation.yield(.text(text)) }
                        case .other, nil:
                            break
                        }
                    }
                    process.waitUntilExit()
                    if process.terminationStatus != 0, !streamedText {
                        let err = String(decoding: stderr.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
                        throw AgentError.api(message: err.isEmpty ? "claude exited with \(process.terminationStatus)" : err)
                    }
                    continuation.finish()
                } catch {
                    continuation.finish(throwing: error)
                }
            }
            continuation.onTermination = { _ in
                task.cancel()
                if process.isRunning { process.terminate() }
            }
        }
    }

    /// Whether the CLI has a usable login (`claude auth status`).
    public func isLoggedIn() async -> Bool {
        let executable = executable
        return await Task.detached {
            let process = Process()
            process.executableURL = executable
            process.arguments = ["auth", "status"]
            process.environment = Self.environment()
            let out = Pipe()
            process.standardOutput = out
            process.standardError = Pipe()
            guard (try? process.run()) != nil else { return false }
            let data = out.fileHandleForReading.readDataToEndOfFile()
            process.waitUntilExit()
            let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any]
            return json?["loggedIn"] as? Bool ?? false
        }.value
    }
}

/// Parses Claude Code's `--output-format stream-json` lines.
enum ClaudeCodeStream {
    enum Event: Equatable {
        case text(String)
        case toolUse(name: String)
        case messageStart
        case result(String, isError: Bool)
        case other
    }

    static func status(forTool name: String) -> String {
        switch name {
        case "WebSearch": "Searching the web…"
        case "WebFetch": "Reading a web page…"
        default: "Using \(name)…"
        }
    }

    private struct Line: Decodable {
        struct StreamEvent: Decodable {
            struct Delta: Decodable {
                let type: String?
                let text: String?
            }
            struct ContentBlock: Decodable {
                let type: String
                let name: String?
            }
            let type: String
            let delta: Delta?
            let content_block: ContentBlock?
        }
        let type: String
        let event: StreamEvent?
        let result: String?
        let is_error: Bool?
    }

    static func parse(line: String) -> Event? {
        guard let parsed = try? JSONDecoder().decode(Line.self, from: Data(line.utf8)) else { return nil }
        switch parsed.type {
        case "stream_event":
            if parsed.event?.type == "content_block_delta", parsed.event?.delta?.type == "text_delta",
               let text = parsed.event?.delta?.text {
                return .text(text)
            }
            if parsed.event?.type == "content_block_start", parsed.event?.content_block?.type == "tool_use",
               let name = parsed.event?.content_block?.name {
                return .toolUse(name: name)
            }
            if parsed.event?.type == "message_start" { return .messageStart }
            return .other
        case "result":
            return .result(parsed.result ?? "", isError: parsed.is_error ?? false)
        default:
            return .other
        }
    }
}
