//! L2 Recorder (spec §3, ADR-0003): the rolling attention buffer, in memory only: ~10 s of dense
//! frames, ~3 min of frames tied to events, ~10 min of events, and the tail after the user leaves
//! Tweakie. [`api`] is the only public surface.
//!
//! Facade only (#53): no frames or events are recorded yet.

pub mod api;

mod events;
mod frames;
mod pause;
