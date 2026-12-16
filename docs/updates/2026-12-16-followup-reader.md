- 2026-12-16 — **A follow-up keeps the look's reader item in the same conversation (#590)**.
  The look's reader evidence and issue notes are now retained in session memory for the current
  conversation, so a follow-up sends the reader item and its text tier through a preloaded reader
  rung without reading again or needing the foreground guard. The retained read is memory-only:
  history still stores no reader body, and the read is dropped on a new look, a new or resumed
  conversation, a cancel, and an ask-policy change (image consent, text floor or dialogue body
  budget).

  The panel's reader and screenshot state now follow the final request payload, including the
  image the request actually keeps, rather than the packet's captured screenshot flag. Tests cover
  rung construction from retained evidence, every clearing point, no reader body in persisted
  history, panel reader and screenshot state matching the payload, and the ask-policy rule diff;
  a documented use case records the multi-turn follow-up once the runner supports it.

  Local gates on Windows: `cargo fmt --all --check`; `cargo clippy --workspace --all-targets
  --locked -- -D warnings`; `cargo test --workspace --locked`; and with `PYTHONUTF8=1 py -3.12`,
  the script tests (382 passed), `scripts/ci_layers.py` (19 crates), `scripts/ci_i18n.py` (634
  keys) and `scripts/ci_usecases.py` (7 scenarios, 64 cases).
  - Closes [#590](https://github.com/Jianyu010/tweakie/issues/590).
