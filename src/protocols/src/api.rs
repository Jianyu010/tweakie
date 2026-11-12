//! The facade: everything other crates may use from `protocols`.

pub use crate::readers::{
    AccessMode, AccessibleTextReader, CAPABILITY_SCHEMA, CapabilityLevel, CapabilityManifest,
    CapabilityView, ContentCapability, ContentOrigin, DIRTY_MARKERS, Freshness, LiveHandle,
    LiveState, LocatorKind, MAX_INLINE_CONTENT_CHARS, ManifestPlatform, OpenerCapability,
    PlatformSupport, PositionAlignment, READER_BLOCK_SCHEMA, Reader, ReaderApp, ReaderAvailability,
    ReaderCapture, ReaderCatalogEntry, ReaderContext, ReaderFailure, ReaderField, ReaderKind,
    ReaderLocator, ReaderRegistry, ReaderReport, SCREEN_TEXT_TOOL, STALE_NOTE, SupportStatus,
    capability_manifest, dirty_marker, freshness_for, read_reader_context,
};
pub use crate::sensors::{capture_context, capture_context_traced};
pub use crate::ui_tree::ui_tree_evidence;
