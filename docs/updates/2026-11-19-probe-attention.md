- 2026-11-19 — **One capture entry, and attention shaping moves into the Probe (#305)**: the
  order `Recorder::snapshot` → `protocols::capture_context` → `attach_attention` lived in three
  callers (`ui`, `usecase`, `probe-cli`), so each kept its own copy of the sequence. `probe` now
  owns it: `api::capture_scene(driver, snapshot)` runs the caller's snapshot closure first (the
  Probe still does not depend on the concrete Recorder), then `protocols::api::capture_context`,
  then `api::attach_attention`, returning the `ContextPacket` and the clip; the traced variant
  reports each step under the existing crash-evidence contract (#149). `attach_attention` and its
  tests moved from `ambient-rt` into `probe::attention_packet`, beside the `attention` heuristic
  it consumes, matching the accepted `docs/protocols/code-placement.md` assignment. The capture
  still happens before any Tweakie UI appears and the snapshot still precedes the driver read;
  behavior is otherwise unchanged. Refs #305, #297.
