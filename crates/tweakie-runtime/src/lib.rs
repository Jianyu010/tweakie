//! L4 Session Runtime (spec §2, §5, issue #50): runs one session end to end and is the composition
//! root. Today it holds the ask panel's session model, moved from `tweakie-app`; lanes, budgets,
//! the tool-call router and the wiring are not built yet. [`api`] is the only public surface.

pub mod api;

mod attention;
mod budget;
mod lanes;
mod router;
mod session;
mod tails;
mod wiring;
