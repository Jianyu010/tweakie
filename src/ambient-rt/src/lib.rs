//! L4 Session Runtime (spec §2, §5, issue #50): runs one session end to end and is the composition
//! root. Today it holds the ask panel's session model and the Quick lane's hunt (the packet as a
//! read-only tool registry, seeded with what the capture always contributes); the tool-call router
//! and the job lane are not built yet. [`api`] is the only public surface.

pub mod api;

mod behavior_engine;
mod bubble_gate;
mod budget;
mod core;
mod delivery;
mod diff;
mod digest;
mod harness;
mod hunt;
mod judge_schedule;
mod lanes;
mod ledger;
mod look_diagnostics;
mod look_host;
mod media_port;
mod model_router;
mod presentation;
mod probe_client;
mod replay;
mod router;
mod session;
mod tails;
mod text_ring;
mod theme_router;
mod tool_eval;
mod wiring;
mod work_packet;
mod worker_router;
mod working_set;
