//! L2 Inference (spec §3, issue #50): structured one-shot model calls for the model leaves
//! (Attention's resolver, the Strategist's planner, the Assembler's compressor, the Verifier's
//! judge). A call returns a value and has no loop or tools of its own; conversations belong to
//! the Agent Bridge. [`api`] is the only public surface.
//!
//! Facade only (#53): no model client is wired yet.

pub mod api;

mod clients;
mod schema;
