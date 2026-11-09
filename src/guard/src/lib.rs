//! L1 Guard (spec §3, ADR-0004): per-app and per-capability grants, budgets, confirmation for
//! irreversible actions, the e-stop and an append-only audit log. The L2 registries call it on
//! every invoke, so no caller can skip it. [`api`] is the only public surface.
//!
//! Facade only (#53): nothing is granted yet, so every check is refused.

pub mod api;

mod audit;
mod budgets;
mod confirm;
mod grants;
