- 2026-10-28 — **Windows reads the system proxy too (#161)**: `OsDriver::system_proxy` on Windows
  reads the manual proxy of Internet Options with `WinHttpGetIEProxyConfigForCurrentUser` and
  parses its list (`host:port`, or `http=…;https=…` with the per-scheme entry winning; port 80
  when omitted; PAC and auto-detect are not followed), so the Claude Code CLI gets `HTTPS_PROXY`
  there as on macOS (#159).
