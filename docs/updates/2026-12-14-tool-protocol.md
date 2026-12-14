- 2026-12-14 — **Every connected agent runs Tweakie's tool loop (#573)**: capability is now a
  property of the adapter, not of a model id. Every Anthropic-compatible endpoint advertises
  `TweakieTools`, and the OpenAI-compatible adapter implements Chat Completions tool rounds. The
  model-name and official-URL check is gone; an endpoint that ignores the tool declarations still
  answers in one text round, which ends normally.

  A text-shaped first call no longer ends the round. The shared guard holds the text tail, detects
  DeepSeek DSML markup, and parses every complete call in the block into the typed surface; the
  round continues with their results. The prose before the marker is still answered, a string
  parameter keeps its own edge whitespace, and the closing `invoke` tag is required, so an opener
  alone is a truncated stream; a truncated call anywhere in the block fails the whole block.
  Parameters are read one closing tag at a time, so a value that mentions `parameter>`, `invoke>`
  or another tag, even the text `invoke name="…"`, is kept whole; a value that is missing its
  closer and would swallow the next real parameter or invoke fails closed. A malformed or incomplete call still ends in the
  protocol error, so markup is never shown or saved as an answer. DSML carries no call id, so one is generated;
  an unknown name or argument is `Unknown`, answered with an error result and never executed.

  The OpenAI adapter declares tools as function schemas, using the function-name spelling of a
  dotted tool (`content_read`) because a Chat Completions name may contain only `[A-Za-z0-9_-]`
  and at most 64 bytes; an unknown name is sanitized to that form before replay, and an incoming
  call in either spelling parses back to the catalog tool. It replays one assistant message
  carrying every `tool_calls` entry of a turn plus one `tool` message per result, and appends the
  turn's result images as a user message once the turn ends, because a `tool` message is
  text-only and results of a turn stay contiguous. Streamed `tool_calls` deltas are assembled by index, with
  the id, name and arguments split across chunks; an endpoint that omits the index is keyed by
  id, and an index that arrives on a later fragment joins the call it started at its creation
  ordinal, so one call is never split even when several start without an index. A call that
  arrives without an id gets a generated one. A provider that writes
  markup instead of `tool_calls` uses the same parse as the Messages API. An endpoint that
  refuses the `tools` field answers with its API error, which the panel shows; the round fails
  closed rather than silently dropping the user's step-by-step choice.

  Local gates pass: `cargo fmt --all --check`; `cargo clippy --workspace --all-targets --locked
  -- -D warnings`; `cargo test --workspace --locked` (2,585 passed); and, with
  `PYTHONUTF8=1 py -3.12`, `scripts/ci_layers.py` (19 crates), `scripts/ci_i18n.py` (630 keys),
  `scripts/ci_usecases.py` (7 scenarios, 62 cases) and the script tests (382 passed). Unit tests
  cover the capability, a complete call split across deltas, an ASCII-bar opener, the prose
  before a marker, truncated calls, malformed markup, a non-string parameter, every invoke of a
  block, a value that names `invoke>`, edge whitespace in a string value, the round request and
  replay shape, parallel calls with their images, the function-name spelling, delta assembly by
  index or id, and a missing id. Both ignored live tests completed a read, a failed result and a round-two answer
  against the configured relay, one over the Messages API and one over Chat Completions.
  `capability-disabled` now names Claude Code only, since both URL backends run the loop.
  Closes [#573](https://github.com/Jianyu010/tweakie/issues/573).
