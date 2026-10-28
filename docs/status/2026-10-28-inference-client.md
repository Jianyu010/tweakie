- 2026-10-28 — **Inference makes its first real structured calls (#144)**: `tweakie-inference`
  now speaks the Anthropic Messages API and OpenAI-compatible chat completions instead of
  returning `Unsupported` for every call. `Inference::new(InferenceConfig)` builds a client from
  Settings' backend, base URL and model plus a key the caller reads from the OS secret store;
  `infer::<T: Schema>(prompt, images, budget, cancel)` forces a single `answer` tool whose input
  schema is `T::json_schema()`, sends JPEGs as image blocks or data URLs, and parses the tool
  input into `T`. The call is bounded by `Budget::time` (60 s otherwise), a pre-cancelled call
  never reaches the network, and HTTP, transport and schema errors come back as short `Issue`s.
  An unconfigured `Inference` still returns `Unsupported`. Tests cover both request shapes and
  response parsings against a loopback mock endpoint; the runtime and Hunter wiring is still #4.
