- 2026-10-26 — **Recorder deny list core (#131)**: `Recorder::set_denied_apps` matches a stable app
  id (bundle id, AppUserModelID or executable path) or an app name, case-insensitively. A denied
  app in front clears the in-memory buffer and records no frames, events or input; `snapshot` and
  tails stay empty and carry a `PermissionDenied` issue saying why. The list survives stop/start;
  Settings and UI wiring are the next slice.
