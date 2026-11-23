//! L2 Inference (spec §3, issue #50): structured one-shot model calls for the model leaves
//! (Attention's resolver, the Strategist's planner, the Assembler's compressor, the Verifier's
//! judge). A call returns a value and has no loop or tools of its own; conversations belong to
//! the Agent Bridge. [`api`] is the only public surface.
//!
//! The first client (#144) speaks the Anthropic Messages API and OpenAI-compatible chat
//! completions, forcing a tool whose input schema is the caller's `Schema`. Calls block; async
//! callers run them on a blocking pool.

pub mod api;

mod clients;
mod judge;
mod schema;
