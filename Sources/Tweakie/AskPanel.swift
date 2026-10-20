import AppKit
import SwiftUI
import TweakieCore

/// Spotlight-style floating panel. Non-activating, so the app the user was in stays frontmost.
final class AskPanel: NSPanel {
    let model: AskModel

    init(model: AskModel = AskModel()) {
        self.model = model
        super.init(
            contentRect: NSRect(x: 0, y: 0, width: 460, height: 120),
            styleMask: [.nonactivatingPanel, .titled, .fullSizeContentView, .resizable],
            backing: .buffered,
            defer: true
        )
        titleVisibility = .hidden
        titlebarAppearsTransparent = true
        isMovableByWindowBackground = true
        level = .floating
        collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary]
        hidesOnDeactivate = false
        isReleasedWhenClosed = false
        contentView = NSHostingView(rootView: AskView(model: model, close: { [weak self] in self?.dismiss() }))
    }

    override var canBecomeKey: Bool { true }
    override func cancelOperation(_ sender: Any?) { dismiss() }
    /// Clicking anywhere outside the panel dismisses it, like Spotlight, unless an answer
    /// is still coming: then it stays on screen until the user closes it.
    override func resignKey() {
        super.resignKey()
        if !model.isBusy { dismiss() }
    }

    func dismiss() {
        model.cancel()
        orderOut(nil)
    }

    /// Opens a new conversation about the current screen.
    func present(context: ContextPacket, provider: AgentProvider?) {
        model.reset(context: context, provider: provider)
        positionNearCursor()
        makeKeyAndOrderFront(nil)
    }

    private func positionNearCursor() {
        let mouse = NSEvent.mouseLocation
        guard let screen = NSScreen.screens.first(where: { NSMouseInRect(mouse, $0.frame, false) }) else { return }
        let visible = screen.visibleFrame
        var origin = NSPoint(x: mouse.x + 16, y: mouse.y - frame.height - 16)
        origin.x = min(max(origin.x, visible.minX + 8), visible.maxX - frame.width - 8)
        origin.y = min(max(origin.y, visible.minY + 8), visible.maxY - frame.height - 8)
        setFrameOrigin(origin)
    }
}

@MainActor
final class AskModel: ObservableObject {
    enum Phase: Equatable { case idle, thinking, answering, done, failed(String) }

    @Published var question = ""
    /// The question being answered (or that failed), shown below the finished turns.
    @Published private(set) var pendingQuestion: String?
    @Published var answer = ""
    @Published var phase: Phase = .idle
    @Published var status: String?
    @Published var showingHistory = false
    @Published private(set) var conversation = Conversation()
    @Published private(set) var contextSummary = ""

    let store: ConversationStore
    private var context = ContextPacket()
    private var provider: AgentProvider?
    private var task: Task<Void, Never>?

    nonisolated init(store: ConversationStore = ConversationStore()) {
        self.store = store
    }

    var isBusy: Bool { phase == .thinking || phase == .answering }
    var pastConversations: [Conversation] { store.conversations }

    func reset(context: ContextPacket, provider: AgentProvider?) {
        self.context = context
        self.provider = provider
        contextSummary = context.chipSummary
        newConversation()
    }

    func newConversation() {
        cancel()
        conversation = Conversation()
        clearPending()
        showingHistory = false
    }

    /// Continues a past conversation: new questions are sent with its turns and the current screen.
    func resume(_ past: Conversation) {
        cancel()
        conversation = past
        clearPending()
        showingHistory = false
    }

    func clearHistory() {
        store.clear()
        objectWillChange.send()
    }

    func cancel() {
        task?.cancel()
        task = nil
        if isBusy { clearPending() }
    }

    private func clearPending() {
        question = ""
        pendingQuestion = nil
        answer = ""
        status = nil
        phase = .idle
    }

    func submit() {
        let q = question.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !q.isEmpty, !isBusy else { return }
        showingHistory = false
        pendingQuestion = q
        question = ""
        answer = ""
        status = nil
        guard let provider else {
            phase = .failed(AgentError.notConfigured.localizedDescription)
            return
        }
        phase = .thinking
        let context = context
        let history = conversation.turns
        task?.cancel()
        task = Task {
            do {
                for try await output in provider.ask(question: q, context: context, history: history) {
                    switch output {
                    case let .text(chunk):
                        phase = .answering
                        status = nil
                        answer += chunk
                    case let .status(text):
                        status = text
                    }
                }
                try Task.checkCancellation()
                conversation.turns.append(ConversationTurn(question: q, answer: answer, contextDescription: context.describe()))
                store.save(conversation)
                pendingQuestion = nil
                answer = ""
                status = nil
                phase = .done
            } catch is CancellationError {
            } catch {
                phase = .failed(error.localizedDescription)
            }
        }
    }
}

