//! The facade: everything other crates may use from `media-manager`.

pub use crate::evidence_cache::{EvidenceCache, EvidenceCachePort};
pub use crate::history::{Conversation, ConversationStore, ConversationTurn};
