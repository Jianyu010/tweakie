# Working baseline

Read with [current status](../current-status.md) for every task.

1. Establish requested outcome and authorized scope; inspect affected crates and
   [protocols](../protocols/README.md) before changing code; ask about substantive ambiguity
   ([current status](../current-status.md) open questions) while making routine choices within the
   accepted design.
2. Follow explicit owner instructions and accepted protocols/ADRs. Distinguish proposed
   specs/RFCs (such as unbuilt facades or RFC #198 streams) from accepted and implemented
   constraints. Surface conflicts rather than silently picking the convenient option.
3. Preserve user work and unrelated changes; follow the issue-first workflow
   ([LABELING.md](../../LABELING.md)).
4. Use current [protocols](../protocols/README.md) for normative rules, [ADRs](../adr/README.md)
   for decision rationale, and [lessons](../lessons/README.md) for empirical evidence and pitfalls.
   Read relevant branches rather than the entire tree.
5. Never commit secrets, API keys, or private screen captures. Use fake ports/dependencies for
   ordinary unit tests (`cargo test --workspace`); live model calls require `TWEAKIE_LIVE=1`
   (`cargo test -p model-call live`) or `cargo run -p usecase`.
6. Verify changed behavior and document links. Report exactly what ran (`make check`, `make rust`,
   `make check-mac`, `probe-cli`, `usecase`), distinguish Linux/scoped checks from a full
   macOS/Windows verification, and state remaining gaps.

For accepted-rule changes use [change control](change-control.md). For docs use
[documentation maintenance](documentation-maintenance.md).
