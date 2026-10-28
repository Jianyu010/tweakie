- 2026-10-28 — **The Claude Code CLI goes through the OS proxy (#159)**: `OsDriver::system_proxy`
  reads the manual HTTP(S) proxy (macOS `CFNetworkCopySystemProxySettings`; a PAC-only setup is
  reported as an error, not followed; Windows follows in #161), and the app passes it to the
  provider, re-reading it before each ask and rebuilding the provider when it changed, so the CLI
  gets `HTTPS_PROXY` without shell variables even when a proxy starts after Tweakie. Where
  api.anthropic.com is blocked directly, asks no longer fail with `403 Request not allowed`.
  The use-case runner does the same, and `tweakie-probe` prints the proxy it reads.
