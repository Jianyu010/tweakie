//! The Harness (RFC #198, issue #197): TweakieCore's adaptor. The `context_engine` assembles
//! the `ContextBundle` a task sends to a lane — ranked, deduplicated, budget-fitted, with
//! untrusted screen/page text fenced as data — and the `workflow_management` orchestrates the
//! two end-to-end flows: the proactive ambient analysis and the explicit ask.

pub mod context_engine;
pub mod workflow_management;
