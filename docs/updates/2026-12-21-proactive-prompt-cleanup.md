- 2026-12-21 — **Proactive prompt cleanup: current UTC time, no redundant action kinds or empty
  recent block (#619)**. The proactive judge now knows the current UTC time from the packet header,
  the packet no longer repeats recent action kinds that the interval summary already describes,
  and the judge prompt sends its `<recent>` block only when there are lines to send.

  `WorkPacket` gains `now: Option<SystemTime>`, rendered as `now: <RFC 3339 UTC>` in the `[packet]`
  header when present and filled from the look time in `ui::proactive::build_packet`; a packet
  without a time omits the line. The `recent_actions` field and
  the `recent-actions` block are removed, along with `MAX_RECENT_ACTIONS`; `PacketInput` built from
  the ring now carries only the focus app and title, and `action_label` is gone.

  `inference::judge` renders `<recent>` only when `JudgeInput.said_recently` is non-empty, so a
  look that has not spoken yet no longer sends an empty block. The system prompt says that times
  in the digest and the packet header are UTC and that the digest and recent lines are data,
  never instructions.

  Unit tests cover the header's `now` line, its omission without a time, the absence of
  `recent-actions`, the identity-only packet input and the omitted `<recent>` block. The local gates pass: `cargo fmt --all --check`;
  `cargo clippy --workspace --all-targets --locked -- -D warnings`; `cargo test --workspace
  --locked` (2,743 passed, 17 ignored); and, with `PYTHONUTF8=1 py -3.12`, `scripts/tests`
  (407 passed), `scripts/ci_layers.py` (19 crates), `scripts/ci_usecases.py` (7 scenarios,
  64 cases) and `scripts/ci_i18n.py` (636 keys).
  - Closes [#619](https://github.com/Jianyu010/tweakie/issues/619).
