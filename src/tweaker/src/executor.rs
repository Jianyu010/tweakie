//! Executor: runs an action inline or in the background. Not built yet (#53).

/// The user's foreground window, visible cursor. Code.
mod inline {}

/// Background windows, a headless browser, a virtual display. Code.
mod background {}

/// Hands goal + scope + budget to a delegated engine. Agentic loop, external.
mod delegate {}
