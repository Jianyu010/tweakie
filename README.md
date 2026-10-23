# Tweakie

Turn anything on your screen into context for your agent. See [docs/idea.md](docs/idea.md).

**Status:** v0 scaffold. A menu-bar app. Press **⌃⌥T** (configurable) anywhere and ask a
question. Tweakie captures what you were looking at and streams an answer from
Claude in a floating panel.

Follow-up questions in the open panel continue the same conversation. The panel
stays up while an answer is coming, even if you click elsewhere; Esc or ✕ closes it.
Past conversations are under the clock button (pick one to continue it) and are
saved, without screenshots, in `~/Library/Application Support/Tweakie/history.json`.

## Requirements

- macOS 14+
- Xcode (full Xcode, not just the Command Line Tools: SwiftUI macros need it)
- One of:
  - a Claude subscription, with the [Claude Code](https://claude.com/claude-code) CLI
    installed and logged in (`claude auth login`), or
  - an Anthropic API key (base URL and model can be overridden), or
  - any OpenAI-compatible endpoint (base URL and model; the key is optional for local
    gateways)

## Run

```bash
./scripts/bundle.sh && open build/Tweakie.app
```

On first launch the Settings window asks you to connect an agent (your Claude
subscription via Claude Code, or an API key stored in the Keychain) and lists the
permissions to grant:

| Permission | Used for | Without it |
|------------|----------|------------|
| Screen & System Audio Recording | Screenshot of the display you're on | Text-only context |
| Accessibility | Window title, selected text, open document path | App name only |
| Automation (per browser, prompted on first use) | Current page URL | No URL |

macOS ties permissions to the app's signature. To keep them across rebuilds, create
a self-signed code-signing certificate named `Tweakie Dev` (Keychain Access ›
Certificate Assistant › Create a Certificate…, Self Signed Root, Code Signing);
`bundle.sh` uses it automatically and falls back to ad-hoc signing otherwise.

## Develop

```bash
export DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer
swift build
swift test
TWEAKIE_LIVE=1 swift test --filter ClaudeCodeLiveTests   # real call via your Claude login
```

## Cross-platform core (Rust, in progress)

The Rust workspace at the repo root (`Cargo.toml`, `crates/`) is the start of the
cross-platform core (issue #11): one `OsDriver` trait with a macOS and a Windows
implementation, and shared logic above it. The macOS driver is ported from the Swift v0; the
Windows driver has secret storage, the global hotkey, the focused app, the cursor and UI
Automation context, with screenshots still to come.
The Swift app above stays until the Rust app has replaced it. Windows contributors: start with
[docs/windows-driver.md](docs/windows-driver.md).

Build and install the Rust app as `/Applications/Tweakie.app` (needs the Tauri CLI,
`cargo install tauri-cli --version "^2" --locked`; signs with the `Tweakie Dev` certificate
described above when it exists):

```bash
./scripts/bundle-app.sh --install
```

```bash
cargo test --workspace
cargo run -p tweakie-probe        # what the current OS driver captures
cargo run -p tweakie-app          # the Tauri tray app (crates/tweakie-app)
TWEAKIE_LIVE=1 cargo test -p tweakie-agent-bridge live   # real call via your Claude login
```

`tweakie-app` is the Tauri shell that will replace the Swift app: tray menu, global hotkey through
the driver, capture before the panel shows, a floating panel that streams answers and keeps
follow-ups in one conversation, and Settings. Settings chooses the agent and, for the API
choices, the base URL, model id and whether the model accepts screenshots. “Test connection”
probes the endpoint's models listing with the values currently in the form (and the entered or
saved key) without saving anything, so a wrong URL or key is visible before asking a question.
The model backends (Anthropic Messages API, any OpenAI-compatible chat-completions endpoint,
Claude Code headless) live in `tweakie-agent-bridge` and the conversation history in
`tweakie-store`; history is the same `history.json` the Swift app writes. While parts of capture
are still missing on Windows, the panel shows what could not be captured; the global hotkey and the
tray's "Ask Tweakie" item work on both platforms. API keys are stored through the driver's secret
storage (macOS Keychain, Windows Credential Manager); `ANTHROPIC_API_KEY`, Claude Code's
`ANTHROPIC_AUTH_TOKEN` and `OPENAI_API_KEY` are development fallbacks when nothing is saved.
Settings states whether a key is saved, comes from the environment, or is missing; a saved key
is never shown in the field again. In debug builds,
`TWEAKIE_SMOKE_QUESTION="..." cargo run -p tweakie-app` opens the panel, types the question and
logs the result.

## Issues and labels

Every issue follows [LABELING.md](LABELING.md): at least one `type/*` and `source/*`, exactly
one `priority/*`. New issues are labeled by the auto-label bot and checked by label lint (both
run on the trusted self-hosted `tweakie-merge` runners on hp-laptop, which never run PR code). After editing the manifest, run
`scripts/sync-labels.sh --repo Jianyu010/tweakie`; the bot's tests run with
`python3 -m pytest scripts/tests`.

## Layout

```
Sources/TweakieCore/      # no UI, unit-tested
  Context/                # ContextPacket + on-demand capture (AX, AppleScript, ScreenCaptureKit)
  Agent/                  # AgentProvider protocol; Claude Code (subscription) and Anthropic API providers
  Support/                # Keychain, permissions
Sources/Tweakie/          # menu-bar app: hotkey, ask panel, settings
Tests/TweakieCoreTests/
crates/                   # Rust workspace, layered (ARCHITECTURE.md §7): tweakie-common,
                          #   tweakie-contracts, tweakie-driver (OsDriver trait), tweakie-tools,
                          #   tweakie-driver-{macos,windows}, tweakie-store (history),
                          #   tweakie-probe, tweakie-agent-bridge (model backends),
                          #   tweakie-runtime (the panel session), tweakie-app (Tauri shell, ui/)
                          #   facades only so far: tweakie-{guard,recorder,inference,engines,
                          #   hunter,tweaker}
docs/idea.md              # product idea and roadmap
docs/windows-driver.md    # guide for implementing the Windows driver
```

## Agents

| Provider | Auth | How |
|----------|------|-----|
| `ClaudeCodeProvider` (default when installed) | Claude subscription | Runs `claude -p` headless; screenshot sent as an image over `--input-format stream-json`; only WebSearch/WebFetch tools; user settings/hooks not loaded |
| `AnthropicProvider` | API key | Messages API over HTTP + SSE; base URL and model configurable (`claude-opus-5-5` by default); effort `medium` and `fallbacks: "default"` on Anthropic's own endpoint |
| `OpenAiProvider` | Base URL + model; key optional | Any OpenAI-compatible `chat/completions` endpoint over HTTP + SSE; key sent as `Authorization: Bearer`; screenshot sent as an `image_url` when the model accepts images, text-only otherwise |

When “Model accepts images” is off, the screenshot is left out of the request and the model still
gets the text context (app, window title, URL, selection, cursor).

The subscription route is meant for personal use. A distributed product would use
API keys (or Anthropic's sanctioned auth); check Anthropic's terms first.

## Contributing

See [AGENTS.md](AGENTS.md) for the repo's guide. Run `make check-mac` (on a Mac: the scripts tests
plus `swift build && swift test`) before opening a PR.
