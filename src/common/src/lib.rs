//! L0 shared utilities with no domain logic (spec §2, §6 rule 4). Any crate may depend on this
//! one; it depends on no workspace crate.

mod cancel;
mod clock;
pub mod counters;
pub mod redact;
mod text;
pub mod tokens;

pub use cancel::Cancel;
pub use clock::rfc3339_utc;
pub use text::{app_key, one_line, url_host};
