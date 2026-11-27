- 2026-11-27 — **Each payload tail has one owner, and the never-produced `Presence` message is
  removed (#406, #408, both from #388)**.
  - `ContextPayload.tail` now means **this ask's return tail** only: where the user went right
    after submitting, events only. `RecorderPart.tail` keeps meaning **the previous turn's post
    tail** (`ContextPacket.post_tail`). `assemble_payload` no longer copies the post tail into
    both fields: the top-level one is empty at freeze time, because a return tail cannot exist
    before the user submits.
  - `Session::attach_tail(TailKind::Return)` fills `ContextPayload.tail` when the tail settles
    and clears its frames (#385), so pixels never enter the payload tail. A post tail writes
    `ContextPacket.post_tail` and mirrors the same tail, without frames, into
    `RecorderPart.tail`; the assembler also strips frames from the look-time copy, keeping the
    payload metadata-only. The look's post tail survives `begin`/panel opening (an ask must be
    able to use it) and is dropped when a turn ends (`finish`/`fail`/`cancel`) from the packet
    and the payload together, so the chip, the status summary and the payload cannot disagree.
    `ContextSummary::from_payload` now reads both tails from the payload (`recorder.tail` is the
    previous post tail, top-level `tail` is this ask's return tail); only the earlier-screen
    count and the S3-5a request screenshot stay on the packet. A look opened while an answer is
    still streaming abandons that turn before the new state is installed, so its cleanup cannot
    clear the new look's post tail; a whole-payload replacement (`set_payload`) rebuilds both
    tails, without frames, from the session's context so the summary and the request agree.
    Session tests cover both paths.
  - `ProbeSense::look_from_payload` maps only `recorder.tail` back to
    `ContextPacket.post_tail`; it ignores a top-level payload tail. A freeze reply happens
    before submission, so it cannot carry a return tail — and an old assembler's payload put
    the post tail there, which must not be relabelled as a look the user never took. The
    emptiness test also stops counting that field, so a reply whose only content is such a
    tail cannot bypass a `PermissionDenied`/`Expired` refusal. Contract round-trip, assembler,
    probe rebuild and session each have a test pinning the ownership.
  - `ProbeMessage::Presence` and `PresenceSample` are removed: they were defined in S1-2 but no
    build ever produced or consumed them, and the server ignored them. `PROTOCOL_VERSION` moves
    from 1 to 2, with the removal itself as the documented migration (no peer ever sent the
    message). A test asserts the old `"type":"presence"` tag no longer parses. The supply spec's
    §2 and §6 record both decisions.
  - No wire field changed for `Freeze`/`Frozen`, `ContextPayload` or `ContextPacket`; no
    `rules.toml` key changed and no setting was added.
