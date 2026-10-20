import Foundation

/// A connected agent that can answer a question given Tweakie's context.
/// Tweakie owns context; providers own the thinking.
public protocol AgentProvider: Sendable {
    var displayName: String { get }
    /// Streams the answer as text chunks, interleaved with progress statuses.
    /// `history` holds the earlier turns of the same conversation, oldest first.
    func ask(question: String, context: ContextPacket, history: [ConversationTurn]) -> AsyncThrowingStream<AgentOutput, Error>
}

public extension AgentProvider {
    /// A standalone question with no earlier turns.
    func ask(question: String, context: ContextPacket) -> AsyncThrowingStream<AgentOutput, Error> {
        ask(question: question, context: context, history: [])
    }
}

public enum AgentOutput: Equatable, Sendable {
    /// A chunk of the answer.
    case text(String)
    /// What the agent is doing right now, e.g. "Searching the web…".
    case status(String)
}

public enum AgentError: LocalizedError, Equatable {
    case notConfigured
    case http(status: Int, message: String)
    case api(message: String)
    case refusal

    public var errorDescription: String? {
        switch self {
        case .notConfigured: "No agent connected. Open Tweakie › Settings to add one."
        case let .http(status, message): "Agent request failed (\(status)): \(message)"
        case let .api(message): "Agent error: \(message)"
        case .refusal: "The agent declined to answer this request."
        }
    }
}

/// Shared instructions for any provider.
public enum TweakiePrompt {
    public static func system(webAccess: Bool) -> String {
        webAccess ? base + "\n\n" + web : base
    }

    static let web = """
    You can search the web and fetch pages. When the screen alone isn't enough, look it up \
    before saying you can't tell: for example, open the URL in the context to read the full \
    page, or search for what you see.
    """

    static let base = """
    You are Tweakie, a helper the user summoned from anywhere on their Mac, like a \
    knowledgeable friend sitting next to them. Each request includes a screenshot of the \
    display the user is on (when available) and structured context: the frontmost app, \
    window title, browser URL, selected text, and where the cursor is. The cursor usually \
    marks what the user is pointing at.

    Answer the question directly and concisely, grounded in what is on screen. Use short \
    Markdown when it helps. If the answer needs information that is not visible, say what \
    you would need instead of guessing.

    A request can be a follow-up in an ongoing conversation. Earlier turns come with the \
    context captured when they were asked (without their screenshots); answer the latest \
    question, using the earlier turns where they help.
    """

    public static func userText(question: String, context: ContextPacket) -> String {
        userText(question: question, contextDescription: context.describe())
    }

    static func userText(question: String, contextDescription: String) -> String {
        "<context>\n\(contextDescription)\n</context>\n\n\(question)"
    }

    /// Earlier turns as one text block, for providers that take a single user message.
    public static func historyText(_ history: [ConversationTurn]) -> String? {
        guard !history.isEmpty else { return nil }
        let turns = history.map { turn in
            "<turn>\n<user>\n\(userText(question: turn.question, contextDescription: turn.contextDescription))\n</user>\n"
                + "<assistant>\n\(turn.answer)\n</assistant>\n</turn>"
        }
        return "<conversation_history>\n" + turns.joined(separator: "\n") + "\n</conversation_history>"
    }
}
