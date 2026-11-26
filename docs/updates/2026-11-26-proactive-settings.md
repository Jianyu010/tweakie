- 2026-11-26 — **Proactive settings are a pace, not seventeen numbers (#381)**: the page asked for
  every rule as a bare input, so choosing how talkative the cat should be meant understanding
  `look-every-secs`, span sizes, digest sizes and two token caps first.
  - **One Pace control.** Quiet (a look every 30 minutes, 2 looks/hour, 1 bubble/day), Balanced
    (15 minutes, 6, 5) and Frequent (5 minutes, 10, 6) each also set the two early-look dwell
    values and the idle-return value, so a preset is a complete answer that passes validation on
    its own. The select is derived from the values on screen: a saved rules file whose values
    match a preset reads as that preset, and any hand edit switches it to Custom and keeps it
    there across refreshes and saves until a preset is chosen again.
  - **Fine-tuning is folded away.** The seventeen numbers remain, in four groups with plain
    labels ("Seconds between looks", "Pages kept in memory", "Pause the same topic for") and one
    line per group saying what it changes. Save sits on the visible card, so changing a preset
    never requires opening the fold. A refused value opens the fold, so its field error is
    visible rather than hidden. The bubble-ignore note moves from the switch to Limits, worded
    as what it does: ignoring a bubble lengthens the pause, up to 8×.
  - **Proactive without recent activity says so.** With proactive looks on and recent activity
    off, the card shows one inline note and a "Turn on recent activity" button that calls the
    existing `set_record_activity` command. The note is a reminder plus a one-click fix, not a
    second gate; the consent question and the rules are unchanged.
  - All new copy is keyed and translated (the catalog grows to 507 keys). The rule tables,
    defaults, validation and preview stay in `rules`; this changes the surface only, and no
    `rules.toml` key is renamed. Verified with `cargo fmt --all --check`, `cargo clippy -p ui
    --all-targets -- -D warnings`, `cargo test -p ui` (89 passed), the 344 script tests and the
    i18n, layer and usecase gates (507 keys). Refs #381.
