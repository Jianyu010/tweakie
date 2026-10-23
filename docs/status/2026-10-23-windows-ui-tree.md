- 2026-10-23 — **Windows UI Automation tree (#102)**: the Windows driver's `ui_tree` walks the
  foreground window's control view through the shared UIA worker, maps control types to `UiRole`,
  normalizes bounds to the window's monitor, never exposes password values, and caps depth and
  nodes; `tweakie-probe --ui-tree` prints the tree.
