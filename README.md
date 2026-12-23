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

On Windows, run the app from the repo root with `cargo run -p ui` (setup:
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

The workspace (`Cargo.toml`, `src/`) is layered (ARCHITECTURE.md §1): one `OsDriver` trait
with a macOS and a Windows implementation, and shared logic above it. Windows contributors: start
with [docs/windows-driver.md](docs/windows-driver.md).

```bash
cargo test --workspace
cargo run -p probe-cli        # what the current OS driver captures
cargo run -p ui          # the Tauri tray app (src/ui)
TWEAKIE_LIVE=1 cargo test -p model-call live   # real call via your Claude login
```

`ui` is the tray menu, the global hotkey through the driver, capture before the panel
shows, a floating panel that streams answers and keeps follow-ups in one conversation, and
Settings. Settings chooses the agent and, for the API choices, the base URL, model id and whether
the model accepts screenshots. “Test connection” probes the endpoint's models listing with the
values currently in the form (and the entered or saved key) without saving anything, so a wrong
URL or key is visible before asking a question. The model backends (Anthropic Messages API, any
OpenAI-compatible chat-completions endpoint, Claude Code headless) live in `model-call`
and the conversation history in `media-manager`. Where a platform is missing part of capture, the
panel shows what could not be captured. API keys are stored through the driver's secret storage
(macOS Keychain, Windows Credential Manager); `ANTHROPIC_API_KEY`, Claude Code's
`ANTHROPIC_AUTH_TOKEN` and `OPENAI_API_KEY` are development fallbacks when nothing is saved.
Settings states whether a key is saved, comes from the environment, or is missing; a saved key
is never shown in the field again. In debug builds,
`TWEAKIE_SMOKE_QUESTION="..." cargo run -p ui` opens the panel, types the question and
logs the result.

## Issues and labels

Every issue follows [LABELING.md](LABELING.md): at least one `type/*` and `source/*`, exactly
one `priority/*`. New issues are labeled by the auto-label bot on hp-laptop's trusted
`tweakie-merge` runner (it calls the local model gateway) and checked by label lint on
GitHub-hosted `ubuntu-24.04`; neither runs PR code. After editing the manifest, run
`scripts/sync-labels.sh --repo Jianyu010/tweakie`; the bot's tests run with
`python3 -m pytest scripts/tests`.

## Layout

```
src/                   # Rust workspace, layered (ARCHITECTURE.md §1): common,
                          #   contracts, driver (OsDriver trait), protocols,
                          #   driver-{macos,windows}, media-manager (history),
                          #   probe-cli, model-call (model backends),
                          #   ambient-rt (the panel session), ui (Tauri shell, ui/)
                          #   facades only so far: {guard,recorder,inference,engines,
                          #   probe,tweaker}
docs/idea.md              # product idea and roadmap
docs/windows-driver.md    # guide for implementing the Windows driver
```

## Attention & Persistence in the Back

User attention on a desktop is rarely confined to the single topmost OS window (`focused_window`).
In real workflows, attention spans **parallel windows** (side-by-side reference docs and an editor),
**multi-window split screens**, and **high-frequency switching sets** (rapidly cycling across a
browser, terminal, and IDE, or hover-scrolling an unfocused window).

To stay helpful without stealing either OS keyboard focus or visual attention, Tweakie's model-free
Persistence runtime (`ambient-rt`) evaluates an **Attention Working Set (`AttentionWorkingSet`)**
over local spatial and temporal signals before any model is called:

$$\text{AttentionScore}(w, t) = w_{\text{focus}} + w_{\text{visible\_ratio}} + \sum_{e \in \{\text{Focus}, \text{Click}, \text{HoverScroll}, \text{CursorDwell}\}} \text{weight}(e) \cdot e^{-\lambda (t - t_e)}$$

- **Spatial co-presence (parallel & split-screen windows):** Unminimized windows whose unoccluded
  visible ratio exceeds a threshold—or that receive hover-scrolls / cursor dwell while unfocused—stay
  in the active working set alongside the keyboard-focused window.
- **Temporal working set (ping-pong & revisit decay):** Windows visited or interacted with in recent
  seconds decay exponentially (`e^{-\lambda \Delta t}`) rather than dropping to zero on focus loss,
  keeping frequently revisited windows protected.
- **Multi-window avoidance & anti-thrashing hysteresis:** Every window in the working set contributes
  protected viewports. The companion avatar docks to the **union outer perimeter** rather than
  wedging into the seam between split-screen windows, and locks its dock position during rapid
  ping-pong switches so movement never steals peripheral vision.
- **Working-set-aware arbitration & non-activating surfaces:** Cross-window highlights remain
  anchored as long as their target window stays visible in the working set, bubbles defer during
  high-frequency switching or typing bursts, and ambient surfaces (`avatar`, `bubble`, `highlight`)
  use OS non-activating window primitives (`NSPanel` + `NonactivatingPanel` on macOS,
  `WS_EX_NOACTIVATE` on Windows) to preserve both keyboard focus and multi-window Z-order.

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

See [docs/CONTRIBUTING.md](docs/CONTRIBUTING.md) for how to take part: ways to contribute, the
issue-to-merge flow and what to expect from review. Repo rules are in [AGENTS.md](AGENTS.md). Run
`make check-mac` (on a Mac: the scripts tests, the layer check and the full Rust build) before
opening a PR.

## License

[Apache-2.0](LICENSE).
