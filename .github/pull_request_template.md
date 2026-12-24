Closes #<!-- issue number: issue first, PR next (docs/procedures/change-control.md) -->

## What and why

<!-- One concern per PR. Link the spec/plan/ADR if there is one. -->

## Checklist

- [ ] Platform evidence (ADR-0005, see docs/procedures/verification.md; CI is Linux only):
  `make check-mac` passes on a Mac if this touches `src/driver-macos` or `src/ui`; `probe-cli`
  output from Windows is below if it touches `src/driver-windows`; otherwise n/a.
  Not run? Say so and ask a maintainer.
- [ ] Docs updated in this PR where behavior changed: `README.md`, `ARCHITECTURE.md`, a status or
  update entry file in `docs/updates/` or `docs/status/` (see docs/procedures/documentation-maintenance.md
  and docs/UPDATES.md)
- [ ] Changes an invariant, a boundary or the stack? ⇒ new ADR in `docs/adr/` (docs/procedures/change-control.md)
- [ ] Open as a draft until ready; marking it ready lets a trusted author's PR merge itself once
  tier 1 and the AI review pass and each review finding is answered (add `pr/hold` to stop that).
  Outsider PRs follow the external policy: at most 2 open PRs per author, automatic strict-JSON
  fork review within scope, and a person merges except narrow whitelisted docs with a
  collaborator's `pr/docs-approved` scope label and a clean fork review. `ai-review` asks a
  collaborator to force the internal review; `pr/hold` stops automatic merging (ADR-0015, #642)
