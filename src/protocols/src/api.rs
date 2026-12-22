//! The facade: everything other crates may use from `protocols`.

pub use crate::adapters::browser::{
    BROWSER_WORKSPACE_ID, BrowserWorkspaceRead, BrowserWorkspaceReader, LIVE_WORKSPACE_ID,
    LiveTextBodyRead, LiveTextBodySlice, LiveTextChannel, LiveTextContentReader, LiveTextDocument,
    LiveTextRead, LiveTextSlice, LiveTextTarget, MAX_LIVE_TEXT_NODE_CHARS, browser_document_id,
    live_text_cursor, live_text_ref,
};
pub use crate::adapters::notepad::{
    NOTEPAD_LINE_TEXT_CHARS, NOTEPAD_TIMEOUT, NotepadPositionProvider,
};
pub use crate::adapters::office::{
    EXCEL_WORKSPACE_ID, EXCEL_WRITE_TIMEOUT, ExcelContentApplied, ExcelContentApply,
    ExcelContentEdit, ExcelContentRead, ExcelContentReader, ExcelContentResult,
    ExcelContentRoundTrip, ExcelEdit, ExcelEditEffects, ExcelEditOutcome, ExcelEditReason,
    ExcelEditReceipt, ExcelEditRefusal, ExcelEditor, ExcelFillOutcome, ExcelFillReceipt,
    ExcelFillRoundTrip, ExcelRangeFill, ExcelRangeFillOutcome, ExcelRangeFillReceipt,
    ExcelRegionFill, ExcelRoundTrip, ExcelTarget, ExcelUndo, ExcelUndoOutcome, ExcelUndoReceipt,
    ExcelWorkspaceRead, ExcelWorkspaceReader, MAX_EXCEL_CELL_CHARS, MAX_EXCEL_CELL_NODES,
    MAX_EXCEL_FILL_CELLS, MAX_EXCEL_RANGE_CELLS, OFFICE_COM_TIMEOUT, OFFICE_DIRTY_SOURCE,
    OfficePositionProvider, excel_cursor, excel_range_cell_ref, excel_range_cursor,
    excel_range_ref, excel_ref,
};
pub use crate::adapters::word_live::content::{
    MAX_CONTENT_NODE_CHARS, WordBody, WordBodyRead, WordContentApplied, WordContentApply,
    WordContentEdit, WordContentRead, WordContentReader, WordContentSlice, WordTarget, word_cursor,
    word_ref, wps_ref,
};
pub use crate::adapters::word_live::edit::{
    WORD_WRITE_TIMEOUT, WordEdit, WordEditEffects, WordEditOutcome, WordEditReason,
    WordEditReceipt, WordEditRefusal, WordEditor, WordRoundTrip, WordUndo, WordUndoOutcome,
    WordUndoReceipt,
};
pub use crate::adapters::word_live::{
    MAX_SELECTION_CHARS, WORD_LIVE_TIMEOUT, WORD_WORKSPACE_ID, WPS_WORKSPACE_ID, WordCaret,
    WordDocument, WordLiveRead, WordSelection, WordSelectionReader, WordWorkspace,
    WordWorkspaceRead, WordWorkspaceReader, selection_hash,
};
pub use crate::adapters::workspace::{
    OfficeContentApply, OfficeContentEdit, OfficeContentRead, OfficeContentReader,
    OfficeWorkspaceRead, OfficeWorkspaceReader,
};
pub use crate::adapters::wps::{WPS_DIRTY_SOURCE, WPS_TIMEOUT, WpsPositionProvider, is_wps_writer};
pub use crate::cdp::{
    BrowserOptions, CDP_TOOL, CdpEndpoint, CdpError, CdpPage, CdpTarget, ChromiumFamily,
    ControlledBrowser, MAX_LINKS, MAX_PAGE_TEXT_CHARS, MAX_VIEWPORT_TEXT_CHARS, MediaElement,
    MediaState, PageLink, PageSnapshot, PdfPosition, TextTrack, Viewport, cdp_manifest,
};
pub use crate::fetchers::{
    FetchedPage, HttpFetcher, MAX_WEB_BYTES, WebFetcher, decode_body, read_local,
};
pub use crate::media::{
    DEFAULT_TIMEOUT as MEDIA_SESSION_DEFAULT_TIMEOUT, MAX_EXTRAPOLATION, MAX_SESSION_TEXT_CHARS,
    MAX_SESSIONS, MEDIA_SESSION_TOOL, MediaPosition, MediaPositionSource, MediaSession,
    MediaSessions, PlaybackState, media_session_manifest, media_sessions,
    media_sessions_with_timeout,
};
pub use crate::readers::{
    AUDIO_EXTRACTION_TIMEOUT, AUDIO_TOOL, AccessMode, AudioExtractionPort, AudioReader,
    CAPABILITY_SCHEMA, CAPTION_WINDOW_CHARS, CAPTION_WINDOW_CUES, CAPTION_WINDOW_SECONDS,
    CapabilityLevel, CapabilityManifest, CapabilityView, ContentCapability, ContentOrigin,
    DIRTY_MARKERS, DOCUMENT_CONTENT_CHARS, DOCUMENT_OUTLINE_ENTRIES, DOCUMENT_PREVIEW_COLUMNS,
    DOCUMENT_PREVIEW_ROWS, DOCUMENT_PREVIEW_SHEETS, DOCUMENT_SHEETS, DOCUMENT_TOOL, DocumentFormat,
    DocumentHeading, DocumentLiveState, DocumentPosition, DocumentPositionProvider, DocumentReader,
    FfmpegAudio, FfmpegKeyframes, Freshness, KEYFRAME_TIMEOUT, KeyframeProvider, LiveHandle,
    LivePageProvider, LivePositionProviders, LiveState, LiveTextReader, LocatorKind,
    MAX_AUDIO_TRACK_BYTES, MAX_CAPTION_CUES, MAX_CAPTION_FILE_BYTES, MAX_DOCUMENT_BYTES,
    MAX_INLINE_CONTENT_CHARS, MAX_KEYFRAME_BYTES, MAX_PDF_BYTES, MAX_TRANSCRIPT_SEGMENT_CHARS,
    MAX_TRANSCRIPT_SEGMENTS, ManifestPlatform, MediaSessionProvider, OpenerCapability,
    PDF_OUTLINE_ENTRIES, PDF_PAGE_CHARS, PDF_SCAN_PAGES, PDF_TOOL, PageProvider, PdfReader,
    PlatformSupport, PositionAlignment, READER_BLOCK_SCHEMA, Reader, ReaderApp, ReaderAvailability,
    ReaderCapture, ReaderCatalogEntry, ReaderContext, ReaderFailure, ReaderField, ReaderKind,
    ReaderLocator, ReaderRegistry, ReaderReport, SCREEN_TEXT_TOOL, STALE_NOTE, SupportStatus,
    TRANSCRIPT_WINDOW_CHARS, TRANSCRIPT_WINDOW_SECONDS, TRANSCRIPT_WINDOW_SEGMENTS, Transcript,
    TranscriptSegment, TranscriptionPort, VIDEO_TOOL, VideoPositionSource, VideoReader, VideoState,
    VideoStateProvider, ViewedPage, WEBPAGE_BODY_CHARS, WEBPAGE_LINKS, WEBPAGE_TOOL,
    WEBPAGE_VIEWPORT_CHARS, WebPageReader, anchor_label, capability_manifest, capture_pause_issue,
    context_from_capture, dirty_marker, freshness_for, issue_kind_name, read_reader_context,
};
pub use crate::sensors::{
    capture_context, capture_context_behind_own_traced,
    capture_context_deferred_with_binding_traced, capture_context_traced,
    capture_context_with_binding_traced,
};
pub use crate::ui_tree::{
    render_node_detail, render_snapshot_line, render_snapshot_tree, ui_tree_evidence,
};
