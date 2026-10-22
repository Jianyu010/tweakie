Closes #<!-- issue number: issue first, PR next (AGENTS.md §10) -->

## What and why

<!-- One concern per PR. Link the spec/plan/ADR if there is one. -->

## Checklist

- [ ] Platform evidence (ADR-0005; CI is Linux only): `make check-mac` passes on a Mac if this
  touches `Sources/`, `Tests/`, `Package.swift` or `crates/tweakie-driver-macos`; `tweakie-probe`
  output from Windows is below if it touches `crates/tweakie-driver-windows`; otherwise n/a.
  Not run? Say so and ask a maintainer.
- [ ] Docs updated in this PR where behavior changed: `README.md`, `ARCHITECTURE.md`, a status
  entry file in `docs/status/` (`AGENTS.md` §2; never §2 itself)
- [ ] Changes an invariant, a boundary or the stack? ⇒ new ADR in `docs/adr/`
- [ ] Open as a draft until ready; marking it ready lets it merge itself once tier 1 and the AI
  review pass and each review finding is answered (add `pr/hold` to stop that)
