//! L2 Recorder (spec §3, ADR-0003): the rolling attention buffer, in memory only: ~10 s of dense
//! frames, ~3 min of frames tied to events, ~10 min of events, and the tail after the user leaves
//! Tweakie. [`api`] is the only public surface.
//!
//! Built so far (#100, #120, #128, #131): the dense and sparse tiers and the event track (focus,
//! clicks, scrolls) through the OS driver, with the Secure Input and lock pauses, the tails after
//! the hotkey (return and post), and the user's deny list. Not yet: cursor crops, other displays
//! and the Settings/UI wiring for the deny list.

pub mod api;

mod events;
mod frames;
mod pause;
mod recording;
