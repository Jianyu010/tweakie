//! L1 storage (spec §3, issue #50): conversation history today; the evidence cache for drill-down
//! handles and settings later. Never pixels: screenshots are not kept (invariant 4).
//! [`api`] is the only public surface.

pub mod api;

mod evidence_cache;
mod history;
mod settings;
