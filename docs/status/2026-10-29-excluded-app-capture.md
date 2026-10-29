- 2026-10-29 — **Excluded apps now leave the screenshot too (#164)**: macOS removes their windows
  from the `SCContentFilter`, Windows fills only the visible parts of their windows (minus higher
  opaque windows) before the full-resolution cursor crop, and an unreadable window owner or
  geometry fails closed.
