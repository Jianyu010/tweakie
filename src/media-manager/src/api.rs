//! The facade: everything other crates may use from `media-manager`.

pub use crate::evidence_cache::{EvidenceCache, EvidenceCachePort};
pub use crate::history::{
    Conversation, ConversationQuery, ConversationStore, ConversationTurn, HistoryErase,
    HistoryEraseReport,
};
pub use crate::media::{
    CapturePolicy, DEFAULT_EPHEMERAL_BUDGET_BYTES, DEFAULT_LEASE_TTL, EphemeralEviction,
    EphemeralPriority, EphemeralPutOptions, EphemeralPutReport, GcReport, MAX_METADATA_INDEX,
    MediaErase, MediaEraseReport, MediaManager, MetadataQuery,
};
pub use crate::usage::UsageStore;
