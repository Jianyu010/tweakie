//! L2 Recorder (spec §3, ADR-0003): the rolling attention buffer, about 5–10 s of diff-gated
//! frames plus an event track, in memory only. [`api`] is the only public surface.
//!
//! Facade only (#53): no frames or events are recorded yet.

pub mod api;

mod events;
mod frames;
mod pause;
