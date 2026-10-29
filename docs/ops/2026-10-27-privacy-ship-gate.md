# Recent-activity privacy ship gate (ADR-0003)

- Status: slice 3 of #131, 2026-10-27. Windows-verifiable items are covered by tests below; the
  Mac cost measurement (slice 4) and private browsing (slice 5) are still open.
- Scope: the Recorder, the tails it returns and the history that is written. ADR-0003, AGENTS.md
  invariants 4–6.

A release is ready only when every "Test" below passes and every "Manual" item has been run on
the named platform. Anything unchecked here blocks a release, not a merge.

## Invariants and their tests

| Promise | Test | Manual |
|---|---|---|
| Off until the user turns it on; stopping forgets everything | `tweakie-recorder`: `off_by_default_and_says_so`, `stop_forgets_everything` | Toggle the tray switch and check the ● indicator |
| The lock screen clears the buffer and records nothing | `tweakie-recorder`: `a_locked_screen_clears_the_buffer_and_records_nothing`, `a_snapshot_asks_about_a_pause_itself`; `tweakie-driver-windows`: `pause::tests::everything_but_an_explicit_unlock_pauses`, `a_missing_session_record_is_an_error`, and the live `the_session_state_can_be_read` (`-- --ignored`) | Windows: run `cargo run -p tweakie-probe -- --attention 15`, Win+L, wait, unlock; the clip has no frame/event from the locked stretch |
| Secure Input (macOS) clears the buffer and records nothing | `tweakie-recorder`: `a_pause_clears_the_buffer_and_records_nothing`; UC-005 `paused-password` | macOS: the UC-005 fixture, live |
| A pause that begins during a capture drops that frame | `tweakie-recorder`: `a_frame_taken_as_a_pause_begins_is_dropped`, `a_late_click_from_a_pause_is_dropped` |  |
| An unreadable pause state fails closed | `tweakie-recorder`: `a_pause_check_that_fails_records_nothing`, `missing_driver_pieces_become_issues` |  |
| Tails obey every pause; a tail into a pause is empty and unnamed | `tweakie-recorder`: `a_tail_records_nothing_while_paused_or_locked` |  |
| An excluded app contributes no text on the ask path, with recent activity off | `tweakie-tools`: `an_excluded_frontmost_app_leaves_no_text_but_keeps_the_screenshot`, `an_app_without_an_identity_leaves_no_text`, `an_unreadable_focus_leaves_no_text`, `a_focus_change_during_the_reads_drops_the_text`, `a_policy_added_during_the_focus_read_still_applies`; `tweakie-driver`: `excluded_apps_match_ids_and_names_case_insensitively` | Run `cargo run -p tweakie-probe -- --deny "<app>"` with the app focused: no `app:`, title, URL, selection or cursor line, and no cursor drawn |
| An excluded app leaves no name, title, input or tail detail in recent activity | `tweakie-recorder`: `an_excluded_app_records_safe_frames_but_leaves_no_name`, `setting_the_deny_list_clears_at_once_when_the_app_is_already_in_front`, `changing_the_deny_list_scrubs_data_from_a_newly_denied_app`, `a_click_in_a_denied_app_between_polls_is_dropped`, `a_tail_into_an_excluded_app_keeps_safe_frames_without_naming_it`, `a_tail_does_not_name_an_app_excluded_while_it_was_recording`, `a_windows_executable_path_keeps_an_app_out` | UC-008 `denied-app` |
| Windows frames keep only the excluded app's visible pixels out | `tweakie-driver-windows`: `visible_parts_keep_only_what_higher_windows_leave`, `a_fully_covered_window_has_no_visible_parts`, `several_occluders_can_leave_a_small_visible_region`, `a_window_is_clipped_to_the_captured_monitor`, `the_occluder_inset_covers_rounded_corners_at_every_dpi` | Probe with the excluded app partly covered: the uncovered part is filled, the covering window stays |
| The mask runs on the full frame before the cursor crop and the scaling | `screenshot.rs` masks the frame first, takes `optional_crop` from the full-resolution image and then scales; the window list is sampled before and after the frame and both are masked | Probe with the cursor over the excluded app: no crop and no excluded pixels |
| macOS leaves the excluded app's windows out of the capture | `screen.rs` builds `SCContentFilter(display, excludingWindows: own + excluded)`; a window whose owner cannot be read is left out | macOS: put the excluded app beside another and ask; only the other app is in the screenshot |
| An unreadable focus holds recording off rather than guess | `tweakie-recorder`: `an_unreadable_focus_holds_recording_off`, `a_failed_focus_read_after_a_capture_drops_the_frame` |  |
| Other displays are recorded, obey the same pause and focus guards, and are masked too | `tweakie-recorder`: `other_displays_are_recorded_too`, `other_displays_obey_the_pause`, `a_tail_keeps_only_the_returned_windows_display`; the mask is per captured monitor | Two monitors: the excluded app is left out of both displays' frames |
| Settings stores stable ids and flags what it cannot match | `tweakie-app`: `an_old_name_list_migrates_to_legacy_entries`, `a_legacy_text_resolves_only_when_it_is_one_running_apps_id`, `a_path_id_is_normalized_for_the_platform`, `an_entry_without_a_label_shows_its_id`, `denied_apps_are_trimmed_and_deduplicated`, `only_a_missing_path_id_is_flagged` | Settings: the picker lists running apps with window counts; a legacy entry is tied to the app when its text is exactly one running app's id, else marked name-only; a stored path that no longer exists is flagged |
| Tweakie's own windows are never captured or named | `tweakie-recorder`: `tweakie_windows_leave_no_frame_or_event`, `a_click_just_before_tweakie_is_seen_in_front_is_dropped`, `a_tail_stops_when_focus_comes_back_to_tweakie`, `a_tail_while_tweakie_stays_in_front_is_empty` | Windows: CCD/WDA_EXCLUDEFROMCAPTURE in `driver-windows/src/screenshot.rs`; ask once and check no Tweakie frame is in the timeline |
| Buffer and tails are never written to disk or history | `tweakie-contracts`: `recent_activity_and_earlier_screens_are_described`, `tails_are_described_but_never_kept_in_history`; `tweakie-runtime`: `a_finished_turn_writes_no_attention_or_tail_detail_to_history` | Ask once with recent activity, close the app, inspect `history.json`: only `contextDescription`, no frames, tail blocks or attention lines |
| A screenshot never reaches history | `tweakie-contracts`: `tails_are_described_but_never_kept_in_history` (screenshot fact kept, bytes not); `tweakie-runtime`: `a_finished_turn_writes_no_attention_or_tail_detail_to_history`; `ConversationTurn` has no image field by construction |  |
| Capture stays on the device | No network client in `tweakie-recorder`; only the chosen provider receives the packet | Check the provider is the one configured in Settings |

