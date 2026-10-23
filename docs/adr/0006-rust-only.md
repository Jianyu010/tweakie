# ADR-0006: Rust is the only codebase; the Swift app is removed

- Status: Accepted
- Date: 2026-10-23
- Amends: ADR-0001 (`make check-mac` no longer runs Swift), ADR-0005 (platform-evidence paths)
- Issue: #118

## Context
Two codebases lived in the repo: the Swift v0 (`Sources/`, `Tests/`, `Package.swift`, macOS only)
and the Rust workspace (`crates/`, macOS and Windows) with its Tauri app, `tweakie-app`, meant to
replace the Swift app once it reached parity. The Rust app now runs the whole ask flow on both
platforms and is where all new work (the layered components, the Recorder, the Windows driver)
lands. Keeping the Swift app meant a second build to keep green on a Mac, invariants stated twice
and docs describing two apps. The maintainer decided to focus on Rust only.

## Decision
- Remove the Swift app: `Sources/`, `Tests/`, `Package.swift`, `scripts/bundle.sh`, the `swift`
  Makefile target and the Swift dependabot entry. `git log -- Sources/` keeps the history.
- `tweakie-app` is the app. `make bundle` runs `scripts/bundle-app.sh`.
- `make check-mac` is `check` plus `make rust` (ADR-0001's `swift` step is gone).
- Platform evidence (ADR-0005): `make check-mac` on a Mac when a PR touches
  `crates/tweakie-driver-macos` or `crates/tweakie-app` (CI does not build `tweakie-app` for
  macOS); the Windows rule is unchanged.
- The invariants in AGENTS.md §4 are restated against the Rust code; their meaning is unchanged,
  except that invariant 1 (UI only in the app) names `tweakie-app` and invariant 9 drops the
  full-Xcode requirement, which only SwiftUI needed.

## Consequences
- One app, one build, one set of docs. The Rust crates keep the formats the Swift app wrote
  (`history.json`, the Keychain service and accounts), so an existing install's data still loads.
- Comments in `crates/` that say "port of `X.swift`" now point at files that exist only in git
  history.
- Nothing ships to users from Swift any more: until `tweakie-app` is packaged for release, users
  build it with `scripts/bundle-app.sh`.
