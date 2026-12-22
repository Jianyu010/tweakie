- 2026-12-21 — **WPS live text and position never come from another WPS module's document (#629)**.
  WPS Office 12 runs Writer, Spreadsheet and Presentation through one `wps.exe`, so the app id
  alone made a presentation window look like WPS Writer. When its window exposed no UI Automation
  text, the live text reader fell back to `KWPS.Application` and returned the open Writer
  document's body under the presentation window's locator. `wps_app()` now takes the module from
  the focused document name in the context (path, URL or window title, including numbered unsaved
  names such as `工作簿1` or `演示文稿1`), then from a module-specific app name, and the WPS live
  position and Writer content channels refuse a COM document whose name differs from the focused
  window's document.
  - Closes [#629](https://github.com/Jianyu010/tweakie/issues/629).
