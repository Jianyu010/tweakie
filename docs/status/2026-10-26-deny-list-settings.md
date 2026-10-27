- 2026-10-26 — **Deny list in Settings (#131)**: `settings.json` gains `deniedApps`, edited from a
  list on the Recent activity section of Settings (add a bundle id, AppUserModelID or app name;
  remove entries). The app applies the list to the Recorder at startup and on every change, so a
  denied app in front stops recording at once. Blanks and duplicates are removed before the
  100-entry cap; an entry that cannot be added is reported instead of dropped, saves are
  serialized so a quick second click cannot overwrite the first, and a list loaded from
  `settings.json` is cleaned but never truncated, so hand-added entries keep denying. The list is
  plain text, never the apps' screens or history.
