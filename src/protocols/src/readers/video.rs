//! Video reader: locator first, then an explicit position and a bounded caption window (issue
//! #231, part of #205).
//!
//! Position comes from an injected media-state provider when the controlled Chromium channel
//! (#227) can see the tab (`cdp`), and falls back to the OS media sessions (#228, `smtc`) for
//! the focused app. A caller-supplied provider may report a stored position (`file`); when no
//! channel answers, the position is `none`. The block always says which one it used, and a
//! player that reports 0 s while still loading is not presented as an exact timestamp: it may be
//! a seek reset on a source without Range support, so it becomes an issue.
//!
//! Content is a caption window around that position: a sidecar VTT/SRT next to a local video, or
//! the page's caption `<track>`, read anonymously when it is an `http(s)` URL. The window is
//! ±30 s, at most 40 cues and 8 KiB. A keyframe is optional: an injected [`KeyframeProvider`]
//! (the built-in one runs `ffmpeg` on a local file) writes a JPEG to managed storage. The reader
//! never captures the user's window, parses DRM-protected content or drives a player.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use common::Cancel;
use contracts::{
    Budget, Confidence, Issue, IssueKind, MAX_BODY_BUDGET, SideEffect, Tier, ToolManifest,
};
use encoding_rs::WINDOWS_1252;

use crate::cdp::{MediaElement, MediaState, TextTrack};
use crate::fetchers::{HttpFetcher, WebFetcher, decode_body, is_public_http_url, read_text_file};
use crate::media::{
    DEFAULT_TIMEOUT as MEDIA_SESSION_DEFAULT_TIMEOUT, MediaSession, MediaSessions,
    media_sessions_with_timeout,
};
use crate::readers::context::ReaderContext;
use crate::readers::registry::{Reader, ReaderFailure};
use crate::readers::report::{
    ContentOrigin, PositionAlignment, ReaderKind, ReaderLocator, ReaderReport,
};
use crate::readers::url::{file_url_path, is_http_url, url_ends_with_extension};

/// The reader and `provenance.tool` name.
pub const VIDEO_TOOL: &str = "video_watcher";

/// The caption window around the position, in seconds on each side.
pub const CAPTION_WINDOW_SECONDS: f64 = 30.0;

/// The largest number of cues a window reports.
pub const CAPTION_WINDOW_CUES: usize = 40;

/// The largest rendered caption window, in characters.
pub const CAPTION_WINDOW_CHARS: usize = MAX_BODY_BUDGET.read_chars();

/// The largest caption file or track body read, in bytes.
pub const MAX_CAPTION_FILE_BYTES: u64 = 1024 * 1024;

/// The largest number of cues parsed from one file; a longer file is marked truncated.
pub const MAX_CAPTION_CUES: usize = 10_000;

/// The hard deadline for one ffmpeg keyframe extraction.
pub const KEYFRAME_TIMEOUT: Duration = Duration::from_secs(30);

/// The largest keyframe file accepted from a provider, in bytes.
pub const MAX_KEYFRAME_BYTES: u64 = 16 * 1024 * 1024;

const MAX_TRACK_LINES: usize = 5;
const MAX_CUE_TEXT_CHARS: usize = 2_000;
const MAX_CAPTION_SIDECARS: usize = 8;
const MAX_DIRECTORY_ENTRIES: usize = 512;
const CAPTION_FETCH_TIMEOUT: Duration = Duration::from_secs(8);
// `ts`/`mts` are deliberately absent: they are also TypeScript source extensions, and the
// focused app's document path would otherwise turn an editor buffer into a video.
const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "webm", "mkv", "mov", "avi", "m2ts", "ogv", "3gp",
];

/// Where a position came from. Every position carries one of these; `None` is not a guess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoPositionSource {
    /// The controlled Chromium tab's media element.
    Cdp,
    /// The OS media session, with the sensor's extrapolation rules.
    Smtc,
    /// A caller-supplied provider that read a stored position.
    File,
    /// No channel reported a position.
    None,
}

impl VideoPositionSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cdp => "cdp",
            Self::Smtc => "smtc",
            Self::File => "file",
            Self::None => "none",
        }
    }
}

/// One media state plus the truth about where its position came from. A provider must report
/// [`VideoPositionSource::None`] rather than claiming a source for a timestamp it did not read.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoState {
    pub media: MediaState,
    pub source: VideoPositionSource,
}

/// A read-only channel that can see a video element. The controlled Chromium adapter (#227)
/// implements this; a test or an extension bridge can inject another.
pub trait VideoStateProvider: Send + Sync {
    /// `deadline` is the caller's remaining budget; an implementation must return an
    /// `OverBudget` issue rather than run past it.
    fn state(
        &self,
        context: &ReaderContext,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Option<VideoState>, Issue>;
}

/// A read-only source of OS media sessions. The production implementation is the #228 sensor.
pub trait MediaSessionProvider: Send + Sync {
    fn sessions(&self, deadline: Option<Instant>, cancel: &Cancel) -> Result<MediaSessions, Issue>;
}

/// Extracts one frame from a local video at a position. Implementations must write only to
/// managed media storage, never capture the desktop or the player's window, and observe `cancel`
/// and `deadline`.
pub trait KeyframeProvider: Send + Sync {
    fn extract(
        &self,
        video: &Path,
        position: f64,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<PathBuf, Issue>;
}

/// The production media-session source: the #228 SMTC sensor (Windows) or its `Unsupported`
/// note (macOS/Linux).
pub(crate) struct SystemMediaSessions;

impl MediaSessionProvider for SystemMediaSessions {
    fn sessions(&self, deadline: Option<Instant>, cancel: &Cancel) -> Result<MediaSessions, Issue> {
        let timeout = match deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(Issue::new(
                        IssueKind::OverBudget,
                        "no time is left for the media-session read",
                    ));
                }
                remaining.min(MEDIA_SESSION_DEFAULT_TIMEOUT)
            }
            None => MEDIA_SESSION_DEFAULT_TIMEOUT,
        };
        media_sessions_with_timeout(timeout, cancel)
    }
}

/// Reads a local or browser video: its locator, explicit position, caption window and an
/// optional keyframe.
pub struct VideoReader {
    state: Option<Arc<dyn VideoStateProvider>>,
    sessions: Arc<dyn MediaSessionProvider>,
    keyframes: Option<Arc<dyn KeyframeProvider>>,
    fetcher: Arc<dyn WebFetcher>,
}

impl VideoReader {
    /// The production reader: no controlled-browser provider and no keyframe provider, so it
    /// reads a local sidecar and falls back to the OS media session for a position.
    pub fn new() -> Self {
        Self {
            state: None,
            sessions: Arc::new(SystemMediaSessions),
            keyframes: None,
            fetcher: Arc::new(HttpFetcher::new()),
        }
    }

    /// Add a controlled-browser media state channel.
    pub fn with_state_provider(mut self, provider: Arc<dyn VideoStateProvider>) -> Self {
        self.state = Some(provider);
        self
    }

    /// Replace the OS media-session source (a test or another platform channel).
    pub fn with_media_sessions(mut self, provider: Arc<dyn MediaSessionProvider>) -> Self {
        self.sessions = provider;
        self
    }

    /// Enable optional keyframe extraction.
    pub fn with_keyframes(mut self, provider: Arc<dyn KeyframeProvider>) -> Self {
        self.keyframes = Some(provider);
        self
    }

    /// Replace the anonymous caption-track fetch channel.
    pub fn with_fetcher(mut self, fetcher: Arc<dyn WebFetcher>) -> Self {
        self.fetcher = fetcher;
        self
    }

    fn load_caption(
        &self,
        candidate: &CaptionCandidate,
        video: Option<&Path>,
        budget: Budget,
        started: Instant,
        cancel: &Cancel,
    ) -> Result<LoadedCaptions, Issue> {
        match candidate {
            CaptionCandidate::Sidecar(path) => {
                let (body, truncated) =
                    read_text_file(path, MAX_CAPTION_FILE_BYTES, "the caption sidecar", cancel)?;
                Ok(LoadedCaptions {
                    label: path.to_string_lossy().into_owned(),
                    kind: "sidecar".into(),
                    language: None,
                    track_label: None,
                    channel: "sidecar",
                    from_track: false,
                    local: true,
                    text: decode_captions(&body, truncated),
                    truncated,
                })
            }
            CaptionCandidate::Track(track) => {
                let source = track.src.trim();
                if source.is_empty() {
                    return Err(Issue::new(
                        IssueKind::Unsupported,
                        "the page reported a caption track without a source; it was not read",
                    ));
                }
                if let Some(path) = file_url_path(source) {
                    // The page controls this URL. A local track is acceptable only next to the
                    // local video it is supposed to caption; otherwise the page could make the
                    // daemon read an arbitrary file.
                    if !video.is_some_and(|video| same_parent(video, &path)) {
                        return Err(Issue::new(
                            IssueKind::Unsupported,
                            "the page's file caption track is outside the local video's \
                             directory; it was not read",
                        ));
                    }
                    let (body, truncated) = read_text_file(
                        &path,
                        MAX_CAPTION_FILE_BYTES,
                        "the caption track file",
                        cancel,
                    )?;
                    return Ok(LoadedCaptions {
                        label: path.to_string_lossy().into_owned(),
                        kind: caption_kind(track),
                        language: optional(track.language.clone()),
                        track_label: optional(track.label.clone()),
                        channel: "track",
                        from_track: true,
                        local: true,
                        text: decode_captions(&body, truncated),
                        truncated,
                    });
                }
                if !is_http_url(source) {
                    return Err(Issue::new(
                        IssueKind::Unsupported,
                        "the page's caption track is not a file or HTTP URL; it was not read",
                    ));
                }
                if !is_public_http_url(source) {
                    return Err(Issue::new(
                        IssueKind::Unsupported,
                        "the page's caption track is not a public destination; it was not fetched",
                    ));
                }
                let timeout = fetch_timeout(budget, started);
                if timeout.is_zero() {
                    return Err(Issue::new(
                        IssueKind::OverBudget,
                        "no time is left for the caption track fetch",
                    ));
                }
                let page = self.fetcher.fetch(source, timeout, cancel)?;
                if !(200..300).contains(&page.status) {
                    let kind = if matches!(page.status, 401 | 403 | 429) {
                        IssueKind::Downgraded
                    } else {
                        IssueKind::Failed
                    };
                    return Err(Issue::new(
                        kind,
                        format!(
                            "the caption track returned HTTP status {}; it was not read",
                            page.status
                        ),
                    ));
                }
                let decoded = decode_body(&page.body, page.content_type.as_deref());
                let (text, clipped) = cap_text(decoded, MAX_CAPTION_FILE_BYTES as usize);
                Ok(LoadedCaptions {
                    label: source.to_owned(),
                    kind: caption_kind(track),
                    language: optional(track.language.clone()),
                    track_label: optional(track.label.clone()),
                    channel: "track",
                    from_track: true,
                    local: false,
                    text,
                    truncated: page.truncated || clipped,
                })
            }
        }
    }
}

