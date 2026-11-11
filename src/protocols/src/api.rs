//! The facade: everything other crates may use from `protocols`.

pub use crate::readers::{
    AccessMode, CAPABILITY_SCHEMA, CapabilityLevel, CapabilityManifest, CapabilityView,
    ContentCapability, ContentOrigin, Freshness, LocatorKind, MAX_INLINE_CONTENT_CHARS,
    ManifestPlatform, OpenerCapability, PlatformSupport, PositionAlignment, READER_BLOCK_SCHEMA,
    Reader, ReaderApp, ReaderAvailability, ReaderCapture, ReaderCatalogEntry, ReaderContext,
    ReaderFailure, ReaderField, ReaderKind, ReaderLocator, ReaderRegistry, ReaderReport,
    SupportStatus, capability_manifest, read_reader_context,
};
pub use crate::sensors::{capture_context, capture_context_traced};
pub use crate::ui_tree::ui_tree_evidence;
