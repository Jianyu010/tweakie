//! Strategist: `AttentionReport` + question → `HuntPlan`, as data. Not built yet (#53).

/// Filters tool manifests by grants and lane. Code.
mod catalog_view {}

/// Prompt + schema → `HuntPlan`. Model leaf.
mod planner {}

/// Checks the plan against the catalog, Guard and the budget. Code.
mod validator {}
