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
| Only explicitly allowed apps contribute text on the ask path, with recent activity off | `tweakie-tools`: `an_excluded_frontmost_app_leaves_no_text_but_keeps_the_screenshot`, `an_app_without_an_identity_leaves_no_text`, `an_unreadable_focus_leaves_no_text`, `a_focus_change_during_the_reads_drops_the_text`, `a_policy_change_during_the_focus_read_discards_the_packet`, `a_policy_change_during_the_selection_read_discards_the_packet`; `tweakie-driver`: `only_allowed_stable_ids_are_captured`, `only_real_policy_changes_bump_the_revision` | Run `cargo run -p tweakie-probe -- --allow "<stable-id>"` with an unallowed app focused: no `app:`, title, URL, selection or cursor line, and no cursor drawn |
| An unallowed app leaves no name, title, input or tail detail in recent activity | `tweakie-recorder`: `an_empty_allowlist_leaves_no_app_name_or_input`, `an_excluded_app_records_safe_frames_but_leaves_no_name`, `revoking_the_frontmost_app_clears_at_once`, `revoking_access_scrubs_data_from_that_app`, `a_policy_change_during_capture_drops_the_stale_frame`, `a_click_in_a_denied_app_between_polls_is_dropped`, `a_tail_into_an_excluded_app_keeps_safe_frames_without_naming_it`, `a_tail_does_not_name_an_app_excluded_while_it_was_recording` | UC-008 `denied-app` |
| Windows frames keep only the excluded app's visible pixels out | `tweakie-driver-windows`: `visible_parts_keep_only_what_higher_windows_leave`, `a_fully_covered_window_has_no_visible_parts`, `several_occluders_can_leave_a_small_visible_region`, `a_window_is_clipped_to_the_captured_monitor`, `the_occluder_inset_covers_rounded_corners_at_every_dpi` | Probe with the excluded app partly covered: the uncovered part is filled, the covering window stays |
| The mask runs on the full frame before the cursor crop and the scaling | `screenshot.rs` masks the frame first, takes `optional_crop` from the full-resolution image and then scales; the window list is sampled before and after the frame and both are masked | Probe with the cursor over the excluded app: no crop and no excluded pixels |
| macOS captures only explicitly allowed windows | `screen.rs` builds `SCContentFilter(display, includingWindows: allowed)`; unknown owners and blank bundle ids are never included; `tweakie-driver`: `tweakie_is_excluded_even_when_its_id_is_allowed`; `tweakie-driver-macos`: `allowlist_capture_live` | macOS: put an unallowed app beside an allowed one and ask; only the allowed app is in the screenshot |
| An unreadable focus holds recording off rather than guess | `tweakie-recorder`: `an_unreadable_focus_holds_recording_off`, `a_failed_focus_read_after_a_capture_drops_the_frame` |  |
| Other displays are recorded, obey the same pause and focus guards, and are masked too | `tweakie-recorder`: `other_displays_are_recorded_too`, `other_displays_obey_the_pause`, `a_tail_keeps_only_the_returned_windows_display`; the mask is per captured monitor | Two monitors: the excluded app is left out of both displays' frames |
| Settings grants stable ids with per-app switches and fails closed on migration | `tweakie-app`: `old_denied_apps_never_become_allowances`, `a_loaded_allow_list_drops_invalid_entries_and_duplicates`, `a_path_id_is_normalized_for_the_platform`, `an_entry_without_a_label_shows_its_id`, `allowed_apps_are_trimmed_and_deduplicated_by_stable_id`, `a_name_only_grant_is_rejected`, `loaded_excessive_grants_fail_closed`, `history_replay_requires_the_same_allowlist` | Settings: running apps appear with switches; saved offline grants stay visible; there is no typed-name flow; turning access off clears the buffer and open captured context |
| Tweakie's own windows are never captured or named | `tweakie-recorder`: `tweakie_windows_leave_no_frame_or_event`, `a_click_just_before_tweakie_is_seen_in_front_is_dropped`, `a_tail_stops_when_focus_comes_back_to_tweakie`, `a_tail_while_tweakie_stays_in_front_is_empty` | Windows: CCD/WDA_EXCLUDEFROMCAPTURE in `driver-windows/src/screenshot.rs`; ask once and check no Tweakie frame is in the timeline |
| Buffer and tails are never written to disk or history | `tweakie-contracts`: `recent_activity_and_earlier_screens_are_described`, `tails_are_described_but_never_kept_in_history`; `tweakie-runtime`: `a_finished_turn_writes_no_attention_or_tail_detail_to_history` | Ask once with recent activity, close the app, inspect `history.json`: only `contextDescription`, no frames, tail blocks or attention lines |
| A screenshot never reaches history | `tweakie-contracts`: `tails_are_described_but_never_kept_in_history` (screenshot fact kept, bytes not); `tweakie-runtime`: `a_finished_turn_writes_no_attention_or_tail_detail_to_history`; `ConversationTurn` has no image field by construction |  |
| Capture stays on the device | No network client in `tweakie-recorder`; only the chosen provider receives the packet | Check the provider is the one configured in Settings |

Run the automated gate with:

```bash
cargo test -p tweakie-recorder
cargo test -p tweakie-tools                   # capture_context's text exclusion
cargo test -p tweakie-driver                  # the shared CapturePolicy allowlist
cargo test -p tweakie-driver-macos allowlist_capture_live -- --ignored  # macOS, writes /tmp/tweakie-allowlist-test.jpg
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
- The allowlist stores the executable path (`FocusedApp::id`) as the stable key. Settings lists
  the driver's `running_apps()` with switches, including minimized apps, so the path does not have
  to be typed; a path that no longer exists is flagged and cannot match until the user enables the
  app's new path. Empty and unreadable identities are denied (#177).
- Tweakie's own windows are excluded from frames twice: `WDA_EXCLUDEFROMCAPTURE` on capture and
  the Recorder's own-pid check.

## Manual Windows run (before a release)

1. `cargo run -p tweakie-probe -- --attention 8 --allow "C:\\path\\to\\first.exe" --allow "C:\\path\\to\\second.exe"`
   with a window switch between those two apps and a click: the clip has frames, focus events and
   a click, and no Tweakie window.
2. Run `cargo run -p tweakie-probe -- --attention 8 --allow "C:\\path\\to\\allowed.exe"` with an
   unallowed app focused for the whole run (`--allow` takes the executable path and repeats):
   the clip keeps only safe frames, has no event that names the app, and carries the generic
   "excluded" note. Then run one more time with the same allowance: start with the unallowed app
   focused for about 3 s, switch to the allowed app and keep working there. The note is there, the
   printed `event:` lines never name the unallowed app, and nothing from its stretch comes back.
3. Start `cargo run -p tweakie-probe -- --attention 15 --allow "C:\\path\\to\\allowed.exe"`,
   press Win+L immediately, wait about 5 s, unlock: no printed `frame:` or `event:` line falls
   between the lock and the unlock (each line says how long before the snapshot it happened, and
   events are not printed past a crash).
   The probe prints each main-thread step to stderr before it runs; if it dies instead, the last
   `probe:`/`capture:` line names the step (the recording phase, the clip's snapshot or printing,
   one driver call, attaching the clip, the Recorder stop or the packet print) — add it to #149.
   The Recorder's own thread is not instrumented, so a crash there can show the main thread's
   marker instead.
4. Ask once with recent activity on; close the panel; open `history.json`: the turn has a
   `contextDescription`, no image bytes, no `after_asking` block and no timeline.