impl Default for VideoReader {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader for VideoReader {
    fn manifest(&self) -> ToolManifest {
        ToolManifest {
            name: VIDEO_TOOL.into(),
            description: "Reads a local video file or video URL: locator, position and \
                          duration with an explicit source (cdp, smtc, file or none), and a \
                          bounded caption window from a sidecar VTT/SRT or the page's caption \
                          track. An optional keyframe is written to managed storage. A seek \
                          reset, missing captions or absent channel are reported, never \
                          fabricated; DRM content is not parsed."
                .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            tier: Tier::Text,
            side_effect: SideEffect::ReadsUserState,
        }
    }

    fn kind(&self) -> ReaderKind {
        ReaderKind::Video
    }

    /// Run only when the context names a local video file or a video URL. A page URL without a
    /// video extension belongs to a platform adapter, which is out of scope (#231).
    fn applies(&self, context: &ReaderContext) -> bool {
        detect(context).is_some()
    }

    fn read(
        &self,
        context: &ReaderContext,
        budget: Budget,
        cancel: &Cancel,
    ) -> Result<ReaderReport, ReaderFailure> {
        let started = Instant::now();
        let deadline = budget.time.and_then(|limit| started.checked_add(limit));
        if cancel.is_cancelled() {
            return Err(cancelled(started));
        }
        if out_of_time(deadline) {
            return Err(over_budget(started));
        }
        let Some(source) = detect(context) else {
            return Err(ReaderFailure::spent(
                Issue::new(
                    IssueKind::Unsupported,
                    "video_watcher does not apply: the context names no video file or URL",
                ),
                spent(started),
            ));
        };
        let VideoSource { locator, path } = source;
        let mut report = ReaderReport::new(ReaderKind::Video, locator)
            .confidence(Confidence::Medium)
            .origin(ContentOrigin::None);
        if let Some(selection) = &context.selection {
            report = report.attention("selection", selection);
        }

        let mut issues = Vec::new();
        let mut position = PositionInfo::default();
        if let Some(provider) = &self.state {
            match provider.state(context, deadline, cancel) {
                Ok(Some(state)) => {
                    let (info, more) = position_from_media_state(state);
                    position = info;
                    issues.extend(more);
                }
                Ok(None) => {}
                Err(issue) => issues.push(issue),
            }
        }
        if cancel.is_cancelled() {
            return Err(cancelled(started));
        }

        // The OS session is the fallback, not a second opinion: it can fill in a missing
        // position (and its state/duration/title), but an exact CDP position wins.
        if position.source.is_none() {
            match self.sessions.sessions(deadline, cancel) {
                Ok(sessions) => {
                    let (info, more) = position_from_sessions(context, &sessions, path.as_deref());
                    merge_position(&mut position, info);
                    issues.extend(more);
                }
                Err(issue) => issues.push(issue),
            }
        }
        if cancel.is_cancelled() {
            return Err(cancelled(started));
        }
        for issue in issues {
            report = report.issue(issue);
        }
        report = with_position(report, &position);

        if out_of_time(deadline) {
            return Ok(report.issue(over_budget_note()));
        }

        let candidates = caption_candidates(&position.tracks, path.as_deref());
        let mut loaded = None;
        let mut cues = None;
        for candidate in &candidates {
            if cancel.is_cancelled() {
                return Err(cancelled(started));
            }
            if out_of_time(deadline) {
                return Ok(report.issue(over_budget_note()));
            }
            match self.load_caption(candidate, path.as_deref(), budget, started, cancel) {
                Ok(caption) => {
                    let parsed = parse_captions(&caption.text);
                    if parsed.cues.is_empty() {
                        report = report.issue(Issue::new(
                            IssueKind::Downgraded,
                            "the caption source has no cues; it was not used",
                        ));
                        continue;
                    }
                    loaded = Some(caption);
                    cues = Some(parsed);
                    break;
                }
                Err(issue) => report = report.issue(issue),
            }
        }

        if let (Some(caption), Some(parsed)) = (loaded, cues) {
            let cue_count = parsed.cues.len();
            let anchor = position.seconds.unwrap_or(0.0).max(0.0);
            let anchor_source = position.source_name();
            let (content, window_cues, window_truncated) =
                render_caption_window(parsed.cues, anchor);
            let window_chars = content.chars().count();
            let truncated = caption.truncated || parsed.truncated || window_truncated;
            if window_cues == 0 {
                report = report.issue(Issue::new(
                    IssueKind::Downgraded,
                    "the caption source has no cues around the current position",
                ));
            }
            let alignment = caption_alignment(&position, &caption, path.as_deref());
            report = report
                .position("caption.source", caption.label.clone())
                .position("caption.channel", caption.channel)
                .position("caption.kind", caption.kind.clone())
                .position("caption.cues", cue_count.to_string())
                .position("caption.window_cues", window_cues.to_string())
                .position("caption.window_chars", window_chars.to_string())
                .position("caption.anchor_s", fmt_seconds(anchor))
                .position("caption.anchor_source", anchor_source)
                .position("caption.truncated", truncated.to_string())
                .origin(if caption.local {
                    ContentOrigin::File
                } else {
                    ContentOrigin::None
                })
                .position_alignment(alignment)
                .content_window(content, CAPTION_WINDOW_CHARS)
                .content_already_truncated(truncated);
            if let Some(language) = caption.language {
                report = report.position("caption.language", language);
            }
            if let Some(label) = caption.track_label {
                report = report.position("caption.label", label);
            }
            if position.seconds.is_some() && window_cues > 0 {
                report = report.confidence(Confidence::High);
            }
        } else if candidates.is_empty() {
            report = report.issue(Issue::new(
                IssueKind::Downgraded,
                "no caption track or sidecar VTT/SRT was found; the locator and position are \
                 still reported",
            ));
        } else {
            report = report.issue(Issue::new(
                IssueKind::Downgraded,
                "no readable caption source was found; the locator and position are still \
                 reported",
            ));
        }

        // A DRM note is already recorded; extracting a protected frame is not attempted.
        if let (Some(provider), Some(video), Some(seconds)) =
            (&self.keyframes, path.as_deref(), position.seconds)
            && !position.encrypted
        {
            if cancel.is_cancelled() {
                return Err(cancelled(started));
            }
            if out_of_time(deadline) {
                return Ok(report.issue(over_budget_note()));
            }
            match provider.extract(video, seconds, deadline, cancel) {
                Ok(frame) => match check_frame(&frame) {
                    Ok(()) => {
                        report = report
                            .position("keyframe.format", "jpeg")
                            .position("keyframe.t_s", fmt_seconds(seconds))
                            .position("keyframe.path", frame.to_string_lossy());
                    }
                    Err(issue) => report = report.issue(issue),
                },
                Err(issue) => report = report.issue(issue),
            }
        }

        if cancel.is_cancelled() {
            return Err(cancelled(started));
        }
        if out_of_time(deadline) {
            return Ok(report.issue(over_budget_note()));
        }
        Ok(report)
    }
}

/// The production keyframe provider: one `ffmpeg` frame per requested position, written to a
/// managed directory. It never captures the desktop; a missing binary is an `Unsupported` note.
pub struct FfmpegKeyframes {
    binary: PathBuf,
    directory: PathBuf,
}

/// Frame names are unique across providers in one process, so a second extraction never
/// replaces a path the agent may still hold.
static NEXT_FRAME: AtomicU64 = AtomicU64::new(0);

impl FfmpegKeyframes {
    /// Use `ffmpeg` from `PATH` and write frames under `directory`.
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        Self {
            binary: PathBuf::from("ffmpeg"),
            directory: directory.into(),
        }
    }

    /// Use a specific binary, for a caller that manages its own ffmpeg installation.
    pub fn with_binary(directory: impl Into<PathBuf>, binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            directory: directory.into(),
        }
    }
}

