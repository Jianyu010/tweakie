- 2026-10-29 — **The excluded-app list now reaches both context paths (#164)**: the shared
  driver carries one policy, the hotkey's on-demand capture sends no app name, title, document,
  URL, selection or cursor position from an excluded frontmost app (and draws no cursor into the
  image), the Windows UI tree refuses an excluded or unidentifiable foreground app, and
  `tweakie-probe --deny` exercises the policy without `--attention`; image masking follows.
