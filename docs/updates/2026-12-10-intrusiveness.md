- 2026-12-10 — **The live cases record time-to-context and intrusiveness (#553)**. Two
  reproducible samples now come out of the existing Windows ask path, with no thresholds, tuning
  or CI gate. Time-to-context is the metric the runner already took: `capture_seconds`, the
  interval from the moment the hotkey would fire (the ask step's start) to the packet being
  ready to answer from — snapshot, capture and attention included. It is reported per attempt
  and as a median, unchanged.

  Intrusiveness is four per-attempt counts sampled around that same capture. `focus_changes`
  comes from the driver's listen-only foreground watch (`EVENT_SYSTEM_FOREGROUND` on Windows);
  `cursor_moves` from its listen-only pointer watch, which reports at most about once per 50 ms
  while the pointer moves; `modal_dialogs` is the number of visible, non-minimized, enabled
  top-level windows whose owner is disabled and whose process is the app in front as the ask
  starts — Windows' own sign of an open modal dialog — with Tweakie's own windows and cloaked or
  tool surfaces left out. `blocked_keys` stays `null`: the input hook never
  sees keyboard events, so the runner reports it unknown rather than inventing a zero. Every
  count that the platform cannot observe is likewise `null`, never guessed, including the modal
  count when the app in front cannot be read.

  The watches start before the capture timer and are released after the packet, so a count
  covers exactly the interval the capture ran and nothing from the step's setup. The interval is
  shared with whatever the user does meanwhile, so a count is "observed during the ask", not a
  claim of who caused it; in a scripted case nobody moves the pointer, so a nonzero count points
  at the capture path itself. The counts appear in `run.json` beside `capture_seconds`, and the
  case medians take the median over the attempts that have a value.

  `probe-cli intrusion [--seconds <1-600>] [--pid <pid>]` samples the same counts outside the
  runner: it starts both watches, prints nothing else while it samples for the requested wall
  time, then prints the three counts and releases the watches. It never changes focus, moves the
  pointer, sends or blocks a key, and prints no app name, window title or other text. `--pid`
  narrows the modal count; without it the app in front at the start is used, as the runner uses
  the captured app, and the count is unknown when that app cannot be read.

  **Sample (Windows 11, 2026-12-10).** Three attempts of the existing `read-screen/notepad-text`
  case through the local OpenAI-compatible gateway (a local-only shim in front of the Responses
  gateway), with GLM-5.3 answering and judging, printed `capture_seconds` 2.2305, 1.7155
  and 1.7411 s (median 1.7411), `focus_changes` 0, `cursor_moves` 0 and `modal_dialogs` 0 in
  every attempt, with `blocked_keys` unknown; `front_app`, `capture_issues` and `screenshot`
  passed in all three. The answer's first token took 11.82 and 12.53 s in the two attempts that
  reached the model; one attempt stopped at a gateway 502 before any token. The case still
  failed on the model's answer to the picture question, not on the capture: the sample is the
  metrics, and it is the same for any verdict. On this image Notepad is the packaged build, so
  the local run pointed the case's `setup.allow` at the executable path the OS reports for that
  process (the committed entry names the classic System32 stub); that local edit was not
  committed and no document title, name or text enters the output.

  A probe sample with five synthetic pointer-move events over six seconds printed
  `focus_changes=0 cursor_moves=5 modal_dialogs=0`; a second with one app activation printed
  `focus_changes=1 cursor_moves=0 modal_dialogs=0`. Both show the counters follow observed
  events instead of staying at zero by construction.

  Unit tests cover a driver without the watches leaving both counts unknown, watched events
  counted and both watches released on drop, and the case medians taking the median of counts
  while unknowns stay out. The ask-modes scenario (#443) already carries its nightly
  `single-turn-unchanged` case; this change adds no scenario or case.

  The local gates pass after merging current `main`: `cargo fmt --all --check`; `cargo clippy
  --workspace --all-targets --locked -- -D warnings`; `cargo test --workspace --locked` (2,410
  passed); and, with `PYTHONUTF8=1 py -3.12`, `scripts/ci_layers.py` (19 crates),
  `scripts/ci_i18n.py` (618 keys), `scripts/ci_usecases.py` (7 scenarios, 50 cases) and the
  script tests (366 passed).
  - Closes [#553](https://github.com/Jianyu010/tweakie/issues/553); refs #443.