impl KeyframeProvider for FfmpegKeyframes {
    fn extract(
        &self,
        video: &Path,
        position: f64,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<PathBuf, Issue> {
        if cancel.is_cancelled() {
            return Err(Issue::new(
                IssueKind::Cancelled,
                "the keyframe extraction was cancelled",
            ));
        }
        // The caller's remaining budget caps the fixed extraction deadline; a short capture
        // request must not wait the full 30 seconds for a frame.
        let limit = deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
            .map_or(KEYFRAME_TIMEOUT, |remaining| {
                remaining.min(KEYFRAME_TIMEOUT)
            });
        if limit.is_zero() {
            return Err(Issue::new(
                IssueKind::OverBudget,
                "no time is left for the keyframe extraction",
            ));
        }
        if !position.is_finite() || position < 0.0 {
            return Err(Issue::new(
                IssueKind::Failed,
                "the keyframe position is not a finite, non-negative time",
            ));
        }
        let metadata = std::fs::symlink_metadata(video).map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("the keyframe video could not be inspected: {error}"),
            )
        })?;
        if !metadata.file_type().is_file() {
            return Err(Issue::new(
                IssueKind::Unsupported,
                "the keyframe was requested for a non-regular file; nothing was extracted",
            ));
        }
        std::fs::create_dir_all(&self.directory).map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("the keyframe directory could not be created: {error}"),
            )
        })?;
        let millis = (position * 1000.0).round().min(u64::MAX as f64) as u64;
        let sequence = NEXT_FRAME.fetch_add(1, Ordering::Relaxed);
        let frame = self.directory.join(format!(
            "keyframe-{}-{sequence:04}-{millis:09}ms.jpg",
            std::process::id()
        ));
        let mut child = Command::new(&self.binary)
            .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-ss"])
            .arg(format!("{position:.3}"))
            .arg("-i")
            .arg(video)
            .args(["-frames:v", "1", "-q:v", "3", "-y"])
            .arg(&frame)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    Issue::new(
                        IssueKind::Unsupported,
                        "ffmpeg was not found; the keyframe was not extracted and nothing was \
                         written",
                    )
                } else {
                    Issue::new(
                        IssueKind::Failed,
                        format!("ffmpeg could not be started: {error}"),
                    )
                }
            })?;
        let started = Instant::now();
        let status = loop {
            if cancel.is_cancelled() {
                let _ = child.kill();
                let _ = child.wait();
                remove_frame(&frame);
                return Err(Issue::new(
                    IssueKind::Cancelled,
                    "the keyframe extraction was cancelled",
                ));
            }
            if started.elapsed() >= limit {
                let _ = child.kill();
                let _ = child.wait();
                remove_frame(&frame);
                return Err(Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "ffmpeg did not finish within {:.1} s; the keyframe was not kept",
                        limit.as_secs_f64()
                    ),
                ));
            }
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    remove_frame(&frame);
                    return Err(Issue::new(
                        IssueKind::Failed,
                        format!("the ffmpeg process could not be observed: {error}"),
                    ));
                }
            }
        };
        if !status.success() {
            remove_frame(&frame);
            return Err(Issue::new(
                IssueKind::Failed,
                format!("ffmpeg exited with {status} while extracting the keyframe"),
            ));
        }
        check_frame(&frame)?;
        Ok(frame)
    }
}

// --- Locator ---------------------------------------------------------------------------------

struct VideoSource {
    locator: ReaderLocator,
    /// The local file, when the locator names one. `None` is a remote video URL.
    path: Option<PathBuf>,
}

fn detect(context: &ReaderContext) -> Option<VideoSource> {
    if let Some(path) = context
        .document_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        let path = PathBuf::from(path);
        if is_video_path(&path) {
            return Some(file_source(path));
        }
    }
    let url = context.url.as_deref().map(str::trim)?;
    if is_http_url(url) && url_has_video_extension(url) {
        return Some(VideoSource {
            locator: ReaderLocator::url(url),
            path: None,
        });
    }
    if let Some(path) = file_url_path(url)
        && is_video_path(&path)
    {
        return Some(file_source(path));
    }
    None
}

fn file_source(path: PathBuf) -> VideoSource {
    VideoSource {
        locator: ReaderLocator::file(path.to_string_lossy().into_owned()),
        path: Some(path),
    }
}

pub(crate) fn is_video_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            VIDEO_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

pub(crate) fn url_has_video_extension(url: &str) -> bool {
    VIDEO_EXTENSIONS
        .iter()
        .any(|extension| url_ends_with_extension(url, extension))
}

// --- Position --------------------------------------------------------------------------------

/// What the reader knows about the user's place in the video. `source` is only set when a
/// channel actually reported a position.
#[derive(Debug, Default)]
struct PositionInfo {
    source: Option<VideoPositionSource>,
    state: Option<String>,
    seconds: Option<f64>,
    observed_seconds: Option<f64>,
    duration_seconds: Option<f64>,
    detail: Option<String>,
    estimated: bool,
    buffering: bool,
    video_src: Option<String>,
    tracks: Vec<TextTrack>,
    encrypted: bool,
    title: Option<String>,
}

impl PositionInfo {
    fn source_name(&self) -> &'static str {
        self.source.unwrap_or(VideoPositionSource::None).as_str()
    }
}

fn position_from_media_state(state: VideoState) -> (PositionInfo, Vec<Issue>) {
    let mut issues = Vec::new();
    let media = state.media;
    if media.element != MediaElement::Video {
        return (
            PositionInfo::default(),
            vec![Issue::new(
                IssueKind::Downgraded,
                "the controlled tab's media element is audio, not video; its position was not \
                 used",
            )],
        );
    }
    let mut position = PositionInfo {
        state: Some(if media.ended {
            "ended".into()
        } else if media.paused {
            "paused".into()
        } else {
            "playing".into()
        }),
        duration_seconds: media
            .duration
            .filter(|duration| duration.is_finite() && *duration > 0.0),
        video_src: (!media.src.is_empty()).then(|| media.src.clone()),
        tracks: media.tracks.clone(),
        encrypted: media.encrypted,
        ..PositionInfo::default()
    };
    if media.encrypted {
        issues.push(Issue::new(
            IssueKind::Unsupported,
            "the player uses encrypted media extensions (DRM); Tweakie does not parse \
             protected content or extract its frames",
        ));
    }
    let Some(current) = media.current_time else {
        issues.push(Issue::new(
            IssueKind::Downgraded,
            "the player did not report a current position",
        ));
        return (position, issues);
    };
    if state.source == VideoPositionSource::None {
        position.observed_seconds = Some(current);
        issues.push(Issue::new(
            IssueKind::Failed,
            "the media-state provider did not name a position source; the timestamp was not used",
        ));
        return (position, issues);
    }
    // A CDP seek on a source without Range support can leave `currentTime` at zero with the
    // media still loading. That number is not the user's position, so it is reported as unknown
    // with an explanation instead of an exact 0.000. Only a CDP observation can be a parser
    // reset: a `file` provider reports a stored position, so its 0 s is trusted as given.
    let reset_suspected = state.source == VideoPositionSource::Cdp
        && !media.paused
        && !media.ended
        && current <= 0.5
        && media.ready_state <= 1
        && position.duration_seconds.is_some();
    if reset_suspected {
        position.observed_seconds = Some(current);
        position.buffering = true;
        issues.push(Issue::new(
            IssueKind::Downgraded,
            "the player reports 0 s while the media is still loading; if this followed a seek, \
             the source may not support Range requests, so the timestamp is not trusted",
        ));
    } else {
        position.source = Some(state.source);
        position.seconds = Some(current);
        if state.source != VideoPositionSource::Cdp {
            position.observed_seconds = Some(current);
        }
    }
    (position, issues)
}

fn position_from_sessions(
    context: &ReaderContext,
    sessions: &MediaSessions,
    video: Option<&Path>,
) -> (PositionInfo, Vec<Issue>) {
    let mut issues = sessions.issues.clone();
    let Some(session) = select_session(context, sessions, video) else {
        if sessions.sessions.is_empty() && sessions.current.is_none() {
            // When the sensor itself failed, its own issue explains the absence; a second
            // "no session" note would contradict it.
            if issues.is_empty() {
                issues.push(Issue::new(
                    IssueKind::Downgraded,
                    "the OS reports no media session; the position is unknown",
                ));
            }
        } else {
            issues.push(Issue::new(
                IssueKind::Downgraded,
                "the OS media session does not belong to the focused app; its position was not \
                 used",
            ));
        }
        return (PositionInfo::default(), issues);
    };
    issues.extend(session.issues.clone());
    let mut position = PositionInfo {
        state: Some(session.playback_state.as_str().into()),
        duration_seconds: session_duration(session),
        title: session.title.clone(),
        ..PositionInfo::default()
    };
    if let Some(reported) = &session.position
        && reported.seconds.is_finite()
        && reported.seconds >= 0.0
    {
        position.source = Some(VideoPositionSource::Smtc);
        position.seconds = Some(reported.seconds);
        position.observed_seconds = Some(reported.observed_seconds)
            .filter(|observed| observed.is_finite() && *observed >= 0.0);
        position.estimated = reported.is_estimated();
        position.detail = reported.detail.clone().or_else(|| {
            position
                .estimated
                .then(|| "estimated from SMTC LastUpdatedTime".into())
        });
    }
    if position.source.is_none() {
        issues.push(Issue::new(
            IssueKind::Downgraded,
            "the OS media session reported no position",
        ));
    }
    (position, issues)
}

fn merge_position(base: &mut PositionInfo, filled: PositionInfo) {
    // A fallback channel only fills in a position; it does not erase what the primary channel
    // observed (for example the 0 s of a suspected seek reset).
    if base.source.is_none() && filled.source.is_some() {
        base.source = filled.source;
        base.seconds = filled.seconds;
        base.observed_seconds = base.observed_seconds.or(filled.observed_seconds);
        base.estimated = filled.estimated;
        base.detail = filled.detail;
        // The buffering flag belongs to the primary channel's reset observation; the position
        // reported now came from the fallback channel.
        base.buffering = false;
    }
    if base.state.is_none() {
        base.state = filled.state;
    }
    if base.duration_seconds.is_none() {
        base.duration_seconds = filled.duration_seconds;
    }
    if base.title.is_none() {
        base.title = filled.title;
    }
    if base.video_src.is_none() {
        base.video_src = filled.video_src;
    }
    if base.tracks.is_empty() {
        base.tracks = filled.tracks;
    }
    base.encrypted |= filled.encrypted;
}

