import Foundation
import Testing
@testable import TweakieCore

@Suite struct ContextPacketTests {
    @Test func describeIncludesPresentFieldsOnly() {
        let packet = ContextPacket(
            appName: "Safari",
            bundleID: "com.apple.Safari",
            url: "https://www.youtube.com/watch?v=abc",
            cursorInScreenshot: CGPoint(x: 0.25, y: 0.5)
        )
        let text = packet.describe()
        #expect(text.contains("app: Safari (com.apple.Safari)"))
        #expect(text.contains("url: https://www.youtube.com/watch?v=abc"))
        #expect(text.contains("cursor: 25% from left, 50% from top"))
        #expect(text.contains("screenshot: unavailable"))
        #expect(!text.contains("window_title"))
        #expect(!text.contains("selected_text"))
    }

    @Test func chipSummaryUsesHost() {
        let packet = ContextPacket(appName: "Safari", url: "https://www.youtube.com/watch?v=abc", screenshotJPEG: Data([1]))
        #expect(packet.chipSummary == "Safari · www.youtube.com · screenshot")
    }
}

@Suite struct SSETests {
    @Test func textDelta() {
        let line = #"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}"#
        #expect(SSE.parse(line: line) == .text("Hello"))
    }

    @Test func thinkingDeltaIsIgnored() {
        let line = #"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":""}}"#
        #expect(SSE.parse(line: line) == .other)
    }

    @Test func stopReason() {
        let line = #"data: {"type":"message_delta","delta":{"stop_reason":"refusal"},"usage":{"output_tokens":1}}"#
        #expect(SSE.parse(line: line) == .stop(reason: "refusal"))
    }

    @Test func errorEvent() {
        let line = #"data: {"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#
        #expect(SSE.parse(line: line) == .error("Overloaded"))
    }

    @Test func nonDataLinesIgnored() {
        #expect(SSE.parse(line: "event: message_start") == nil)
        #expect(SSE.parse(line: "") == nil)
    }
}

@Suite struct AnthropicRequestTests {
    @Test func requestShape() throws {
        let provider = AnthropicProvider(apiKey: "test-key")
        let packet = ContextPacket(appName: "Preview", screenshotJPEG: Data([0xFF, 0xD8]))
        let request = try provider.makeRequest(question: "Where is this?", context: packet)

        #expect(request.value(forHTTPHeaderField: "x-api-key") == "test-key")
        #expect(request.value(forHTTPHeaderField: "anthropic-version") == "2023-06-01")

        let body = try #require(JSONSerialization.jsonObject(with: request.httpBody ?? Data()) as? [String: Any])
        #expect(body["model"] as? String == "claude-opus-5-5")
        #expect(body["stream"] as? Bool == true)
        #expect(body["thinking"] == nil)

        let messages = try #require(body["messages"] as? [[String: Any]])
        let content = try #require(messages.first?["content"] as? [[String: Any]])
        #expect(content.first?["type"] as? String == "image")
        let text = try #require(content.last?["text"] as? String)
        #expect(text.hasSuffix("Where is this?"))
        #expect(text.contains("app: Preview"))
    }
}

@Suite struct ClaudeCodeTests {
    @Test func streamTextDelta() {
        let line = #"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}}"#
        #expect(ClaudeCodeStream.parse(line: line) == .text("Hi"))
    }

    @Test func toolUseStart() {
        let line = #"{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t1","name":"WebSearch","input":{}}}}"#
        #expect(ClaudeCodeStream.parse(line: line) == .toolUse(name: "WebSearch"))
        #expect(ClaudeCodeStream.status(forTool: "WebSearch") == "Searching the web…")
    }

    @Test func messageStart() {
        let line = #"{"type":"stream_event","event":{"type":"message_start","message":{"id":"m"}}}"#
        #expect(ClaudeCodeStream.parse(line: line) == .messageStart)
    }

    @Test func resultError() {
        let line = #"{"type":"result","subtype":"success","is_error":true,"result":"Failed to authenticate"}"#
        #expect(ClaudeCodeStream.parse(line: line) == .result("Failed to authenticate", isError: true))
    }

