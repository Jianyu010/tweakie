# Computer-use & context-engineering landscape (Oct 2026)

Scope: the *action* side (agents that operate a Mac) and the *context* side (ambient capture/memory), to place Tweakie as the "eyes and hands" of an external brain (PPMA) while staying useful standalone. Complements the "hotkey + screenshot + ask" survey in `docs/idea.md`.

**Evidence quality:** vendor docs where noted; otherwise search-surfaced blogs/READMEs, **not independently verified** (marked ⚠). Re-check prices/licences before relying on them.

## 1. Action side

| Project | What / architecture | Safety model | Openness / price | Gap for us |
|---|---|---|---|---|
| **Claude computer use** (Cowork + Claude Code, Pro/Max beta, macOS + Windows) | Connector/tool first, falls back to screen control; on macOS 15+ works in background windows without taking pointer/keyboard. Needs Accessibility + Screen Recording. [Anthropic help](https://support.claude.com/en/articles/14128542-let-claude-use-your-computer-in-cowork) | Per-app approval each session, default-blocked apps + user deny list, trained to flag injection/risky ops | Closed, subscription | Bound to Claude; no neutral tool API; no memory of what was on screen |
| **OpenAI Codex / ChatGPT desktop computer use** | "Background computer use" on macOS since Apr 2026: own cursor, parallel agents, installed as a plugin; Screen Recording + Accessibility. [OpenAI docs](https://developers.openai.com/codex/app/computer-use), [Neowin](https://www.neowin.net/news/openai-expands-codex-beyond-coding-with-computer-use-memory-and-plugins/) | Permission prompts, scoped tasks advised; not available in EEA/UK/CH at launch | Closed, ChatGPT plans | Same lock-in; region-limited |
| **ChatGPT Atlas** (browser agent) | Reported shut down 2026-08-09, capability folded into ChatGPT/Codex ⚠ ([Prosopo](https://prosopo.io/blog/chatgpt-atlas-discontinued/), [ai-toolbox](https://www.ai-toolbox.co/chatgpt-management-and-productivity/chatgpt-atlas-browser-guide-2026)) | — | — | Lesson: vendor browser agents get absorbed into the vendor's main app |
| **Perplexity Comet** | Chromium browser + agent mode (forms, booking). Reported free since 2025/26 ⚠ ([aitooltier](https://aitooltier.com/pricing/perplexity-comet)) | Browser-scoped | Closed, free/Max | Browser only; no native apps |
| **Simular (Sai / Agent S)** | Mac agent v1.0 Dec 2025 (Windows later), $21.5M Series A; Agent S is an open-source UI-driving framework. [TechCrunch](https://techcrunch.com/2025/12/02/simular-releases-mac-os-ai-agent-raises-21-5m-from-felicis-with-windows-coming-soon), [docs](https://docs.simular.ai) | Not verified | Framework OSS; app pricing ⚠ unclear (one review: $50–500/mo, invite-only) | Own closed agent loop, not a tool server for others |
| **cua / Cua Driver** | MIT driver for macOS/Win/Linux; CLI + MCP + SDKs; background input without stealing focus; plus VMs (Lume) and bench. Optional perception pack bundles AGPL models. [trycua/cua](https://github.com/trycua/cua) | Minimal in README | Open (MIT, ~26k★ ⚠) | Pure actuator: no capture/memory, no budgets, no per-app permission UX |
| **AX-first macOS MCP servers** (CursorTouch [MacOS-MCP](https://github.com/CursorTouch/MacOS-MCP), [macos-mcp](https://macos-mcp.com/) 44 typed tools, [guillaume-gonano](https://github.com/guillaume-gonano/mac-computer-use-mcp), [open-computer-use](https://github.com/TopherMayor/open-computer-use) with audit log + action budgets + e-stop, [Qwen](https://github.com/QwenLM/open-computer-use)) | Read the Accessibility tree for role/name/index targeting; screenshots/synthetic input as fallback; some run in background. Overview: [Pinggy](https://pinggy.io/blog/best_computer_use_mcp_servers/) | Mostly "grant Accessibility to your terminal"; a few add audit/budgets | OSS (MIT), mostly hobby-scale ⚠ | Fragmented; weak provenance; Electron/canvas apps expose little AX |
| **Apple App Intents / Siri AI (macOS 27)** | Apps declare intents; SiriKit deprecated at WWDC26; adoption uneven (e.g. [OmniFocus](https://9to5mac.com/2026/09/15/omnifocus-adds-siri-ai-support-as-omni-group-updates-its-apps-for-ios-27-macos-27-more/)). MCP-on-App-Intents groundwork seen in 2025 betas ([9to5Mac](https://9to5mac.com/2025/09/22/macos-tahoe-26-1-beta-1-mcp-integration/)); no confirmed shipped MCP bridge. Siri extension hacks exist ([claude-siri-ai](https://github.com/mpociot/claude-siri-ai), needs SIP/AMFI off, don't use) | OS-mediated, per-intent | Platform | The *best* actuation layer where present — adapters should prefer it |
| **Browser Use** | OSS library driving browsers via DOM/Playwright + LLM ⚠ (cloud offering unverified) | Library-level | OSS | Browser-only |
| **Open Interpreter / Rabbit** | Open Interpreter: local code-exec agent, now hardware "01 Light" ⚠; Rabbit's "LAM" reportedly Playwright + scripts ([Tom's Guide](https://www.tomsguide.com/ai/rabbits-next-gen-ai-hardware-is-coming-next-year-to-take-on-openai-and-the-ceo-just-teased-what-to-expect)) | Weak / none | OSS / hardware | Cautionary: unconstrained execution, hype vs. reality |

### AX-first vs pixel-first
- **AX-first** (cua, macOS MCPs, Claude's background mode in practice): cheap in tokens, deterministic element targeting, works behind other windows, gives text without OCR. Fails on canvases, games, many Electron/custom-drawn UIs, and apps with poor accessibility.
- **Pixel-first** (classic computer-use, Agent S): universal but costly, slow, brittle to layout, and every step needs a vision call.
- **Converging pattern:** *API/intent → AX tree → pixels*, as a fallback ladder. Vendors do this internally (Claude: "connector first, screen last"); nobody exposes the ladder as a neutral, inspectable service.

## 2. Context/memory side

| Product | What | Notes |
|---|---|---|
| **screenpipe** | Local screen+audio capture, OCR/AX text, SQLite, API + MCP so agents query it; YC S26 ⚠ ([screenpipe](https://screenpipe.com/blog/best-rewind-ai-alternative-2026), [explainx](https://explainx.ai/blog/screenpipe-yc-s26-local-work-memory-agents-july-2026), [MCP](https://aiagentslist.com/mcp-servers/screenpipe)) | Licence reportedly shifted to source-available/commercial ⚠. Retrieval-oriented ("search my past"), not budgeted packets; no actuation |
| **Rewind → Limitless → Meta** | Meta bought Limitless Dec 2025; Rewind capture shut Dec 19 2025 ⚠ ([Littlebird](https://littlebird.ai/blog/rewind-alternatives), [Carly](https://www.usecarly.com/blog/rewind-ai-alternatives/)) | Proof that cloud-owned personal memory can vanish: argues for local-first, user-owned store |
| **Littlebird, Highlight, Microsoft Recall** | Managed always-on memory + assistant (Littlebird, Highlight; both ⚠ unverified here); Recall is Windows Copilot+ only | Closed, bundled brain; not pluggable |
| **Codex "memory" / Claude memory** | Vendor-side memory inside the agent | Not portable across brains |

Common weakness: capture is treated as *search over a pile*, with no per-item provenance ("which app/window/AX node/time, how derived, how trusted") and no token budgeting, so the brain either gets too little or drowns.

## 3. Whitespace

Everyone ships a **bundled** loop (capture + brain + actions, one vendor). Open pieces are **actuators only** (cua, AX MCPs) or **memory only** (screenpipe). Nobody ships the middle layer a persistent external brain like PPMA needs:

1. **Brain-agnostic sensor+actuator with one neutral MCP surface.** Observe (`snapshot`, `timeline`, `read_element`) and act (`click`, `type`, `run_intent`) behind the same contract, usable by Claude, GPT, DeepSeek, PPMA, or a script. Vendors' computer use cannot be called by a third-party brain.
2. **Budgeted, provenance-tracked context packets.** Caller states a token budget and goal; Tweakie returns a packet of ranked items, each tagged with source (app, window, AX path / OCR / pixels / intent), timestamp, capture method, confidence, redaction status, and a drill-down handle. Closest prior art, screenpipe search and AX dumps, returns unbudgeted raw text. This is the "context engineering" differentiator and is cheap to differentiate on.
3. **Permissioned actuation as a first-class product, not a prompt.** Per-app, per-capability (read / type / click / intent), per-session grants; action budgets, dry-run/confirm for irreversible verbs, e-stop, and an append-only audit log (only open-computer-use has fragments). Vendor models rely on trained refusals plus per-app prompts; a local policy layer the *brain cannot override* is open ground, and it makes untrusted-content/prompt-injection handling tractable (packets carry a `trusted: false` provenance for web/page content).
4. **Capability ladder with explicit fallbacks.** Intents/scripting/app adapters → AX → OCR → pixels, reported in every result so the brain learns which apps are reliable (feeds PPMA memory of "how this app behaves").
5. **Local-first, user-owned store with retention and a "what Tweakie saw" viewer.** Rewind's collapse and screenpipe's licence drift make portability and user ownership a real selling point. No pixels persisted by default (matches v1 in idea.md).
6. **Standalone value.** The ask panel (v0) plus timeline plus MCP server works with any MCP client with no PPMA, so PPMA failure degrades to "Tweakie alone", not "nothing".

## 4. Risks / watch-list
- **Platform absorption:** Apple App Intents + a future MCP bridge, and Claude/Codex background computer use, will commoditize raw clicking. Moat must be the *context + policy + provenance* layers, not the click.
- **Permissions friction:** Screen Recording + Accessibility prompts and macOS Sequoia+ recurring-capture nags; sandbox/App Store distribution is unlikely, so plan for notarized direct distribution.
- **Prompt injection via captured content** is the central security issue; provenance and trust tags must be built in from v1, not retrofitted.
- **Licensing:** avoid AGPL perception bundles if embedding cua; verify screenpipe's current licence before borrowing code.
- **Unverified items above** (Highlight, Littlebird, Browser Use cloud, Simular pricing, Atlas shutdown) need primary-source checks before they appear in public positioning.

## Suggested next steps
- Prototype the packet schema (item, source, method, ts, confidence, trust, budget) and an MCP tool list before any new capture code.
- Decide build-vs-wrap for the AX/actuator layer (wrap cua-driver or write Swift AX adapters); keep policy layer ours either way.
- Read cua's `libs/cua-driver` "how it works" and one Swift AX MCP in full; neither was read beyond README summaries here.
