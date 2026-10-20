import Foundation

/// One finished question → answer exchange.
public struct ConversationTurn: Codable, Equatable, Sendable {
    public var question: String
    public var answer: String
    /// `ContextPacket.describe()` at ask time. Screenshots are not kept in history.
    public var contextDescription: String
    public var askedAt: Date

    public init(question: String, answer: String, contextDescription: String, askedAt: Date = Date()) {
        self.question = question
        self.answer = answer
        self.contextDescription = contextDescription
        self.askedAt = askedAt
    }
}

/// A same-session conversation: follow-ups are sent with the earlier turns.
public struct Conversation: Codable, Equatable, Identifiable, Sendable {
    public let id: UUID
    public var turns: [ConversationTurn]

    public init(id: UUID = UUID(), turns: [ConversationTurn] = []) {
        self.id = id
        self.turns = turns
    }

    public var title: String { turns.first?.question ?? "New conversation" }
    public var updatedAt: Date? { turns.last?.askedAt }
}

/// Past conversations, newest first, saved as JSON in Application Support.
public final class ConversationStore: @unchecked Sendable {
    public static let maxConversations = 100

    public let fileURL: URL
    public private(set) var conversations: [Conversation] = []

    public init(fileURL: URL = ConversationStore.defaultFileURL) {
        self.fileURL = fileURL
        if let data = try? Data(contentsOf: fileURL),
           let saved = try? Self.decoder.decode([Conversation].self, from: data) {
            conversations = saved
        }
    }

    public static var defaultFileURL: URL {
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask)[0]
        return base.appendingPathComponent("Tweakie", isDirectory: true).appendingPathComponent("history.json")
    }

    /// Inserts or replaces the conversation and moves it to the top. Empty ones are not kept.
    public func save(_ conversation: Conversation) {
        conversations.removeAll { $0.id == conversation.id }
        guard !conversation.turns.isEmpty else { return }
        conversations.insert(conversation, at: 0)
        conversations = Array(conversations.prefix(Self.maxConversations))
        write()
    }

    public func clear() {
        conversations = []
        write()
    }

    private func write() {
        do {
            try FileManager.default.createDirectory(at: fileURL.deletingLastPathComponent(), withIntermediateDirectories: true)
            try Self.encoder.encode(conversations).write(to: fileURL, options: .atomic)
        } catch {
            NSLog("Tweakie: could not save history: \(error)")
        }
    }

    private static let encoder: JSONEncoder = {
        let e = JSONEncoder()
        e.dateEncodingStrategy = .iso8601
        return e
    }()

    private static let decoder: JSONDecoder = {
        let d = JSONDecoder()
        d.dateDecodingStrategy = .iso8601
        return d
    }()
}
