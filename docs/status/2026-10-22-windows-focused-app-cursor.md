- 2026-10-22 — **Windows focused app and cursor (#73)**: the Windows driver reads the foreground
  window's process (executable path as `id`, `FileDescription` as the display name, falling back to
  the file stem), window title and pid, resolving `ApplicationFrameHost.exe` to the hosted UWP app;
  and reports the cursor as 0..=1 fractions of its monitor (`DisplayId` = `HMONITOR`) under
  per-monitor DPI awareness v2. `tweakie-probe` now shows the app, title and cursor on Windows.
