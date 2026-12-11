- 2026-12-11 — **A read names whether it may see the bound window behind another app (#569)**:
  `desktop.snapshot` and `desktop.read` accept an explicit `background` boolean, `false` when
  omitted. A `background` snapshot always uses the `bound_window` scope, and a foreground-scope
  snapshot that also asks for `background` is refused as contradictory rather than guessed. A
  read with `background` re-reads the bound window even when another app is in front; without
  the flag it keeps the existing foreground rule and fails in that situation. A background
  request needs a binding with a bound top-level window and is refused before any capture when
  there is none.

  Only the foreground rule is skipped. The allowlist, a paused session, a dropped or reused
  process and a closed window still refuse the read, and a foreground read still requires the
  captured app to be in front. A stale-reference refresh keeps the choice it was made with, so
  a background reference is recovered by a background re-read. The read asks the driver whether
  it can make a background read before serving a cached reference, so a platform without the
  capability refuses instead of returning a stored node. The Windows driver reads the bound
  window by its handle after those checks; macOS reports the capability unsupported. Nothing is
  written to the app, so the read remains read-only.

  Visibility and stopping use what the read already has: it stays a model-requested, read-only
  tool call, and its result keeps the existing evidence provenance (tool, time and method),
  while the session's cancellation and pause still stop it — there is no separate indicator,
  audit line or policy switch.

  The local gates pass: `cargo fmt --all --check`; `cargo clippy --workspace --all-targets
  --locked -- -D warnings`; `cargo test --workspace --locked` (2,549 passed); and, with
  `PYTHONUTF8=1 py -3.12`, `scripts/ci_layers.py` (19 crates), `scripts/ci_usecases.py` (7
  scenarios, 59 cases), `scripts/ci_i18n.py` (630 keys) and the script tests (382 passed).
  Tests cover an explicit and a default choice, refusal of contradictory or malformed values,
  a background snapshot and read while another app is in front, a background refresh, refusal
  without a binding or bound window, a platform without the capability (including a cached
  reference), and that a closed window, a reused process or a pause still refuse. A Windows live
  case binds one app and opens another in front, then proves the
  background snapshot, the recovered reference and the refused ordinary read.
  Closes [#569](https://github.com/Jianyu010/tweakie/issues/569).
