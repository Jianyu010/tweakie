# Architecture Decision Records

[Documentation updates](../UPDATES.md)

Short records of decisions that shape Tweakie. **Do not relitigate an accepted ADR in code or
PRs.** To change a decision, add a new ADR. It can supersede an accepted ADR (mark the old one
`Superseded by ADR-NNNN`) or amend parts of it (mark the old one `amended by ADR-NNNN` and add a
dated amendment note). An amendment written by a still-Proposed ADR is recorded as proposed and
takes effect only when the amending ADR is accepted.

Format: copy `template.md`, next number, kebab-case title.

| ADR | Title | Status |
|---|---|---|
| [0001](0001-ci-runs-make-check.md) | CI runs `make check` and nothing else | Accepted; amended by 0002, 0006 |
| [0002](0002-merge-gate-and-merger.md) | A merge gate and an automatic merger | Accepted; amended by 0005 |
| [0003](0003-rolling-attention-buffer.md) | A rolling, in-memory attention buffer | Accepted; amended 2026-10-29 (#164), 2026-10-30 (#177), and 2026-11-23 (#309) by 0010; amended by 0013 (proposed) |
| [0004](0004-agents-act-only-through-tweakie.md) | Agents act only through Tweakie's `act` tool, behind Guard | Proposed |
| [0005](0005-ai-review-gate.md) | The AI review gates the automatic merge | Accepted; amended by 0006; amended by 0014, 0015 (proposed) |
| [0006](0006-rust-only.md) | Rust is the only codebase; the Swift app is removed | Accepted |
| [0007](0007-media-manager-sqlite-store.md) | An embedded SQLite store for MediaManager history and metadata | Proposed |
| [0008](0008-loopback-media-fetch.md) | A chunked media fetch over the Probe loopback IPC | Proposed |
| [0009](0009-usage-ledger.md) | A third SQLite domain for model-call usage | Proposed |
| [0010](0010-text-first-attention.md) | A text-first attention payload; an event ring and a text ring replace dense frames | Accepted; amends 0003; corrected 2026-12-01 (#426) |
| [0011](0011-static-model-modes-and-call-origins.md) | Static model-call modes and separate call origins | Proposed; amended 2026-12-01 (#425/#426) |
| [0012](0012-background-cua-on-a-bound-window.md) | Background CUA acts only on a bound window, behind an explicit mode | Accepted |
| [0013](0013-capture-at-submit-and-refresh-on-focus-return.md) | Capture the screenshot at submit and refresh the look when focus returns to the panel | Proposed |
| [0014](0014-gate-docs-exemption-trust.md) | The docs-only review exemption covers record docs and trusted authors only | Proposed; amended by 0015 (proposed) |
| [0015](0015-collaborator-ai-review-label.md) | The `ai-review` label replaces the `ready` override; external PRs are merged by a person | Proposed; amends 0005, 0014 |
