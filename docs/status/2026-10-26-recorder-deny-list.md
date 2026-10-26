- 2026-10-26 — **Recorder deny list core (#131)**: `Recorder::set_denied_apps` matches a stable app
  id (bundle id, AppUserModelID or executable path) or an app name, case-insensitively. Any list
  change clears the in-memory buffer, so data from an app just denied is gone even when another
  app is in front; a denied app in front records no frames, events or input (input rechecks focus
  when it happens, so a visit shorter than a poll leaves no click or scroll), and `snapshot` and
  tails stay empty with a `PermissionDenied` issue saying why. An unreadable focus fails closed,
  including after a capture (the frame drops), and a tail drops a window denied while it ran. The
  list survives stop/start; Settings and UI wiring are the next slice.
