- 2026-12-08 — **A proactive look now waits for a quiet moment and is void when its target moves
  (#499)**. `AttentionWorkingSet` gains a read-only `AttentionView`: the focus epoch (advancing on
  every foreground switch), when the current focus began, ping-pong state, the bounded switch
  chain, and the caller's idle time, workspace metadata and target version. `LookHost::poll` reads
  that view through new `LookInput` fields and refuses — naming the reason in the diagnostics
  timeline — while a look is in flight (one at a time, with the mark presumed lost after two
  minutes so one stuck worker cannot silence the feature; the loop clears its own one-at-a-time
  flag after the same window, so recovery does not depend on `poll` being reached; a worker that
  reports after that recovery releases only its own look, because settlement and abandonment clear
  the in-flight mark only while it names their look and the loop's flag records the running
  look's generation; an age made unmeasurable by a backward clock step stays busy rather than
  presumed lost), while an ask
  is being answered, while the user is still acting (under five seconds idle; an unreadable idle
  time is no signal), or while the current workspace took focus less than five seconds ago. A due
  `Look` now carries its epoch, an optional target version and a 30-second deadline; `settle`
  withholds a line whose packet expired, whose epoch advanced, or whose target slice no longer
  matches, and records it as an expired bubble — the call is still charged as silence because its
  tokens were spent. The worker also re-checks the session's busy state just before placing, so a
  question submitted during the call keeps the ask as the user's priority. The target-version gate is exercised by the host; this build's proactive
  caller has no target slice of its own, so the epoch is its only gate until the work packet
  supplies the selection version (#503). The UI passes the session's busy state, the driver's
  idle time and the companion's attention epoch; the case harness has no such sensors and passes
  "no signal". Nothing about the schedule, the bubble gate or the hourly caps changes.
  - Closes [#499](https://github.com/Jianyu010/tweakie/issues/499), part of
    [#210](https://github.com/Jianyu010/tweakie/issues/210); refs #198, #206, #484.
