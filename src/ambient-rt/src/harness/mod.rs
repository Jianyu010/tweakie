//! The Harness (RFC #198, issue #197): TweakieCore's adaptor. The `context_engine` assembles
//! the `ContextBundle` a task sends to a lane — ranked, deduplicated, budget-fitted, with
//! untrusted screen/page text fenced as data — and the `workflow_management` orchestrates the
//! proactive ambient analysis. `agent_run` is the bounded multi-round state machine and
//! `tool_dispatch` the first Tweakie tool over the evidence cache (#430), and `tool_host` the
//! one entry point that routes every offered tool to its handler (P6 prep).

pub mod act;
pub mod agent_run;
pub mod content;
pub mod context_engine;
pub mod desktop;
pub mod tool_dispatch;
pub mod tool_host;
pub mod workflow_management;
