//! Multimedia reader boundary and capability manifest (issue #205).
//!
//! [`report`] turns a locator, position, attention and a bounded content window into one
//! `contracts::Evidence` text item without adding a parallel boundary type. [`capabilities`]
//! states which content kinds, openers, access channels and fields have evidence, so the
//! connector can explain what it can support before a reader exists for that combination.

mod capabilities;
mod report;

pub use capabilities::{
    AccessMode, CAPABILITY_SCHEMA, CapabilityLevel, CapabilityManifest, ContentCapability,
    ManifestPlatform, OpenerCapability, PlatformSupport, SupportStatus, capability_manifest,
};
pub use report::{
    ContentOrigin, Freshness, LocatorKind, MAX_INLINE_CONTENT_CHARS, PositionAlignment,
    READER_BLOCK_SCHEMA, ReaderField, ReaderKind, ReaderLocator, ReaderReport,
};
