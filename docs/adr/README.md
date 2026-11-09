# Architecture Decision Records

Short records of decisions that shape Tweakie. **Do not relitigate an accepted ADR in code or
PRs.** To change a decision, add a new ADR that supersedes it and mark the old one
`Superseded by ADR-NNNN`.

Format: copy `template.md`, next number, kebab-case title.

| ADR | Title | Status |
|---|---|---|
| [0001](0001-ci-runs-make-check.md) | CI runs `make check` and nothing else | Accepted; amended by 0002, 0006 |
| [0002](0002-merge-gate-and-merger.md) | A merge gate and an automatic merger | Accepted; amended by 0005 |
| [0003](0003-rolling-attention-buffer.md) | A rolling, in-memory attention buffer | Accepted; amended 2026-10-29 (#164) |
| [0004](0004-agents-act-only-through-tweakie.md) | Agents act only through Tweakie's `act` tool, behind Guard | Proposed |
| [0005](0005-ai-review-gate.md) | The AI review gates the automatic merge | Accepted; amended by 0006 |
| [0006](0006-rust-only.md) | Rust is the only codebase; the Swift app is removed | Accepted |
| [0007](0007-proposals-not-actions.md) | Ambient proposes; it does not act on its own | Proposed |
| [0008](0008-observation-levels-and-default-deny.md) | Observation levels and default deny | Proposed |
| [0009](0009-artifacts-semantic-actions-injection-last.md) | Artifacts and semantic actions; input injection last | Proposed |
| [0010](0010-ambient-as-l3-component-over-ports.md) | Ambient is an L3 component over ports | Proposed |
| [0011](0011-non-interrupting-execution.md) | Non-interrupting execution first | Proposed |
| [0012](0012-element-identity-in-the-driver.md) | Element identity lives in the driver | Proposed |
| [0013](0013-delivery-outcomes-and-no-retry-once-delivered.md) | Five delivery outcomes; never retry once delivered | Proposed |
| [0014](0014-no-external-computer-use-runtime.md) | No external computer-use runtime as a dependency | Proposed |
| [0015](0015-commands-as-a-third-action-origin.md) | Commands are a third action origin | Proposed |

ADR-0007 … ADR-0015 come from the Ambient Copilot v2 design set
([`docs/specs/2026-11-09-ambient-copilot-v2/`](../specs/2026-11-09-ambient-copilot-v2/)) and are all
Proposed; accepting them is a separate decision.
