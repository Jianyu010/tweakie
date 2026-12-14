- 2026-12-14 — **A malformed tool call names the argument to correct, and the closing round
  no longer saves tool markup as an answer (#579)**. A live agent-loop conversation showed
  `content.edit` called with `mode=apply`, `proposal_id` and `expected_version` but no `ref`,
  `op` or `value`. The dispatcher answered only "its arguments did not parse or were
  incomplete", so the model repeated the identical call. The repeat limit then forced the
  closing round, whose tools are closed; the model re-sent the same DSML as text, and that raw
  markup was saved as the answer.

  Argument problems are now specific for the whole tool surface, not only `content.edit`.
  Each parser returns the missing field, the wrong type or the refused enum value, and
  `TweakieTool::Unknown` carries it (`problem`) into the dispatcher's refusal, which the model
  reads as a `<tool_notes>` entry on the next round. The `content.edit` description now matches
  its schema: `ref`, `op`, `value` and `mode` are required; an apply also names the read as
  `expected_version` or `proposal_id`, and applying by proposal still sends the proposal's own
  fields. It also tells the model to ask the user when no text was given instead of applying a
  guess. An apply without a version still parses and is refused by the handler with the existing
  MissingVersion note, so programmatic callers keep their contract.

  The forced final round now carries the notice it was already building. The Chat Completions
  request appends it as a final user message; the Messages API appends it as a text block to the
  last tool-result user turn, so the roles still alternate. The text-shaped tool-markup guard is
  no longer keyed on whether the round declared tools: `AgentRound::guards_tool_markup` is true
  for a normal tool round and for the closing round of the same run, and false for a single-turn
  round, which may still quote the markup as prose. If the model answers the closing round with
  markup anyway, it is parsed as a call and refused by the closed run; it is never forwarded to
  the answer stream or saved. Native `tool_calls` are assembled on the closing round too, so an
  endpoint that keeps function-calling on reaches the same refusal instead of being dropped and
  ending with an empty answer.

  Unit tests cover the missing, mistyped and refused arguments of `content.edit`, the dispatcher
  note that carries the problem, and both backends' closing-round request (no tools, notice
  present). An integration test drives the real `AgentRun` against the real Chat Completions
  backend with a scripted SSE model: the second round receives the named arguments, the closing
  request carries the notice, plain closing text is saved, and the same DSML in the closing round
  fails the run instead of becoming the answer. Local gates: `cargo fmt --all --check`,
  `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace
  --locked`, and the use-case tree check. Closes #579.
