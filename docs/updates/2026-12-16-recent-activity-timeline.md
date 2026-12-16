- 2026-12-16 — **Ask timeline groups recent activity by window switch under a token budget (#593)**.
  The `<item tool="recorder">` recent-activity timeline sent with a question was a flat list of
  switch, click and scroll lines capped at 12 lines; clicks and scrolls could fill it and push
  window switches out. `probe::attention_packet::attach_attention` now renders
  switch-anchored blocks: `N s ago: switched to <app> — "<title>"`, with the clicks made in
  that window indented under it as `N s ago: clicked <element>` (the UIA/AX label, bare role
  when unnamed, plain `clicked` when no element is known). Click coordinates and scroll lines
  are no longer rendered; the Recorder's event track, clip, payload, text ring, text sampler,
  frames and tails are unchanged, and coordinates remain recorded locally. Same-target clicks
  within two seconds coalesce into `double-clicked` or `clicked N×` (time of the last click),
  clicks before the first switch sit under an `earlier:` block, and a click with the same
  timestamp as a switch stays in the previous block. Multi-display clips keep `(display N)` on
  switch lines and add it to a click only when the click is on another display.

  Each block shows at most six action lines and folds older ones into
  `…and N more clicks (last: <element>)`. The 12-line cap is replaced by an estimated-token
  budget using `common::tokens` (default 300, range 100–2000) that fills the newest blocks
  first and folds the older remainder into `…and N earlier events (M windows)` instead of
  dropping it. The budget is the new `proactive.recent-activity-tokens` rule, editable in
  Settings → Activity → Recent activity, validated through `TEXT_LIMITS` and plumbed through
  `LocalSense` / `ProbeSense::with_activity_budget` on the ask path (daemon, probe-cli and
  usecase use the default). The system prompt's recent-activity wording now describes window
  switches and the clicks made in each window instead of clicks and scrolls.

  The local gates pass: `cargo fmt --all --check`; `cargo clippy --workspace --all-targets
  --locked -- -D warnings`; `cargo test --workspace --locked` (2,649 passed, 19 ignored); and,
  with `PYTHONUTF8=1 py -3.12`, `scripts/ci_layers.py` (19 crates), `scripts/ci_i18n.py` (637
  keys), `scripts/ci_usecases.py` (7 scenarios, 64 cases) and `scripts/tests` (382 passed).
  - Closes [#593](https://github.com/Jianyu010/tweakie/issues/593).
