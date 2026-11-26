- 2026-11-26 — **Settings saves by owner card, not by whole table (#392, part of #383)**: every
  rule save used to send the whole `[proactive]`, `[advanced]` and `[privacy]` table it happened
  to show, so a card that displayed a value could overwrite the saved one even when the user had
  not touched it. The inputs are now partial patches: `ProactivePatch` carries `ask`, `memory`,
  `rhythm`, `payload` and `limits` groups, `AdvancedPatch` carries `budgets`, `debounce`,
  `personaComments`, `activation` and `visualApps`, and `PrivacyInput` carries only
  `deniedApps`. Every field inside a group is optional too: the page sends only the fields it
  shows, and anything omitted keeps its saved value. `checked_rules` still validates the whole
  set, refuses a stale `rules.toml`, writes atomically and reapplies the gate, Recorder and
  allowlist, so the save semantics are unchanged. No patch carries the proactive switch: the
  gate stays the only authority for `enabled`.
  - **One owner for the never-captured list.** `denied_apps` left the Advanced rule groups; it is
    read from `SettingsState.privacy` and at the top level of the Advanced page state. The card
    that displays the list saves it in the same `checked_rules` edit as its own groups
    (`save_advanced_card`), so one refused field leaves nothing half saved; omitting the list
    from that input leaves the saved one alone. `save_privacy_rules` is the list's own save for
    the Access card that will own it next.
  - **One owner for the settle value.** The Proactive page no longer shows
    `text-span-settle-secs`; the Activity entry is its only control and only save path. The
    Proactive memory group now carries just the ring's characters and span count, so no form has
    to mirror or adopt the settle value across pages. `set_text_span_settle` stays registered
    because that Activity control still calls it.
  - **Preview merges.** `preview_proactive_patch` clones the saved rules, applies only the fields
    the card sent, and estimates from the result, so the cost line never depends on a value the
    card does not show. The Proactive page builds its patch from the controls on the page, each
    carrying its `data-group`; no second field-name table can drift from `settings.html`. A
    control added there joins the patch and the dirty check by itself, and a field moved to
    another card drops out of this card's patch instead of being saved by a page that no longer
    owns it. The Advanced draft is built the same way: a group whose rows have left the card is
    omitted, not sent from the server view.
  - **Tests.** Omitted groups, omitted fields and the switch survive an ask or memory save; an
    Advanced group save preserves budgets, persona, activation and the privacy list; the preview
    estimates the patched set; `SettingsState` exposes the privacy view, the Advanced page state
    keeps the list at the top level and the rule state no longer carries it.