fn select_session<'a>(
    context: &ReaderContext,
    sessions: &'a MediaSessions,
    video: Option<&Path>,
) -> Option<&'a MediaSession> {
    let candidates: Vec<&MediaSession> = sessions
        .current
        .iter()
        .chain(sessions.sessions.iter())
        .collect();
    if let Some(session) = candidates
        .iter()
        .copied()
        .find(|session| app_matches(context, session))
    {
        return Some(session);
    }
    // The title is weaker evidence than the app id, so only an exact normalized match to the
    // file stem is accepted. A substring match would let a common stem such as "video" borrow
    // an unrelated app's session titled "A video"; with no focused app, no title is enough
    // unless it names the file exactly.
    let stem = normalize(video?.file_stem()?.to_string_lossy().as_ref());
    if stem.is_empty() {
        return None;
    }
    candidates.iter().copied().find(|session| {
        session
            .title
            .as_deref()
            .is_some_and(|title| normalize(title) == stem)
    })
}

fn app_matches(context: &ReaderContext, session: &MediaSession) -> bool {
    let session = normalize(&session.app_id);
    if session.is_empty() {
        return false;
    }
    let Some(app) = &context.app else {
        return false;
    };
    [app.id.as_deref(), app.name.as_deref()]
        .into_iter()
        .flatten()
        .filter(|value| !value.trim().is_empty())
        .map(normalize)
        .any(|candidate| {
            !candidate.is_empty() && (session.contains(&candidate) || candidate.contains(&session))
        })
}

fn normalize(value: &str) -> String {
    value
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

fn session_duration(session: &MediaSession) -> Option<f64> {
    match (session.start_seconds, session.end_seconds) {
        (Some(start), Some(end)) if start.is_finite() && end.is_finite() && end >= start => {
            let duration = end - start;
            (duration > 0.0).then_some(duration)
        }
        (_, Some(end)) if end.is_finite() && end > 0.0 => Some(end),
        _ => None,
    }
}

fn with_position(mut report: ReaderReport, position: &PositionInfo) -> ReaderReport {
    report = report
        .position(
            "state",
            position.state.clone().unwrap_or_else(|| "unknown".into()),
        )
        .position(
            "position_s",
            position
                .seconds
                .map(fmt_seconds)
                .unwrap_or_else(|| "unknown".into()),
        )
        .position(
            "duration_s",
            position
                .duration_seconds
                .map(fmt_seconds)
                .unwrap_or_else(|| "unknown".into()),
        )
        .position("position_source", position.source_name());
    if let Some(observed) = position.observed_seconds {
        report = report.position("observed_s", fmt_seconds(observed));
    }
    if position.estimated {
        report = report.position("estimated", "true");
    }
    if position.buffering {
        report = report.position("buffering", "true");
    }
    if let Some(detail) = &position.detail {
        report = report.position("detail", detail.clone());
    }
    if let Some(src) = &position.video_src {
        report = report.position("video_src", src.clone());
    }
    if let Some(title) = &position.title {
        report = report.position("title", title.clone());
    }
    if !position.tracks.is_empty() {
        report = report.position("tracks", position.tracks.len().to_string());
        for (index, track) in position.tracks.iter().take(MAX_TRACK_LINES).enumerate() {
            let parts: Vec<&str> = [
                track.kind.as_str(),
                track.language.as_str(),
                track.label.as_str(),
                track.mode.as_str(),
            ]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect();
            report = report.position(format!("track.{index}"), parts.join(" "));
        }
    }
    if position.encrypted {
        report = report.position("encrypted", "true");
    }
    report
}

// --- Captions --------------------------------------------------------------------------------

enum CaptionCandidate {
    Track(TextTrack),
    Sidecar(PathBuf),
}

struct LoadedCaptions {
    label: String,
    kind: String,
    language: Option<String>,
    track_label: Option<String>,
    channel: &'static str,
    from_track: bool,
    local: bool,
    text: String,
    truncated: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct Cue {
    start_s: f64,
    end_s: f64,
    text: String,
}

struct ParsedCaptions {
    cues: Vec<Cue>,
    truncated: bool,
}

fn caption_candidates(tracks: &[TextTrack], video: Option<&Path>) -> Vec<CaptionCandidate> {
    let mut candidates = Vec::new();
    if let Some(track) = caption_track(tracks) {
        candidates.push(CaptionCandidate::Track(track.clone()));
    }
    if let Some(video) = video {
        candidates.extend(
            sidecar_candidates(video)
                .into_iter()
                .map(CaptionCandidate::Sidecar),
        );
    }
    candidates
}

fn caption_track(tracks: &[TextTrack]) -> Option<&TextTrack> {
    tracks
        .iter()
        .filter(|track| {
            !track.src.is_empty()
                && matches!(
                    track.kind.to_ascii_lowercase().as_str(),
                    "captions" | "subtitles"
                )
        })
        .min_by_key(|track| match track.mode.to_ascii_lowercase().as_str() {
            "showing" => 0,
            "hidden" => 1,
            _ => 2,
        })
}

fn caption_kind(track: &TextTrack) -> String {
    optional(track.kind.clone()).unwrap_or_else(|| "captions".into())
}

/// Sidecars next to the video: `<stem>.vtt`/`.srt` first, then `<stem>.<language>.vtt`/`.srt`.
/// The directory listing is flat and bounded; nothing is read recursively.
fn sidecar_candidates(video: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let Some(stem) = video.file_stem().and_then(|stem| stem.to_str()) else {
        return candidates;
    };
    if stem.is_empty() {
        return candidates;
    }
    for extension in ["vtt", "srt", "VTT", "SRT"] {
        push_sidecar(&mut candidates, video.with_extension(extension));
    }
    let Some(parent) = video.parent() else {
        return candidates;
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return candidates;
    };
    let stem = stem.to_ascii_lowercase();
    let mut variants = Vec::new();
    for (index, entry) in entries.flatten().enumerate() {
        if index >= MAX_DIRECTORY_ENTRIES {
            break;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let name = name.to_ascii_lowercase();
        let Some(dot) = name.rfind('.') else {
            continue;
        };
        if !matches!(&name[dot + 1..], "vtt" | "srt") {
            continue;
        }
        let base = &name[..dot];
        if base.len() > stem.len()
            && base.starts_with(&stem)
            && base.as_bytes().get(stem.len()) == Some(&b'.')
        {
            variants.push(entry.path());
        }
    }
    variants.sort();
    for variant in variants {
        push_sidecar(&mut candidates, variant);
    }
    candidates
}

fn push_sidecar(candidates: &mut Vec<PathBuf>, path: PathBuf) {
    if candidates.len() >= MAX_CAPTION_SIDECARS || candidates.iter().any(|known| known == &path) {
        return;
    }
    if std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_file()) {
        candidates.push(path);
    }
}

fn parse_captions(text: &str) -> ParsedCaptions {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut cues = Vec::new();
    let mut truncated = false;
    let mut block: Vec<&str> = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !block.is_empty() {
                push_cue(&block, &mut cues, &mut truncated);
                block.clear();
            }
        } else {
            block.push(line);
        }
    }
    if !block.is_empty() {
        push_cue(&block, &mut cues, &mut truncated);
    }
    ParsedCaptions { cues, truncated }
}

fn push_cue(block: &[&str], cues: &mut Vec<Cue>, truncated: &mut bool) {
    let Some(cue) = cue_from_block(block, truncated) else {
        return;
    };
    if cues.len() >= MAX_CAPTION_CUES {
        *truncated = true;
        return;
    }
    cues.push(cue);
}

fn cue_from_block(block: &[&str], truncated: &mut bool) -> Option<Cue> {
    // A cue identifier may itself contain "-->" (it only has to avoid a blank line), so use the
    // first line whose two sides both parse as timestamps.
    let (arrow, start_s, end_s) = block.iter().enumerate().find_map(|(index, line)| {
        let (left, right) = line.split_once("-->")?;
        let start_s = parse_timestamp(left)?;
        let end_s = parse_timestamp(right.split_whitespace().next()?)?;
        Some((index, start_s, end_s))
    })?;
    if end_s < start_s {
        return None;
    }
    let mut text = String::new();
    for line in &block[arrow + 1..] {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(line);
    }
    if text.is_empty() {
        return None;
    }
    let mut chars = text.chars();
    let text: String = chars.by_ref().take(MAX_CUE_TEXT_CHARS).collect();
    if chars.next().is_some() {
        *truncated = true;
    }
    Some(Cue {
        start_s,
        end_s,
        text,
    })
}

fn parse_timestamp(value: &str) -> Option<f64> {
    let value = value.trim().replace(',', ".");
    let parts: Vec<&str> = value.split(':').collect();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [minutes, seconds] => (0.0, integer(minutes)?, decimal(seconds)?),
        [hours, minutes, seconds] => (integer(hours)?, integer(minutes)?, decimal(seconds)?),
        _ => return None,
    };
    if minutes >= 60.0 || seconds >= 60.0 {
        return None;
    }
    let total = hours * 3600.0 + minutes * 60.0 + seconds;
    total.is_finite().then_some(total)
}

fn integer(value: &str) -> Option<f64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn decimal(value: &str) -> Option<f64> {
    if value.is_empty() || value == "." {
        return None;
    }
    let mut dots = 0;
    for byte in value.bytes() {
        if byte == b'.' {
            dots += 1;
            if dots > 1 {
                return None;
            }
        } else if !byte.is_ascii_digit() {
            return None;
        }
    }
    value.parse().ok()
}

