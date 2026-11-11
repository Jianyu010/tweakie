//! The facade: everything other crates may use from `protocols`.

pub use crate::readers::{
    AccessMode, CAPABILITY_SCHEMA, CapabilityLevel, CapabilityManifest, ContentCapability,
    ContentOrigin, Freshness, LocatorKind, MAX_INLINE_CONTENT_CHARS, ManifestPlatform,
    OpenerCapability, PlatformSupport, PositionAlignment, READER_BLOCK_SCHEMA, ReaderField,
    ReaderKind, ReaderLocator, ReaderReport, SupportStatus, capability_manifest,
};
pub use crate::sensors::{capture_context, capture_context_traced};
pub use crate::ui_tree::ui_tree_evidence;
