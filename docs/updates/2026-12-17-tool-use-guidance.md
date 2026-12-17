- 2026-12-17 — **Tool-use guidance, accurate closing notices, a larger round cap and a per-turn
  tool count (#595)**. A Word request ("change this text") was answered with "the edit quota is
  used up" without an edit: each round spent a tool call on `workspace.current`, an empty
  selection read, and a read of a blank paragraph, and the fourth call hit the round cap. The
  model now gets the route it needs before it starts, and each limit says which limit fired.

  `AgentRound` (model-call) carries an optional `guidance` and an optional
  `tool_calls_remaining` count. A round that offers tools gets `TOOL_GUIDANCE` appended to the
  system prompt: use the content tools for a bound document, read once, then apply with the ref
  and `expected_version` copied exactly from that read, prefer `target=page` when a paragraph
  may be empty, ask when the user has not said what to write, do not repeat a read, and answer
  when no calls remain. After the first tool result, each round's runtime notice reports how
  many tool calls can still run; the first round names the cap in the guidance instead, because
  the two backends keep the question as the first user message. Both backends render the same
  notices: the Chat Completions request appends the guidance to the system message and the
  remaining count as a user notice after the tool turns; the Messages API appends the guidance
  to the system prompt and the notices beside the last user turn, the tool result or the
  question, so a closing round before any tool result never sends two user turns in a row.
  `TweakiePrompt: system_with_guidance` builds the system text so the single-turn prompt is
  unchanged.

  The tool descriptions now say what the handlers do. `workspace.current` is named optional;
  `content.read` states that the default is the selection with an empty selection falling back
  to the page, and that a paragraph can be empty while `target=page` shows the surrounding text;
  `content.edit` says to copy the ref and version fields exactly and that a successful apply
  ends the run. `desktop.snapshot`, `desktop.read` and `desktop.act` name themselves the
  fallback for apps without a content adapter. In `ContentTools`, an empty default-selection
  read retries with `target=page` inside the same call and returns the page with a `Downgraded`
  note when it has text; a failed page probe keeps the adapter's own outcome; an empty
  paragraph, page or ref/cursor read refuses with what would answer instead, and a blank
  paragraph node is rendered as "(empty paragraph; read target=page to see the surrounding
  text)" and keeps its ref.

  `RunLimits::max_rounds` rises from 4 to 6, which allows five executable tool calls and one
  closing round. The closing round's notice is chosen by the limit that closed the tools
  (`ROUND_LIMIT_NOTICE`, `TOOL_LIMIT_NOTICE`, `TIME_LIMIT_NOTICE`, `TOKEN_LIMIT_NOTICE`,
  `REPEATED_TOOL_NOTICE`, `ACTION_NOTICE`), so a round-cap close no longer says the tool budget
  is spent.

  A finished turn records how many tool calls it made. `ConversationTurn` gains `tool_calls`
  (serde default 0); the history schema moves to v3 with a migration from v1 and v2 that adds
  `turns.tool_calls` with default 0; `history_repo` saves and loads it; `Session::finish` takes
  the count from the run's usage; `TurnView` exposes `toolCalls`; the panel shows "N tool
  calls" under a finished answer when the count is above zero, with a `zh-Hans` catalog entry.

  Unit tests cover guidance and remaining counts on rounds, the six-round cap and its notice,
  each limit's notice, backend rendering of guidance and runtime notices, the empty-selection
  page fallback, the empty-paragraph label and target-aware empty refusals, the history v2 → v3
  migration and tool-count round trip, and the session's per-turn count. A new integration test
  drives the real `AgentRun`, the real Chat Completions backend and the real content tools
  through a scripted two-call Word edit: the request carries the guidance, the read result
  carries the remaining count, the apply succeeds, and the closing round carries the one-write
  notice. Local gates: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets
  --locked -- -D warnings`, `cargo test --workspace --locked`, the script tests, layers, use
  cases and UI i18n check. Closes #595.
