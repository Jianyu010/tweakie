- 2026-11-26 — **Proactive and Advanced say what they actually do (#396, part of #383)**: the
  last two pages implied that every visible control was live. They now separate what is saved from
  what is running, and one banner owns the `rules.toml` state.
  - **Proactive · not running yet**: `SettingsState` and `ProactiveState` carry `looksActive`,
    backed by a Rust constant that is `false` until the look loop is composed. With the switch on
    and the flag false the page shows "On, but not running yet"; it disappears on its own when the
    loop ships, so the copy cannot go stale. The switch status, the consent confirmation and the
    card's save confirmation read the same flag, so none of them claims the saved tuning is
    running. `JudgeSchedule` is not implemented in this change.
  - **Pace**: a Frequent / Balanced / Relaxed / Custom select writes the real look interval
    (`proactive.look-every-secs`), so it is a shortcut over the number, not a second copy of the
    value. Choosing Custom is sticky and restores the last non-preset number; the ordinary field
    still accepts any 60–3600 value and stays the thing that is saved.
  - **Recent-activity reminder**: once looks are on and consented, and only then, Proactive
    offers the same `set_record_activity` switch in place; recording off means a look would have
    nothing to read.
  - **One rules banner**: a hand-edited or rejected `rules.toml` is reported once, above every
    page, with the only Reload button. The Access rule-file card and the Advanced page's
    `adv-changed` / `adv-rules-note` / Reload duplicate are removed; the Advanced rule-file card
    keeps Open file, the path and the hand-edit note. Opening Advanced performs a full refresh, so
    a hand edit that landed while the window stayed focused cannot leave the only Reload hidden;
    hiding the banner also clears an old reload error from its live region. A save refused for a
    stale file re-reads the state, so the banner appears on the very refusal that detected it, and
    the refusal text points at the banner instead of the removed Advanced-page button.
  - **Per-card Advanced saves**: Cost caps, Response rhythm, Triggers, Persona and App classes
    each own a form and a Save. A save sends only its group and applies the returned state to its
    own card, so one card's save cannot replace another card's draft; a reload refreshes every
    clean card and leaves only the dirty one alone. Field marks still use the whole page as their
    root, so a whole-set refusal names and focuses the field on whichever card owns it. Each save
    bar is a polite live region, and its confirmation says the values wait for the look loop while
    that loop is not running. App classes is the exception: the ask path reads `apps.visual`, so
    that card's confirmation says the list applies to the next ask now.
  - No `rules.toml` key changes and no new save path. Tests: the settings snapshot asserts
    `looksActive: false`. The i18n catalog is 519 keys; no usecase (Settings is not covered).
