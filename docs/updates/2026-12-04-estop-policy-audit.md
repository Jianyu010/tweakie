- 2026-12-04 — **P6 e-stop, persisted policy and audit (#468)**. Guard's policy and audit now
  outlive a process. `guard::api::PolicyStore` reads `guard/policy.json` under the app data
  directory; each check compares the file's size and modification time and re-reads only when
  they changed, so a hand edit (a revoked grant, a tightened budget, `stopped: true`) applies to
  the live gate without a restart, and a streaming panel costs one `metadata` call per snapshot,
  not a file read. A missing file is the default-deny policy; a file that cannot be read or
  parsed fails closed to default-deny with a note that follows the file (cleared once it reads
  again), so a typo never widens access. Writes go through a temporary file and a rename. `ActionPolicyPort::set_stopped`
  re-reads the file and writes only the e-stop flag, so a hand edit made while Tweakie runs (a
  revoked grant, say) is kept rather than overwritten; a file deleted while Tweakie runs stays
  default-deny, and an invalid file is left untouched and the stop reports why. A failed write
  leaves the previous value, so the panel and the gate keep describing the policy that is
  actually stored. `Guard::stop`/`resume` report a `SwitchOutcome` (in force, persisted,
  audited), and a failed stop or resume becomes a panel note that names the part that failed —
  saved but not audited, or not saved (the tray and the shortcut have no error surface) — and
  clears once a later change is stored. The tray item's title is refreshed from the gate
  whenever the panel snapshots and again at click time, so a hand edit of `stopped` never leaves
  it naming the opposite action. The file is
  hand-editable — `grants`, `budget`, `irreversible` and `stopped` use the existing contract
  shape, and action permission is still never derived from the capture allowlist.
  `guard::api::AuditLog` appends one `TraceEvent` per JSON line to `guard/audit.jsonl`
  (`create` + `append`, flushed per line, opened on first use), refusing with an issue when the
  path cannot be written so `preflight` stays fail-closed. Lines carry the existing Guard
  decisions only: no screen content, title, URL or body.
  The e-stop gains its surfaces: a fixed Ctrl+Alt+Esc shortcut registered beside the ask hotkey
  (a registration failure is a panel note, not a panic), a tray item whose title follows the
  gate, and a header button in the panel. Stopping sets the runtime flag and the persisted
  policy, drops a pending confirmation, audits the stop and refuses every later check; resuming
  is explicit and audited. An action already inside the engine cannot be recalled, but every
  later check refuses while the stop holds. The panel state gains `actionsStopped` so the card
  and the controls agree, and the app restores a stopped state from the persisted policy at
  startup.
  - Part of [#425](https://github.com/Jianyu010/tweakie/issues/425), #210; refs #16, #462, #466.
  - Still following in P6: the acceptance usecase (`cua-act-*`), and a grant-editing surface;
    grants remain hand-edited in the policy file, as projected policy rather than a new
    configuration language.
