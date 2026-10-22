//! L0 shared utilities with no domain logic (spec §2, §6 rule 4). Any crate may depend on this
//! one; it depends on no workspace crate.

mod clock;

pub use clock::rfc3339_utc;
