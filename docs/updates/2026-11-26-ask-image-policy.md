- 2026-11-26 — **Ask payload honors the screenshot policy and question body (#385)**: an ask now
  carries at most one image, the current screen. Earlier-frame and return-tail images are dropped
  from the request (their text and events remain), and the screenshot setting decides the rest on
  the final `ContextBundle`, after the reader's body is known: `never` sends none, `fallback`
  sends only when the body is absent, empty, below `text-floor`, or the app is Visual, and
  `always` sends whenever the model accepts images; `supports_images=false` still wins. When the
  pre-read already has a body, the hunt decides before assembly, so a screen the fallback would
  strip does not evict text first. The final guard keeps only the newest image when one is
  allowed, the panel payload mirrors the image the filtered request actually keeps (including the
  model's image capability) and restores the look's image only then, and usage counts what was
  actually sent. `dialogue-body-chars`
  now reaches the reader, replacing the hardcoded 1500. `never` means "never send", not "never
  capture": the pre-UI in-memory snapshot remains until capture gating has its own Probe/protocol
  flag. Refs #385, #383, #331.
