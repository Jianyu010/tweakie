- 2026-10-28 — **The Claude Code CLI goes through the OS proxy (#159)**: `OsDriver::system_proxy`
  reads the manual HTTP(S) proxy (macOS `CFNetworkCopySystemProxySettings`, Windows
  `WinHttpGetIEProxyConfigForCurrentUser`; PAC is not followed), and the app and the use-case
  runner pass it to the provider on every reload, so the CLI gets `HTTPS_PROXY` without shell
  variables. Where api.anthropic.com is blocked directly, asks no longer fail with
  `403 Request not allowed`. `tweakie-probe` prints the proxy it reads.
