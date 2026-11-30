- 2026-11-30 — **Proactive looks require Recent Activity, and the tray mirrors the switch
  (#420)**. A look reads the Recorder's light ring; with recording off the loop silently skipped
  every check while the switch still said on.
  - **Settings.** The Proactive switch is disabled while Recent Activity is off (or the platform
    cannot record), and the "Turn on recent activity" card now sits directly below it in warn
    style, saying a look has nothing to read without it. Turning Recent Activity off while
    Proactive is on also turns Proactive off; the Activity card says so while they are both on.
    The first-run prompt's "Allow and turn on" button is disabled with the same explanation while
    recording is off, and a platform that cannot record keeps a card saying why the switch stays
    off instead of showing a dead switch.
  - **Backend guards.** `set_proactive_enabled(true)` and `grant_proactive_consent` refuse without
    recording. `set_recording(false)` turns the proactive switch off in the same step (runtime
    first, then `rules.toml`, best-effort — a pending hand edit is not overwritten). Startup and a
    hand-edit reload normalize a saved `enabled = true` with recording off back to off and write
    it, so no path leaves a look that cannot run. `looks_status` reports recording as the reason
    a look cannot run instead of claiming the loop is ready. The automatic recording-off
    switch-off never rewrites `rules.toml` (so comments, a pending hand edit and a rejected-file
    banner survive); it records the intent in settings instead, and the next launch or reload
    writes the normalized switch off even if recording was turned back on meanwhile. An explicit
    switch save clears that note, so it can never undo the user turning Proactive on. The look
    loop also refuses to start a look while the recording setting is off, closing the gap while
    the recorder is still unwinding.
  - **Tray.** A Proactive looks item sits under Record Recent Activity: disabled with a "needs
    Recent Activity" title while recording is off, opening the Proactive page when the first-run
    question is unanswered, and toggling directly (synced both ways) once conditions are met. A
    click that only opens Settings puts the check back, so the tray never advertises a look that
    will not run.
  - **Known cost.** Turning Recent Activity off turns Proactive off, and turning recording back on
    does not turn it back on; the first-run question is asked again because consent is inferred
    from the saved switch, as noted in the issue.
  - Tests cover the recording precondition in the look status and the switch refusal, and the
    startup normalization of a hand-edited switch.
  - Refs #420.
