//! L1 Guard (spec §3, ADR-0004): per-app grants, budgets, confirmation for irreversible actions,
//! the e-stop and an append-only audit log. The L2 registries call it on every invoke, so no
//! caller can skip it. [`api`] is the only public surface.
//!
//! The default policy grants nothing, so Guard refuses every action until the user grants one.
//! Wiring Guard into the engine registry and the panel comes with the quiet engine (P6).

pub mod api;

mod audit;
mod budgets;
mod confirm;
mod grants;
mod store;
