- 2026-11-27 — **Image items are priced from their real dimensions (#404, from #388)**: the
  probe recorded `Image::width`/`height` as 0 for every screen, so the assembler always charged
  the target's fixed 1600 tokens and the panel's estimate could not agree with the spec's
  `w × h / 750` rule.
  - `common::tokens::image_tokens(width, height)` is now the one image basis:
    `(w × h).div_ceil(750)`, so 1512×982 → 1980 and 800×600 → 640. `None` when either
    dimension is zero.
  - The Recorder records the captured JPEG's size on every `Frame` (`shot.width`/`height`, after
    the driver's scaling), and `EarlierFrame` carries the same pair from the frame it was built
    from. The `v0` builder copies them onto the current screen from the packet and onto each
    earlier/tail screen, so a new item never carries 0×0 unless the capture itself did not
    record a size. `Frame` reads a stored clip without the new keys as 0×0.
  - The probe assembler and the runtime's `ContextEngine` price dimensions first, then a
    producer `estimate_tokens` (older media), then `TargetModel::image_tokens`. The last case
    emits a `Downgraded` issue naming the item ("priced … at the target's fixed N tokens: its
    real dimensions are unknown"), so a fixed 1600 is never silent. The floor of one token is
    unchanged, and `usecase`'s reported bundle cost uses the same order.
  - The hunt's return-tail reserve is the largest pre-ask clip screen, priced the same way
    (falling back to the target's fixed price when the clip has no sized frame), so the tail
    image the bridge attaches after the fit still stays inside the lane budget.
  - The one-image ask policy (#385), privacy gates, payload shape and budget fit are unchanged.
    Cropping is not part of this change: the ask still sends the current screen as
    `FullDisplay`, and real region capture needs a driver-side request that does not exist yet.
    The spec's "pricing and cropping must land together" concern is recorded in
    `docs/specs/2026-11-18-context-supply.md` §2.5 with the reasons the two are split here.
  - Evaluation fixtures read a JPEG's frame header locally, so `usecase eval` prices its
    committed screens instead of treating them as unknown media.
  - No `rules.toml` key changed and no setting was added.
