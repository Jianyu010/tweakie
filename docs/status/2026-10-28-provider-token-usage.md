- 2026-10-28 — **Providers report what a request cost (#152)**: `AgentOutput` gains `Usage
  { input_tokens, output_tokens }`, sent once after the answer text. Anthropic reads
  `message_start.message.usage` and `message_delta.usage`, OpenAI-compatible endpoints are asked
  for `stream_options.include_usage` and read the final chunk's `usage`, and Claude Code reports
  the `result` event's usage when it has one. The ask panel ignores it; the use-case runner now
  writes non-null `input_tokens`/`output_tokens` in `attempts[].metrics`, which the context
  evaluation (#15) and #4's cost comparisons need.
