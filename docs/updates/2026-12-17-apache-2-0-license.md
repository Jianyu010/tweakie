- 2026-12-17 — **Apache-2.0 license (#606)**: the repository is public but had no license file,
  so it was legally all rights reserved. Added `LICENSE` with the Apache License 2.0 text
  (matching TeamUp, PPMA and agent-core), set `license = "Apache-2.0"` in `[workspace.package]`
  with `license.workspace = true` in every workspace crate manifest, and added a License section
  to the [README](../README.md). No `CONTRIBUTING.md` was added: [AGENTS.md](../AGENTS.md) and
  `CLAUDE.md` stay the contribution guide, which contributors' agents read automatically.
  Closes #606.
