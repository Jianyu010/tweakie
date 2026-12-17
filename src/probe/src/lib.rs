//! L3 Hunter (spec §3, issue #50): finds out what the user means. Attention → Strategist →
//! Executor → Assembler turn an attention clip and a question into a context bundle. Read-only by
//! construction: it never depends on `engines` (spec §6 rule 6). [`api`] is the only
//! public surface; the L2 pieces it uses come in through [`api::Ports`].
//!
//! `hunt` runs the Quick lane end to end (#4): the deterministic ladder plan, the executor's
//! downgrade walk and the assembler's ranking, dedupe, token budget and cache-backed handles;
//! `expand` returns a cached item in full through the same fit (slice E). The model-backed
//! Strategist (#53) is still a stub.

pub mod api;

mod assembler;
mod attention;
mod attention_extractor;
mod attention_packet;
mod connector;
mod context_extractor;
mod executor;
mod payload;
mod plan;
mod ports;
mod readers;
mod ring_text;
mod sensing;
mod server;
mod strategist;
mod text_sampler;
mod v0;