/// Select cues overlapping `anchor ± 30 s`, in time order, capped at 40 cues and 8 KiB.
fn render_caption_window(cues: Vec<Cue>, anchor: f64) -> (String, usize, bool) {
    let low = anchor - CAPTION_WINDOW_SECONDS;
    let high = anchor + CAPTION_WINDOW_SECONDS;
    let mut selected: Vec<Cue> = cues
        .into_iter()
        .filter(|cue| cue.end_s >= low && cue.start_s <= high)
        .collect();
    selected.sort_by(|left, right| {
        left.start_s
            .total_cmp(&right.start_s)
            .then(left.end_s.total_cmp(&right.end_s))
    });
    let mut truncated = selected.len() > CAPTION_WINDOW_CUES;
    let mut out = String::new();
    let mut count = 0;
    for cue in selected.iter().take(CAPTION_WINDOW_CUES) {
        let line = format!(
            "[{} - {}] {}\n",
            fmt_clock(cue.start_s),
            fmt_clock(cue.end_s),
            cue.text
        );
        let line_chars = line.chars().count();
        let used = out.chars().count();
        if used + line_chars > CAPTION_WINDOW_CHARS {
            let remaining = CAPTION_WINDOW_CHARS.saturating_sub(used);
            if remaining > 0 {
                out.extend(line.chars().take(remaining));
            }
            truncated = true;
            break;
        }
        out.push_str(&line);
        count += 1;
    }
    (out.trim_end().to_owned(), count, truncated)
}

fn caption_alignment(
    position: &PositionInfo,
    caption: &LoadedCaptions,
    video: Option<&Path>,
) -> PositionAlignment {
    match position.source {
        Some(VideoPositionSource::Cdp) => {
            if caption.from_track {
                return PositionAlignment::SameSource;
            }
            if let (Some(src), Some(video)) = (position.video_src.as_deref(), video)
                && same_path(src, video)
            {
                return PositionAlignment::SameSource;
            }
            PositionAlignment::CrossSource
        }
        Some(VideoPositionSource::Smtc) => PositionAlignment::CrossSource,
        Some(VideoPositionSource::File) => {
            if caption.local {
                PositionAlignment::SameSource
            } else {
                PositionAlignment::Unknown
            }
        }
        Some(VideoPositionSource::None) | None => PositionAlignment::Unknown,
    }
}

pub(crate) fn same_path(src: &str, path: &Path) -> bool {
    let Some(known) = file_url_path(src) else {
        return false;
    };
    let known = lexical_path(&known);
    let path = lexical_path(path);
    #[cfg(windows)]
    {
        known
            .to_string_lossy()
            .eq_ignore_ascii_case(&path.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        known == path
    }
}

/// Whether a page-supplied local track sits in the local video's directory. A track in a
/// subdirectory is not accepted: the page does not get to name a path outside the video's folder.
fn same_parent(video: &Path, track: &Path) -> bool {
    let video = lexical_path(video);
    let track = lexical_path(track);
    match (video.parent(), track.parent()) {
        (Some(video), Some(track)) => {
            #[cfg(windows)]
            {
                video
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&track.to_string_lossy())
            }
            #[cfg(not(windows))]
            {
                video == track
            }
        }
        _ => false,
    }
}

/// Remove `.` and resolve `..` without touching the filesystem, so a `file://` URL whose path
/// contains `..` compares equal to the app-reported path.
fn lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Local caption decoding: UTF-8, then Windows-1252. This deliberately skips the web reader's
/// `<meta charset>` prologue scan: a subtitle line that merely mentions `charset=` is content,
/// not a declaration, and must not change how the rest of the file is decoded. When the byte cap
/// cut the file, an incomplete multi-byte sequence at the end is truncation rather than evidence
/// of another encoding: decoding the whole buffer as Windows-1252 would garble the valid UTF-8
/// prefix (which is the only content the reader returns for that caption).
fn decode_captions(bytes: &[u8], truncated: bool) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(error) if truncated && error.error_len().is_none() => {
            String::from_utf8_lossy(&bytes[..error.valid_up_to()]).into_owned()
        }
        Err(_) => WINDOWS_1252.decode(bytes).0.into_owned(),
    }
}

fn cap_text(mut text: String, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text, false);
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    (text, true)
}

fn optional(value: String) -> Option<String> {
    (!value.trim().is_empty()).then_some(value)
}

// --- Helpers ---------------------------------------------------------------------------------

pub(crate) fn fmt_seconds(seconds: f64) -> String {
    if seconds.is_finite() {
        format!("{seconds:.3}")
    } else {
        "unknown".into()
    }
}

pub(crate) fn fmt_clock(seconds: f64) -> String {
    let total_ms = (seconds.max(0.0) * 1000.0).round() as u64;
    let millis = total_ms % 1000;
    let total_seconds = total_ms / 1000;
    format!(
        "{:02}:{:02}:{:02}.{millis:03}",
        total_seconds / 3600,
        (total_seconds / 60) % 60,
        total_seconds % 60
    )
}

fn fetch_timeout(budget: Budget, started: Instant) -> Duration {
    match budget.time {
        Some(limit) => limit
            .saturating_sub(started.elapsed())
            .min(CAPTION_FETCH_TIMEOUT),
        None => CAPTION_FETCH_TIMEOUT,
    }
}

fn check_frame(path: &Path) -> Result<(), Issue> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        Issue::new(
            IssueKind::Failed,
            format!("the keyframe file could not be read after extraction: {error}"),
        )
    })?;
    if !metadata.file_type().is_file() || metadata.len() == 0 || metadata.len() > MAX_KEYFRAME_BYTES
    {
        remove_frame(path);
        return Err(Issue::new(
            IssueKind::Failed,
            "the keyframe provider produced no usable file; it was not reported",
        ));
    }
    Ok(())
}

fn remove_frame(path: &Path) {
    let _ = std::fs::remove_file(path);
}

fn cancelled(started: Instant) -> ReaderFailure {
    ReaderFailure::spent(
        Issue::new(
            IssueKind::Cancelled,
            "video_watcher was cancelled; its partial result was dropped",
        ),
        spent(started),
    )
}

fn over_budget(started: Instant) -> ReaderFailure {
    ReaderFailure::spent(
        Issue::new(
            IssueKind::OverBudget,
            "video_watcher had no time to start; its result was dropped",
        ),
        spent(started),
    )
}

fn over_budget_note() -> Issue {
    Issue::new(
        IssueKind::OverBudget,
        "video_watcher ran out of time; the result reports what it read",
    )
}

fn spent(started: Instant) -> Budget {
    Budget {
        time: Some(started.elapsed()),
        ..Budget::default()
    }
}

