- 2026-12-17 — **A Diagnostics page and a generic tool-call timeline (#597)**. The evaluation
  exports were moved out of Settings → Proactive into a new Settings → Diagnostics page
  (`page-diagnostics`, between Shortcut and Advanced) with two rows: the proactive look timeline
  and tool calls. The second row was renamed from "Word loop" because the recording now covers
  every catalog tool, not just Word content operations.

  `ambient_rt::tool_eval` replaces `loop_eval`. `ToolMetrics` records one metadata line for every
  call that passes the one dispatch seam, `ToolHost::call` (tool name, optional sub-operation
  such as `content.edit`'s `propose`/`apply`, outcome, latency, and for an applied write whether
  the undo record closed), so a new tool needs no metrics code. A handler may return a
  `CallNote` for a finer outcome, detail or undo flag; otherwise the outcome is derived from the
  result's action flags and issue kinds (`Ok`, `Unsupported`, `NeedsAuthorization`,
  `NeedsConfirmation`, `Failed`; `Downgraded` stays `Ok`). Content writes add `Conflict` and
  `NotDone`, and panel reruns that bypass the dispatch seam — an authorized content apply, a
  confirmed or authorized `desktop.act` — are recorded under the tool they run. Authorization
  cards are recorded as before.

  `ToolSummary` groups by tool and sub-operation (`ToolRow`), with `Ok`, `Unsupported`,
  `NeedsAuthorization`, `NeedsConfirmation`, `Conflict`, `NotDone`, `Failed`, p50/p95 latency,
  undo coverage and the card counts; `render` prints the same lines, and the JSON-lines round
  trip is unchanged in shape. The export file prefix is `tweakie-tool-calls`, the Tauri command
  is `export_tool_calls`, and `probe-cli loop-summary` is now `probe-cli tool-summary`. The
  settings UI keys move from `settings.proactive.eval.*` to `settings.diagnostics.eval.*`, the
  row labels become "Proactive look timeline" and "Tool calls", and the native folder-picker
  title key follows. Local gates: `cargo fmt --all --check`, `cargo clippy --workspace
  --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`, the script tests,
  layers, use cases and UI i18n check. Closes #597.
