- 2026-10-23 — **The workflow token cannot be counted on to merge workflow changes (#98)**: it
  merged #42 on 2026-10-21, but GitHub refused its merge of #66 (`rust.yml`) for want of the
  `workflows` permission. A PR that changes `.github/workflows/` needs a `TWEAKIE_MERGE_TOKEN` with
  that permission, or a hand merge while `merge-gate` is green; `AGENTS.md` §9, ADR-0002 and
  `scripts/ci_merge.py` say so.
