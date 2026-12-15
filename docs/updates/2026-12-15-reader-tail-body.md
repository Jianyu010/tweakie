- 2026-12-15 — **The dialogue reader body defaults to 3,000 characters and screen text keeps
  the end (#583)**. `proactive.dialogue-body-chars` now defaults to 3,000 instead of 1,500 and
  its accepted range widens to 300–6,000, so a question carries more of the screen before the
  model has to fall back to an image. The settings card's default row follows.

  `screen-text` content is read top to bottom, and its newest part is at the end: a chat's latest
  message, a log's last line, an editor's current work. A screen-text read with no selection now
  slices the body from the tail instead of the head, so the dialogue turn receives the last N
  characters rather than the oldest N. The slice reports `tail` as its anchor in the reader block,
  keeps `content.chars`/`content.included_chars`/`content.truncated` exact, and records a short
  body whole. A selection still wins, so a highlighted passage keeps its own anchor; PDF, web,
  document, video and audio reads keep their existing anchor behaviour.

  The document read now carries a direction: `DocumentTextRequest.from_end` asks the Windows UIA
  and macOS AX drivers for the document's end, and `DocumentText.document_from_end` reports
  whether the window really came from the end. A document longer than the reader's window
  therefore keeps its newest characters instead of its oldest. A read that can only page forward
  (WPS COM, or a provider that cannot move a range) returns a head window, and the report then
  stays at the head instead of mislabelling a head prefix as `tail`; a `tail` slice requested for
  any other kind or for a head-prefixed report degrades to `head` with a note. A Windows tail read
  that moves zero units, or whose window is only whitespace, falls back to the prefix; a macOS
  tail walk that stops at a node, depth or time cap returns its true head window rather than a
  middle chunk, and a selection outside the read window becomes the body and keeps the selection
  anchor instead of losing to the tail.

  Unit tests cover the tail slice over a longer window, a short screen-text body kept whole, the
  screen-text anchor preference, a driver tail read versus a head-prefixed read, the WPS
  forward-only page, an out-of-window selection keeping its anchor, the kind and direction gates,
  and the `tail` label round-tripping through the reader block. The local gates pass: `cargo fmt
  --all --check`; `cargo clippy --workspace --all-targets --locked -- -D warnings`; `cargo test
  --workspace --locked` (2,616 passed, 19 ignored); and, with `PYTHONUTF8=1 py -3.12`,
  `scripts/ci_layers.py` (19 crates), `scripts/ci_usecases.py` (7 scenarios, 63 cases) and the
  script tests (382 passed).
  - Closes [#583](https://github.com/Jianyu010/tweakie/issues/583), part of #205.
