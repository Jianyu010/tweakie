- 2026-11-30 — **Ask and the proactive look share one model connection (#415)**. The proactive
  judge used to build a second `inference` client from Settings and the secret store. That client
  rejected a remote plaintext `http://` endpoint while the ask path accepted it, so the same
  Settings could work for a question and leave the look silent; the failure reason was discarded
  and Settings kept saying "on, but not running: this build does not run the look loop".
  - `model-call` now owns the one connection. `AgentProvider::structured()` returns a one-shot
    `inference::api::StructuredAgent` built from the endpoint, key, model and image support the
    provider already uses for `ask`: Anthropic and OpenAI-compatible providers delegate to
    `inference`, and a Claude Code API-key endpoint does too, with the CLI's key convention
    (`x-api-key` on Anthropic's API, a Bearer token on a gateway). A Claude Code subscription
    login has no structured endpoint and reports `Unsupported` with the reason; a gateway with no
    model id does too, because the CLI's own default model cannot be named from Settings.
  - `inference` exposes the trait, gains an `AnthropicAuth` choice (the same key as `x-api-key`
    or as a Bearer token, per the connection's convention), and drops the scheme gate entirely:
    a user-configured endpoint
    is used as given, matching the ask path (the user's network may be a relay such as the one
    Claude Code already reaches). Redirects are still refused and an invalid header key is still
    rejected; an unconfigured `Inference` still returns `Unsupported`. `infer_with_system` now
    routes through the same value-in/value-out call, so both paths share one request shape and one
    error vocabulary.
  - `ui` stores a `JudgeStatus` (`Ready(agent)` or `Unavailable(reason)`) instead of an optional
    second client, builds it from the provider in `build_provider`, and passes the provider's
    agent to `inference::judge`. Settings' callout, switch confirmation and save toasts show the
    actual reason (no agent connected, or a subscription login with no one-shot endpoint) instead
    of the stale build copy. When a chosen agent's provider cannot be built at all (no key, no
    model, no CLI), `AgentChoice::make_provider` now returns that reason, so a chosen agent is
    not reported as "no agent connected"; `usecase` prints the same reason.
  - A remote plaintext `http://` base URL is accepted as given and the Model page notes, next to
    the field, that the API key and screen text are sent without transport encryption; loopback
    addresses get no note because they do not leave the machine.
  - Tests: inference's endpoint tests assert a remote plaintext endpoint and a relay key in the
    URL are accepted; judge tests run through the new trait; model-call tests assert each provider
    returns an agent naming the same model as its ask, that a keyless OpenAI-compatible gateway
    works, that a subscription login explains itself, and that an API-key endpoint builds; a
    provider that cannot be built is an `Issue` naming the missing key or model; the settings
    state test pins `looksReason`. i18n check passes.
  - Not in this change: the agent tool loop, `context.expand`/`hunt`/`act`, MCP, and a structured
    judge over the Claude Code subscription CLI. ADR-0011 records the connection rule as an
    amendment. A real-model end-to-end look with a remote `http://` relay has not been recorded;
    the next live run should confirm the bubble path.
  - Refs #415, #403, ADR-0011.
