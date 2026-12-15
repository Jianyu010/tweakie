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

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::{BodyAnchor, MAX_BODY_BUDGET};

    /// The physical windows a reader builds its body from must cover the largest semantic budget
    /// for all-Latin text; otherwise a configured budget would be cut short before the slice.
    #[test]
    fn every_raw_reader_window_covers_the_largest_body_budget() {
        let needed = MAX_BODY_BUDGET.read_chars();
        for (name, cap) in [
            ("pdf page", PDF_PAGE_CHARS),
            ("transcript", TRANSCRIPT_WINDOW_CHARS),
            ("captions", CAPTION_WINDOW_CHARS),
            ("web body", WEBPAGE_BODY_CHARS),
            ("web viewport", WEBPAGE_VIEWPORT_CHARS),
            ("document", DOCUMENT_CONTENT_CHARS),
            ("ui tree", crate::ui_tree::MAX_TEXT_CHARS),
            ("inline", MAX_INLINE_CONTENT_CHARS),
            ("cdp page", crate::cdp::MAX_PAGE_TEXT_CHARS),
            ("cdp viewport", crate::cdp::MAX_VIEWPORT_TEXT_CHARS),
        ] {
            assert!(cap >= needed, "{name} caps at {cap}, below {needed}");
        }
    }

    /// The largest budget keeps its whole all-Latin window instead of being truncated by the
    /// physical cap or miscounted by the token basis.
    #[test]
    fn the_largest_budget_survives_an_all_latin_window() {
        let chars = MAX_BODY_BUDGET.read_chars();
        let mut report = ReaderReport::new(ReaderKind::Document, ReaderLocator::file("/tmp/a.txt"))
            .content_window("a".repeat(chars), chars);
        let (body, anchor) = report.slice_body(BodyAnchor::Head, MAX_BODY_BUDGET);
        assert_eq!(anchor, BodyAnchor::Head);
        assert_eq!(body.chars().count(), chars);
        assert_eq!(
            common::tokens::text_tokens(&body),
            u64::try_from(MAX_BODY_BUDGET.tokens()).unwrap()
        );
    }
}
