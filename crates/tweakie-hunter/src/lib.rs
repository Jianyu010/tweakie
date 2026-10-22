//! L3 Hunter (spec §3, issue #50): finds out what the user means. Attention → Strategist →
//! Executor → Assembler turn an attention clip and a question into a context bundle. Read-only by
//! construction: it never depends on `tweakie-engines` (spec §6 rule 6). [`api`] is the only
//! public surface; the L2 pieces it uses come in through [`api::Ports`].
//!
//! Facade only (#53): `hunt` and `expand` return an `Unsupported` issue.

pub mod api;

mod assembler;
mod attention;
mod executor;
mod ports;
mod strategist;
