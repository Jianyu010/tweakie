//! Multimedia reader boundary and capability manifest (issue #205).
//!
//! [`report`] turns a locator, position, attention and a bounded content window into one
//! `contracts::Evidence` text item without adding a parallel boundary type. [`capabilities`]
//! states which content kinds, openers, access channels and fields have evidence, so the
//! connector can explain what it can support before a reader exists for that combination.
//! [`context`] is the read-only focused-app snapshot a reader may see, and [`registry`] composes
//! the independent readers without introducing a second protocol tree. [`pdf`] is the first
//! concrete reader (#229).

mod accessible;
mod capabilities;
mod context;
mod freshness;
mod pdf;
mod registry;
mod report;
mod url;
mod webpage;

pub use accessible::{AccessibleTextReader, SCREEN_TEXT_TOOL};
pub use capabilities::{
    AccessMode, CAPABILITY_SCHEMA, CapabilityLevel, CapabilityManifest, ContentCapability,
    ManifestPlatform, OpenerCapability, PlatformSupport, SupportStatus, capability_manifest,
};
pub use context::{ReaderApp, ReaderContext, read_context as read_reader_context};
pub use freshness::{DIRTY_MARKERS, LiveHandle, LiveState, dirty_marker, freshness_for};
pub use pdf::{
    MAX_PDF_BYTES, PDF_OUTLINE_ENTRIES, PDF_PAGE_CHARS, PDF_SCAN_PAGES, PDF_TOOL, PageProvider,
    PdfReader,
};
pub use registry::{
    CapabilityView, Reader, ReaderAvailability, ReaderCapture, ReaderCatalogEntry, ReaderFailure,
    ReaderRegistry,
};
pub use report::{
    ContentOrigin, Freshness, LocatorKind, MAX_INLINE_CONTENT_CHARS, PositionAlignment,
    READER_BLOCK_SCHEMA, ReaderField, ReaderKind, ReaderLocator, ReaderReport, STALE_NOTE,
};
pub use webpage::{
    LivePageProvider, WEBPAGE_BODY_CHARS, WEBPAGE_LINKS, WEBPAGE_TOOL, WEBPAGE_VIEWPORT_CHARS,
    WebPageReader,
};
