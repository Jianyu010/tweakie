- 2026-11-11 — **Desktop Companion UI Shell & Model-Free `AttentionWorkingSet` (#206, #198)**:
  implemented `OsDriver::visible_windows` & `OsDriver::display_bounds` (`driver`, `driver-macos` via
  `CGWindowListCopyWindowInfo` with stable `window_id` and layer-0 regular app filtering), seamless
  multi-monitor / extended display awareness across arbitrary Retina/non-Retina screens with global
  logical point positioning (`set_position(LogicalPosition)`), attention-following active monitor
  switching (focused window's monitor or cursor monitor), model-free multi-window `AttentionWorkingSet`
  (`src/ambient-rt/src/working_set.rs`), split-screen outer-perimeter docking, co-planar obstacle
  isolation (preventing background stacked window oscillation), edge-riding cursor dodge, and
  ping-pong anti-thrashing hysteresis in `BehaviorEngine`, working-set highlight retention and
  cognitive-flow bubble deferral in `PresentationArbiter`, 60fps velocity-profiled locomotion
  (`AvatarMotionController` with smooth acceleration, walk/run gait selection, and arrival braking) in
  `src/ui/src/companion.rs` and `src/ui/src/main.rs`, a 60fps HiDPI 2.5D/Live2D-style volumetric rigged
  cat companion (sitting, fur cleaning/grooming, curled napping with `Zzz` bubbles, 4-legged walking,
  bounding run, and interactive hover/petting reactions) in `avatar.html`/`avatar.js`, and the
  3 non-activating companion windows (`avatar`, `bubble`, `highlight`) plus pre-UI freeze transition
  to `panel` in `src/ui`.
