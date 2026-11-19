//! L1 storage (spec §3, issues #4, #50, #193): the unified data boundary over ephemeral
//! memory, the metadata store and the filesystem artifact root (RFC #198). The history keeps no
//! pixels (invariant 4); the evidence cache holds the full items for one session, never on
//! disk; ephemeral media stays in memory under a TTL/lease GC; only user-approved artifacts are
//! written. [`api`] is the only public surface.

pub mod api;

mod database;
mod evidence_cache;
mod history;
mod media;
mod settings;
#[cfg(test)]
mod testutil;
mod usage;
