- 2026-11-19 — **Settings window: rail navigation, one question per page, and progressive
  disclosure (UI-only, #303)**: `settings.html` / `settings.js` were one scrolling column of five boxed
  sections in which the agent form, endpoint hints, API key, permission checklist, the activity
  switch, the allowlist rows and the shortcut all competed for the same screen; the readiness
  verdict sat at the bottom of the first card, the allowlist (up to 100 entries) pushed the
  shortcut below the fold, and every section carried a paragraph of 12 px prose. The window now
  has a navigation rail (`Model`, `Access`, `Activity`, `Shortcut`) beside one scrolling column,
  and each page answers one question. Model: a verdict callout ("Ready: …"), the agent choice,
  then `Endpoint` and `API key` as separate cards with their own save actions. Access: the
  permission checklist with a `n of m granted` pill and `Grant…` buttons, then a filterable
  app-allowlist with a count and per-row `windows · id` detail. Activity: the switch with a
  two-line description and the long explanation behind a `details` disclosure. Shortcut: the
  preset beside one row of help. Long copy moved into `details`; hints shrank to one line; buttons
  became hairline controls with a single accent primary per card; fields align in their own rows
  instead of competing with their labels. Cross-cutting: the rail shows an amber dot only on
  pages that still need a decision (Model not ready, Access missing a permission, Shortcut
  conflicting) and carries the same state in each item's accessible name; `aria-current` tracks
  the page and the `h1` receives focus on navigation; the app list gained a filter (hidden, with
  a stale needle cleared, when there is nothing to filter; `Escape` clears it); switches and
  rows are `<label>`-wrapped so the text toggles them; and the rail collapses to icons under
  620 px. `open_settings` now builds a 720×760 window (min 480×520) so the rail and a 500 px
  column both fit. A caller that needs one page can pass it (`open_settings_at`): the macOS
  first-run "Record Recent Activity" flow and the unseen-notice startup flow open Settings on
  Activity (`settings.html#activity`), so the screen-access note and the switch are on screen.
  No command, event, setting key or `settings.json` field changed; every id the Rust side and
  the JS handlers use is preserved. Verified by `cargo check -p ui --locked` (exit 0),
  `cargo fmt --all --check`, `scripts/ci_layers.py` (19 crates, DAG intact) and
  `scripts/ci_usecases.py`; the four pages were rendered headlessly from a stubbed `__TAURI__`
  harness in light, dark and 500 px-wide layouts. Not verified: a live Tauri run, macOS WebKit
  rendering, real app-name lengths, and a screen-reader pass.
