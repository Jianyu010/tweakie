//! Assembler: evidence → `ContextBundle`, ranked, deduplicated, redacted and trust-tagged. Not
//! built yet (#53).

/// Ranks evidence. Code.
mod ranker {}

/// Drops duplicate evidence. Code.
mod deduper {}

/// Redacts secrets and fences untrusted text as data. Code.
mod redactor {}

/// Renders the bundle with drill-down handles. Code.
mod renderer {}

/// Summarises over-budget evidence. Model leaf.
mod compressor {}
