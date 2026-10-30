- 2026-10-30 — **Context items declare their tier, trust and redaction (#12)**: `Evidence`
  carries a required `Tier` (text → UI tree → OCR → crop → screenshot), `Trust` and `Redaction`, a
  `Provenance` with capture method and confidence, `EvidenceContent::{Text, Image}` where an
  `Image` knows its display and fractional region, and an optional producer token estimate;
  `IssueKind` gained `Downgraded` and `Expired`; the assembler ranks by the declared tier instead
  of mapping `provenance.tool`. The schema is `docs/specs/2026-10-30-context-item-schema.md`.
