- 2026-11-26 — **Settings move to the card that owns them (#394, part of #383)**: after the
  partial-save change (#392) a card could no longer overwrite a value it did not show, but several
  controls still sat on a page whose runtime never read them. Each value now lives on the card
  whose effect it changes, and its old control is deleted in the same change so no page keeps a
  dead entry.
  - **Activity · Page text** owns `text-span-settle-secs`, `text-span-chars` and `text-span-keep`.
    The sampler reads all three; the old Proactive entries are gone. One card save writes the
    `memory` group, replacing the separate `set_text_span_settle` control (the command stays
    registered but the UI no longer calls it).
  - **Model · What a question sends** owns `dialogue-body-chars`, `text-floor` and
    `image-consent`. The option names say “Never send / When the text is thin / Always send”, and
    the note repeats that a question carries at most the current screen and that “never send” is
    not “never capture”.
  - **Access · Never captured** owns `privacy.denied-apps` through `save_privacy_rules`, beside
    the app switches it overrides. The Advanced card keeps only `apps.visual` and is retitled
    “App classes”; `save_advanced_card`, its input and the top-level list on the Advanced page
    state are removed, so the Advanced form sends groups through `save_advanced_patch` again.
  - **Proactive · How it looks** keeps the look interval, look body, early looks, digest/history
    payload and limits in one card, with a note saying where page text, question body and the
    screenshot policy moved.
  - The shared form builder is now `patchFromControls(root)` and the field fills share
    `fillFields(root, values)`, so each card reads its own `[data-field][data-group]` controls and
    no page keeps a second field-name list. `form.adopt` is removed with the cross-page settle
    value it existed for.
  - No `rules.toml` key changes. Every save still takes the one `rules_save` lock, refuses a stale
    file, validates the whole set, writes atomically and reapplies the gate, Recorder and
    allowlist. Tests: the privacy list trims blanks; the patch and preview tests cover the moved
    groups unchanged. The i18n catalog is 509 keys after the moves; no usecase (Settings is not
    covered).
