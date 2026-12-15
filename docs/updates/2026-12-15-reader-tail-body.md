- 2026-12-15 — **The dialogue reader body defaults to 3,000 characters and screen text keeps
  the end (#583)**. `proactive.dialogue-body-chars` now defaults to 3,000 instead of 1,500 (the
  400–4,000 range is unchanged), so a question carries more of the screen before the model has
  to fall back to an image. The settings card's default row follows.

  `screen-text` content is read top to bottom, and its newest part is at the end: a chat's latest
  message, a log's last line, an editor's current work. A screen-text read with no selection now
  slices the body from the tail instead of the head, so the dialogue turn receives the last N
  characters rather than the oldest N. The slice reports `tail` as its anchor in the reader block,
  keeps `content.chars`/`content.included_chars`/`content.truncated` exact, and records a short
  body whole. A selection still wins, so a highlighted passage keeps its own anchor; PDF, web,
  document, video and audio reads keep their existing anchor behaviour.

  Unit tests cover the tail slice over a longer window, a short screen-text body kept whole, the
  screen-text anchor preference, and the `tail` label round-tripping through the reader block.
  The local gates pass: `cargo fmt --all --check`; `cargo clippy --workspace --all-targets
  --locked -- -D warnings`; `cargo test --workspace --locked` (2,611 passed, 19 ignored); and,
  with `PYTHONUTF8=1 py -3.12`, `scripts/ci_layers.py` (19 crates), `scripts/ci_usecases.py`
  (7 scenarios, 63 cases) and the script tests (382 passed).
  - Closes [#583](https://github.com/Jianyu010/tweakie/issues/583), part of #205.
