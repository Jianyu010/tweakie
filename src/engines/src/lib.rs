//! L2 Action engines (spec §3, ADR-0004): the registry of engines the Tweaker acts through.
//! *Primitive* engines take click, type and set-value calls; *delegated* engines take a goal and
//! run their own loop behind Guard. Acting and reading are separate traits in separate crates
//! (spec §6 rule 6): the Hunter may never depend on this crate. [`api`] is the only public
//! surface.
//!
//! The first real rung is the quiet accessibility engine (P6): it acts on a node of the current
//! snapshot through UI Automation (Windows) or AX (macOS), never by position, focus or pointer.

pub mod api;

mod delegated;
mod manifest;
mod primitive;
