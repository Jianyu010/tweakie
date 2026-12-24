# Contributing to Tweakie

[English](CONTRIBUTING.md) · [简体中文](CONTRIBUTING.zh-Hans.md)

Read [AGENTS.md](../AGENTS.md) first for repository rules.
[verification.md](procedures/verification.md) covers local checks and platform evidence.

## Ways to contribute

Code, documentation, tests and use cases, bug reports and ideas, translations
([i18n](i18n/README.md)). You do not need both macOS and Windows: contributing to only one platform
is fine. Build and verify on the system you have, and say in the PR what you could not run.

## Workflow

1. **Find or open an issue.** Search existing issues first; if none fits, open one describing the
   problem or idea. Comment on it if you plan to work on it. One issue per problem; file anything
   unrelated separately.
2. **Create a branch** off `main`, named `<type>/<short-desc>` (for example
   `fix/windows-hotkey-repeat`).
3. **Write the change.** One PR solves one problem. Keep to the boundaries in
   [AGENTS.md](../AGENTS.md); bug fixes start with a failing test. Run `make check` and `make rust`
   before pushing; on Windows, run the commands from the Makefile with `py -3` instead of `make`.
4. **Commit.** Use a Conventional Commit title (`type(scope): summary`) and explain why in the
   body; reference the issue (`Refs #N`). Set your git name and email so commits carry your
   authorship; mark co-authors with `Co-Authored-By:`.
5. **Push and open a PR** against `main` using the PR template. The PR title is also a Conventional
   Commit and the description must include `Closes #N` and platform evidence. Open it as a draft
   while work is in progress.
6. **Review and merge.** CI runs `check` and `hygiene` (plus `Rust` when Rust files change)
   directly on GitHub-hosted runners. PRs from the owner and writers keep the internal flow: tier 1
   passes, the AI review runs on the head, and a green `merge-gate` merges automatically.

   External contributions are governed as follows:
   - At most 2 open PRs per external author (drafts included). A PR opened over that limit is
     closed with a comment and its branch is kept.
   - A PR that changes CI definitions (`.github/`, a root `GNUmakefile`/`makefile`/`Makefile`,
     `scripts/ci_*.py`, `scripts/__init__.py`, `scripts/tests/`, `pytest.ini`/`pyproject.toml`/
     `setup.cfg`/`tox.ini` at the root or under `scripts/`, or `conftest.py` at the root or under
     `scripts/`) or whose `.github` workflow tree differs from base is not trusted for automatic CI
     results: no automatic approval, review or merge; a maintainer reviews it by hand.
   - CI workflow runs for external PRs wait for approval. Within the quota (8 CI heads per PR and
     per author in 7 days), the gate approves the current head's tier-1 runs automatically after
     verifying the head, base, source, workflow tree and current `main`.
   - Once tier 1 passes on the exact current head (no draft, no `pr/hold`, no conflict, a unique
     head, base equal to current `main`, and a complete diff of 1–25 files and at most 1000 changed
     lines with a request under 45KB), the gate runs the strict-JSON fork review automatically.
     Review runs are limited to 8 per PR and per author in 7 days, and one external review runs at
     a time. Findings, invalid or truncated output close the automatic route; fix findings and
     push. A collaborator (currently [@Jianyu010](https://github.com/Jianyu010) and
     [@tong493](https://github.com/tong493)) can add `ai-review` to request or force the OpenCode
     review by hand without the author quota; follow its findings and reply to each one
     (`F2: fixed in <commit>` or `F2: won't change because ...`) or resolve its thread.
   - Narrow public docs (`README.md`, `docs/README.md`, `docs/CONTRIBUTING.md`,
     `docs/CONTRIBUTING.zh-Hans.md`; at most 6 files and 200 changed lines; add/modify only, no
     delete/rename/symlink/executable; linked issue) can merge automatically after internal PRs
     only when a collaborator adds the `pr/docs-approved` scope label, the fork review is clean
     and zero-finding, all CI checks pass, and the merge tree and current `main` still match. New
     pushes, base changes, reopening or removing the label invalidate the scope confirmation.
   - Every other external PR is merged by a collaborator by hand once `merge-gate` is green.
   - `pr/hold` stops automatic merging for any PR.
