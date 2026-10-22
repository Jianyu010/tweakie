//! Attention: `AttentionClip` → `AttentionReport`, the ranked focus hypotheses and the referent of
//! "this". Not built yet (#53).

/// Scores windows and regions from the event track. Code.
mod dwell {}

/// Last meaningful interaction, focus history. Code.
mod heuristics {}

/// Resolves "this" when the heuristics are ambiguous. Model leaf.
mod resolver {}
