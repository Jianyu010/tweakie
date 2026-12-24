# Labeling Standard

Labels drive automation in this repo. Every agent and every human follows this standard. Do not
invent labels outside the axes below; repo-specific values are allowed only for `area/*`.

Adapted from the PPMA labeling standard. Not imported yet: the `area/*` values (they follow the
component split of an architecture document Tweakie does not have yet, #27), the `gate/*` labels
and the automation-only `pr/*` labels, and unattended AI pickup.

## Conventions

- Format: `axis/value`, lowercase kebab-case.
- One color per axis (see the manifest).
- Cardinality is enforced by the label-lint workflow (`.github/workflows/label-lint.yml`):
  - one or more: `type/*`, `source/*`
  - exactly one: `priority/*`
  - zero or one: `size/*`, `agent/*`
  - zero or more: `area/*`, `status/*`
- Minimum on every issue: `type/*` + `source/*` + `priority/*`. An issue missing any of them gets
  `status/triage` automatically and must not be worked on.
- New issues are labeled by the auto-label bot (`.github/workflows/auto-label.yml`) unless a
  human labeled them first. Correct its labels when they are wrong; it does not label again.
- Milestones (M0 foundation … M4 bridges) are GitHub milestones, not labels.

## Issue labels

### `type/*` — what the issue is about (one or more)

An issue may carry several types when its requirements are mixed (common for human-filed issues,
e.g. `type/feature` + `type/docs`).

| Label | Meaning |
|---|---|
| `type/bug` | Wrong behavior vs. intended or documented behavior |
| `type/perf` | Same behavior, faster or cheaper (latency, memory, tokens, cost) |
| `type/feature` | New capability that does not exist yet |
| `type/enhancement` | Improvement to an existing capability, not performance-related |
| `type/refactor` | Internal restructuring with no behavior change |
| `type/test` | Test coverage, flaky tests, test infrastructure |
| `type/ci` | Build, CI, tooling, dev environment |
| `type/docs` | Documentation only |
| `type/security` | Vulnerability or hardening (permissions, credentials, captured data) |
| `type/chore` | Dependency bumps, housekeeping |
| `type/research` | Investigation or verification; the outcome is findings, not code |
| `type/decision` | A direction must be chosen before dependent work proceeds |

`type/research` and `type/decision` are Tweakie additions: the project is early and many issues
are surveys, verifications or open choices. A `type/decision` issue usually also carries
`agent/human-only`.

### `source/*` — where the issue was found (one or more)

An issue found independently on several occasions carries every source. Each extra source is
evidence the issue matters, and a reason to re-check its priority.

| Label | Meaning |
|---|---|
| `source/incidental` | Discovered while working on something unrelated |
| `source/planned` | Roadmap or deliberately scoped work |
| `source/review` | Raised in a PR review, out of that PR's scope |
| `source/ci` | Surfaced by a CI failure on the default branch |
| `source/user` | Reported by a human user or maintainer |
| `source/routine` | Found by a scheduled audit (deps, security sweeps) |

### `priority/*` — urgency (exactly one)

| Label | Meaning | Handling |
|---|---|---|
| `priority/critical` | Default branch broken, data loss, security hole, blocked work | Drop everything; notify a human |
| `priority/high` | Significant impact | Next in line |
| `priority/medium` | Normal backlog | Default when unsure |
| `priority/low` | Nice to have | Only when nothing higher is open |

### `blocker` — release gating (flag, combinable with any priority)

Must be closed before the next release or milestone. Orthogonal to priority: priority is *when*,
blocker is *whether we can ship without it*.

### Optional axes

| Label | Meaning |
|---|---|
| `area/<component>` | Component or subsystem; values are repo-specific (none defined yet, #27) |
| `size/s` | Roughly under an hour |
| `size/m` | Roughly half a day |
| `size/l` | Needs a design or plan before implementation |
| `agent/ok` | Maintainer opt-in to unattended work |
| `agent/human-only` | Needs a human decision; agents must not implement it |

### `status/*` — issue lifecycle

| Label | Set by | Meaning |
|---|---|---|
| `status/triage` | Automation | A required axis is missing |
| `status/claimed` | The agent starting work | Prevents two agents taking the same issue |
| `status/blocked` | Agent or human | Waiting on another issue/PR (link it in a comment) |
| `status/needs-info` | Agent or human | Cannot proceed without clarification |

Duplicate / won't-fix use GitHub close reasons, not labels.

## PR labels

PRs must link an issue (`Closes #N`). PRs inherit type and priority from the issue; their own
labels describe state.

| Label | Set by | Meaning |
|---|---|---|
| `pr/needs-human` | Auto-fix | Auto-fix gave up (N attempts or unresolvable conflict); the agent loop stops |
| `pr/hold` | Humans only | Auto-merge must not merge, even if green |
| `ai-review` | Collaborators only (`write`, `maintain`, `admin`) | Request or force the OpenCode review of an outsider's PR by hand; persists across commits and is not limited by the author's quota. A label added by anyone else is removed (ADR-0015) |
| `pr/docs-approved` | Collaborators only (`write`, `maintain`, `admin`) | Confirm the narrow public-docs scope for automatic merge; a label added by anyone else is removed and new pushes, base changes, reopening or removal invalidate the confirmation |

## Rules for agents

1. When filing an issue, always set `type/*`, `source/*`, `priority/*`. Set every `type/*` that applies; do not drop one to fit a single label. If unsure of priority, use `priority/medium` and say so in the body. Add `size/*` when you can tell.
2. Issues you discover while working on something else are `source/incidental`; file them, do not fold them into the current PR. Search open issues first: if the issue already exists, do not file a duplicate. Add your `source/*` label (if new) and the matching `type/*` (if new), and comment with where you hit it and why it matters to that work. If that raises the impact, propose a priority change in the comment; raise it yourself only up to `priority/high`.
3. Before you start work on an issue, refetch it: if it is assigned to someone else, do not start; comment and leave it to them. Otherwise assign it to the developer you work for (the person whose account or session you act for) and add `status/claimed`, then refetch and confirm you are the only assignee. Remove both if you abandon the work.
4. Never add or remove `pr/hold`, `ai-review`, `pr/docs-approved`, `agent/ok`, `agent/human-only`, or `blocker` on your own judgment. File `priority/critical` only with concrete evidence and flag a human.
5. Never set `pr/needs-human` by hand; it belongs to automation.
6. Do not create labels outside this standard. If a new `area/*` value is needed, add it to the manifest below in the same PR.

## Manifest

Source of truth for label names, colors and descriptions. `scripts/sync-labels.sh` reads this
table (`gh label create --force`); `scripts/ci_autolabel.py` offers the model only the
`type/*`, `source/*`, `priority/*`, `area/*` and `size/*` rows (never `priority/critical`).

| Label | Color | Description |
|---|---|---|
| type/bug | 1D76DB | Wrong behavior vs. intended behavior |
| type/perf | 1D76DB | Faster or cheaper, same behavior |
| type/feature | 1D76DB | New capability |
| type/enhancement | 1D76DB | Improvement to existing capability |
| type/refactor | 1D76DB | Restructuring, no behavior change |
| type/test | 1D76DB | Tests and test infrastructure |
| type/ci | 1D76DB | Build, CI, tooling |
| type/docs | 1D76DB | Documentation only |
| type/security | 1D76DB | Vulnerability or hardening |
| type/chore | 1D76DB | Dependencies, housekeeping |
| type/research | 1D76DB | Investigation or verification |
| type/decision | 1D76DB | A direction must be chosen first |
| source/incidental | 5319E7 | Found while working on something unrelated |
| source/planned | 5319E7 | Roadmap or scoped work |
| source/review | 5319E7 | Raised in PR review, out of scope there |
| source/ci | 5319E7 | CI failure on the default branch |
| source/user | 5319E7 | Reported by a human |
| source/routine | 5319E7 | Found by scheduled audits |
| priority/critical | B60205 | Drop everything; notify a human |
| priority/high | D93F0B | Next in line |
| priority/medium | FBCA04 | Normal backlog |
| priority/low | 0E8A16 | Nice to have |
| blocker | 000000 | Must close before next release/milestone |
| size/s | BFD4F2 | Under ~1 hour |
| size/m | BFD4F2 | ~Half a day |
| size/l | BFD4F2 | Needs a design first |
| agent/ok | 0E8A16 | Agents may implement unattended |
| agent/human-only | D876E3 | Needs a human decision |
| status/triage | EDEDED | Missing a required label |
| status/claimed | EDEDED | Someone is working on it |
| status/blocked | EDEDED | Waiting on another issue/PR |
| status/needs-info | EDEDED | Needs clarification |
| pr/needs-human | D93F0B | Auto-fix gave up |
| pr/hold | B60205 | Do not merge |
| ai-review | 0E8A16 | Collaborator requests the AI review |
| pr/docs-approved | 0E8A16 | Collaborator confirms the narrow public-docs auto-merge scope |
