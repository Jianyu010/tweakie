//! L2 Recorder (spec §3, ADR-0003): the rolling attention buffer, in memory only: ~10 s of dense
//! frames, ~3 min of frames tied to events, ~10 min of events, and the tail after the user leaves
//! Tweakie. [`api`] is the only public surface.
//!
//! Built so far (#100, #120, #128, #131, #177, #327): the dense and sparse tiers and the event
//! track (focus, clicks, scrolls) through the OS driver, Secure Input and lock pauses, return and
//! post tails, cursor crops, other displays, the default-deny app allowlist shared with Settings,
//! and the text-span ring (spec §2.2) that keeps the last read bodies beside the event track.

pub mod api;

mod events;
mod frames;
mod pause;
mod recording;
mod text_ring;
