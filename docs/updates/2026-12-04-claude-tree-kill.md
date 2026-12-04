- 2026-12-04 — **A cancelled ask kills the Claude Code process tree (#476)**. The Claude Code
  backend relied on `kill_on_drop`, which kills only the child Tweakie spawned; the CLI is a
  launcher, so its real work in a grandchild kept running after the ask was cancelled. Each
  spawned CLI — an ask and the `auth status` login check alike — now goes into a tree container
  and an armed guard kills the whole tree when the
  ask's future is dropped. Windows uses a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
  and terminates it on drop; Unix spawns the CLI as its own process-group leader and sends
  `SIGKILL` to the group. A normal child exit disarms the guard, so a later PID/PGID reuse is
  never signalled; on Windows disarming also clears kill-on-close, so closing the job handle
  terminates no surviving descendant (a failure to clear is logged and leaves that backstop in
  place). On Unix the attach verifies the child is its own
  process-group leader before the guard is accepted, and a container that was never attached
  never signals Tweakie's own group. The container is created before the spawn, leaving only the
  assignment after it. A platform that refuses the container leaves `kill_on_drop` as the
  fallback and never fails the ask.
  - Evidence: unit tests cover the armed and disarmed drop; a platform-gated test spawns a child
    that starts a grandchild, drops the guard, and polls until the grandchild is gone.
    `cargo test -p model-call` (118 passed) and clippy with `-D warnings` are green on Windows;
    the Unix path is checked by the macOS-target build and the Mac CI job.
  - Part of [#210](https://github.com/Jianyu010/tweakie/issues/210); refs #425.
