- 2026-10-30 — **Drill-down handles and `context.expand` (#4)**: the assembler stores every item
  that survives the empty and duplicate checks in `tweakie-store::evidence_cache` in full before
  the token fit, and the bundle carries the handle the cache mints, `h-<session>-<n>`. The cache
  holds one conversation in memory only (invariant 4), capped with LRU at 64 items or 32 MiB; a
  clear — a hotkey ask, a new conversation or a resume — starts a new session id, so a stale
  handle never reaches later evidence. An insert also carries the session the ask began in, and a
  blocking hunt abandoned by that switch has its insert refused. One assembly is admitted as a
  batch that evicts older entries only, so an assembly larger than the cap still hands back
  resolvable handles. `Hunter::expand(handle, budget, target)` returns the cached item
  re-trimmed by the same fit (text may be cut again, an image is whole or dropped), without
  minting a new handle; an unknown, evicted or cleared handle is `IssueKind::Expired`. The Runtime
  owns the cache for the ask flow and routes an API provider's expand through it; Claude Code
  stays read-only. The item-schema spec, the layered spec and `ARCHITECTURE.md` describe it.
