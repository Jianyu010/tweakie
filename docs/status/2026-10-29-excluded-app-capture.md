- 2026-10-29 — **Excluded apps now leave the screenshot too (#164)**: macOS removes their windows
  from the `SCContentFilter`; Windows reads the top-level windows before and after the frame and
  fills the visible parts of their windows (minus higher opaque windows) before the
  full-resolution cursor crop, matching an executable path or a legacy display name; an unreadable
  window owner or geometry fails closed.