Run the automated gate with:

```bash
cargo test -p tweakie-recorder
cargo test -p tweakie-tools                   # capture_context's text exclusion
cargo test -p tweakie-driver                  # the shared ExcludedApps policy
cargo test -p tweakie-driver-windows          # Windows only; the crate is empty elsewhere
cargo test -p tweakie-driver-windows the_session_state_can_be_read -- --ignored
cargo test -p tweakie-contracts
cargo test -p tweakie-runtime
cargo test -p tweakie-app
```

## Windows-specific notes

- **There is no Secure Input equivalent on Windows.** The lock screen is the pause state; a
  password field inside a normal window does not stop recording. This is documented in
  `docs/windows-driver.md` and PR #125; the Settings copy says "on macOS" for password fields.
  A UI Automation `IsPassword` pause is not implemented.
- `capture_pause` reads `WTSQuerySessionInformationW` on every tick; only an explicit
  `WTS_SESSIONSTATE_UNLOCK` resumes, and a failed query fails closed.
- The excluded list stores the executable path (`FocusedApp::id`) as the stable key. Settings
  lists the driver's `running_apps()` so the path does not have to be typed; AUMID is not exposed
  by the driver yet (`docs/windows-driver.md`). A name saved before stable ids still matches by
  display name and is flagged name-only in Settings.
- Tweakie's own windows are excluded from frames twice: `WDA_EXCLUDEFROMCAPTURE` on capture and
  the Recorder's own-pid check.

## Manual Windows run (before a release)

1. `cargo run -p tweakie-probe -- --attention 8` with a window switch and a click: the clip has
   frames, focus events and a click, and no Tweakie window.
2. Run `cargo run -p tweakie-probe -- --attention 8 --deny "Notepad"` with Notepad focused
   for the whole run (`--deny` takes the executable path or the display name, and repeats): the
   clip keeps frames of the rest of the screen, has no event that names Notepad, and carries the
   generic "excluded" note. Then run one more time, still with `--deny "Notepad"`: start with
   Notepad focused for about 3 s, then switch to an allowed app and keep working there for the
   rest. The note is there, the printed `event:` lines never name Notepad, and nothing from the
   excluded stretch comes back.
3. Start `cargo run -p tweakie-probe -- --attention 15`, press Win+L immediately, wait about
   5 s, unlock: no printed `frame:` or `event:` line falls between the lock and the unlock (each
   line says how long before the snapshot it happened, and events are not printed past a crash).
   The probe prints each main-thread step to stderr before it runs; if it dies instead, the last
   `probe:`/`capture:` line names the step (the recording phase, the clip's snapshot or printing,
   one driver call, attaching the clip, the Recorder stop or the packet print) — add it to #149.
   The Recorder's own thread is not instrumented, so a crash there can show the main thread's
   marker instead.
4. Ask once with recent activity on; close the panel; open `history.json`: the turn has a
   `contextDescription`, no image bytes, no `after_asking` block and no timeline.
