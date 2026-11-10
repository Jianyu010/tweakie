# Documentation maintenance

## Navigation and scope

- `AGENTS.md` (and `CLAUDE.md`) holds only stable constitutional principles and entry links.
  Edits require explicit maintainer approval under [change control](change-control.md).
- `README.md` files act as navigation menus. Place a link to `docs/UPDATES.md` near the top, then
  explain what each document covers and when to read it. Do not create separate menu files.
- Add a local `README.md` wherever substantive content requires navigation.
- Keep one canonical home per rule:
  - `docs/protocols/` defines normative architectural constraints and invariants.
  - `docs/procedures/` explains workflow, operational governance, and verification.
  - `docs/adr/` records architectural decisions and historical rationale.
  - `docs/specs/` and `docs/plans/` hold feature designs, specifications, and implementation steps.
  - `docs/lessons/` preserves empirical evidence, operational pitfalls, and findings.
- Keep protocol and lesson directories flat until a category warrants sub-grouping.
- Update affected `README.md` links when topics move. Distinct statuses (`Proposed`, `Accepted`,
  `Implemented`, `Verified`) must be explicitly labeled. History is not normative guidance.

## History without shared-file conflicts

To allow parallel PRs to land without merge conflicts on a single shared changelog:
- Meaningful documentation or architecture changes add a uniquely named fragment in
  `docs/updates/` (e.g., `docs/updates/YYYY-MM-DD-<slug>.md`). Code and feature status bullets
  may also use `docs/status/YYYY-MM-DD-<slug>.md` to preserve compatibility with existing PR checklists.
  Pure formatting or typo fixes need no fragment.
- Never append directly to `docs/UPDATES.md` in routine feature PRs, and do not edit
  `docs/updates/README.md` per entry.
- Each fragment uses links relative to `docs/` (its final consolidated home in `docs/UPDATES.md`)
  and states `- YYYY-MM-DD — **Summary (#issue)**: details...`. Do not invent PR or issue numbers.
- Maintainer-controlled consolidation periodically folds pending fragments:
  - Appends entries to the bottom of `docs/UPDATES.md` in chronological order with
    `<!-- source: YYYY-MM-DD-<slug> -->` markers.
  - Preserves prior `docs/UPDATES.md` bytes as an exact prefix (facilitating caching and clean diffs).
  - Removes consumed fragments in the same reviewed PR that folds them.
  - Pending fragments remain part of readable history until folded.
- Do not rewrite or reorder historical entries. Corrections append a new entry referencing the
  earlier claim. Never put secrets or credentials in status or update entries.

## Lessons

Record lessons in `docs/lessons/*.md` whenever an implementation attempt reveals unexpected behavior,
platform quirks, or performance realities:
- Structure each lesson: context/date, attempt, observed outcome, actionable lesson, and
  evidence/limitations.
- Distinguish measured facts from hypotheses and untested assumptions.
- Update an existing topic file when new evidence arrives rather than creating duplicate files.
- A lesson informs future design and trade-offs, but never silently overrides an accepted protocol.
  Overriding a protocol requires the [change control](change-control.md) process.

## Checks

Before opening a documentation PR, perform the following verification:
1. Verify all relative Markdown links resolve to real files and line anchors.
2. Verify status labels (`Proposed`, `Accepted`, `Implemented`, `Verified`) accurately reflect
   current state.
3. Check stale references when files are moved or refactored.
4. Verify byte-identity between `AGENTS.md` and `CLAUDE.md` (`cmp AGENTS.md CLAUDE.md` or
   `diff -u AGENTS.md CLAUDE.md`).
