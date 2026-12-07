//! The dispatch seam every tool handler implements, and the run's pre-dispatch policy check.
//!
//! A handler executes one typed tool call and is synchronous and bounded: the Job lane that
//! wraps it in a thread owns the wait. The policy port runs first, so a refused call becomes a
//! result with a note the model can read — no panic and no silently empty result.

use common::Cancel;
use contracts::{Budget, Issue, ToolCall, ToolResult};

/// Executes one typed tool call. Synchronous and bounded: the Job lane wraps it in a thread
/// later (P4).
pub trait ToolDispatchPort: Send + Sync {
    fn call(&self, call: &ToolCall, cancel: &Cancel) -> ToolResult;
}

/// The Workflow's budget and permission check (#210), kept beside the run's own limits: the
/// run bounds rounds and repeats, this decides whether one call may touch user state at all.
pub trait ToolPolicyPort: Send + Sync {
    fn allow(&self, call: &ToolCall, budget: Budget) -> Result<(), Issue>;
}
