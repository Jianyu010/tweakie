- 2026-11-27 — **Settings say what each number means and what it costs (#398, part of #383)**:
  the last pass over labels, units and translations. No `rules.toml` key, command or save path
  changed.
  - **One line per bounded number**: the default and allowed range moved out of the label into a
    quiet `.field-meta` line (`Default 1500 · 400–4000 · saves with this card`). The page builds
    it from the input's `data-default` plus its `min`/`max`, so a label stays a short name with
    its unit and the numbers cannot drift into a second copy. Backend validation is still the
    authority; a rejected hand-typed value is still marked at the field.
  - **Prices say USD** because the cost line renders `$`, and a note says the two prices only feed
    the estimate (tokens still show without them).
  - **Recent calls say what they show**: the list keeps its 50-row cap but now writes “Showing 50
    of 120 kept calls”, so a long history is not silently truncated.
  - **One disclosure style**: the read-only API help and the Advanced rule groups share
    `details.disclosure`; the marker, hover and padding behave the same everywhere.
  - **Simplified Chinese**: range suffixes left the labels with the English source, price labels
    gained `（USD）`, and four keys were added for the new lines (523 keys; the i18n gate reports
    every interface string keyed and translated). The i18n glossary gained the ask and Proactive
    terms so later copy stays consistent.
  - **Docs**: the context-supply spec's settings section and the context-supply plan record the
    owner-per-value layout, the partial saves, the `looksActive` callout and this presentation
    pass. No usecase: the usecase families do not cover Settings.