fn out_of_time(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|deadline| Instant::now() >= deadline)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicU64;

    use contracts::{EvidenceContent, Trust};

    use super::*;
    use crate::readers::context::ReaderApp;

    const VTT: &str = "WEBVTT\n\n\
        00:00:05.000 --> 00:00:07.000\nfirst\n\n\
        00:00:12.000 --> 00:00:15.000\nsecond\n\n\
        00:00:40.000 --> 00:00:42.000\nthird\n\n\
        00:01:20.000 --> 00:01:22.000\nfourth\n";

    fn scratch_dir() -> PathBuf {
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("video-reader-tests");
        std::fs::create_dir_all(&directory).expect("the test scratch directory");
        directory
    }

    fn scratch_path(name: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        scratch_dir().join(format!(
            "tweakie-video-{}-{sequence}-{name}",
            std::process::id()
        ))
    }

    fn write(path: &Path, text: &str) {
        std::fs::write(path, text).expect("a test file");
    }

    fn file_url(path: &Path) -> String {
        let path = path.to_string_lossy();
        #[cfg(windows)]
        let path = path.replace('\\', "/");
        format!("file:///{path}")
    }

    fn context(path: Option<&Path>, url: Option<&str>) -> ReaderContext {
        ReaderContext {
            app: Some(ReaderApp {
                id: Some("chrome.exe".into()),
                name: Some("Google Chrome".into()),
                pid: Some(1),
                window_title: None,
            }),
            url: url.map(str::to_owned),
            document_path: path.map(|path| path.to_string_lossy().into_owned()),
            ..ReaderContext::default()
        }
    }

    fn media_state(current_time: f64, paused: bool, ready_state: u32, src: String) -> MediaState {
        MediaState {
            element: MediaElement::Video,
            src,
            sources: Vec::new(),
            current_time: Some(current_time),
            duration: Some(120.0),
            paused,
            ended: false,
            ready_state,
            muted: false,
            volume: Some(1.0),
            playback_rate: Some(1.0),
            encrypted: false,
            tracks: Vec::new(),
        }
    }

    struct FixedState {
        state: Option<VideoState>,
        calls: AtomicU64,
    }

    impl VideoStateProvider for FixedState {
        fn state(
            &self,
            _: &ReaderContext,
            _: Option<Instant>,
            _: &Cancel,
        ) -> Result<Option<VideoState>, Issue> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.state.clone())
        }
    }

    struct NoSessions;

    impl MediaSessionProvider for NoSessions {
        fn sessions(&self, _: Option<Instant>, _: &Cancel) -> Result<MediaSessions, Issue> {
            Ok(MediaSessions::default())
        }
    }

    struct FixedSessions {
        sessions: MediaSessions,
    }

    impl MediaSessionProvider for FixedSessions {
        fn sessions(&self, _: Option<Instant>, _: &Cancel) -> Result<MediaSessions, Issue> {
            Ok(self.sessions.clone())
        }
    }

    struct FixedFetcher {
        body: Vec<u8>,
        status: u16,
        calls: AtomicU64,
        seen: Mutex<Vec<String>>,
    }

    impl FixedFetcher {
        fn ok(body: &str) -> Self {
            Self {
                body: body.as_bytes().to_vec(),
                status: 200,
                calls: AtomicU64::new(0),
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl WebFetcher for FixedFetcher {
        fn fetch(
            &self,
            url: &str,
            _: Duration,
            _: &Cancel,
        ) -> Result<crate::fetchers::FetchedPage, Issue> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.seen.lock().unwrap().push(url.to_owned());
            Ok(crate::fetchers::FetchedPage {
                status: self.status,
                content_type: Some("text/vtt; charset=utf-8".into()),
                body: self.body.clone(),
                truncated: false,
            })
        }
    }

    struct FixedKeyframes {
        frame: PathBuf,
        calls: AtomicU64,
        fail: bool,
    }

    impl KeyframeProvider for FixedKeyframes {
        fn extract(
            &self,
            _: &Path,
            _: f64,
            _: Option<Instant>,
            _: &Cancel,
        ) -> Result<PathBuf, Issue> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                return Err(Issue::new(IssueKind::Failed, "ffmpeg failed"));
            }
            Ok(self.frame.clone())
        }
    }

    fn reader_with_state(state: MediaState) -> VideoReader {
        VideoReader::new()
            .with_state_provider(Arc::new(FixedState {
                state: Some(VideoState {
                    media: state,
                    source: VideoPositionSource::Cdp,
                }),
                calls: AtomicU64::new(0),
            }))
            .with_media_sessions(Arc::new(NoSessions))
    }

    fn read(reader: &VideoReader, context: &ReaderContext) -> String {
        reader
            .read(context, Budget::default(), &Cancel::default())
            .expect("a video report")
            .render()
    }

    #[test]
    fn a_local_mp4_and_a_sidecar_yield_position_and_a_caption_window() {
        let video = scratch_path("sample.mp4");
        let sidecar = video.with_extension("vtt");
        write(&sidecar, VTT);
        let reader = reader_with_state(media_state(12.5, false, 4, file_url(&video)));
        let text = read(&reader, &context(Some(&video), None));

        assert!(
            text.starts_with(&format!(
                "schema: {}\n",
                crate::readers::report::READER_BLOCK_SCHEMA
            )),
            "{text}"
        );
        assert!(!text.contains("\nkind:"), "{text}");
        assert!(text.contains("locator.type: file"), "{text}");
        assert!(text.contains("position.position_s: 12.500"), "{text}");
        assert!(text.contains("position.duration_s: 120.000"), "{text}");
        assert!(text.contains("position.position_source: cdp"), "{text}");
        assert!(text.contains("position.state: playing"), "{text}");
        assert!(text.contains("content.freshness: unknown"), "{text}");
        assert!(!text.contains("content.position_alignment"), "{text}");
        assert!(text.contains("position.caption.channel: sidecar"), "{text}");
        assert!(text.contains("position.caption.cues: 4"), "{text}");
        assert!(text.contains("position.caption.window_cues: 3"), "{text}");
        assert!(text.contains("position.caption.anchor_s: 12.500"), "{text}");
        assert!(
            text.contains("position.caption.anchor_source: cdp"),
            "{text}"
        );
        assert!(!text.contains("content.truncated"), "{text}");
        assert!(
            text.contains("[00:00:12.000 - 00:00:15.000] second"),
            "{text}"
        );
        assert!(!text.contains("fourth"), "{text}");
        let _ = std::fs::remove_file(&sidecar);
    }

    #[test]
    fn an_srt_sidecar_with_comma_timestamps_is_parsed() {
        let video = scratch_path("sample.srt-video.mkv");
        let sidecar = video.with_extension("srt");
        write(
            &sidecar,
            "1\n00:00:01,250 --> 00:00:03,500\nfirst line\nsecond line\n\n\
             2\n00:00:59,000 --> 00:01:01,000\nlater\n",
        );
        let text = read(
            &VideoReader::new().with_media_sessions(Arc::new(NoSessions)),
            &context(Some(&video), None),
        );
        assert!(text.contains("position.position_source: none"), "{text}");
        assert!(
            text.contains("position.caption.anchor_source: none"),
            "{text}"
        );
        assert!(
            text.contains("[00:00:01.250 - 00:00:03.500] first line second line"),
            "{text}"
        );
        assert!(text.contains("position.caption.window_cues: 1"), "{text}");
        let _ = std::fs::remove_file(&sidecar);
    }

    #[test]
    fn a_language_variant_sidecar_is_found_without_recursion() {
        let video = scratch_path("movie.mp4");
        let sidecar = video.with_extension("en.vtt");
        write(&sidecar, VTT);
        let text = read(
            &VideoReader::new().with_media_sessions(Arc::new(NoSessions)),
            &context(Some(&video), None),
        );
        assert!(text.contains("position.caption.channel: sidecar"), "{text}");
        assert!(text.contains("first"), "{text}");
        let _ = std::fs::remove_file(&sidecar);
    }

    #[test]
    fn the_caption_window_is_capped_by_cue_count() {
        let video = scratch_path("many-cues.mp4");
        let sidecar = video.with_extension("vtt");
        let mut vtt = String::from("WEBVTT\n\n");
        for index in 0..60 {
            let start = index as f64 * 0.3;
            vtt.push_str(&format!(
                "00:00:{start:06.3} --> 00:00:{:06.3}\ncue {index}\n\n",
                start + 0.3
            ));
        }
        write(&sidecar, &vtt);
        let text = read(
            &VideoReader::new().with_media_sessions(Arc::new(NoSessions)),
            &context(Some(&video), None),
        );
        assert!(text.contains("position.caption.window_cues: 40"), "{text}");
        assert!(text.contains("position.caption.truncated: true"), "{text}");
        assert!(text.contains("content.truncated: true"), "{text}");
        let _ = std::fs::remove_file(&sidecar);
    }

    #[test]
    fn the_caption_window_is_capped_by_characters() {
        let video = scratch_path("many-chars.mp4");
        let sidecar = video.with_extension("vtt");
        let mut vtt = String::from("WEBVTT\n\n");
        for index in 0..40 {
            let start = index as f64 * 0.5;
            vtt.push_str(&format!(
                "00:00:{start:06.3} --> 00:00:{:06.3}\ncue {index} {}\n\n",
                start + 0.5,
                "x".repeat(1_000)
            ));
        }
        write(&sidecar, &vtt);
        let text = read(
            &VideoReader::new().with_media_sessions(Arc::new(NoSessions)),
            &context(Some(&video), None),
        );
        assert!(text.contains("position.caption.truncated: true"), "{text}");
        assert!(text.contains("content.truncated: true"), "{text}");
        let chars = text
            .lines()
            .find(|line| line.starts_with("position.caption.window_chars: "))
            .and_then(|line| line.split(": ").nth(1))
            .and_then(|value| value.parse::<usize>().ok())
            .expect("window chars");
        assert_eq!(chars, CAPTION_WINDOW_CHARS, "{text}");
        let _ = std::fs::remove_file(&sidecar);
    }

    #[test]
    fn a_seek_that_resets_the_timeline_is_not_an_exact_position() {
        let video = scratch_path("reset.mp4");
        let reader = reader_with_state(media_state(0.0, false, 1, file_url(&video)));
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.position_source: none"), "{text}");
        assert!(text.contains("position.position_s: unknown"), "{text}");
        assert!(text.contains("position.observed_s: 0.000"), "{text}");
        assert!(text.contains("position.buffering: true"), "{text}");
        assert!(text.contains("Range"), "{text}");
        assert!(text.contains("issue.0.downgraded"), "{text}");
    }

    #[test]
    fn a_played_zero_is_still_an_exact_position() {
        let video = scratch_path("start.mp4");
        let reader = reader_with_state(media_state(0.0, false, 4, file_url(&video)));
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.position_source: cdp"), "{text}");
        assert!(text.contains("position.position_s: 0.000"), "{text}");
        assert!(!text.contains("Range"), "{text}");
    }

    fn smtc_session(app_id: &str, seconds: Option<f64>) -> MediaSession {
        MediaSession {
            app_id: app_id.into(),
            title: Some("A video".into()),
            artist: None,
            album: None,
            playback_state: crate::media::PlaybackState::Playing,
            start_seconds: Some(0.0),
            end_seconds: Some(120.0),
            position: seconds.map(|seconds| crate::media::MediaPosition {
                seconds,
                observed_seconds: seconds,
                source: crate::media::MediaPositionSource::SmtcExtrapolated,
                detail: None,
            }),
            last_updated: None,
            issues: Vec::new(),
        }
    }

    fn sessions_with(session: MediaSession) -> MediaSessions {
        MediaSessions {
            current: Some(session.clone()),
            sessions: vec![session],
            issues: Vec::new(),
        }
    }

    #[test]
    fn smtc_is_used_for_the_focused_app_with_an_explicit_source() {
        let video = scratch_path("smtc.mp4");
        let sidecar = video.with_extension("vtt");
        write(&sidecar, VTT);
        let reader = VideoReader::new().with_media_sessions(Arc::new(FixedSessions {
            sessions: sessions_with(smtc_session("Chrome", Some(16.831))),
        }));
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.position_source: smtc"), "{text}");
        assert!(text.contains("position.position_s: 16.831"), "{text}");
        assert!(text.contains("position.estimated: true"), "{text}");
        assert!(text.contains("position.duration_s: 120.000"), "{text}");
        assert!(!text.contains("content.position_alignment"), "{text}");
        let _ = std::fs::remove_file(&sidecar);
    }

    #[test]
    fn a_session_from_another_app_is_not_used() {
        let video = scratch_path("other.mp4");
        let reader = VideoReader::new().with_media_sessions(Arc::new(FixedSessions {
            sessions: sessions_with(smtc_session("Spotify.exe", Some(16.831))),
        }));
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.position_source: none"), "{text}");
        assert!(
            text.contains("does not belong to the focused app"),
            "{text}"
        );
    }

    #[test]
    fn a_page_caption_track_is_fetched_anonymously() {
        let video = scratch_path("page.mp4");
        let mut state = media_state(10.0, true, 4, file_url(&video));
        state.tracks = vec![TextTrack {
            kind: "captions".into(),
            label: "English".into(),
            language: "en".into(),
            mode: "showing".into(),
            src: "https://cdn.test/captions.vtt".into(),
        }];
        let fetcher = Arc::new(FixedFetcher::ok(VTT));
        let reader = reader_with_state(state).with_fetcher(fetcher.clone());
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.caption.channel: track"), "{text}");
        assert!(
            text.contains("position.caption.source: https://cdn.test/captions.vtt"),
            "{text}"
        );
        assert!(text.contains("position.caption.language: en"), "{text}");
        assert!(!text.contains("content.position_alignment"), "{text}");
        assert!(text.contains("second"), "{text}");
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            fetcher.seen.lock().unwrap().as_slice(),
            ["https://cdn.test/captions.vtt"]
        );
    }

    #[test]
    fn a_refused_track_falls_back_to_a_sidecar_with_a_note() {
        let video = scratch_path("fallback.mp4");
        let sidecar = video.with_extension("vtt");
        write(&sidecar, VTT);
        let mut state = media_state(12.0, true, 4, file_url(&video));
        state.tracks = vec![TextTrack {
            kind: "captions".into(),
            label: "English".into(),
            language: "en".into(),
            mode: "showing".into(),
            src: "https://cdn.test/private.vtt".into(),
        }];
        let fetcher = Arc::new(FixedFetcher {
            body: Vec::new(),
            status: 403,
            calls: AtomicU64::new(0),
            seen: Mutex::new(Vec::new()),
        });
        let reader = reader_with_state(state).with_fetcher(fetcher);
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.caption.channel: sidecar"), "{text}");
        assert!(text.contains("HTTP status 403"), "{text}");
        assert!(text.contains("second"), "{text}");
        let _ = std::fs::remove_file(&sidecar);
    }

    #[test]
    fn a_file_track_is_read_without_a_fetch() {
        let video = scratch_path("file-track.mp4");
        let track = scratch_path("file-track.vtt");
        write(&track, VTT);
        let mut state = media_state(12.0, true, 4, file_url(&video));
        state.tracks = vec![TextTrack {
            kind: "subtitles".into(),
            label: "Local".into(),
            language: "en".into(),
            mode: "showing".into(),
            src: file_url(&track),
        }];
        let fetcher = Arc::new(FixedFetcher::ok(
            "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nwrong\n",
        ));
        let reader = reader_with_state(state).with_fetcher(fetcher.clone());
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.caption.kind: subtitles"), "{text}");
        assert!(text.contains("second"), "{text}");
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_file(&track);
    }

    #[test]
    fn a_page_caption_track_on_a_private_host_is_not_fetched() {
        let video = scratch_path("private-track.mp4");
        let mut state = media_state(10.0, true, 4, file_url(&video));
        state.tracks = vec![TextTrack {
            kind: "captions".into(),
            label: "Private".into(),
            language: "en".into(),
            mode: "showing".into(),
            src: "http://127.0.0.1:9/captions.vtt".into(),
        }];
        let fetcher = Arc::new(FixedFetcher::ok(VTT));
        let reader = reader_with_state(state).with_fetcher(fetcher.clone());
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("not a public destination"), "{text}");
        assert_eq!(fetcher.calls.load(Ordering::SeqCst), 0);
        assert!(!text.contains("second"), "{text}");
    }

    #[test]
    fn a_page_file_track_outside_the_video_directory_is_refused() {
        let directory = scratch_path("confined-dir");
        std::fs::create_dir_all(&directory).expect("a video directory");
        let video = directory.join("confined.mp4");
        let outside = scratch_path("outside.vtt");
        write(&outside, VTT);
        let mut state = media_state(10.0, true, 4, file_url(&video));
        state.tracks = vec![TextTrack {
            kind: "captions".into(),
            label: "Outside".into(),
            language: "en".into(),
            mode: "showing".into(),
            src: file_url(&outside),
        }];
        let reader = reader_with_state(state);
        let text = read(&reader, &context(Some(&video), None));
        assert!(
            text.contains("outside the local video's directory"),
            "{text}"
        );
        assert!(!text.contains("second"), "{text}");
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_common_file_stem_does_not_borrow_another_apps_session() {
        let directory = scratch_path("common-stem-dir");
        std::fs::create_dir_all(&directory).expect("a video directory");
        let video = directory.join("video.mp4");
        let reader = VideoReader::new().with_media_sessions(Arc::new(FixedSessions {
            sessions: sessions_with(smtc_session("Spotify.exe", Some(16.831))),
        }));
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.position_source: none"), "{text}");
        assert!(
            text.contains("does not belong to the focused app"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn an_exact_title_match_can_name_a_local_video() {
        let directory = scratch_path("exact-title-dir");
        std::fs::create_dir_all(&directory).expect("a video directory");
        let video = directory.join("concert.mp4");
        let mut session = smtc_session("Unknown.exe", Some(20.0));
        session.title = Some("concert".into());
        let reader = VideoReader::new().with_media_sessions(Arc::new(FixedSessions {
            sessions: sessions_with(session),
        }));
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.position_source: smtc"), "{text}");
        assert!(text.contains("position.position_s: 20.000"), "{text}");
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_stored_position_at_zero_is_trusted() {
        let video = scratch_path("stored.mp4");
        let reader = VideoReader::new()
            .with_state_provider(Arc::new(FixedState {
                state: Some(VideoState {
                    media: media_state(0.0, false, 0, file_url(&video)),
                    source: VideoPositionSource::File,
                }),
                calls: AtomicU64::new(0),
            }))
            .with_media_sessions(Arc::new(NoSessions));
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.position_source: file"), "{text}");
        assert!(text.contains("position.position_s: 0.000"), "{text}");
        assert!(!text.contains("position.buffering"), "{text}");
    }

    #[test]
    fn an_smtc_fallback_keeps_the_reset_observation() {
        let video = scratch_path("reset-smtc.mp4");
        let reader = VideoReader::new()
            .with_state_provider(Arc::new(FixedState {
                state: Some(VideoState {
                    media: media_state(0.0, false, 1, file_url(&video)),
                    source: VideoPositionSource::Cdp,
                }),
                calls: AtomicU64::new(0),
            }))
            .with_media_sessions(Arc::new(FixedSessions {
                sessions: sessions_with(smtc_session("Chrome", Some(42.0))),
            }));
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.position_source: smtc"), "{text}");
        assert!(text.contains("position.position_s: 42.000"), "{text}");
        assert!(text.contains("position.observed_s: 0.000"), "{text}");
        assert!(!text.contains("position.buffering: true"), "{text}");
    }

    #[test]
    fn a_windows_1252_sidecar_is_decoded_not_replaced() {
        let video = scratch_path("latin1.mp4");
        let sidecar = video.with_extension("srt");
        std::fs::write(
            &sidecar,
            b"1\r\n00:00:00,000 --> 00:00:02,000\r\ncaf\xe9\r\n",
        )
        .expect("a sidecar");
        let reader = reader_with_state(media_state(1.0, true, 4, file_url(&video)));
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("café"), "{text}");
        let _ = std::fs::remove_file(&sidecar);
    }

    #[test]
    fn a_capped_utf8_caption_cut_mid_character_keeps_its_valid_prefix() {
        let mut cut = "WEBVTT\n\n00:00:00.000 --> 00:00:02.000\n中文"
            .as_bytes()
            .to_vec();
        // Drop the last byte of the three-byte 文 so the cap lands inside a sequence.
        cut.pop();
        let text = decode_captions(&cut, true);
        assert!(text.contains("中"), "{text}");
        assert!(!text.contains('ä'), "{text}");
    }

    #[test]
    fn an_untruncated_windows_1252_tail_stays_windows_1252() {
        // `é` in Windows-1252 is also a UTF-8 lead byte; without truncation this is an
        // encoding mismatch, not a cut.
        let text = decode_captions(b"caf\xe9", false);
        assert_eq!(text, "café");
    }

    #[test]
    fn a_local_caption_that_mentions_charset_is_still_decoded_as_utf8() {
        let video = scratch_path("charset.mp4");
        let sidecar = video.with_extension("vtt");
        write(
            &sidecar,
            "WEBVTT\n\n00:00:00.000 --> 00:00:02.000\nheader talk: charset=gbk 中文\n",
        );
        let reader = reader_with_state(media_state(1.0, true, 4, file_url(&video)));
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("charset=gbk 中文"), "{text}");
        let _ = std::fs::remove_file(&sidecar);
    }

    #[test]
    fn an_expired_deadline_skips_the_keyframe() {
        let directory = scratch_path("frame-deadline");
        let video = scratch_path("deadline.mp4");
        write(&video, "not really a video");
        let provider = FfmpegKeyframes::with_binary(&directory, "ffmpeg-does-not-exist");
        let deadline = Instant::now()
            .checked_sub(Duration::from_secs(1))
            .expect("a past instant");
        let issue = provider
            .extract(&video, 1.0, Some(deadline), &Cancel::default())
            .expect_err("an expired deadline");
        assert_eq!(issue.kind, IssueKind::OverBudget);
        assert!(!directory.exists());
    }

    #[test]
    fn no_caption_source_is_a_note_but_the_position_is_kept() {
        let video = scratch_path("silent.mp4");
        let reader = reader_with_state(media_state(12.0, true, 4, file_url(&video)));
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.position_s: 12.000"), "{text}");
        assert!(text.split_once("---\n").unwrap().1.is_empty(), "{text}");
        assert!(!text.contains("content.chars"), "{text}");
        assert!(text.contains("no caption track or sidecar"), "{text}");
        assert!(text.contains("issue.0.downgraded"), "{text}");
    }

    #[test]
    fn a_non_video_context_does_not_apply() {
        let reader = VideoReader::new();
        assert!(reader.applies(&context(Some(Path::new("C:\\v\\a.mp4")), None)));
        assert!(reader.applies(&context(None, Some("https://example.test/a.webm?x=1"))));
        assert!(!reader.applies(&context(Some(Path::new("C:\\v\\a.pdf")), None)));
        assert!(!reader.applies(&context(Some(Path::new("C:\\v\\a.html")), None)));
        assert!(!reader.applies(&context(Some(Path::new("C:\\v\\a.ts")), None)));
        assert!(!reader.applies(&context(Some(Path::new("C:\\v\\a.mts")), None)));
        assert!(!reader.applies(&context(None, Some("https://example.test/watch?v=1"))));
    }

    #[test]
    fn every_position_names_its_source_or_none() {
        let video = scratch_path("file-source.mp4");
        let reader = VideoReader::new()
            .with_state_provider(Arc::new(FixedState {
                state: Some(VideoState {
                    media: media_state(3.0, true, 4, file_url(&video)),
                    source: VideoPositionSource::File,
                }),
                calls: AtomicU64::new(0),
            }))
            .with_media_sessions(Arc::new(NoSessions));
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.position_source: file"), "{text}");
        assert!(text.contains("position.position_s: 3.000"), "{text}");

        let reader = VideoReader::new()
            .with_state_provider(Arc::new(FixedState {
                state: Some(VideoState {
                    media: media_state(3.0, true, 4, file_url(&video)),
                    source: VideoPositionSource::None,
                }),
                calls: AtomicU64::new(1),
            }))
            .with_media_sessions(Arc::new(NoSessions));
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.position_source: none"), "{text}");
        assert!(text.contains("did not name a position source"), "{text}");
    }

    #[test]
    fn a_keyframe_is_recorded_only_when_it_is_real() {
        let video = scratch_path("frame.mp4");
        let frame = scratch_path("frame.jpg");
        write(&frame, "jpeg");
        let provider = Arc::new(FixedKeyframes {
            frame: frame.clone(),
            calls: AtomicU64::new(0),
            fail: false,
        });
        let reader = reader_with_state(media_state(8.25, true, 4, file_url(&video)))
            .with_keyframes(provider.clone());
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.keyframe.format: jpeg"), "{text}");
        assert!(text.contains("position.keyframe.t_s: 8.250"), "{text}");
        assert!(text.contains("position.keyframe.path:"), "{text}");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_file(&frame);
    }

    #[test]
    fn a_keyframe_is_not_requested_without_a_position() {
        let video = scratch_path("no-position.mp4");
        let provider = Arc::new(FixedKeyframes {
            frame: scratch_path("unused.jpg"),
            calls: AtomicU64::new(0),
            fail: false,
        });
        let reader = VideoReader::new()
            .with_media_sessions(Arc::new(NoSessions))
            .with_keyframes(provider.clone());
        let text = read(&reader, &context(Some(&video), None));
        assert!(!text.contains("keyframe."), "{text}");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_keyframe_failure_is_a_note() {
        let video = scratch_path("frame-fail.mp4");
        let provider = Arc::new(FixedKeyframes {
            frame: scratch_path("missing.jpg"),
            calls: AtomicU64::new(0),
            fail: true,
        });
        let reader =
            reader_with_state(media_state(8.0, true, 4, file_url(&video))).with_keyframes(provider);
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("ffmpeg failed"), "{text}");
    }

    #[test]
    fn an_encrypted_player_is_not_extracted() {
        let video = scratch_path("drm.mp4");
        let mut state = media_state(8.0, true, 4, file_url(&video));
        state.encrypted = true;
        let provider = Arc::new(FixedKeyframes {
            frame: scratch_path("drm.jpg"),
            calls: AtomicU64::new(0),
            fail: false,
        });
        let reader = reader_with_state(state).with_keyframes(provider.clone());
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("position.encrypted: true"), "{text}");
        assert!(text.contains("DRM"), "{text}");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_audio_element_is_not_a_video_position() {
        let video = scratch_path("audio.mp4");
        let mut state = media_state(8.0, true, 4, file_url(&video));
        state.element = MediaElement::Audio;
        let text = read(&reader_with_state(state), &context(Some(&video), None));
        assert!(text.contains("position.position_source: none"), "{text}");
        assert!(text.contains("audio, not video"), "{text}");
    }

    #[test]
    fn a_pre_cancelled_read_does_not_call_the_provider() {
        let video = scratch_path("cancelled.mp4");
        let provider = Arc::new(FixedState {
            state: Some(VideoState {
                media: media_state(1.0, true, 4, file_url(&video)),
                source: VideoPositionSource::Cdp,
            }),
            calls: AtomicU64::new(0),
        });
        let reader = VideoReader::new()
            .with_state_provider(provider.clone())
            .with_media_sessions(Arc::new(NoSessions));
        let cancel = Cancel::default();
        cancel.cancel();
        let failure = reader
            .read(&context(Some(&video), None), Budget::default(), &cancel)
            .expect_err("cancelled");
        assert_eq!(failure.issue.kind, IssueKind::Cancelled);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_registry_mints_untrusted_video_evidence() {
        let video = scratch_path("registry.mp4");
        let sidecar = video.with_extension("vtt");
        write(&sidecar, VTT);
        let reader: Arc<dyn Reader> = Arc::new(reader_with_state(media_state(
            12.0,
            true,
            4,
            file_url(&video),
        )));
        let registry = crate::readers::registry::ReaderRegistry::new(vec![reader]);
        let evidence = registry
            .invoke(
                VIDEO_TOOL,
                &context(Some(&video), None),
                Budget::default(),
                &Cancel::default(),
                None,
            )
            .expect("video evidence");
        assert_eq!(evidence.provenance.tool, VIDEO_TOOL);
        assert_eq!(evidence.tier, Tier::Text);
        assert_eq!(evidence.trust, Trust::Untrusted);
        let EvidenceContent::Text(text) = &evidence.content else {
            panic!("expected text evidence");
        };
        assert!(
            !text.contains(
                "
kind:"
            ),
            "{text}"
        );
        assert!(text.contains("second"), "{text}");
        let _ = std::fs::remove_file(&sidecar);
    }

    #[test]
    fn a_missing_ffmpeg_is_an_unsupported_note() {
        let video = scratch_path("ffmpeg-input.mp4");
        write(&video, "not really a video");
        let provider =
            FfmpegKeyframes::with_binary(scratch_dir(), "tweakie-no-such-ffmpeg-binary-9f3c");
        let issue = provider
            .extract(&video, 1.0, None, &Cancel::default())
            .expect_err("no ffmpeg");
        assert_eq!(issue.kind, IssueKind::Unsupported);
        assert!(
            issue.message.contains("ffmpeg was not found"),
            "{}",
            issue.message
        );
        let _ = std::fs::remove_file(&video);
    }

    #[test]
    fn ffmpeg_refuses_a_non_regular_video() {
        let directory = scratch_path("ffmpeg-dir");
        std::fs::create_dir_all(&directory).expect("a directory");
        let provider = FfmpegKeyframes::new(scratch_dir());
        let issue = provider
            .extract(&directory, 1.0, None, &Cancel::default())
            .expect_err("not a file");
        assert_eq!(issue.kind, IssueKind::Unsupported);
        let _ = std::fs::remove_dir(&directory);
    }

    #[test]
    fn malformed_timestamps_and_backwards_cues_are_skipped() {
        let parsed = parse_captions(
            "WEBVTT\n\nNOTE a note\n\n\
             00:00:05.000 --> nope\nbad\n\n\
             00:00:10.000 --> 00:00:09.000\nbackwards\n\n\
             00:00:01.000 --> 00:00:02.000\nkept\n",
        );
        assert_eq!(parsed.cues.len(), 1);
        assert_eq!(parsed.cues[0].text, "kept");
        assert!(!parsed.truncated);
    }

    #[test]
    fn a_cue_identifier_that_looks_like_a_timing_line_is_skipped() {
        let parsed = parse_captions("WEBVTT\n\ntrack --> 1\n00:00:01.000 --> 00:00:02.000\nkept\n");
        assert_eq!(parsed.cues.len(), 1);
        assert_eq!(parsed.cues[0].text, "kept");
    }

    #[test]
    fn a_cue_text_cap_marks_the_parse_truncated() {
        let long = "y".repeat(MAX_CUE_TEXT_CHARS + 1);
        let parsed = parse_captions(&format!(
            "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\n{long}\n"
        ));
        assert_eq!(parsed.cues[0].text.chars().count(), MAX_CUE_TEXT_CHARS);
        assert!(parsed.truncated);
    }

    #[test]
    fn timestamps_accept_hours_minutes_and_decimal_seconds() {
        assert_eq!(parse_timestamp("00:01:02.345"), Some(62.345));
        assert_eq!(parse_timestamp("01:02.500"), Some(62.5));
        assert_eq!(parse_timestamp("01:02,500"), Some(62.5));
        assert_eq!(parse_timestamp("99:00:00.000"), Some(99.0 * 3600.0));
        assert_eq!(parse_timestamp("00:60:00.000"), None);
        assert_eq!(parse_timestamp("00:00:60.000"), None);
        assert_eq!(parse_timestamp("1e3"), None);
        assert_eq!(parse_timestamp(""), None);
    }
}
