- 2026-12-10 — **Step-by-step rounds are counted as tool work, text-shaped tool calls are
  refused, and inserts take an explicit side (#546)**. Three defects were observed in one live
  agent-loop conversation, and each is fixed without weakening the existing gates.

  A round that ended in a tool call with no visible text was charged as `Silent`, because the
  outcome was decided from the turn's cumulative answer. The session now tracks the text and the
  tool call of the current round, and the ledger records `tool` for a tool-only round. Only
  visible text counts as speaking, and a call the run refuses at a round, tool, time or token
  limit still marks the round as tool work. The Settings usage line shows `{count} tool rounds`
  instead of `{count} silent`; a genuinely empty or whitespace-only round is still silent. The persisted usage schema is v2: `usage_hours` gains `tool INTEGER NOT
  NULL DEFAULT 0`, and a v1 file migrates in place, reading back existing rows with zero tool
  rounds.

  A model behind an Anthropic-compatible relay may write its own tool markup (DeepSeek DSML)
  as ordinary text instead of a `tool_use` block. Visible text is now held back by a few
  characters while it streams and checked for the DSML opener; when the markup appears, the
  stream ends with a visible protocol error instead of rendering the markup or saving it into
  history. The held tail is forwarded before a tool call, so a preamble the model writes ahead
  of the call is not lost when the run starts waiting on the tool. The markup check runs only on
  a round that offered Tweakie's tools, so a single-turn answer may quote the format. The
  Anthropic adapter also advertises the tool loop only for the official endpoint and Claude model
  ids: a relay serving another model answers single-turn, with the existing reason in the mode
  picker, until its tool protocol is proven. An answer that merely names DSML is not affected.

  `content.edit(op=insert)` was defined as an empty span immediately before the read slice, with
  no caret or after position. The request now carries an optional `position` (`before`, the
  default, or `after`); the model-facing spec states both, the Word adapter writes at the slice's
  end for `after`, and the version gate still hashes the slice the read returned. A proposal keeps
  and compares the position, and the receipts name it.

  Unit tests cover the tool outcome and bucket count, the v1 usage migration, the DSML guard
  across split deltas (and the prose case it must not reject), the capability gate, position
  parsing and echo, a proposal whose position differs from the request, and the Word adapter's
  after-slice span with its unchanged check span. `cargo test` passes for `contracts`,
  `model-call`, `media-manager`, `ambient-rt`, `protocols` and `ui`; `cargo clippy` and the
  scripts, layer, i18n and use-case checks run in the PR. The live Word insertion and the live
  DeepSeek answer were not re-run in this pass.
