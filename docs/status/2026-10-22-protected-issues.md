- 2026-10-22 — **Protected issues stay open (#82)**: `.github/protected-issues.txt` lists issues
  that must never close, seeded with the use case reservoir #81. PR hygiene fails a PR whose title
  or body uses a closing keyword on one (write `Refs #81`), and `protect-issues.yml` (on the trusted
  `tweakie-merge` runners) reopens one that closes anyway and comments on who or what closed it.
  Hygiene enforces the base branch's list, and a PR that drops an entry needs `Unprotect #n` in
  its body; a sweep that `gate-tick.yml` dispatches hourly reopens closes that fire no event.
