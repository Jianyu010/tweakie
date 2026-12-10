- 2026-12-10 — **A proactive draft is a structured card, and only its body is copied (#545)**.
  The verdict's draft is now a nested object: a required `body` plus optional `subject`,
  `recipient`, `context` and `source`, and a separate `commentary` the cat writes about it. The
  judge's schema carries the same fields, the body stays at 600 characters, the optional fields
  at 120 and the commentary at 200. Normalization cleans each field on its own, keeps the
  commentary out of the body, and drops every field when no visible body remains; a verdict that
  speaks still clears its draft, so one look still delivers once. The tray lane stores the
  structured payload and re-applies the same bounds, so a caller cannot hand the card an
  oversized body or metadata without one.

  The tray's draft item now opens the draft as its own card in the panel instead of pasting the
  text into a new ask: opening it captures nothing, starts no turn and takes no write budget.
  The card shows the commentary above the body, lists whichever optional fields are present, and
  wraps or scrolls a long body. `Copy text` writes only the body through one explicit command;
  the command rejects an empty or oversized paste, retries a busy Windows clipboard briefly, and
  returns an error the card shows instead of reporting success. There is no clipboard read and
  no model-accessible clipboard tool, and closing, asking, switching to history or starting a
  new conversation drops the card.

  **Live evidence (Windows 11, 2026-12-10).** A debug build opened a synthetic structured draft.
  The panel exposed a draft card with a copy button, and a UI Automation invocation of that
  button left the clipboard with exactly the 37-character body and none of the commentary; the
  button then read Copied. A second run opened the same card without pressing the button and a
  sentinel value stayed on the clipboard. The sample text came from the fixed debug hook and was
  never written to logs or artifacts.

  Unit tests cover the schema's nested body and commentary caps, the fields staying separate,
  metadata without a body yielding no card, body and commentary truncation, the lane's bounds
  and replacement rules, and the copy command accepting only a non-empty bounded body. The local
  gates pass: `cargo fmt --all --check`; `cargo clippy --workspace --all-targets --locked -- -D
  warnings`; `cargo test --workspace --locked` (2,409 passed); and, with `PYTHONUTF8=1 py
  -3.12`, `scripts/ci_layers.py` (19 crates), `scripts/ci_i18n.py` (626 keys),
  `scripts/ci_usecases.py` (7 scenarios, 49 cases) and the script tests (366 passed).
  - Closes [#545](https://github.com/Jianyu010/tweakie/issues/545).
