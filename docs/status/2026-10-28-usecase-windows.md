- 2026-10-28 — **The use-case runner runs on Windows (#155)**: `tweakie-usecase` gains a Windows
  `Host` and the Windows driver. It opens the case's app on the fixture copy (Chromium browsers
  on a throwaway profile), brings that instance's window forward, and closes only the document it
  opened, ending the isolated process tree if it has to; an app is matched by display name or by
  executable, so cases can name `notepad.exe` while the driver reports "Notepad". A Windows-only
  nightly case reads a text file in Notepad, and the first live run passed its front-app,
  capture-issue and screenshot checks; the macOS path is unchanged.
