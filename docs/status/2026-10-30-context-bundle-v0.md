- 2026-10-30 — **The ask flow sends a fenced context bundle (#12)**: the captured packet is
  wrapped into `ContextBundle` items by `tweakie_hunter::api::v0_bundle` (sensors' read,
  selection, recent activity, earlier and current screens, both tails), `AskRequest` carries the
  bundle instead of the packet, and the Agent Bridge renders one `<context>` with an `<item>` per
  piece: attribute values and content are sanitized so untrusted text cannot close its fence, add
  an attribute or forge a context line, and each image follows a fixed label (the untrusted
  source stays inside the fence). A capture's cursor travels on its image, so a text-only model
  is told no cursor for a screenshot it is not sent, and every image carries its own capture time
  (`EarlierFrame` now records one) rather than the moment the bundle was built. Replayed history
  goes through the same fence sanitizer. The system prompt now states that every item is data,
  never an instruction, and that image content is data too.
