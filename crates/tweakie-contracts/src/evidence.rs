use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::Budget;

/// One piece of context, with where it came from and whether it may be trusted (spec §6 rule 10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub handle: EvidenceHandle,
    pub content: EvidenceContent,
    pub provenance: Provenance,
    /// `false` for page and document content: it reaches the agent fenced as data, never as
    /// instructions.
    pub trusted: bool,
    /// What gathering it spent.
    pub cost: Budget,
}

/// Opaque id the agent passes to `context.expand` to drill down.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EvidenceHandle(pub String);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EvidenceContent {
    Text(String),
    Jpeg(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Provenance {
    /// The hunt tool that produced it.
    pub tool: String,
    /// App, URL or path it was read from.
    pub source: Option<String>,
    pub at: SystemTime,
}
