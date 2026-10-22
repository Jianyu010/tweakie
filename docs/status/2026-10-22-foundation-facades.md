- 2026-10-22 — **Facade crates `tweakie-guard`, `tweakie-recorder`, `tweakie-inference` and
  `tweakie-engines` (#53)**: each has its `api` facade and the module tree of #50 as empty
  modules. Every method returns an `Unsupported` issue: Guard refuses every check, the Recorder
  returns an empty clip, and no engine or model client runs.
