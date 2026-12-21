- 2026-12-21 — **Settings honesty: fewer fake rows, wired companion and digest settings, corrected
  copy (#625)**. The Advanced page drops the Rule file card, the Triggers card and the rows that
  never reached the running app; the remaining rows now take effect in the app.

  The Rule file card and the `open_rules_file` command are gone; the global rules-changed banner
  and its Reload remain. Triggers, session quiet and the five unused debounce rows leave the
  Advanced page and `advanced_state` / `save_advanced_patch`; their keys stay in the rules schema
  so old `rules.toml` files still load. `history-looks` leaves `ProactiveRules`, the view, the
  patch and the cost estimate, and joins `REMOVED_KEYS`.

  The wired settings now reach the running app:
  - `CompanionCoordinator::set_rules` applies `[debounce]` and `[persona]` at startup and after
    every rules save or reload (`BehaviorEngine::set_debounce`,
    `PresentationArbiter::set_persona_rules`).
  - The look digest receives `DigestLimits` built from `proactive.digest-spans-per-call` and
    `proactive.digest-span-tokens`; 0 spans sends no excerpts.
  - `look-every-secs` is validated and offered as 600–3600 s, matching the schedule's 600 s
    floor; a legacy 60–599 value in an existing `rules.toml` is raised to 600 on load instead of
    failing the file and resetting every other table, while new saves below 600 are still
    rejected. The default estimate is 1,460 tokens per call, 5,840/hour, capped at 8,760/hour.

  Copy fixes: 0-value limits explained (and `max-tokens-per-hour = 0` now validates as off);
  the 1,500-character body slice cap noted; Activity's timeline and page spans scoped to questions; price labels no longer commit to USD and the
  `$` display sign is stated; "Tokens per session" replaces the theme-session label; the
  look-refresh field moves to a Panel refresh card on Chat with its own Save button and status.
  `zh-Hans.json` follows (614 keys).

  Unit tests cover the digest limits, the two setters, the companion quota, the narrowed
  Advanced patch, the look-interval floor and legacy conversion, the zero hourly ceiling and the
  removed-key migration. The local gates pass:
  `cargo fmt --all --check`; `cargo clippy --workspace --all-targets --locked -- -D warnings`;
  `cargo test --workspace --locked` (2,785 passed, 19 ignored); and, with `PYTHONUTF8=1 py
  -3.12`, `scripts/tests` (407 passed), `scripts/ci_layers.py` (19 crates),
  `scripts/ci_usecases.py` (7 scenarios, 64 cases) and `scripts/ci_i18n.py` (614 keys). No
  use-case tree change: defaults are unchanged where the end-to-end scenarios read them.
  - Closes [#625](https://github.com/Jianyu010/tweakie/issues/625).
