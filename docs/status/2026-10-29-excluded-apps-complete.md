- 2026-10-29 — **Excluded apps never reach the model, on either path (#164)**: one driver policy
  matches stable ids (bundle id or executable path, with display names only for entries saved
  before stable ids). The ask capture and `ui_tree` drop an excluded app's name, title, document,
  URL, selection, cursor and tree; every screenshot masks its visible pixels on every display
  (`SCContentFilter` on macOS, visible-region fill before the cursor crop on Windows); recent
  activity keeps recording around it without naming it or keeping its clicks; and Settings picks
  apps from `running_apps()`, tying a legacy entry when its text is exactly one running app's id
  and flagging the rest name-only. Privacy gate: `docs/ops/2026-10-27-privacy-ship-gate.md`.