struct AskView: View {
    @ObservedObject var model: AskModel
    let close: () -> Void
    @FocusState private var focused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Image(systemName: "sparkles").foregroundStyle(.tint)
                TextField(
                    model.conversation.turns.isEmpty ? "Ask about what's on your screen…" : "Ask a follow-up…",
                    text: $model.question
                )
                .textFieldStyle(.plain)
                .font(.system(size: 16))
                .focused($focused)
                .onSubmit { model.submit() }
                iconButton("clock.arrow.circlepath", help: "History") { model.showingHistory.toggle() }
                iconButton("square.and.pencil", help: "New conversation") {
                    model.newConversation()
                    focused = true
                }
                .keyboardShortcut("n", modifiers: .command)
                iconButton("xmark", help: "Close (Esc)", action: close)
            }
            Text(model.contextSummary)
                .font(.caption)
                .foregroundStyle(.secondary)

            if model.showingHistory {
                HistoryList(model: model) { focused = true }
            } else {
                transcript
            }
        }
        .padding(14)
        .frame(width: 460)
        .fixedSize(horizontal: false, vertical: true)
        .onAppear { focused = true }
        .onExitCommand(perform: close) // Esc, even while the text field has focus
    }

    private var hasTranscript: Bool {
        !model.conversation.turns.isEmpty || model.pendingQuestion != nil || model.phase != .idle
    }

    @ViewBuilder private var transcript: some View {
        if hasTranscript {
            ScrollViewReader { proxy in
                ScrollView {
                    VStack(alignment: .leading, spacing: 12) {
                        ForEach(Array(model.conversation.turns.enumerated()), id: \.offset) { _, turn in
                            TurnView(question: turn.question, answer: turn.answer)
                        }
                        if let pending = model.pendingQuestion {
                            TurnView(question: pending, answer: model.answer)
                        }
                        progress
                        Color.clear.frame(height: 1).id("bottom")
                    }
                }
                .frame(minHeight: 60, maxHeight: 360)
                .onChange(of: model.answer) { proxy.scrollTo("bottom", anchor: .bottom) }
                .onChange(of: model.conversation.turns.count) { proxy.scrollTo("bottom", anchor: .bottom) }
                .onAppear { proxy.scrollTo("bottom", anchor: .bottom) }
            }
        }
    }

    @ViewBuilder private var progress: some View {
        switch model.phase {
        case .thinking:
            HStack(spacing: 6) {
                ProgressView().controlSize(.small)
                Text(model.status ?? "Thinking…").foregroundStyle(.secondary)
            }
        case .answering:
            if let status = model.status {
                HStack(spacing: 6) {
                    ProgressView().controlSize(.small)
                    Text(status).foregroundStyle(.secondary)
                }
            }
        case let .failed(message):
            Text(message).foregroundStyle(.red)
        case .idle, .done:
            EmptyView()
        }
    }

    private func iconButton(_ symbol: String, help: String, action: @escaping () -> Void) -> some View {
        Button(action: action) { Image(systemName: symbol) }
            .buttonStyle(.borderless)
            .foregroundStyle(.secondary)
            .help(help)
    }
}

private struct TurnView: View {
    let question: String
    let answer: String

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(question).font(.body.weight(.semibold))
            if !answer.isEmpty {
                Text(markdown(answer))
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
    }

    private func markdown(_ text: String) -> AttributedString {
        let options = AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        return (try? AttributedString(markdown: text, options: options)) ?? AttributedString(text)
    }
}

/// Past conversations; picking one continues it.
private struct HistoryList: View {
    @ObservedObject var model: AskModel
    let picked: () -> Void

    var body: some View {
        if model.pastConversations.isEmpty {
            Text("No past conversations yet.").foregroundStyle(.secondary)
        } else {
            ScrollView {
                VStack(alignment: .leading, spacing: 2) {
                    ForEach(model.pastConversations) { past in
                        Button {
                            model.resume(past)
                            picked()
                        } label: {
                            HStack {
                                Text(past.title).lineLimit(1)
                                Spacer()
                                Text(subtitle(past)).font(.caption).foregroundStyle(.secondary)
                            }
                            .contentShape(Rectangle())
                            .padding(.vertical, 4)
                        }
                        .buttonStyle(.plain)
                    }
                }
            }
            .frame(maxHeight: 280)
            Button("Clear history", role: .destructive) { model.clearHistory() }
                .buttonStyle(.borderless)
                .font(.caption)
        }
    }

    private func subtitle(_ past: Conversation) -> String {
        let when = past.updatedAt.map { $0.formatted(.relative(presentation: .named)) } ?? ""
        let count = past.turns.count == 1 ? "1 turn" : "\(past.turns.count) turns"
        return "\(count) · \(when)"
    }
}
