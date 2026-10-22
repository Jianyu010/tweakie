//! L3 Tweaker (spec §3, ADR-0004): changes things on screen when the agent asks through `act`. A
//! router, a policy check and a verifier over borrowed engines; it never decides *what* to do.
//! [`api`] is the only public surface; the L2 pieces it uses come in through [`api::Ports`].
//!
//! Facade only (#53): `act` and `confirm` change nothing and return an `Unsupported` issue.

pub mod api;

mod executor;
mod normalizer;
mod ports;
mod router;
mod undo;
mod verifier;
