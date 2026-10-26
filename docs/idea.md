# Tweakie — Idea (v0.1)

> Turn anything on your screen into context for your agent.

## One-liner

Tweakie is a background macOS app that lets you ask for help *anywhere*: point at
what you're looking at, ask (type or speak), and Tweakie assembles the right context
and routes it to the AI agent you connected. No copy-paste, no app switching.

## Principles

1. **Invisible until summoned.** Lives in the menu bar. No windows, no nagging.
2. **Agent-agnostic.** Bring your own agent (Claude subscription via Claude Code,
   or the Claude API, first; others later).
   Tweakie's job is *context*, not being yet another chatbot.
3. **Semantic context over pixels.** Capture what something *is*, not just how it
   looks: a URL + timestamp, a file path + page, selected text, the accessibility
   tree. Screenshots are the fallback, not the default.
4. **Local-first and legible.** Everything captured stays on the device by default,
   and the user can always see (and delete) what Tweakie knows.
5. **Permissioned action.** Reading is cheap; acting (editing files, driving apps)
   always asks first. Permission levels are a later design topic.

## Core use cases

| # | Scenario | Mode | What Tweakie does |
|---|----------|------|-------------------|
| 1 | Watching a video, "this place looks familiar — where is it?" | **Ask (instant)** | Hotkey → capture screen region near cursor + app/URL + timestamp → answer in a small floating panel |
| 2 | "Write me a summary of the video I just watched" | **Job (async)** | Look up recent context timeline → hand the agent the URL/transcript, not frames → write a file to `~/Downloads` → notify when done |
| 3 | CAD designer: "this component doesn't fit, why?" | **Investigate (deep)** | Screen + app-specific context (via per-app adapters / APIs) → agent investigates → proposes changes, asks before applying |

## Three layers

```
┌──────────────────────────────────────────────┐
│ Surfaces   hotkey panel · voice · menu bar   │  how the user asks
├──────────────────────────────────────────────┤
│ Context    capture → structure → timeline    │  what Tweakie knows  ← the product
├──────────────────────────────────────────────┤
│ Agents     Claude API · MCP clients · ...    │  who does the thinking
└──────────────────────────────────────────────┘
```

- **Context capture (on demand):** frontmost app, window title, browser URL,
  selected text, cursor position, screenshot of the active display.
- **Context timeline (ambient, later):** lightweight log of *what* the user looked
  at (app, URL/file, time span) — never raw video. Powers "the video I just watched".
- **App adapters (later):** richer context for specific apps (YouTube transcript,
  PDF page text, IDE file/line, CAD model APIs).
- **Context out (later):** expose the timeline over MCP so any agent
  (Claude Code, etc.) can pull "what the user is looking at".

## Scope for v0: mostly screenshots + two showcase adapters

Generic support for every app is not a goal. v0 relies on the screenshot + basic
metadata (app, window title, selection, cursor) for everything, and proves the
"semantic context" idea with two adapters that are cheap to bridge:

| Adapter | Bridge | What the agent gets | Showcase question |
|---------|--------|---------------------|-------------------|
| **YouTube** (Safari / Chrome) | AppleScript → page URL; page JS → `video.currentTime` (needs the browser's one-time "Allow JavaScript from Apple Events") | Video ID + exact timestamp + transcript window around it (full transcript for jobs) | "Where is this place?" · "Summarize the video I just watched" |
| **PDF in Preview** (and other document apps) | Accessibility `AXDocument` → file path (already captured in the scaffold) | The whole PDF as a document attachment + the page on screen | "Explain this figure" · "Is this claim supported elsewhere in the paper?" |

Both are good demos because a screenshot alone *can't* answer them well: the
agent needs the whole video/paper, not one frame/page.

Candidate third adapter later: Finder selection (attach the selected files).

## Landscape (as of 2026-10)

The "hotkey + screenshot + ask" UX is crowded: model vendors' desktop apps
(ChatGPT, Claude, Gemini), OS assistants (Apple's rebuilt Siri, Copilot Vision),
and startups (Clicky, Caret, VoiceOS, Cluely). Always-on memory: Highlight AI,
Littlebird, screenpipe. OpenAI acquired Sky; Meta acquired Limitless.

**Our bet:** differentiate on *context quality* (semantic capture, timeline,
app adapters) and being agent-agnostic, plus async jobs that produce real
artifacts — not on the popup UI alone.

## Roadmap

The order of work now lives in `docs/plans/2026-10-26-milestones.md`; the versions below
are the original sketch.

- **v0 — Ask:** menu-bar app, global hotkey, floating ask panel, on-demand
  context capture, Claude API with streaming answers, API key in Keychain
  *(scaffold done)*; then the YouTube and PDF adapters.
- **v1 — Remember:** ambient context timeline (no pixels), privacy controls,
  per-app exclusions, "what Tweakie saw" viewer.
- **v2 — Jobs:** async tasks that write files and notify.
- **v3 — Open up:** MCP server for the timeline; more agent providers, including
  text-only models (e.g. DeepSeek) fed by on-device OCR (Apple Vision) instead of
  the image; voice input.
- **v4 — Act:** app adapters and permissioned computer use.

## Open questions

- Hotkey: default ⌃⌥T (⌃⌥Space clashes with input-source switching); presets in Settings. Later: custom recorder and a "point at region" gesture.
- How much to capture ambiently vs. on trigger; retention policy.
- Cost of vision per ask; when to downscale/crop to cursor region.
- Windows support (many pro tools, e.g. SolidWorks, are Windows-only).
- Name check: trademark/domain for "Tweakie".
