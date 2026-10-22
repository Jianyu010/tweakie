- 2026-10-22 — **Protected issues stay open (#82)**: `.github/protected-issues.txt` lists issues
  that must never close, seeded with the use case reservoir #81. PR hygiene fails a PR whose title
  or body uses a closing keyword on one (write `Refs #81`), and `protect-issues.yml` reopens one
  that closes anyway and comments on who or what closed it.
