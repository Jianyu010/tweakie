- 2026-10-23 — **Assembler core (#107)**: the Hunter's assembler now ranks evidence (extracted
  text → UI tree → OCR → crop → screenshot), drops exact duplicates, fits `Budget::tokens` with
  text truncation and records every drop or truncation as an `Issue` with its handle; text-only
  `TargetModel`s drop images. Crate-private until `hunt` has an executor.
