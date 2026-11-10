# Status entries

[Documentation updates](../UPDATES.md)

Each change worth knowing adds one file here (or in `docs/updates/`), in the PR that makes the change
(see [docs/procedures/documentation-maintenance.md](../procedures/documentation-maintenance.md) and
[docs/procedures/verification.md](../procedures/verification.md)).
One file per entry means two PRs never edit the same lines, so a merge to `main` does not put
every other open PR into conflict.

- **Name:** `YYYY-MM-DD-<slug>.md`: the date, then a few words, e.g.
  `2026-10-21-repo-skeleton.md`. Only names that start with a date are entries.
- **Text:** one bullet, written like the rest of the documentation (wrapped at 100 columns):

  ```markdown
  - 2026-10-21 — **What is now true (#n)**: the details, with the issue.
  ```

  A text that does not start with its dated bullet gets the date of the file name.
- **Never** edit consolidated logs by hand in feature PRs, and never edit or delete another PR's entry file.

Consolidated history lives in [docs/UPDATES.md](../UPDATES.md) (and historically `docs/status-log.md`).
Entries are folded into `docs/UPDATES.md` following [docs/procedures/documentation-maintenance.md](../procedures/documentation-maintenance.md).
