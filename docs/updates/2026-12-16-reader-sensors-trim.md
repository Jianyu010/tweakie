- 2026-12-16 — **Model-bound reader and sensors metadata keep only high-signal fields (#589)**.
  The `<context>` block repeated machine-side reader state and neutral defaults that dominated
  its size: a `screen_text_reader` item with a two-token body cost about 195 tokens, and the
  `sensors` item about 70–78. The block now renders only what the model uses, dropping the
  measured pair to roughly 80 tokens without touching reader selection or captured content.

  `ReaderReport::render()` (schema `tweakie.multimedia-reader/0.2`) keeps the schema marker,
  an optional non-empty locator, non-empty `position.*`/`attention.*` lines, one
  `content.freshness` line, the body, and issue lines. Truncation facts (`content.chars` and
  `content.truncated: true`) appear only when the body is truncated; `content.anchor` appears
  only when it is not the head; empty `position`/`attention` sections are omitted rather than
  written as `unknown`. The machine record stays on `ReaderReport` and `provenance` for
  freshness rules and the registry but is no longer rendered: `kind`, `app.id`,
  `locator.confidence`, `source.saved`/`source.dirty_source`, `handle.live.*`,
  `content.origin`, `content.position_alignment`, `content.included_chars` and
  `content.tokens`. `body_tokens` falls back to `text_tokens(body)`; `reader_part` defaults
  missing locator to `none`/empty, missing chars to the body length, false truncation and head
  anchor. The status block for a capture with no evidence is now the schema marker plus the
  issue lines and an empty body.

  The `sensors` item drops the duplicate `captured_at` line (the item's `at` attribute carries
  the UTC capture time, now explained in the system prompt), the stable app id/executable path
  on the `app:` line, and the `source` attribute; `selected_text` drops the duplicate `source`
  too. The screen-text reader now names an unsaved document with `locator.type: unsaved` and
  the window display name (a trailing ` - <app>` suffix stripped), or `file` when the capture
  named a document path, instead of `none` with `position.channel`/`position.window` rows.
  Protocol docs, the affected reader tests, payload parser tests and `docs/current-status.md`
  describe the emitted fields; the panel summary and digest/ranking read the payload defaults
  unchanged.

  The local gates pass: `cargo fmt --all --check`; `cargo clippy --workspace --all-targets
  --locked -- -D warnings`; `cargo test --workspace --locked` (2,633 passed, 19 ignored); and,
  with `PYTHONUTF8=1 py -3.12`, `scripts/ci_layers.py` (19 crates), `scripts/ci_i18n.py` (634
  keys), `scripts/ci_usecases.py` (7 scenarios, 63 cases) and `scripts/tests` (382 passed).
  - Closes [#589](https://github.com/Jianyu010/tweakie/issues/589), part of #205.
