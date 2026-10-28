- 2026-10-28 — **Claude Code can run with a base URL and API key (#157)**: Settings offers
  "Claude Code with an API key" next to the subscription choice. The key is kept in the OS secret
  store (`claude-code-api-key`); the CLI Tweakie starts gets the base URL as
  `ANTHROPIC_BASE_URL`, the key as `ANTHROPIC_API_KEY` for Anthropic's API or
  `ANTHROPIC_AUTH_TOKEN` for a gateway, and the model as `--model`, so a stale claude.ai login
  (`403 Request not allowed`) no longer blocks asks. The CLI stays limited to web tools.
