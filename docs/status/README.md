# Status entries

Each change worth knowing adds one file here, in the PR that makes the change (AGENTS.md §2, §10).
One file per entry means two PRs never edit the same lines, so a merge to `main` does not put
every other open PR into conflict.

- **Name:** `YYYY-MM-DD-<slug>.md`: the date, then a few words, e.g.
  `2026-10-21-repo-skeleton.md`. Only names that start with a date are entries.
- **Text:** one bullet, written like the rest of AGENTS.md (wrapped at 100 columns):

  ```markdown
  - 2026-10-21 — **What is now true (#n)**: the details, with the issue.
  ```

  A text that does not start with its dated bullet gets the date of the file name.
- **Never** edit AGENTS.md §2's list by hand, and never edit or delete another PR's entry file.

There is no nightly bot yet: entries are folded into AGENTS.md §2 and moved to `docs/status-log.md`
by hand, for now. Until then, this folder holds the changes since the last fold.
