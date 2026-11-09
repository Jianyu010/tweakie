//! Engine router: the fallback ladder, app intent or AppleScript → AX → DOM → pixels. Not built yet
//! (#53).

/// Ordered engine candidates per app and verb. Code.
mod ladder {}

/// Per-app record of which rung worked. Code.
mod health {}

/// Picks the rung; every result reports the rung used. Code.
mod select {}
