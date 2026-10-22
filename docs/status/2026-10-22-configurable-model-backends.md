- 2026-10-22 — **Configurable model backends (#13)**: Settings can pick Claude Code, the
  Anthropic Messages API, or any OpenAI-compatible `chat/completions` endpoint, with a base URL,
  model id and an “accepts images” toggle that sends text-only context without the screenshot.
  API keys go to the OS secret store; the Windows driver now implements Credential Manager
  get/set/delete (`app.tweakie/<account>`) instead of returning `Unsupported`. Base URLs and model
  ids come only from Settings, not from the environment. Settings has a “Test connection” button
  that probes the models endpoint with the current (unsaved) form values and reports whether the
  endpoint answers and lists the configured model. Claude Code's `ANTHROPIC_AUTH_TOKEN` is
  accepted as a key fallback, and Settings says whether the key is saved, comes from the
  environment, or is missing. Covered by request-shape, SSE, endpoint and settings-migration
  tests; verified against a local streaming mock endpoint on Windows.
