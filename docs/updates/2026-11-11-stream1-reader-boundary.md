- 2026-11-11 — **Stream 1 reader boundary and capability manifest (#224)**: `protocols` now
  exposes `ReaderReport`, which turns a locator, position, attention and a capped content window
  into one `Tier::Text` / `Trust::Untrusted` / `CaptureMethod::Adapter` `Evidence` item without
  adding a `contracts` type. The metadata block has stable one-line fields (`kind`,
  `locator.*`, `position.*`, `attention.*`, `content.*`) sanitized through `common::one_line`,
  with explicit freshness/origin/alignment and truncation fields. The embedded
  `capabilities.json` parses into a 43-entry opener matrix across
  content × opener × access × level × platform × status, with Windows tested, macOS expected
  through AX and Linux compile/test only. Review hardening: `provenance.source` is sanitized and
  bounded like the block, content is truncated eagerly, issue keys are indexed, document file
  parsing is reachable by real app names, and lookups drop channels the platform cannot run.
  Documented in
  [protocols/multimedia-readers.md](../protocols/multimedia-readers.md). Refs #205, refs #224.