    @Test func inputLineCarriesImageAndQuestion() throws {
        let packet = ContextPacket(appName: "Preview", screenshotJPEG: Data([0xFF, 0xD8]))
        let data = try ClaudeCodeProvider.inputLine(question: "What is this?", context: packet)
        #expect(data.last == 0x0A)
        let json = try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
        #expect(json["type"] as? String == "user")
        let message = try #require(json["message"] as? [String: Any])
        let content = try #require(message["content"] as? [[String: Any]])
        #expect(content.map { $0["type"] as? String } == ["image", "text"])
    }

    @Test func argumentsAllowOnlyWebToolsAndNoUserSettings() {
        let args = ClaudeCodeProvider.arguments()
        #expect(args.contains("-p"))
        #expect(args[args.firstIndex(of: "--tools")! + 1] == "WebSearch,WebFetch")
        #expect(args[args.firstIndex(of: "--allowedTools")! + 1] == "WebSearch,WebFetch")
        #expect(args[args.firstIndex(of: "--setting-sources")! + 1] == "")
    }
}

@Suite struct ProxyTests {
    let system: [String: Any] = [
        kCFNetworkProxiesHTTPSEnable as String: 1,
        kCFNetworkProxiesHTTPSProxy as String: "127.0.0.1",
        kCFNetworkProxiesHTTPSPort as String: 7897,
    ]

    @Test func usesSystemProxyWhenEnvHasNone() {
        let env = ClaudeCodeProvider.environment(base: ["HOME": "/tmp"], systemProxy: system)
        #expect(env["HTTPS_PROXY"] == "http://127.0.0.1:7897")
        #expect(env["HOME"] == "/tmp")
    }

    @Test func keepsExplicitEnvProxy() {
        let env = ClaudeCodeProvider.environment(base: ["HTTPS_PROXY": "http://proxy:1"], systemProxy: system)
        #expect(env["HTTPS_PROXY"] == "http://proxy:1")
    }

    @Test func noProxyWhenSystemDisabled() {
        let env = ClaudeCodeProvider.environment(base: [:], systemProxy: [:])
        #expect(env["HTTPS_PROXY"] == nil)
    }
}

/// Live end-to-end call through the local Claude Code CLI. Opt in with TWEAKIE_LIVE=1.
@Suite(.enabled(if: ProcessInfo.processInfo.environment["TWEAKIE_LIVE"] == "1"))
struct ClaudeCodeLiveTests {
    @Test func answersWithScreenshotContext() async throws {
        let url = try #require(ClaudeCodeProvider.locate())
        let packet = ContextPacket(appName: "Preview", windowTitle: "paper.pdf")
        var answer = ""
        for try await output in ClaudeCodeProvider(executable: url)
            .ask(question: "Reply with exactly: pong", context: packet) {
            if case let .text(chunk) = output { answer += chunk }
        }
        #expect(answer.lowercased().contains("pong"))
    }

    @Test func usesWebFetchForURLInContext() async throws {
        let url = try #require(ClaudeCodeProvider.locate())
        let packet = ContextPacket(appName: "Safari", url: "https://example.com")
        var statuses: [String] = []
        var answer = ""
        for try await output in ClaudeCodeProvider(executable: url)
            .ask(question: "Open the page in my context and tell me its exact heading.", context: packet) {
            switch output {
            case let .text(chunk): answer += chunk
            case let .status(text): statuses.append(text)
            }
        }
        #expect(statuses.contains("Reading a web page…"))
        #expect(answer.contains("Example Domain"))
    }
}

@Suite struct CaptureIssueTests {
    @Test func chipShowsWhyContextIsMissing() {
        var packet = ContextPacket(appName: "Claude")
        packet.captureIssues = ["Accessibility off", "Screen Recording off"]
        #expect(packet.chipSummary == "Claude · no screenshot (Accessibility off; Screen Recording off)")
    }
}
