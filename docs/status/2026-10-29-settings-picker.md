- 2026-10-29 — **Settings picks excluded apps from a list (#164)**: entries store a stable bundle
  id or executable path with a display label; the picker lists the driver's `running_apps()`
  (searchable, with visible window counts where the platform counts them), a hand-typed bundle id
  or path is stored as a stable id, names saved before stable ids are upgraded when exactly one
  running app matches or shown as name-only, and a stored path that no longer exists is flagged.
