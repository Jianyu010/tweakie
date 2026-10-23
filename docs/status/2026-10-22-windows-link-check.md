- 2026-10-22 — **CI links the Windows target (#65)**: `rust.yml` builds every crate and test
  binary for `x86_64-pc-windows-msvc` with cargo-xwin on the Linux runner (MSVC CRT/SDK cached
  in the runner's `$HOME`, `rust-lld` as `lld-link`). Nothing Windows runs in CI (no Wine), so
  PRs touching the Windows driver still paste the `tweakie-probe` output (docs/windows-driver.md).
