- 2026-12-09 — **The read, act and refusal capabilities are repeatable on a real Windows desktop
  through the use-case runner (#520)**.
  A use-case case can now name its live inputs in `[setup]` and run steps against the real
  desktop instead of a recorded packet. `policy` names a policy fixture, copied into the run's
  own guard directory, so a case exercises grants, budget and the e-stop without reading or
  writing the user's policy. `binding` names the app the case is allowed to act in; the run
  refuses to start if the app in front is not that app. `snapshot` names a fixture that resolves
  the fixture app's controls by platform role and name (or by position within a role when the
  provider exposes no names), and holds each one to the actions and state it declares. Node
  identities always come from the live tree; a fixture never carries a runtime id, so a case
  cannot silently keep acting after the tree changes shape. A missing, ambiguous, unaddressable
  or fallback-identity control, a control that does not advertise the declared verb, or one that
  does not report the declared state fails the snapshot step.

  The new steps are `snapshot` (a labelled accessibility-tree read), `read` (a bounded read
  through an earlier reference, expected recovered or refused as a named issue), and an `act`
  form that names a fixture control, a verb and the expected receipt outcome or refusal. A
  case that only uses these steps is a checks-only case: it needs no question, no judge and no
  model call, and reports its per-step result directly. Windows copies of `.ps1` fixtures run
  with `-NoProfile -ExecutionPolicy Bypass -Sta -File`, so the committed fixture app opens
  without depending on the machine's execution policy.

  The committed fixture app is a synthetic PowerShell WinForms window with fixed names for a
  checkbox, radio button, tab control, tree, text field and button. The live cases bind to it,
  open it through the runner and act only inside it; none touches a real document or another
  application. The tab items expose neither a runtime nor an automation identity through this
  provider, so the tab stays a documented use case; the tree's child item is addressable and
  is the verified `select` target.

  **Live evidence (Windows 11, 2026-12-09).** Each case was run with
  `usecase run --case cua-act/<case> --no-agent` after `cargo build -p usecase`; each printed a
  per-case `PASS`; the nine cases:

  - `live-read-recover` — a reference from a superseded snapshot recovers with one bounded
    re-read and a note that the earlier reference expired.
  - `live-node-capabilities` — every fixture control resolves exactly once with its advertised
    verbs and declared state.
  - `live-toggle-checkbox` — toggle dispatches and the observed toggle state flips;
    `verified=true`.
  - `live-select-tree-item` — select dispatches and the observed selection flips;
    `verified=true`.
  - `live-expand-collapse-tree` — collapse and expand each dispatch and verify the observed
    expansion state.
  - `live-act-after-recovery` — after a second snapshot expires the first, a recovering read
    re-reads the node, and a following act with no snapshot label resolves the fixture alias in
    that recovered tree, toggles the checkbox and verifies the observed flip.
  - `live-refusals` — an expired reference is refused as `Expired` and a verb the node does not
    advertise as `Unsupported`; neither dispatches.
  - `live-no-grant` — a default-deny policy asks for authorization and nothing dispatches.
  - `live-e-stop` — a policy with the e-stop set refuses with `PermissionDenied` naming the
    stop, and nothing dispatches.

  The overall run verdict prints `BLOCKED` because these cases are on probation, so they run but
  do not count, and the run used no agent or judge. The per-case verdicts above are the result;
  this is not a pass of the excluded-counted set. There is no nightly Windows desktop: every live
  case is weekly and selected by a person on Windows, and CI never runs a real desktop. On other
  platforms the runner marks them `BLOCKED (platform)`. A radio button in the same fixture
  reports `select`, but its provider did not change its selected state after a dispatched
  select, so the case that proves a verified select uses the tree item instead; the earlier
  observation of that radio behaviour is unchanged.

  The local gates pass: `cargo fmt --all`; `cargo clippy --workspace --all-targets --locked --
  -D warnings`; `cargo test --workspace --locked`; and, with `PYTHONUTF8=1 py -3.12`,
  `scripts/ci_layers.py`, `scripts/ci_i18n.py`, `scripts/ci_usecases.py` and the script tests.
  - Closes [#520](https://github.com/Jianyu010/tweakie/issues/520).
