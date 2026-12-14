- 2026-12-14 — **A background action runs only while the snapshot still describes the target,
  and the bound app's windows can be listed (#571)**: background mode is open. The OS-neutral
  gate skips only the foreground rule; the allowlist, a paused session, the binding and a bound
  top-level window are still required, and no user input may have reached the session for at
  least one second before the action. The wait is session-wide, so an action never runs between
  the user's keystrokes; a short wait is refused rather than treated as a conflict. It is read
  on the model's request, before the authorization card: the click that answers the card is
  itself the newest input, so the click-time re-check skips only the wait and still enforces
  every other gate. A renewal that follows such a click skips the wait for the same reason. A
  platform without the capability answers `Unsupported` before any card, as macOS does.

  Only the focus-independent verbs may run in the background: `invoke`, `set-value`, `toggle`,
  `select`, `expand`, `collapse`, `scroll` and `scroll-to`. `type`, `paste`, `key` and
  `open-menu` stay inline, and a background request for one is refused as `Unsupported` before
  anything runs, on a single call and on every step of a batch. A grant is exact-mode: without
  a background grant the action reaches the authorization card and does not fall back to
  inline, and an inline-only grant naming the verb does not satisfy a background request.

  Before a background action is decided from a snapshot, the engine records the target's
  enabled state and the state facets the snapshot knew (toggled, selected, expanded, value),
  plus the process creation stamp. The driver re-checks the window exists and belongs to the
  same process, refuses a reused process id, then re-reads the node after locating it inside
  the bound window and compares it with the recorded expectation. Any difference - a disabled
  or re-stated node, an unreadable facet, a password value, a reused window or process - is an
  `Expired` result: the action does not run, is not retried, is not widened to inline, and the
  note says the state changed since the snapshot. The driver reads no value to compare it
  (a password value fails closed), so the check never copies content. The check and the
  pattern invocation are two reads with no compare-and-swap between them; a state change made
  exactly in that gap can still be missed, which is why a mismatch refuses instead of guessing.

  `desktop.windows` is a new read-only tool, the seventh in the catalog: for the bound app it
  lists each visible top-level window's id, title, whether it exists and whether it is in
  front, appending the bound window when the visible list omits it (for example while hidden)
  so a hidden bound window is not mistaken for a closed one. It never shows, raises, focuses,
  resizes or reads the content of a window. The bound window leads the list, so the cap can
  never cut the window the proof depends on. The driver bounds each title and the listing names
  at most 32 windows, summarizing the rest, so a misbehaving app cannot make the evidence
  arbitrarily large. A background renewal keeps the action's mode, so a background scroll
  re-reads with the background choice and the same gate.

  The local gates pass: `cargo fmt --all --check`; `cargo clippy --workspace --all-targets
  --locked -- -D warnings`; `cargo test --workspace --locked` (2,557 passed); and, with
  `PYTHONUTF8=1 py -3.12`, `scripts/ci_layers.py` (19 crates), `scripts/ci_usecases.py` (7
  scenarios, 62 cases), `scripts/ci_i18n.py` (630 keys) and the script tests (382 passed).
  Unit tests cover the mode split, the state mismatch, the reused process and window, the idle
  wait at request time and its absence at the card's click and the renewal that follows it, the
  platform capability, the default deny, the window list, its cap and the bound window leading
  it; the use-case checker validates the new `mode` and `windows` fields. Windows live: one case toggles the bound fixture window in `background` mode
  under a background grant while another app stays in front, verifies the changed state, and
  shows the bound window still not in front; one invokes the fixture's button and holds the
  receipt to `dispatched` with the same window proof; one runs the same toggle with the
  default-deny policy and reaches the authorization card while `desktop.windows` still lists the
  bound window.
  Closes [#571](https://github.com/Jianyu010/tweakie/issues/571).
