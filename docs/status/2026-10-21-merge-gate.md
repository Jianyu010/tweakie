- 2026-10-21 — **Merge gate and automatic merger ported from PPMA (#37)**: `scripts/ci_gate.py`
  posts the `merge-gate` commit status (every required `check,hygiene` run on the head must pass;
  drafts, `pr/hold`, conflicts and a shared head keep it pending) and `scripts/ci_merge.py` merges
  every eligible green PR, oldest first. `gate.yml` and `gate-queue.yml` run on two new trusted runners, `tweakie-merge`, apart from
  the `tweakie-gate` runner that runs PR code;
  `TWEAKIE_MERGE_TOKEN` and `MERGER=dry-run` configure the merger. See ADR-0002.
