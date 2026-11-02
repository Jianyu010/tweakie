- 2026-11-02 — **The context evaluation compiles through the real pipeline (#184)**: `tweakie-usecase
  eval` gains `--compiled-mode fixture|assembler|real`, an `empty` arm for the no-context prompt
  baseline, `--disable-tier` ablation and `--two-turn` diff measurement; the use-case runner now
  sends the Runtime's hunted bundle instead of a v0 packet. `long-page` has a follow-up turn that
  the diff turns into a smaller text item, and `usecases/compiled-context/` records the
  below-the-fold, follow-up and injection cases. A two-scenario smoke passed on the configured
  relay; the full three-repeat baseline is deferred because the relay limits requests. Refs #4,
  #12, #15, #170.
