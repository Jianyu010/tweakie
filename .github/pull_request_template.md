Closes #<!-- issue number: issue first, PR next (AGENTS.md §10) -->

## What and why

<!-- One concern per PR. Link the spec/plan/ADR if there is one. -->

## Checklist

- [ ] `make check-mac` passes on a Mac (CI runs `make check` only; it has no Swift)
- [ ] Docs updated in this PR where behavior changed: `README.md`, `ARCHITECTURE.md`, a status
  entry file in `docs/status/` (`AGENTS.md` §2; never §2 itself)
- [ ] Changes an invariant, a boundary or the stack? ⇒ new ADR in `docs/adr/`
- [ ] Open as a draft until ready; once `make check-mac` passes, marking it ready lets a green PR
  merge itself (add `pr/hold` to stop that)
