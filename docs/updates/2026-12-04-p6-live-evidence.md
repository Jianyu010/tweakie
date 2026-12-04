- 2026-12-04 — **A live quiet `act` was verified (#474)**. One production `ToolHost` run against a
  real WinForms text field in front of the user, through the foreground gate, Guard and audit: the
  receipt reported rung `uia`, dispatched and verified, with focus, pointer, clipboard and windows
  all unchanged and only `text_changed` set; a fresh snapshot read the written value back, the
  pointer stayed put and the audit log held two lines (will-act and result). The P6 engine
  acceptance row is no longer an unknown; #443's first macOS nightly pass and the deferred
  grant-editing surface remain open.
  - Part of [#425](https://github.com/Jianyu010/tweakie/issues/425), #210.
