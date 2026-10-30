- 2026-10-30 — **The ask flow hunts (#4)**: on submit the Runtime runs `Hunter::hunt` beside the
  tail grace, over the packet captured before any Tweakie UI appeared: a read-only registry whose
  only tool is the current screen (the Screenshot rung), the packet's metadata, selection, recent
  activity, earlier screens and post tail as the hunt's seed (hunted evidence first, seed screens
  newest first, so a tight budget drops the oldest screens, never the live one), and `Lane::Quick`'s budget and
  target (the Deep lane is defined with a larger one). The return tail is no longer an item: the
  session sets it on `ContextBundle::return_tail` and the Agent Bridge renders it as its own
  fenced `after_asking:` block, its last frame under the fixed image label. A provider reports
  `supports_images`, so a text-only model gets no image tier and a text-only hunt keeps the whole
  token budget; a failed hunt still sends the captured context. The hunt's issues and its plan and
  executor trace appear as panel notes, keyed to their run and shown only while it is the panel's,
  and both are cleared with the conversation they describe. The session shares its clip with the
  hunt (`Arc`) and the packet is copied on the worker, not the command thread, so a full recorder
  buffer is not copied on the UI thread.
