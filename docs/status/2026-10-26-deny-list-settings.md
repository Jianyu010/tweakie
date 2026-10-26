- 2026-10-26 — **Deny list in Settings (#131)**: `settings.json` gains `deniedApps`, edited from a
  list on the Recent activity section of Settings (add a bundle id, AppUserModelID or app name;
  remove entries). The app applies the list to the Recorder at startup and on every change, so a
  denied app in front stops recording at once. The list is plain text, never the apps' screens or
  history.
