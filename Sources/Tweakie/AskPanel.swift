import AppKit
import SwiftUI
import TweakieCore

/// Spotlight-style floating panel. Non-activating, so the app the user was in stays frontmost.
final class AskPanel: NSPanel {
    let model = AskModel()

    init() {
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
    /// Clicking anywhere outside the panel dismisses it, like Spotlight.
    override func resignKey() {
        super.resignKey()
        dismiss()
    }

    func dismiss() {
        model.cancel()
        orderOut(nil)
    }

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
    @Published var answer = ""
    @Published var phase: Phase = .idle
    @Published var status: String?
    @Published private(set) var contextSummary = ""

    private var context = ContextPacket()
    private var provider: AgentProvider?
    private var task: Task<Void, Never>?

    func reset(context: ContextPacket, provider: AgentProvider?) {
        task?.cancel()
        self.context = context
        self.provider = provider
        contextSummary = context.chipSummary
        question = ""
        answer = ""
        status = nil
        phase = .idle
    }

    func cancel() {
        task?.cancel()
        task = nil
    }

    func submit() {
        let q = question.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !q.isEmpty else { return }
        guard let provider else {
            phase = .failed(AgentError.notConfigured.localizedDescription)
            return
        }
        answer = ""
        phase = .thinking
        let context = context
        task?.cancel()
        task = Task {
            do {
                for try await output in provider.ask(question: q, context: context) {
                    switch output {
                    case let .text(chunk):
                        phase = .answering
                        status = nil
                        answer += chunk
                    case let .status(text):
                        status = text
                    }
                }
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
                TextField("Ask about what's on your screen…", text: $model.question)
                    .textFieldStyle(.plain)
                    .font(.system(size: 16))
                    .focused($focused)
                    .onSubmit { model.submit() }
            }
            Text(model.contextSummary)
                .font(.caption)
                .foregroundStyle(.secondary)

            switch model.phase {
            case .idle:
                EmptyView()
            case .thinking:
                HStack(spacing: 6) {
                    ProgressView().controlSize(.small)
                    Text(model.status ?? "Thinking…").foregroundStyle(.secondary)
                }
            case .answering, .done:
                ScrollView {
                    Text(markdown(model.answer))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                .frame(minHeight: 60, maxHeight: 360)
                if let status = model.status {
                    HStack(spacing: 6) {
                        ProgressView().controlSize(.small)
                        Text(status).foregroundStyle(.secondary)
                    }
                }
            case let .failed(message):
                Text(message).foregroundStyle(.red)
            }
        }
        .padding(14)
        .frame(width: 460)
        .fixedSize(horizontal: false, vertical: true)
        .onAppear { focused = true }
        .onExitCommand(perform: close) // Esc, even while the text field has focus
    }

    private func markdown(_ text: String) -> AttributedString {
        let options = AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        return (try? AttributedString(markdown: text, options: options)) ?? AttributedString(text)
    }
}
