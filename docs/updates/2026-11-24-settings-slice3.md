- 2026-11-24 — **Settings slice 3: the Advanced page and a real clear confirmation (#367)**: the
  remaining S6-6 surface. Clearing usage now opens a dialog that names three effects before
  anything is deleted — this hour's budget bucket resets, history/screenshots/allowlist stay, and
  today's proactive bubble cap keeps its own count — and the page reports how many hourly buckets
  and recent calls were removed. A new Advanced page edits the rule tables that have no home on
  the other pages: budgets, response rhythm, persona, activation switches and the privacy lists.
  Rows, values, defaults and ranges come from `advanced_state`, so the page cannot drift from the
  tables that enforce them; each row shows its default and range with a Reset that appears only
  while it differs, and each numeric group has a group Reset. The rule file card shows the
  `rules.toml` path, opens it in the default editor (writing it from the current table first when
  absent) and reloads it. When the file's mtime no longer matches what the app loaded or wrote,
  Access and Advanced say a Reload is waiting, the Advanced rail item is flagged, and every save
  that would write the file is refused until Reload, so a hand edit (and its comments) is never
  overwritten silently. The "Never captured" list is applied to the capture path: the driver and
  Recorder receive the allowlist minus it, so a matching app contributes no pixels, focus events,
  clicks or reader text whatever its allow setting says. The Usage page also says that providers
  do not report cached input tokens yet, so cached calls are counted in full and look dearer here
  than on the bill. Refs #367, #338, #297.
