- 2026-10-21 — **What `TWEAKIE_MERGE_TOKEN` is for, corrected (#48)**: the workflow token can merge
  PRs that change `.github/workflows/` (it merged #42); without the token, the bot's merges start no
  push workflows, so `main` gets no CI run for them. ADR-0002 and AGENTS.md said otherwise.
