- 2026-11-26 — **Settings saves by owner card, not by whole table (#392, part of #383)**: every
  rule save used to send the whole `[proactive]`, `[advanced]` and `[privacy]` table it happened
  to show, so a card that displayed a value could overwrite the saved one even when the user had
  not touched it. The inputs are now partial patches: `ProactivePatch` carries `ask`, `memory`,
  `rhythm`, `payload` and `limits` groups, `AdvancedPatch` carries `budgets`, `debounce`,
  `personaComments`, `activation` and `visualApps`, and `PrivacyInput` carries only
  `deniedApps`. Omitted groups keep their saved values; `checked_rules` still validates the whole
  set, refuses a stale `rules.toml`, writes atomically and reapplies the gate, Recorder and
  allowlist, so the save semantics are unchanged. No patch carries the proactive switch: the
  gate stays the only authority for `enabled`.
  - **One owner for the never-captured list.** `denied_apps` left `AdvancedState`; it is read
    from `SettingsState.privacy` and a new `privacy_state`, and written only by
    `save_privacy_rules`. The Advanced card shows the list until it moves to Access in the next
    step, and its Save sends the privacy input first, then the Advanced patch, so a rejected list
    leaves every other group untouched.
  - **The settle value can be omitted.** `RecorderMemoryInput.text_span_settle_secs` is optional
    because the card that will own the Recorder's text ring does not show it; an omitted value is
    preserved rather than zeroed. `set_text_span_settle` stays registered for compatibility.
  - **Preview merges.** `preview_proactive_patch` clones the saved rules, applies only the groups
    the card sent, and estimates from the result, so the cost line never depends on a field the
    card does not show. The page builds its patch from the `data-field` names its own root shows;
    a value moved to another card in a later change drops out of this card's patch instead of
    being saved by a page that no longer owns it.
  - **Tests.** Omitted groups and the switch survive an ask save; a memory patch without the
    settle value keeps the saved one; an Advanced group save preserves budgets, persona,
    activation and the privacy list; the preview estimates the patched set; `SettingsState`
    exposes the privacy view and `AdvancedState` no longer carries it.
