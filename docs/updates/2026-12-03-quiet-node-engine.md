- 2026-12-03 — **P6 quiet node engine (#464)**. The first real action rung: an action can now
  name a P5 node, and one quiet accessibility engine can run it. Nothing calls the engine yet, so
  the read-only surface is unchanged.
  `contracts` gains `ActionTarget::Node(NodeRef)` (the snapshot and stable node id the model
  read), `ActionEffects`, `ActionReceipt` and `ActionReport`; `dispatched` and `verified` stay
  separate, so an accepted call whose effect was not observed is dispatched but not verified.
  `driver` gains `OsDriver::act_on_node` (`NodeAction::{Invoke, SetValue}`, carrying the
  reference, the snapshot's pid and window), whose default is `Unsupported`; `DriverError::issue`
  now owns the one error-to-`Issue` mapping both the tool layer and the engine use. Windows
  locates the element by the identity the snapshot emitted through a 3 s / 4000-node walk in the
  same order as `ui_tree` (pre-order, offscreen elements skipped), so the first node that
  computes a stable id is the one the snapshot labelled and a later duplicate stays a positional
  fallback; a positional fallback is never mapped by position. It then uses
  `InvokePattern::Invoke` or `ValuePattern::SetValue`; disabled, offscreen and password nodes are
  refused, and `set-value` re-reads the value once for verification, keeping an empty string as a
  real observation and only a failed read as unknown. macOS does the same over AX with `AXPress` /
  `AXValue` and the same ordered walk, after requiring the snapshot's window to still be the
  app's front window, like a bound `ui_tree` read; a field whose subrole cannot be read is
  refused along with a secure one. Both platforms refuse while capture is paused (screen lock or
  secure input) and when the app is no longer in the capture allowlist. Neither platform focuses,
  clicks, types or writes the clipboard.
  `engines` gains `QuietNodeEngine`: it resolves the `NodeRef` through `driver::SnapshotResolver`
  first, so an expired or ambiguous reference is refused before dispatch, `set-value` reports
  `verified` only when the re-read equals the value, an `invoke` is dispatched with
  `verified: false`, and the quiet rung reports only `text_changed` when verified. `Engines`
  holds a static ladder: a rung that does not handle the request (`Unsupported`) falls through,
  and any other outcome is final — a refusal is never escalated to another engine.
  - Part of [#425](https://github.com/Jianyu010/tweakie/issues/425), #210; refs #16, #451, #452,
    #458, #462, #464.
