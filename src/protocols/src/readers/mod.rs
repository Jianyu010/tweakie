//! Multimedia reader boundary and capability manifest (issue #205).
//!
//! [`report`] turns a locator, position, attention and a bounded content window into one
//! `contracts::Evidence` text item without adding a parallel boundary type. [`capabilities`]
//! states which content kinds, openers, access channels and fields have evidence, so the
//! connector can explain what it can support before a reader exists for that combination.
//! [`context`] is the read-only focused-app snapshot a reader may see, and [`registry`] composes
//! the independent readers without introducing a second protocol tree. [`pdf`] is the first
//! concrete reader (#229); [`video`] adds the position/caption/keyframe reader (#231).

mod accessible;
mod audio;
mod capabilities;
mod context;
mod document;
mod freshness;
mod package;
mod pdf;
pub(crate) mod position;
mod registry;
mod report;
pub(crate) mod url;
mod video;
mod webpage;

pub use accessible::{LiveTextReader, SCREEN_TEXT_TOOL};
pub use audio::{
    AUDIO_EXTRACTION_TIMEOUT, AUDIO_TOOL, AudioExtractionPort, AudioReader, FfmpegAudio,
    MAX_AUDIO_TRACK_BYTES, MAX_TRANSCRIPT_SEGMENT_CHARS, MAX_TRANSCRIPT_SEGMENTS,
    TRANSCRIPT_WINDOW_CHARS, TRANSCRIPT_WINDOW_SECONDS, TRANSCRIPT_WINDOW_SEGMENTS, Transcript,
    TranscriptSegment, TranscriptionPort,
};
pub use capabilities::{
    AccessMode, CAPABILITY_SCHEMA, CapabilityLevel, CapabilityManifest, ContentCapability,
    ManifestPlatform, OpenerCapability, PlatformSupport, SupportStatus, capability_manifest,
};
pub use context::{
    ReaderApp, ReaderContext, capture_pause_issue, context_from_capture,
    read_context as read_reader_context,
};
pub use document::{
    DOCUMENT_CONTENT_CHARS, DOCUMENT_OUTLINE_ENTRIES, DOCUMENT_PREVIEW_COLUMNS,
    DOCUMENT_PREVIEW_ROWS, DOCUMENT_PREVIEW_SHEETS, DOCUMENT_SHEETS, DOCUMENT_TOOL, DocumentFormat,
    DocumentHeading, DocumentLiveState, DocumentPosition, DocumentPositionProvider, DocumentReader,
    MAX_DOCUMENT_BYTES,
};
pub use freshness::{DIRTY_MARKERS, LiveHandle, LiveState, dirty_marker, freshness_for};
pub use pdf::{
    MAX_PDF_BYTES, PDF_OUTLINE_ENTRIES, PDF_PAGE_CHARS, PDF_SCAN_PAGES, PDF_TOOL, PageProvider,
    PdfReader, ViewedPage,
};
pub use position::LivePositionProviders;
pub use registry::{
    CapabilityView, Reader, ReaderAvailability, ReaderCapture, ReaderCatalogEntry, ReaderFailure,
    ReaderRegistry,
};
pub use report::{
    ContentOrigin, Freshness, LocatorKind, MAX_INLINE_CONTENT_CHARS, PositionAlignment,
    READER_BLOCK_SCHEMA, ReaderField, ReaderKind, ReaderLocator, ReaderReport, STALE_NOTE,
    anchor_label, issue_kind_name,
};
pub use video::{
    CAPTION_WINDOW_CHARS, CAPTION_WINDOW_CUES, CAPTION_WINDOW_SECONDS, FfmpegKeyframes,
    KEYFRAME_TIMEOUT, KeyframeProvider, MAX_CAPTION_CUES, MAX_CAPTION_FILE_BYTES,
    MAX_KEYFRAME_BYTES, MediaSessionProvider, VIDEO_TOOL, VideoPositionSource, VideoReader,
    VideoState, VideoStateProvider,
};
pub use webpage::{
    LivePageProvider, WEBPAGE_BODY_CHARS, WEBPAGE_LINKS, WEBPAGE_TOOL, WEBPAGE_VIEWPORT_CHARS,
    WebPageReader,
};
