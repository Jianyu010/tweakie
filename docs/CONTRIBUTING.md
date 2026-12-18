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
6. **Review and merge.** CI runs `check` and `hygiene`. For a PR from outside the project, a
   collaborator (currently [@Jianyu010](https://github.com/Jianyu010) and
   [@tong493](https://github.com/tong493)) adds the `ai-review` label, and the AI reviewer posts
   findings on the PR's head commit. Fix blocking findings, reply to each finding
   (`F2: fixed in <commit>` or `F2: won't change because ...`) or resolve its thread, and push
   new commits to the branch; the
   label stays and each new commit is reviewed again. When checks pass and the review is clean,
   `merge-gate` turns green and a collaborator merges the PR by hand. PRs from the owner and
   writers merge automatically once green; `pr/hold` stops that.
