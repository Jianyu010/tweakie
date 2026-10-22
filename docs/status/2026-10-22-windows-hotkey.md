- 2026-10-22 — **Windows global hotkey (#62)**: the Windows driver registers the preset chord
  (Ctrl+Alt+T by default) with `RegisterHotKey` on its own message-only-window thread, invokes
  the callback on `WM_HOTKEY`, reports a chord owned by another app as `HotKeyTaken`, and
  unregisters synchronously so Settings can switch presets without restarting.
