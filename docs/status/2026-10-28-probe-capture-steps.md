- 2026-10-28 — **The probe names the capture step a crash died in (#149)**: `tweakie-tools` adds
  `api::capture_context_traced(driver, trace)`, which reports `permissions`, `focused_app`,
  `browser_url`, `selected_text`, `cursor` and `screenshot` before each driver call, and
  `capture_context` is that with a no-op trace. `tweakie-probe` announces its main-thread steps on
  stderr (the recording phase, the clip's snapshot and printing, those steps, attaching the clip,
  the Recorder stop, the packet print and the UI tree reads), and
  by default keeps the Recorder recording while the packet is captured, as an ask does, so a
  native crash after a lock screen leaves the step that died as its last line.
