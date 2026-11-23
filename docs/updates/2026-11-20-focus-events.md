- 2026-11-20 — **Focus and return tails run on OS events (#317, S2-4 of #297)**: `OsDriver` gained
  defaulted `watch_focus`/`unwatch_focus`; a platform without one answers `Unsupported` and every
  caller keeps its read-every-tick behaviour. A new `driver::FocusEvents` hub installs one watch,
  keeps the latest change and wakes waiters: Windows runs `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)`
  out-of-context on a message-pump thread, macOS observes
  `NSWorkspaceDidActivateApplicationNotification` (a recorded substitution for the spec's
  `AXObserver`: `focused_app` already reads NSWorkspace, activation needs no Accessibility
  permission and is what a tail waits for, and an in-app window switch falls to the fallback
  read). The Recorder reads focus when the hub's generation changes, at most every 2 s otherwise
  (and every tick when the driver has no watch), and a change cuts the tick sleep through the
  existing `Stop` condvar; both tails wait on the same hub instead of polling every 50/150 ms,
  taking the watch's own timestamp as `left_at`. A fallback reading is tagged `Observed::Poll` and
  cannot overwrite a newer change (an event or another reading), and the input-drop boundary at a
  switch to Tweakie uses the watch's switch time when it has one. The tick loop asks the OS for
  focus zero times between switches; the one remaining read rides the capture cadence, because a
  frame can be taken after the last focus read but before its switch event arrives, and only a
  read after the capture can show that the frame belongs to the next window — that re-read also
  catches the macOS in-app window switch the activation watch does not report. Tail waits are
  cancel-aware in 100 ms slices, a departure that a fallback read discovers keeps the watch's own
  time, and closing the hub while a tail is parking wakes it instead of leaving it to its timeout.
  Refs #317, #297.
