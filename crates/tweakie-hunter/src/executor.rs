//! Executor: runs the plan's steps through the tool registry and returns evidence. Not built yet
//! (#53).

/// Runs the plan DAG in parallel, with timeouts. Code.
mod scheduler {}

/// Invokes one step through the registry. Code.
mod runner {}

/// Decides whether to replan, bounded (default 1 round); calls the planner. Code.
mod replanner {}
