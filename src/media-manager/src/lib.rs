//! L1 storage (spec §3, issue #50): conversation history and the in-memory evidence cache behind
//! drill-down handles (#4). The history keeps no pixels (invariant 4); the evidence cache holds
//! the full items — images included — for one session, never on disk. Settings live in the app
//! today. [`api`] is the only public surface.

pub mod api;

mod evidence_cache;
mod history;
mod settings;
