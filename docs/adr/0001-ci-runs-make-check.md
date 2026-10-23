# ADR-0001: CI runs `make check` and nothing else

- Status: Accepted; amended by ADR-0006 (no Swift: `make check-mac` is `check` plus `rust`)
- Date: 2026-10-21

## Context
CI is painful when it runs things developers cannot run locally, or runs them differently. This
repo's CI runs on a self-hosted Linux box (`tweakie-gate`) with no Swift toolchain, and GitHub
hosted runners are billing-blocked, so a Swift build cannot run in CI. The app is a Swift package
with a small set of Python helper scripts under `scripts/`.

## Decision
- `make check` is the full gate and is exactly what CI runs: the Python helper-script tests
  (`python3 -m pytest -q scripts/tests`).
- CI invokes `make check` and nothing else (`ci.yml`).
- The Swift build and tests are the `swift` target (`swift build && swift test`); `make check-mac`
  runs `check` plus `swift`. It is run on a Mac before a PR is marked ready.
- Until a macOS runner exists, Swift is verified on a Mac by hand, not in CI.
- *Amended by ADR-0006: the Swift app and the `swift` target are removed; `make check-mac` runs
  `check` plus `rust`, the full Rust build with `tweakie-app`.*

## Consequences
- If `make check` passes locally, CI passes. A CI-only failure is a bug in the CI setup.
- Swift code is not covered by CI; a broken build is caught when `make check-mac` runs on a Mac.
- A future macOS runner can move `swift` into `check`; this ADR would be superseded.
