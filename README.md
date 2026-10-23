# Tweakie

Turn anything on your screen into context for your agent. See [docs/idea.md](docs/idea.md).

**Status:** early. A tray (menu-bar) app for macOS and Windows, written in Rust with Tauri. Press
**⌃⌥T** (Ctrl+Alt+T on Windows; configurable) anywhere and ask a question. Tweakie captures what you were looking at
and streams an answer from your agent in a floating panel.

Follow-up questions in the open panel continue the same conversation. Past conversations are
saved, without screenshots, in `history.json` under the platform's data directory
(`~/Library/Application Support/Tweakie/` on macOS).

## Requirements

- macOS 14+ or Windows (see [docs/windows-driver.md](docs/windows-driver.md))
- Rust (the workspace's `rust-version`) and, to build the app bundle, the Tauri CLI:
  `cargo install tauri-cli --version "^2" --locked`
- One of:
  - a Claude subscription, with the [Claude Code](https://claude.com/claude-code) CLI
    installed and logged in (`claude auth login`), or
  - an Anthropic API key (base URL and model can be overridden), or
  - any OpenAI-compatible endpoint (base URL and model; the key is optional for local
    gateways)

## Run

On Windows, run the app from the repo root with `cargo run -p tweakie-app` (setup:
[docs/windows-driver.md](docs/windows-driver.md)). On macOS, build and install it as
`/Applications/Tweakie.app`:

```bash
./scripts/bundle-app.sh --install
```

On first launch Settings asks you to connect an agent and, on macOS, lists the permissions to
grant:

| Permission | Used for | Without it |
|------------|----------|------------|
| Screen & System Audio Recording | Screenshot of the display you're on | Text-only context |
| Accessibility | Window title, selected text, open document path | App name only |
| Automation (per browser, prompted on first use) | Current page URL | No URL |

macOS ties permissions to the app's signature. To keep them across rebuilds, create
a self-signed code-signing certificate named `Tweakie Dev` (Keychain Access ›
Certificate Assistant › Create a Certificate…, Self Signed Root, Code Signing);
`bundle-app.sh` uses it automatically and falls back to ad-hoc signing otherwise.

## Develop

The workspace (`Cargo.toml`, `crates/`) is layered (ARCHITECTURE.md §1): one `OsDriver` trait
with a macOS and a Windows implementation, and shared logic above it. Windows contributors: start
with [docs/windows-driver.md](docs/windows-driver.md).

```bash
cargo test --workspace
cargo run -p tweakie-probe        # what the current OS driver captures
cargo run -p tweakie-app          # the Tauri tray app (crates/tweakie-app)
TWEAKIE_LIVE=1 cargo test -p tweakie-agent-bridge live   # real call via your Claude login
```

`tweakie-app` is the tray menu, the global hotkey through the driver, capture before the panel
shows, a floating panel that streams answers and keeps follow-ups in one conversation, and
Settings. Settings chooses the agent and, for the API choices, the base URL, model id and whether
the model accepts screenshots. “Test connection” probes the endpoint's models listing with the
values currently in the form (and the entered or saved key) without saving anything, so a wrong
URL or key is visible before asking a question. The model backends (Anthropic Messages API, any
OpenAI-compatible chat-completions endpoint, Claude Code headless) live in `tweakie-agent-bridge`
and the conversation history in `tweakie-store`. Where a platform is missing part of capture, the
panel shows what could not be captured. API keys are stored through the driver's secret storage
(macOS Keychain, Windows Credential Manager); `ANTHROPIC_API_KEY`, Claude Code's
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
crates/                   # Rust workspace, layered (ARCHITECTURE.md §1): tweakie-common,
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

See [AGENTS.md](AGENTS.md) for the repo's guide. Run `make check-mac` (on a Mac: the scripts tests,
the layer check and the full Rust build) before opening a PR.
