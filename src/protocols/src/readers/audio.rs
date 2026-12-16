//! Audio reader: locator first, then an explicit position and a bounded transcript window (issue
//! #232, part of #205).
//!
//! Position comes from an injected media-state provider when the controlled Chromium channel
//! (#227) can see the tab (`cdp`), and falls back to the OS media sessions (#228, `smtc`) for the
//! focused app. A caller-supplied provider may report a stored position (`file`); when no channel
//! answers, the position is `none`. A player that reports 0 s while still loading is not
//! presented as an exact timestamp: it may be a seek reset on a source without Range support.
//!
//! Transcription is an injected [`TranscriptionPort`]. This crate bundles no model and starts no
//! process by itself: the engine/model choice belongs to the caller. Without a port, or for a
//! remote stream with no local file, the reader returns the locator/position metadata plus an
//! issue and never invents a transcript. A local video's audio track needs an injected
//! [`AudioExtractionPort`]; the built-in one runs `ffmpeg` only when it was explicitly
//! constructed. The window is ±30 s, at most 60 segments and 8 KiB. The reader never captures
//! loopback audio, parses DRM-protected content or drives a player.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Cancel, one_line};
use contracts::{
    Budget, Confidence, Issue, IssueKind, MAX_BODY_BUDGET, SideEffect, Tier, ToolManifest,
};

use crate::cdp::MediaElement;
use crate::media::{MediaSession, MediaSessions};
use crate::readers::context::ReaderContext;
use crate::readers::registry::{Reader, ReaderFailure};
use crate::readers::report::{
    ContentOrigin, PositionAlignment, ReaderKind, ReaderLocator, ReaderReport,
};
use crate::readers::url::{file_url_path, is_http_url, url_ends_with_extension};
use crate::readers::video::{
    MediaSessionProvider, SystemMediaSessions, VideoPositionSource, VideoState, VideoStateProvider,
    fmt_clock, fmt_seconds, is_video_path, same_path, url_has_video_extension,
};

/// The reader and `provenance.tool` name.
pub const AUDIO_TOOL: &str = "audio_analyzer";

/// The transcript window around the position, in seconds on each side.
pub const TRANSCRIPT_WINDOW_SECONDS: f64 = 30.0;

/// The largest number of transcript segments a window reports.
pub const TRANSCRIPT_WINDOW_SEGMENTS: usize = 60;

/// The largest rendered transcript window, in characters. It covers the largest configured body
/// budget for all-Latin text instead of binding before it.
pub const TRANSCRIPT_WINDOW_CHARS: usize = MAX_BODY_BUDGET.read_chars();

/// The largest number of segments accepted from one transcription; more are marked truncated.
pub const MAX_TRANSCRIPT_SEGMENTS: usize = 4_000;

/// The largest text kept for one segment, in characters.
pub const MAX_TRANSCRIPT_SEGMENT_CHARS: usize = 2_000;

/// The hard deadline for one audio-track extraction.
pub const AUDIO_EXTRACTION_TIMEOUT: Duration = Duration::from_secs(30);

/// The largest extracted audio track accepted, in bytes (32 MiB; about 17 minutes of 16 kHz
/// mono PCM). `FfmpegAudio` also passes it to `ffmpeg -fs`, so an over-long track is never
/// written past the cap.
pub const MAX_AUDIO_TRACK_BYTES: u64 = 32 * 1024 * 1024;

/// The media-session probe used by [`AudioReader::applies`] to recognize a streaming app. It
/// only bounds the session enumeration, not the read itself.
const SESSION_DISCOVERY_TIMEOUT: Duration = Duration::from_millis(500);

/// How long `applies` reuses a media-session snapshot for the same focused app, so an ordinary
/// capture does not enumerate SMTC every observation.
const SESSION_CACHE_TTL: Duration = Duration::from_secs(2);

/// How long a streaming read may reuse the snapshot `applies` just took for the same app. A
/// later read re-enumerates, so its state and position are current.
const SESSION_PAIR_TTL: Duration = Duration::from_secs(1);

// `ts`/`mts` are deliberately absent: they are also TypeScript source extensions.
const AUDIO_EXTENSIONS: &[&str] = &[
    "wav", "mp3", "m4a", "aac", "flac", "ogg", "oga", "opus", "wma", "aif", "aiff", "caf", "amr",
];

/// One transcript segment. Times are seconds from the start of the audio.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptSegment {
    pub start_s: f64,
    pub end_s: f64,
    pub text: String,
}

/// What one transcription returned. `duration_seconds` and `language` are optional engine
/// metadata; `truncated` says the engine itself stopped early.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Transcript {
    pub segments: Vec<TranscriptSegment>,
    pub language: Option<String>,
    pub duration_seconds: Option<f64>,
    pub truncated: bool,
    pub detail: Option<String>,
}

/// A local transcription engine. The engine/model choice belongs to the implementation: this
/// crate bundles no model, starts no process and never chooses one silently. An implementation
/// must observe `cancel` and `deadline` and must not read the user's screen or window.
pub trait TranscriptionPort: Send + Sync {
    /// Transcribe the local file at `audio`. `deadline` is the caller's remaining budget; an
    /// implementation must return an `OverBudget` issue rather than run past it.
    fn transcribe(
        &self,
        audio: &Path,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<Transcript, Issue>;
}

/// Extracts a local video's audio track into a temporary file for [`TranscriptionPort`]. The
/// reader removes the returned file after the transcription attempt only when canonical-path
/// identity proves it is not the source, so an extractor that points at the video itself,
/// even re-spelled, can never make the reader delete the user's media. When identity cannot be
/// proven, the file is kept. An implementation must write only to caller-owned managed storage
/// and observe `cancel` and `deadline`.
pub trait AudioExtractionPort: Send + Sync {
    fn extract(
        &self,
        video: &Path,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<PathBuf, Issue>;
}

/// Reads a local audio file, a local video's audio track or a browser audio URL: its locator,
/// explicit position and a bounded transcript window when a transcription engine is injected.
pub struct AudioReader {
    state: Option<Arc<dyn VideoStateProvider>>,
    sessions: Arc<dyn MediaSessionProvider>,
    transcriber: Option<Arc<dyn TranscriptionPort>>,
    extractor: Option<Arc<dyn AudioExtractionPort>>,
    /// The last successful session snapshot, keyed by the focused app, shared by `applies` and
    /// the streaming read that follows it.
    sessions_cache: Mutex<Option<SessionCache>>,
}

/// One cached session enumeration. The app key prevents a snapshot taken for one focused app
/// from deciding another app's applicability or supplying its position.
struct SessionCache {
    at: Instant,
    app: String,
    sessions: MediaSessions,
}

impl AudioReader {
    /// The production reader: no transcription engine and no extractor, so it reports the
    /// locator and position and explains that no transcript is configured.
    pub fn new() -> Self {
        Self {
            state: None,
            sessions: Arc::new(SystemMediaSessions),
            transcriber: None,
            extractor: None,
            sessions_cache: Mutex::new(None),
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

    /// Inject the transcription engine. Without one, no transcript is produced.
    pub fn with_transcriber(mut self, transcriber: Arc<dyn TranscriptionPort>) -> Self {
        self.transcriber = Some(transcriber);
        self
    }

    /// Inject the video-to-audio extractor needed to transcribe a video's audio track.
    pub fn with_audio_extractor(mut self, extractor: Arc<dyn AudioExtractionPort>) -> Self {
        self.extractor = Some(extractor);
        self
    }

    /// The session snapshot shared by `applies` and a streaming read. A successful snapshot is
    /// reused only for the same focused app and only while it is younger than `max_age`; a
    /// failed enumeration is not cached.
    fn session_snapshot(
        &self,
        context: &ReaderContext,
        max_age: Duration,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<MediaSessions, Issue> {
        let key = session_key(context);
        let now = Instant::now();
        let cached = match self.sessions_cache.lock() {
            Ok(cache) => cache.as_ref().and_then(|entry| {
                (entry.app == key && now.saturating_duration_since(entry.at) < max_age)
                    .then(|| entry.sessions.clone())
            }),
            Err(_) => None,
        };
        if let Some(sessions) = cached {
            return Ok(sessions);
        }
        let sessions = self.sessions.sessions(deadline, cancel)?;
        if let Ok(mut cache) = self.sessions_cache.lock() {
            *cache = Some(SessionCache {
                at: now,
                app: key,
                sessions: sessions.clone(),
            });
        }
        Ok(sessions)
    }

    fn transcribe_source(
        &self,
        path: &Path,
        kind: AudioSourceKind,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<(Transcript, String, &'static str), Issue> {
        let Some(transcriber) = &self.transcriber else {
            return Err(Issue::new(
                IssueKind::Unsupported,
                "no transcription engine is configured; the locator and position are still \
                 reported",
            ));
        };
        let (audio, channel) = match kind {
            AudioSourceKind::AudioFile => (path.to_path_buf(), "file"),
            AudioSourceKind::VideoFile => {
                let Some(extractor) = &self.extractor else {
                    return Err(Issue::new(
                        IssueKind::Unsupported,
                        "a video's audio track needs an audio extraction provider; no transcript \
                         was produced",
                    ));
                };
                if out_of_time(deadline) {
                    return Err(Issue::new(
                        IssueKind::OverBudget,
                        "no time is left for the audio-track extraction",
                    ));
                }
                (extractor.extract(path, deadline, cancel)?, "extracted")
            }
            AudioSourceKind::Remote => {
                return Err(Issue::new(
                    IssueKind::Unsupported,
                    "the audio source is remote; transcription needs a local file",
                ));
            }
            AudioSourceKind::Streaming => {
                return Err(Issue::new(
                    IssueKind::Unsupported,
                    "the audio source is a streaming app; transcription needs a local file",
                ));
            }
        };
        let extracted = kind == AudioSourceKind::VideoFile;
        let result = transcriber.transcribe(&audio, deadline, cancel);
        if extracted && proven_distinct(&audio, path) {
            // The extracted track is an intermediate; the transcript owns the content. Remove
            // it only when identity proves it is not the source, even a re-spelled source.
            let _ = std::fs::remove_file(&audio);
        }
        let transcript = result?;
        let label = path.to_string_lossy().into_owned();
        Ok((transcript, label, channel))
    }
}

impl Default for AudioReader {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader for AudioReader {
    fn manifest(&self) -> ToolManifest {
        ToolManifest {
            name: AUDIO_TOOL.into(),
            description: "Reads a local audio file, a local video's audio track or an audio URL: \
                          locator, position and duration with an explicit source (cdp, smtc, \
                          file or none), and a bounded transcript window when a transcription \
                          engine is injected. No engine is bundled; without one, or for a \
                          remote stream, only metadata plus an issue is reported. DRM content is \
                          not parsed."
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
        ReaderKind::Audio
    }

    /// Run for a local audio file, a local video file (its audio track), an `http(s)` audio URL,
    /// or a streaming app with no file source whose focused-app media session exists. A video is
    /// claimed only when both a transcription engine and an extractor are injected, so an
    /// unconfigured reader does not add a second, transcript-less item to the video reader's
    /// capture. The streaming probe enumerates OS sessions once with a short bound; loopback
    /// capture remains a separate opt-in issue.
    fn applies(&self, context: &ReaderContext) -> bool {
        if let Some(source) = detect(context) {
            return match source.kind {
                AudioSourceKind::VideoFile => {
                    self.transcriber.is_some() && self.extractor.is_some()
                }
                AudioSourceKind::AudioFile | AudioSourceKind::Remote => true,
                AudioSourceKind::Streaming => unreachable!("detect never returns a stream"),
            };
        }
        if !streaming_eligible(context) {
            return false;
        }
        let probe = Instant::now() + SESSION_DISCOVERY_TIMEOUT;
        self.session_snapshot(context, SESSION_CACHE_TTL, Some(probe), &Cancel::default())
            .is_ok_and(|sessions| session_source(context, &sessions).is_some())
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
        let mut issues = Vec::new();
        let mut sessions_snapshot = None;
        let source = match detect(context) {
            Some(source) => source,
            None if !streaming_eligible(context) => {
                return Err(ReaderFailure::spent(
                    Issue::new(
                        IssueKind::Unsupported,
                        "audio_analyzer does not apply: the context names no audio file, video \
                         file or audio URL",
                    ),
                    spent(started),
                ));
            }
            None => match self.session_snapshot(context, SESSION_PAIR_TTL, deadline, cancel) {
                Ok(sessions) => match session_source(context, &sessions) {
                    Some(source) => {
                        sessions_snapshot = Some(sessions);
                        source
                    }
                    None => {
                        return Err(ReaderFailure::spent(
                            Issue::new(
                                IssueKind::Unsupported,
                                "audio_analyzer does not apply: the context names no audio file, \
                                 video file or audio URL, and the focused app has no media session",
                            ),
                            spent(started),
                        ));
                    }
                },
                Err(issue) => return Err(ReaderFailure::spent(issue, spent(started))),
            },
        };
        let AudioSource {
            locator,
            path,
            kind,
        } = source;
        let mut report = ReaderReport::new(ReaderKind::Audio, locator)
            .confidence(Confidence::Medium)
            .origin(ContentOrigin::None);
        if let Some(selection) = &context.selection {
            report = report.attention("selection", selection);
        }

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

        // The OS session is the fallback, not a second opinion: an exact CDP position wins. A
        // streaming source already fetched the sessions to identify itself, so reuse them.
        if position.source.is_none() {
            let sessions = match sessions_snapshot.take() {
                Some(sessions) => Ok(sessions),
                None => self.sessions.sessions(deadline, cancel),
            };
            match sessions {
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

        let mut transcribed = None;
        if position.encrypted {
            // The DRM note is recorded by the position stage; parsing protected audio or
            // transcribing it is not attempted.
        } else if kind == AudioSourceKind::Remote {
            issues.push(Issue::new(
                IssueKind::Downgraded,
                "the audio source is a remote stream; only metadata and position are reported \
                 (loopback capture is out of scope)",
            ));
        } else if kind == AudioSourceKind::Streaming {
            issues.push(Issue::new(
                IssueKind::Downgraded,
                "the audio source is a streaming app with no local file; only metadata and \
                 position are reported (loopback capture is out of scope)",
            ));
        } else if let Some(local) = path.as_deref().filter(|_| !out_of_time(deadline)) {
            match self.transcribe_source(local, kind, deadline, cancel) {
                Ok((raw, label, channel)) => {
                    let (transcript, more) =
                        sanitize_transcript(raw, position.seconds.map(|anchor| anchor.max(0.0)));
                    issues.extend(more);
                    if transcript.segments.is_empty() {
                        issues.push(Issue::new(
                            IssueKind::Downgraded,
                            "the transcription engine returned no transcript segments",
                        ));
                    }
                    if position.duration_seconds.is_none() {
                        position.duration_seconds = transcript
                            .duration_seconds
                            .filter(|duration| duration.is_finite() && *duration > 0.0)
                            .or_else(|| {
                                transcript
                                    .segments
                                    .last()
                                    .map(|segment| segment.end_s)
                                    .filter(|end| end.is_finite() && *end > 0.0)
                            });
                    }
                    transcribed = Some((transcript, label, channel));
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

        if let Some((transcript, label, channel)) = transcribed {
            let anchor = position.seconds.unwrap_or(0.0).max(0.0);
            let anchor_source = position.source_name();
            let (content, window_segments, window_truncated) =
                render_transcript_window(&transcript.segments, anchor);
            let full_chars: usize = transcript
                .segments
                .iter()
                .map(|segment| segment.text.chars().count())
                .sum();
            let window_chars = content.chars().count();
            if window_segments == 0 && !transcript.segments.is_empty() {
                report = report.issue(Issue::new(
                    IssueKind::Downgraded,
                    "the transcript has no segments around the current position",
                ));
            }
            let truncated = transcript.truncated || window_truncated;
            if position.seconds.is_some() && window_segments > 0 {
                report = report.confidence(Confidence::High);
            }
            let alignment = transcript_alignment(&position, path.as_deref());
            report = report
                .position("transcript.source", label)
                .position("transcript.channel", channel)
                .position("transcript.segments", transcript.segments.len().to_string())
                .position("transcript.chars", full_chars.to_string())
                .position("transcript.window_segments", window_segments.to_string())
                .position("transcript.window_chars", window_chars.to_string())
                .position("transcript.anchor_s", fmt_seconds(anchor))
                .position("transcript.anchor_source", anchor_source)
                .position("transcript.truncated", truncated.to_string())
                .origin(ContentOrigin::File)
                .position_alignment(alignment)
                .content_window(content, TRANSCRIPT_WINDOW_CHARS)
                .content_already_truncated(truncated);
            if let Some(language) = transcript.language {
                report = report.position("transcript.language", language);
            }
            if let Some(detail) = transcript.detail {
                report = report.position("transcript.detail", detail);
            }
        }

        if out_of_time(deadline) {
            return Ok(report.issue(over_budget_note()));
        }
        Ok(report)
    }
}

/// The production audio extractor: one `ffmpeg` run per video, writing a 16 kHz mono WAV to
/// caller-owned managed storage. A missing binary is an `Unsupported` note and writes nothing.
pub struct FfmpegAudio {
    binary: PathBuf,
    directory: PathBuf,
}

/// Track names are unique across providers in one process, so a second extraction never
/// replaces a path the agent may still hold.
static NEXT_AUDIO: AtomicU64 = AtomicU64::new(0);

impl FfmpegAudio {
    /// Use `ffmpeg` from `PATH` and write tracks under `directory`.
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

impl AudioExtractionPort for FfmpegAudio {
    fn extract(
        &self,
        video: &Path,
        deadline: Option<Instant>,
        cancel: &Cancel,
    ) -> Result<PathBuf, Issue> {
        if cancel.is_cancelled() {
            return Err(Issue::new(
                IssueKind::Cancelled,
                "the audio-track extraction was cancelled",
            ));
        }
        let limit = deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
            .map_or(AUDIO_EXTRACTION_TIMEOUT, |remaining| {
                remaining.min(AUDIO_EXTRACTION_TIMEOUT)
            });
        if limit.is_zero() {
            return Err(Issue::new(
                IssueKind::OverBudget,
                "no time is left for the audio-track extraction",
            ));
        }
        let metadata = std::fs::symlink_metadata(video).map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("the audio video could not be inspected: {error}"),
            )
        })?;
        if !metadata.file_type().is_file() {
            return Err(Issue::new(
                IssueKind::Unsupported,
                "the audio track was requested for a non-regular file; nothing was extracted",
            ));
        }
        std::fs::create_dir_all(&self.directory).map_err(|error| {
            Issue::new(
                IssueKind::Failed,
                format!("the audio extraction directory could not be created: {error}"),
            )
        })?;
        let sequence = NEXT_AUDIO.fetch_add(1, Ordering::Relaxed);
        let track = self
            .directory
            .join(format!("audio-{}-{sequence:04}.wav", std::process::id()));
        let mut child = Command::new(&self.binary)
            .args(["-nostdin", "-hide_banner", "-loglevel", "error", "-i"])
            .arg(video)
            .args(["-vn", "-ac", "1", "-ar", "16000", "-f", "wav", "-fs"])
            .arg(MAX_AUDIO_TRACK_BYTES.to_string())
            .arg("-y")
            .arg(&track)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    Issue::new(
                        IssueKind::Unsupported,
                        "ffmpeg was not found; the audio track was not extracted and nothing was \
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
                remove_track(&track);
                return Err(Issue::new(
                    IssueKind::Cancelled,
                    "the audio-track extraction was cancelled",
                ));
            }
            if started.elapsed() >= limit {
                let _ = child.kill();
                let _ = child.wait();
                remove_track(&track);
                return Err(Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "ffmpeg did not finish within {:.1} s; the audio track was not kept",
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
                    remove_track(&track);
                    return Err(Issue::new(
                        IssueKind::Failed,
                        format!("the ffmpeg process could not be observed: {error}"),
                    ));
                }
            }
        };
        if !status.success() {
            remove_track(&track);
            return Err(Issue::new(
                IssueKind::Failed,
                format!("ffmpeg exited with {status} while extracting the audio track"),
            ));
        }
        check_track(&track)?;
        Ok(track)
    }
}

fn check_track(path: &Path) -> Result<(), Issue> {
    let result = check_track_inner(path);
    if result.is_err() {
        // An unusable intermediate must not accumulate in the caller's managed directory.
        remove_track(path);
    }
    result
}

fn check_track_inner(path: &Path) -> Result<(), Issue> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        Issue::new(
            IssueKind::Failed,
            format!("the extracted audio track could not be inspected: {error}"),
        )
    })?;
    if !metadata.file_type().is_file() || metadata.len() == 0 {
        return Err(Issue::new(
            IssueKind::Failed,
            "ffmpeg produced no regular audio track; it was not used",
        ));
    }
    if metadata.len() > MAX_AUDIO_TRACK_BYTES {
        return Err(Issue::new(
            IssueKind::Downgraded,
            format!(
                "ffmpeg wrote more than the {MAX_AUDIO_TRACK_BYTES}-byte audio-track cap; the \
                 track was not used"
            ),
        ));
    }
    Ok(())
}

fn remove_track(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Whether two paths name the same file. `None` means identity could not be proven.
fn same_file(left: &Path, right: &Path) -> Option<bool> {
    let left = std::fs::canonicalize(left).ok()?;
    let right = std::fs::canonicalize(right).ok()?;
    Some(left == right)
}

/// Whether removal is safe: only a proven difference counts. An unprovable identity keeps the
/// file, so a canonicalization failure can never delete the source.
fn proven_distinct(left: &Path, right: &Path) -> bool {
    same_file(left, right) == Some(false)
}

// --- Sources ---------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioSourceKind {
    AudioFile,
    VideoFile,
    Remote,
    /// A streaming app with no file or audio URL, identified by its focused-app media session.
    Streaming,
}

struct AudioSource {
    locator: ReaderLocator,
    /// The local file, when the locator names one. `None` is a remote audio URL.
    path: Option<PathBuf>,
    kind: AudioSourceKind,
}

fn detect(context: &ReaderContext) -> Option<AudioSource> {
    if let Some(path) = context
        .document_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        && let Some(source) = source_for_path(PathBuf::from(path))
    {
        return Some(source);
    }
    let url = context.url.as_deref().map(str::trim)?;
    if is_http_url(url) && url_has_audio_extension(url) {
        return Some(AudioSource {
            locator: ReaderLocator::url(url),
            path: None,
            kind: AudioSourceKind::Remote,
        });
    }
    if let Some(path) = file_url_path(url) {
        return source_for_path(path);
    }
    None
}

/// Whether the context can be a streaming app at all: no document path names a file source (a
/// blank path is absent), the URL is not one another reader owns, and a focused app exists to
/// match a session. A video or PDF URL belongs to the video or PDF reader; a `file:` URL that
/// reaches here names no audio or video file (`detect` claims those first), so its own reader
/// owns it. A plain `http(s)` page URL stays eligible, because a page can be playing audio.
/// `applies` and `read` share this rule so their claim decisions cannot drift.
fn streaming_eligible(context: &ReaderContext) -> bool {
    let no_document = context
        .document_path
        .as_deref()
        .map(str::trim)
        .is_none_or(str::is_empty);
    let url_owned_elsewhere = context.url.as_deref().map(str::trim).is_some_and(|url| {
        if is_http_url(url) {
            url_has_video_extension(url) || url_ends_with_extension(url, "pdf")
        } else {
            url_is_file(url)
        }
    });
    no_document && !url_owned_elsewhere && context.app.is_some()
}

/// Whether `url` uses a `file:` scheme, whatever its host or path.
fn url_is_file(url: &str) -> bool {
    url.split_once(':')
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("file"))
}

/// A streaming app with no file source: it has no locator, but the focused app's media session
/// supplies state, position, duration and title. #232 says such a source yields metadata plus an
/// issue and never invented content.
fn session_source(context: &ReaderContext, sessions: &MediaSessions) -> Option<AudioSource> {
    select_session(context, sessions, None)?;
    Some(AudioSource {
        locator: ReaderLocator::none(),
        path: None,
        kind: AudioSourceKind::Streaming,
    })
}

fn source_for_path(path: PathBuf) -> Option<AudioSource> {
    let kind = if is_audio_path(&path) {
        AudioSourceKind::AudioFile
    } else if is_video_path(&path) {
        AudioSourceKind::VideoFile
    } else {
        return None;
    };
    Some(AudioSource {
        locator: ReaderLocator::file(path.to_string_lossy().into_owned()),
        path: Some(path),
        kind,
    })
}

fn is_audio_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            AUDIO_EXTENSIONS
                .iter()
                .any(|known| extension.eq_ignore_ascii_case(known))
        })
}

fn url_has_audio_extension(url: &str) -> bool {
    AUDIO_EXTENSIONS
        .iter()
        .any(|extension| url_ends_with_extension(url, extension))
}

// --- Position --------------------------------------------------------------------------------

/// What the reader knows about the user's place in the audio. `source` is only set when a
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
    media_element: Option<&'static str>,
    media_src: Option<String>,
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
        media_element: Some(match media.element {
            MediaElement::Video => "video",
            MediaElement::Audio => "audio",
        }),
        media_src: (!media.src.is_empty()).then(|| media.src.clone()),
        encrypted: media.encrypted,
        ..PositionInfo::default()
    };
    if media.encrypted {
        issues.push(Issue::new(
            IssueKind::Unsupported,
            "the player uses encrypted media extensions (DRM); Tweakie does not parse or \
             transcribe protected audio",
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
    // A CDP seek on a source without Range support can leave `currentTime` at zero while the
    // media is still loading. Only a CDP observation can be a parser reset; a `file` provider
    // reports a stored position, so its 0 s is trusted as given.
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
    audio: Option<&Path>,
) -> (PositionInfo, Vec<Issue>) {
    let mut issues = sessions.issues.clone();
    let Some(session) = select_session(context, sessions, audio) else {
        if sessions.sessions.is_empty() && sessions.current.is_none() {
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
    if base.source.is_none() && filled.source.is_some() {
        base.source = filled.source;
        base.seconds = filled.seconds;
        base.observed_seconds = base.observed_seconds.or(filled.observed_seconds);
        base.estimated = filled.estimated;
        base.detail = filled.detail;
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
    if base.media_element.is_none() {
        base.media_element = filled.media_element;
    }
    if base.media_src.is_none() {
        base.media_src = filled.media_src;
    }
    base.encrypted |= filled.encrypted;
}

fn select_session<'a>(
    context: &ReaderContext,
    sessions: &'a MediaSessions,
    audio: Option<&Path>,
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
    let stem = normalize(audio?.file_stem()?.to_string_lossy().as_ref());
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

/// The cache key for a focused app: its normalized id, else its normalized name. An empty id
/// and name still produce one key, so an unidentified app never reuses another app's snapshot.
fn session_key(context: &ReaderContext) -> String {
    context.app.as_ref().map_or_else(String::new, |app| {
        let id = app.id.as_deref().unwrap_or("").trim();
        let name = app.name.as_deref().unwrap_or("").trim();
        normalize(if id.is_empty() { name } else { id })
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
    if let Some(element) = position.media_element {
        report = report.position("media_element", element);
    }
    if let Some(src) = &position.media_src {
        report = report.position("media_src", src.clone());
    }
    if let Some(title) = &position.title {
        report = report.position("title", title.clone());
    }
    if position.encrypted {
        report = report.position("encrypted", "true");
    }
    report
}

// --- Transcript ------------------------------------------------------------------------------

/// Drop malformed or empty segments, put the rest in time order, and apply the count cap. When
/// the engine returns more than [`MAX_TRANSCRIPT_SEGMENTS`], keep the segments nearest `anchor`
/// so a long recording's current position still has a transcript window; with no anchor, keep
/// the earliest ones. The engine is caller-supplied code, so its output is validated like any
/// other untrusted input.
fn sanitize_transcript(
    mut transcript: Transcript,
    anchor: Option<f64>,
) -> (Transcript, Vec<Issue>) {
    let mut issues = Vec::new();
    let mut valid = Vec::with_capacity(transcript.segments.len());
    let mut skipped = 0usize;
    for segment in std::mem::take(&mut transcript.segments) {
        if segment.text.trim().is_empty() {
            skipped += 1;
            continue;
        }
        if !segment.start_s.is_finite()
            || segment.start_s < 0.0
            || !segment.end_s.is_finite()
            || segment.end_s < segment.start_s
        {
            skipped += 1;
            continue;
        }
        valid.push(segment);
    }
    valid.sort_by(|left, right| left.start_s.total_cmp(&right.start_s));
    let last_end = valid.last().map(|segment| segment.end_s);
    if valid.len() > MAX_TRANSCRIPT_SEGMENTS {
        let anchor = anchor.filter(|anchor| anchor.is_finite());
        if let Some(anchor) = anchor {
            valid.sort_by(|left, right| {
                segment_distance(left, anchor).total_cmp(&segment_distance(right, anchor))
            });
            valid.truncate(MAX_TRANSCRIPT_SEGMENTS);
            valid.sort_by(|left, right| left.start_s.total_cmp(&right.start_s));
        } else {
            valid.truncate(MAX_TRANSCRIPT_SEGMENTS);
        }
        // The cap can drop the tail, so keep a duration derived from the full result.
        if transcript.duration_seconds.is_none() {
            transcript.duration_seconds = last_end.filter(|end| *end > 0.0);
        }
        transcript.truncated = true;
        issues.push(Issue::new(
            IssueKind::Downgraded,
            if anchor.is_some() {
                format!(
                    "the transcription returned more than {MAX_TRANSCRIPT_SEGMENTS} segments; \
                     only those nearest the current position were kept"
                )
            } else {
                format!(
                    "the transcription returned more than {MAX_TRANSCRIPT_SEGMENTS} segments; \
                     the earliest were kept"
                )
            },
        ));
    }
    if skipped > 0 {
        issues.push(Issue::new(
            IssueKind::Downgraded,
            format!("{skipped} transcript segment(s) were malformed or empty and were skipped"),
        ));
    }
    transcript.segments = valid;
    if transcript
        .duration_seconds
        .is_some_and(|duration| !duration.is_finite() || duration <= 0.0)
    {
        transcript.duration_seconds = None;
    }
    (transcript, issues)
}

/// Seconds between `anchor` and the nearest edge of `segment`; zero when the anchor is inside.
fn segment_distance(segment: &TranscriptSegment, anchor: f64) -> f64 {
    if anchor < segment.start_s {
        segment.start_s - anchor
    } else if anchor > segment.end_s {
        anchor - segment.end_s
    } else {
        0.0
    }
}

fn render_transcript_window(segments: &[TranscriptSegment], anchor: f64) -> (String, usize, bool) {
    let from = anchor - TRANSCRIPT_WINDOW_SECONDS;
    let to = anchor + TRANSCRIPT_WINDOW_SECONDS;
    let mut out = String::new();
    let mut count = 0usize;
    let mut chars = 0usize;
    let mut truncated = false;
    for segment in segments {
        if segment.end_s < from || segment.start_s > to {
            continue;
        }
        if count >= TRANSCRIPT_WINDOW_SEGMENTS {
            truncated = true;
            break;
        }
        let text = segment.text.trim();
        if text.chars().count() > MAX_TRANSCRIPT_SEGMENT_CHARS {
            // The per-segment cap drops text, so the block must not claim to be complete even
            // when the aggregate window caps do not fire.
            truncated = true;
        }
        let line = format!(
            "[{} --> {}] {}",
            fmt_clock(segment.start_s),
            fmt_clock(segment.end_s),
            one_line(text, MAX_TRANSCRIPT_SEGMENT_CHARS)
        );
        let separator = usize::from(!out.is_empty());
        let line_chars = line.chars().count() + separator;
        if chars + line_chars > TRANSCRIPT_WINDOW_CHARS {
            truncated = true;
            break;
        }
        if separator == 1 {
            out.push('\n');
        }
        out.push_str(&line);
        chars += line_chars;
        count += 1;
    }
    (out, count, truncated)
}

/// Whether the position and the transcript describe the same thing. A `file` position is stored
/// for the local file; a CDP position is same-source only when the element's `src` names that
/// file. SMTC and an unmatched CDP source are cross-source.
fn transcript_alignment(position: &PositionInfo, path: Option<&Path>) -> PositionAlignment {
    match position.source {
        Some(VideoPositionSource::File) => PositionAlignment::SameSource,
        Some(VideoPositionSource::Cdp) => {
            if position
                .media_src
                .as_deref()
                .zip(path)
                .is_some_and(|(src, path)| same_path(src, path))
            {
                PositionAlignment::SameSource
            } else {
                PositionAlignment::CrossSource
            }
        }
        Some(VideoPositionSource::Smtc) => PositionAlignment::CrossSource,
        Some(VideoPositionSource::None) | None => PositionAlignment::Unknown,
    }
}

fn cancelled(started: Instant) -> ReaderFailure {
    ReaderFailure::spent(
        Issue::new(
            IssueKind::Cancelled,
            "audio_analyzer was cancelled; its partial result was dropped",
        ),
        spent(started),
    )
}

fn over_budget(started: Instant) -> ReaderFailure {
    ReaderFailure::spent(
        Issue::new(
            IssueKind::OverBudget,
            "audio_analyzer had no time to start; its result was dropped",
        ),
        spent(started),
    )
}

fn over_budget_note() -> Issue {
    Issue::new(
        IssueKind::OverBudget,
        "audio_analyzer ran out of time; the result reports what it read",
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
    use crate::cdp::MediaState;
    use crate::media::{MediaPosition, MediaPositionSource, PlaybackState};
    use crate::readers::context::ReaderApp;

    fn scratch_dir() -> PathBuf {
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("target")
            .join("audio-reader-tests");
        std::fs::create_dir_all(&directory).expect("the test scratch directory");
        directory
    }

    fn scratch_path(name: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        scratch_dir().join(format!(
            "tweakie-audio-{}-{sequence}-{name}",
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

    fn media_state(
        element: MediaElement,
        current_time: f64,
        paused: bool,
        ready_state: u32,
        src: String,
    ) -> MediaState {
        MediaState {
            element,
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

    fn audio_state(current_time: f64, paused: bool, ready_state: u32, src: String) -> MediaState {
        media_state(MediaElement::Audio, current_time, paused, ready_state, src)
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

    fn session(app_id: &str, title: &str, seconds: f64, end: f64) -> MediaSession {
        MediaSession {
            app_id: app_id.into(),
            title: Some(title.into()),
            artist: None,
            album: None,
            playback_state: PlaybackState::Playing,
            start_seconds: Some(0.0),
            end_seconds: Some(end),
            position: Some(MediaPosition {
                seconds,
                observed_seconds: seconds,
                source: MediaPositionSource::Smtc,
                detail: None,
            }),
            last_updated: None,
            issues: Vec::new(),
        }
    }

    fn streaming_context(app_id: &str, name: &str) -> ReaderContext {
        ReaderContext {
            app: Some(ReaderApp {
                id: Some(app_id.into()),
                name: Some(name.into()),
                pid: Some(7),
                window_title: None,
            }),
            ..ReaderContext::default()
        }
    }

    fn segment(start_s: f64, end_s: f64, text: &str) -> TranscriptSegment {
        TranscriptSegment {
            start_s,
            end_s,
            text: text.into(),
        }
    }

    fn default_transcript() -> Transcript {
        Transcript {
            segments: vec![
                segment(5.0, 7.0, "first"),
                segment(12.0, 15.0, "second"),
                segment(40.0, 42.0, "third"),
                segment(80.0, 82.0, "fourth"),
            ],
            language: Some("en".into()),
            duration_seconds: None,
            truncated: false,
            detail: None,
        }
    }

    struct FixedTranscriber {
        transcript: Transcript,
        calls: AtomicU64,
        fail: bool,
        seen: Mutex<Vec<PathBuf>>,
    }

    impl FixedTranscriber {
        fn new(transcript: Transcript) -> Self {
            Self {
                transcript,
                calls: AtomicU64::new(0),
                fail: false,
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl TranscriptionPort for FixedTranscriber {
        fn transcribe(
            &self,
            audio: &Path,
            _: Option<Instant>,
            _: &Cancel,
        ) -> Result<Transcript, Issue> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.seen.lock().unwrap().push(audio.to_path_buf());
            if self.fail {
                return Err(Issue::new(IssueKind::Failed, "the engine failed"));
            }
            Ok(self.transcript.clone())
        }
    }

    struct FixedExtractor {
        track: PathBuf,
        calls: AtomicU64,
    }

    impl AudioExtractionPort for FixedExtractor {
        fn extract(&self, _: &Path, _: Option<Instant>, _: &Cancel) -> Result<PathBuf, Issue> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            write(&self.track, "RIFF");
            Ok(self.track.clone())
        }
    }

    /// A degenerate but documented shape: the extractor points the reader at the video itself,
    /// re-spelled through a canonical path.
    struct SourceExtractor;

    impl AudioExtractionPort for SourceExtractor {
        fn extract(&self, video: &Path, _: Option<Instant>, _: &Cancel) -> Result<PathBuf, Issue> {
            Ok(std::fs::canonicalize(video).unwrap_or_else(|_| video.to_path_buf()))
        }
    }

    struct CountingSessions {
        sessions: MediaSessions,
        calls: AtomicU64,
    }

    impl MediaSessionProvider for CountingSessions {
        fn sessions(&self, _: Option<Instant>, _: &Cancel) -> Result<MediaSessions, Issue> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.sessions.clone())
        }
    }

    fn reader_with_state(
        state: MediaState,
        transcriber: Option<Arc<dyn TranscriptionPort>>,
    ) -> AudioReader {
        let reader = AudioReader::new()
            .with_state_provider(Arc::new(FixedState {
                state: Some(VideoState {
                    media: state,
                    source: VideoPositionSource::Cdp,
                }),
                calls: AtomicU64::new(0),
            }))
            .with_media_sessions(Arc::new(NoSessions));
        match transcriber {
            Some(transcriber) => reader.with_transcriber(transcriber),
            None => reader,
        }
    }

    fn read(reader: &AudioReader, context: &ReaderContext) -> String {
        reader
            .read(context, Budget::default(), &Cancel::default())
            .expect("an audio report")
            .render()
    }

    #[test]
    fn a_local_wav_yields_position_duration_and_a_window() {
        let audio = scratch_path("talk.wav");
        write(&audio, "RIFF");
        let transcriber = Arc::new(FixedTranscriber::new(default_transcript()));
        let reader = reader_with_state(
            audio_state(12.0, false, 4, file_url(&audio)),
            Some(transcriber.clone()),
        );
        let text = read(&reader, &context(Some(&audio), None));
        assert!(
            !text.contains(
                "
kind:"
            ),
            "{text}"
        );
        assert!(
            text.contains(&format!("locator.value: {}", audio.display())),
            "{text}"
        );
        assert!(text.contains("position.position_s: 12.000"), "{text}");
        assert!(text.contains("position.duration_s: 120.000"), "{text}");
        assert!(text.contains("position.position_source: cdp"), "{text}");
        assert!(text.contains("position.media_element: audio"), "{text}");
        assert!(text.contains("transcript.source: "), "{text}");
        assert!(text.contains("transcript.channel: file"), "{text}");
        assert!(text.contains("transcript.segments: 4"), "{text}");
        assert!(text.contains("transcript.language: en"), "{text}");
        assert!(!text.contains("content.origin"), "{text}");
        assert!(!text.contains("content.position_alignment"), "{text}");
        assert!(
            text.contains("[00:00:05.000 --> 00:00:07.000] first"),
            "{text}"
        );
        assert!(
            text.contains("[00:00:12.000 --> 00:00:15.000] second"),
            "{text}"
        );
        assert!(
            text.contains("[00:00:40.000 --> 00:00:42.000] third"),
            "{text}"
        );
        assert!(!text.contains("fourth"), "{text}");
        assert_eq!(transcriber.calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn without_an_engine_the_metadata_is_reported_with_an_unsupported_note() {
        let audio = scratch_path("no-engine.wav");
        write(&audio, "RIFF");
        let reader = reader_with_state(audio_state(3.0, true, 4, file_url(&audio)), None);
        let text = read(&reader, &context(Some(&audio), None));
        assert!(text.contains("position.position_s: 3.000"), "{text}");
        assert!(text.contains("position.duration_s: 120.000"), "{text}");
        assert!(
            text.contains("issue.0.unsupported: no transcription engine"),
            "{text}"
        );
        assert!(!text.contains("transcript."), "{text}");
    }

    #[test]
    fn a_remote_audio_url_is_metadata_only_and_never_calls_the_engine() {
        let transcriber = Arc::new(FixedTranscriber::new(default_transcript()));
        let reader = AudioReader::new()
            .with_state_provider(Arc::new(FixedState {
                state: Some(VideoState {
                    media: audio_state(3.0, false, 4, "https://cdn.test/talk.mp3".into()),
                    source: VideoPositionSource::Cdp,
                }),
                calls: AtomicU64::new(0),
            }))
            .with_media_sessions(Arc::new(NoSessions))
            .with_transcriber(transcriber.clone());
        let text = read(&reader, &context(None, Some("https://cdn.test/talk.mp3")));
        assert!(text.contains("locator.type: url"), "{text}");
        assert!(text.contains("position.position_s: 3.000"), "{text}");
        assert!(text.contains("remote stream"), "{text}");
        assert!(!text.contains("transcript."), "{text}");
        assert_eq!(transcriber.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn smtc_is_the_fallback_for_the_focused_app() {
        let audio = scratch_path("session.wav");
        write(&audio, "RIFF");
        let transcriber = Arc::new(FixedTranscriber::new(default_transcript()));
        let sessions = MediaSessions {
            current: Some(MediaSession {
                app_id: "chrome.exe".into(),
                title: Some("Talk".into()),
                artist: None,
                album: None,
                playback_state: PlaybackState::Playing,
                start_seconds: Some(0.0),
                end_seconds: Some(300.0),
                position: Some(MediaPosition {
                    seconds: 42.0,
                    observed_seconds: 42.0,
                    source: MediaPositionSource::Smtc,
                    detail: None,
                }),
                last_updated: None,
                issues: Vec::new(),
            }),
            sessions: Vec::new(),
            issues: Vec::new(),
        };
        let reader = AudioReader::new()
            .with_media_sessions(Arc::new(FixedSessions { sessions }))
            .with_transcriber(transcriber);
        let text = read(&reader, &context(Some(&audio), None));
        assert!(text.contains("position.position_source: smtc"), "{text}");
        assert!(text.contains("position.position_s: 42.000"), "{text}");
        assert!(text.contains("position.duration_s: 300.000"), "{text}");
        assert!(!text.contains("content.position_alignment"), "{text}");
    }

    #[test]
    fn a_streaming_app_with_no_file_reports_metadata_and_an_issue() {
        let sessions = MediaSessions {
            current: Some(session("spotify.exe", "Track", 42.0, 300.0)),
            sessions: Vec::new(),
            issues: Vec::new(),
        };
        let reader = AudioReader::new().with_media_sessions(Arc::new(FixedSessions { sessions }));
        let context = streaming_context("spotify.exe", "Spotify");
        assert!(reader.applies(&context));

        let text = read(&reader, &context);
        assert!(
            !text.contains(
                "
kind:"
            ),
            "{text}"
        );
        assert!(!text.contains("locator."), "{text}");
        assert!(text.contains("position.state: playing"), "{text}");
        assert!(text.contains("position.position_source: smtc"), "{text}");
        assert!(text.contains("position.position_s: 42.000"), "{text}");
        assert!(text.contains("position.duration_s: 300.000"), "{text}");
        assert!(text.contains("position.title: Track"), "{text}");
        assert!(text.contains("streaming app with no local file"), "{text}");
        assert!(!text.contains("transcript."), "{text}");
    }

    #[test]
    fn a_blank_document_path_does_not_block_a_stream() {
        let sessions = MediaSessions {
            current: Some(session("spotify.exe", "Track", 42.0, 300.0)),
            sessions: Vec::new(),
            issues: Vec::new(),
        };
        let reader = AudioReader::new().with_media_sessions(Arc::new(FixedSessions { sessions }));
        let mut context = streaming_context("spotify.exe", "Spotify");
        context.document_path = Some("   ".into());
        assert!(reader.applies(&context));
        let text = read(&reader, &context);
        assert!(text.contains("streaming app with no local file"), "{text}");
    }

    #[test]
    fn an_http_video_url_is_left_to_the_video_reader() {
        let provider = Arc::new(CountingSessions {
            sessions: MediaSessions {
                current: Some(session("chrome.exe", "Clip", 12.0, 300.0)),
                sessions: Vec::new(),
                issues: Vec::new(),
            },
            calls: AtomicU64::new(0),
        });
        let reader = AudioReader::new().with_media_sessions(provider.clone());
        let mut context = streaming_context("chrome.exe", "Google Chrome");
        context.url = Some("https://cdn.test/clip.mp4".into());
        assert!(!reader.applies(&context));
        let failure = reader
            .read(&context, Budget::default(), &Cancel::default())
            .expect_err("a video URL is not an audio stream");
        assert_eq!(failure.issue.kind, IssueKind::Unsupported);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_document_url_is_left_to_its_own_reader() {
        for url in ["file:///tmp/paper.pdf", "https://host/paper.pdf"] {
            let provider = Arc::new(CountingSessions {
                sessions: MediaSessions {
                    current: Some(session("chrome.exe", "Music", 12.0, 300.0)),
                    sessions: Vec::new(),
                    issues: Vec::new(),
                },
                calls: AtomicU64::new(0),
            });
            let reader = AudioReader::new().with_media_sessions(provider.clone());
            let mut context = streaming_context("chrome.exe", "Google Chrome");
            context.url = Some(url.into());
            assert!(!reader.applies(&context), "{url}");
            let failure = reader
                .read(&context, Budget::default(), &Cancel::default())
                .expect_err("a document URL is not an audio stream");
            assert_eq!(failure.issue.kind, IssueKind::Unsupported, "{url}");
            assert_eq!(provider.calls.load(Ordering::SeqCst), 0, "{url}");
        }
    }

    #[test]
    fn a_streaming_app_without_a_matching_session_is_not_claimed() {
        let reader = AudioReader::new().with_media_sessions(Arc::new(NoSessions));
        let context = streaming_context("spotify.exe", "Spotify");
        assert!(!reader.applies(&context));
    }

    #[test]
    fn applies_and_a_streaming_read_share_one_session_snapshot() {
        let provider = Arc::new(CountingSessions {
            sessions: MediaSessions {
                current: Some(session("spotify.exe", "Track", 42.0, 300.0)),
                sessions: Vec::new(),
                issues: Vec::new(),
            },
            calls: AtomicU64::new(0),
        });
        let reader = AudioReader::new().with_media_sessions(provider.clone());
        let context = streaming_context("spotify.exe", "Spotify");
        assert!(reader.applies(&context));
        assert!(reader.applies(&context));
        let text = read(&reader, &context);
        assert!(text.contains("streaming app with no local file"), "{text}");
        assert_eq!(
            provider.calls.load(Ordering::SeqCst),
            1,
            "the snapshot is reused instead of enumerating once per call"
        );
    }

    #[test]
    fn an_explicit_read_of_a_document_context_never_claims_a_stream() {
        let provider = Arc::new(CountingSessions {
            sessions: MediaSessions {
                current: Some(session("chrome.exe", "Track", 42.0, 300.0)),
                sessions: Vec::new(),
                issues: Vec::new(),
            },
            calls: AtomicU64::new(0),
        });
        let reader = AudioReader::new().with_media_sessions(provider.clone());
        let failure = reader
            .read(
                &context(Some(Path::new("notes.txt")), None),
                Budget::default(),
                &Cancel::default(),
            )
            .expect_err("a document context does not apply");
        assert_eq!(failure.issue.kind, IssueKind::Unsupported);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_explicit_read_without_a_focused_app_never_claims_a_stream() {
        let provider = Arc::new(CountingSessions {
            sessions: MediaSessions {
                current: Some(session("chrome.exe", "Track", 42.0, 300.0)),
                sessions: Vec::new(),
                issues: Vec::new(),
            },
            calls: AtomicU64::new(0),
        });
        let reader = AudioReader::new().with_media_sessions(provider.clone());
        let failure = reader
            .read(
                &ReaderContext::default(),
                Budget::default(),
                &Cancel::default(),
            )
            .expect_err("a context without an app does not apply");
        assert_eq!(failure.issue.kind, IssueKind::Unsupported);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_long_segment_marks_the_transcript_and_content_truncated() {
        let audio = scratch_path("long-segment.wav");
        write(&audio, "RIFF");
        let text = "a".repeat(MAX_TRANSCRIPT_SEGMENT_CHARS + 50);
        let reader = reader_with_state(
            audio_state(10.0, false, 4, file_url(&audio)),
            Some(Arc::new(FixedTranscriber::new(Transcript {
                segments: vec![segment(10.0, 11.0, &text)],
                ..Transcript::default()
            }))),
        );
        let text = read(&reader, &context(Some(&audio), None));
        assert!(text.contains("transcript.truncated: true"), "{text}");
        assert!(text.contains("content.truncated: true"), "{text}");
    }

    #[test]
    fn the_session_cache_is_keyed_by_the_focused_app() {
        let provider = Arc::new(CountingSessions {
            sessions: MediaSessions {
                current: Some(session("spotify.exe", "Track", 42.0, 300.0)),
                sessions: Vec::new(),
                issues: Vec::new(),
            },
            calls: AtomicU64::new(0),
        });
        let reader = AudioReader::new().with_media_sessions(provider.clone());
        assert!(!reader.applies(&streaming_context("notepad.exe", "Notepad")));
        assert!(reader.applies(&streaming_context("spotify.exe", "Spotify")));
        assert!(reader.applies(&streaming_context("spotify.exe", "Spotify")));
        assert_eq!(
            provider.calls.load(Ordering::SeqCst),
            2,
            "an app change re-enumerates; the same app reuses its snapshot"
        );
    }

    #[test]
    fn an_unprovable_file_identity_keeps_the_track() {
        let missing = scratch_path("unprovable.wav");
        assert_eq!(same_file(&missing, &missing), None);
        assert!(
            !proven_distinct(&missing, &missing),
            "an unprovable identity must never authorize removal"
        );

        let left = scratch_path("identity-left.wav");
        let right = scratch_path("identity-right.wav");
        write(&left, "RIFF");
        write(&right, "RIFF");
        assert_eq!(same_file(&left, &left), Some(true));
        assert_eq!(same_file(&left, &right), Some(false));
        assert!(proven_distinct(&left, &right));
        assert!(!proven_distinct(&left, &left));
    }

    #[test]
    fn a_seek_reset_is_not_an_exact_position() {
        let audio = scratch_path("reset.wav");
        write(&audio, "RIFF");
        let reader = reader_with_state(audio_state(0.0, false, 1, file_url(&audio)), None);
        let text = read(&reader, &context(Some(&audio), None));
        assert!(text.contains("position.position_source: none"), "{text}");
        assert!(text.contains("position.position_s: unknown"), "{text}");
        assert!(text.contains("position.observed_s: 0.000"), "{text}");
        assert!(text.contains("position.buffering: true"), "{text}");
    }

    #[test]
    fn encrypted_audio_is_not_transcribed() {
        let audio = scratch_path("drm.wav");
        write(&audio, "RIFF");
        let mut state = audio_state(12.0, false, 4, file_url(&audio));
        state.encrypted = true;
        let transcriber = Arc::new(FixedTranscriber::new(default_transcript()));
        let reader = reader_with_state(state, Some(transcriber.clone()));
        let text = read(&reader, &context(Some(&audio), None));
        assert!(text.contains("position.encrypted: true"), "{text}");
        assert!(text.contains("protected audio"), "{text}");
        assert!(!text.contains("transcript."), "{text}");
        assert_eq!(transcriber.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn malformed_segments_are_skipped_and_reported() {
        let audio = scratch_path("malformed.wav");
        write(&audio, "RIFF");
        let transcript = Transcript {
            segments: vec![
                segment(5.0, 7.0, "kept"),
                segment(f64::NAN, 9.0, "nan"),
                segment(-1.0, 2.0, "negative"),
                segment(10.0, 8.0, "backwards"),
                segment(20.0, 22.0, "   "),
            ],
            ..Transcript::default()
        };
        let reader = reader_with_state(
            audio_state(12.0, false, 4, file_url(&audio)),
            Some(Arc::new(FixedTranscriber::new(transcript))),
        );
        let text = read(&reader, &context(Some(&audio), None));
        assert!(text.contains("transcript.segments: 1"), "{text}");
        assert!(text.contains("malformed or empty"), "{text}");
        assert!(text.contains("kept"), "{text}");
        assert!(!text.contains("nan"), "{text}");
    }

    #[test]
    fn an_empty_transcript_is_a_note() {
        let audio = scratch_path("empty.wav");
        write(&audio, "RIFF");
        let reader = reader_with_state(
            audio_state(12.0, false, 4, file_url(&audio)),
            Some(Arc::new(FixedTranscriber::new(Transcript::default()))),
        );
        let text = read(&reader, &context(Some(&audio), None));
        assert!(text.contains("no transcript segments"), "{text}");
        assert!(text.contains("transcript.segments: 0"), "{text}");
    }

    #[test]
    fn the_transcript_window_is_capped_by_segment_count() {
        let audio = scratch_path("dense.wav");
        write(&audio, "RIFF");
        let segments = (0..100)
            .map(|index| segment(index as f64, index as f64 + 0.5, &format!("line {index}")))
            .collect();
        let reader = reader_with_state(
            audio_state(50.0, false, 4, file_url(&audio)),
            Some(Arc::new(FixedTranscriber::new(Transcript {
                segments,
                ..Transcript::default()
            }))),
        );
        let text = read(&reader, &context(Some(&audio), None));
        assert!(
            text.contains(&format!(
                "transcript.window_segments: {TRANSCRIPT_WINDOW_SEGMENTS}"
            )),
            "{text}"
        );
        assert!(text.contains("transcript.truncated: true"), "{text}");
    }

    #[test]
    fn the_transcript_window_is_capped_by_characters() {
        let audio = scratch_path("long.wav");
        write(&audio, "RIFF");
        // Twenty segments of 2,000 CJK characters exceed the 32,000-character window in tokens
        // as well as characters, so the window and the block both report truncation.
        let long = "中".repeat(MAX_TRANSCRIPT_SEGMENT_CHARS);
        let segments = (0..20)
            .map(|index| segment(index as f64, index as f64 + 0.5, &long))
            .collect();
        let reader = reader_with_state(
            audio_state(5.0, false, 4, file_url(&audio)),
            Some(Arc::new(FixedTranscriber::new(Transcript {
                segments,
                ..Transcript::default()
            }))),
        );
        let text = read(&reader, &context(Some(&audio), None));
        let chars = text
            .lines()
            .find_map(|line| line.strip_prefix("position.transcript.window_chars: "))
            .and_then(|value| value.parse::<usize>().ok())
            .expect("a window char count");
        assert!(chars <= TRANSCRIPT_WINDOW_CHARS, "{chars}");
        assert!(text.contains("transcript.truncated: true"), "{text}");
    }

    #[test]
    fn a_transcript_duration_fills_an_absent_channel_duration() {
        let audio = scratch_path("duration.wav");
        write(&audio, "RIFF");
        let transcript = Transcript {
            duration_seconds: Some(38.03),
            ..default_transcript()
        };
        let reader = AudioReader::new()
            .with_media_sessions(Arc::new(NoSessions))
            .with_transcriber(Arc::new(FixedTranscriber::new(transcript)));
        let text = read(&reader, &context(Some(&audio), None));
        assert!(text.contains("position.duration_s: 38.030"), "{text}");
        assert!(text.contains("position.position_source: none"), "{text}");
        assert!(text.contains("transcript.anchor_source: none"), "{text}");
    }

    #[test]
    fn a_transcription_failure_is_a_note_not_a_failed_read() {
        let audio = scratch_path("engine-fails.wav");
        write(&audio, "RIFF");
        let mut transcriber = FixedTranscriber::new(default_transcript());
        transcriber.fail = true;
        let reader = reader_with_state(
            audio_state(12.0, false, 4, file_url(&audio)),
            Some(Arc::new(transcriber)),
        );
        let text = read(&reader, &context(Some(&audio), None));
        assert!(text.contains("issue."), "{text}");
        assert!(text.contains("the engine failed"), "{text}");
        assert!(!text.contains("transcript."), "{text}");
        assert!(text.contains("position.position_s: 12.000"), "{text}");
    }

    #[test]
    fn a_video_needs_both_an_extractor_and_an_engine() {
        let video = scratch_path("clip.mp4");
        write(&video, "not really a video");
        let transcriber = Arc::new(FixedTranscriber::new(default_transcript()));
        let reader = reader_with_state(
            media_state(MediaElement::Video, 12.0, false, 4, file_url(&video)),
            Some(transcriber.clone()),
        );
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("audio extraction provider"), "{text}");
        assert!(!text.contains("transcript."), "{text}");
        assert_eq!(transcriber.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_video_track_is_extracted_transcribed_and_removed() {
        let video = scratch_path("extract.mp4");
        write(&video, "not really a video");
        let track = scratch_path("extract.wav");
        let extractor = Arc::new(FixedExtractor {
            track: track.clone(),
            calls: AtomicU64::new(0),
        });
        let transcriber = Arc::new(FixedTranscriber::new(default_transcript()));
        let reader = reader_with_state(
            media_state(MediaElement::Video, 12.0, false, 4, file_url(&video)),
            Some(transcriber.clone()),
        )
        .with_audio_extractor(extractor.clone());
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("transcript.channel: extracted"), "{text}");
        assert!(text.contains("second"), "{text}");
        assert_eq!(extractor.calls.load(Ordering::SeqCst), 1);
        assert_eq!(transcriber.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            transcriber.seen.lock().unwrap().as_slice(),
            std::slice::from_ref(&track)
        );
        assert!(!track.exists(), "the extracted track is not kept");
    }

    #[test]
    fn an_extractor_returning_the_source_never_deletes_it() {
        let video = scratch_path("source.mp4");
        write(&video, "the user's media");
        let reader = reader_with_state(
            media_state(MediaElement::Video, 12.0, false, 4, file_url(&video)),
            Some(Arc::new(FixedTranscriber::new(default_transcript()))),
        )
        .with_audio_extractor(Arc::new(SourceExtractor));
        let text = read(&reader, &context(Some(&video), None));
        assert!(text.contains("transcript.channel: extracted"), "{text}");
        assert!(video.exists(), "the source video must survive the read");
    }

    #[test]
    fn an_unusable_extracted_track_is_removed() {
        let empty = scratch_path("empty-track.wav");
        write(&empty, "");
        let issue = check_track(&empty).expect_err("an empty track");
        assert_eq!(issue.kind, IssueKind::Failed);
        assert!(!empty.exists(), "the empty track is not kept");

        let oversized = scratch_path("oversized-track.wav");
        let file = std::fs::File::create(&oversized).expect("a sparse track");
        file.set_len(MAX_AUDIO_TRACK_BYTES + 1)
            .expect("a sparse track length");
        drop(file);
        let issue = check_track(&oversized).expect_err("an oversized track");
        assert_eq!(issue.kind, IssueKind::Downgraded);
        assert!(!oversized.exists(), "the oversized track is not kept");
    }

    #[test]
    fn a_capped_transcript_keeps_the_segments_near_the_position() {
        let audio = scratch_path("many.wav");
        write(&audio, "RIFF");
        let count = MAX_TRANSCRIPT_SEGMENTS + 100;
        let segments = (0..count)
            .map(|index| segment(index as f64, index as f64 + 0.5, &format!("line {index}")))
            .collect();
        let anchor = (count - 5) as f64;
        let reader = reader_with_state(
            audio_state(anchor, false, 4, file_url(&audio)),
            Some(Arc::new(FixedTranscriber::new(Transcript {
                segments,
                ..Transcript::default()
            }))),
        );
        let text = read(&reader, &context(Some(&audio), None));
        assert!(
            text.contains(&format!("transcript.segments: {MAX_TRANSCRIPT_SEGMENTS}")),
            "{text}"
        );
        assert!(text.contains("transcript.truncated: true"), "{text}");
        assert!(
            text.contains(&format!("] line {}", count - 5)),
            "the segment at the position must survive the cap: {text}"
        );
        assert!(text.contains("nearest the current position"), "{text}");
    }

    #[test]
    fn an_expired_budget_does_not_start_a_read() {
        let audio = scratch_path("expired.wav");
        write(&audio, "RIFF");
        let reader = reader_with_state(audio_state(12.0, false, 4, file_url(&audio)), None);
        let failure = reader
            .read(
                &context(Some(&audio), None),
                Budget {
                    time: Some(Duration::ZERO),
                    ..Budget::default()
                },
                &Cancel::default(),
            )
            .expect_err("an over-budget read");
        assert_eq!(failure.issue.kind, IssueKind::OverBudget);
    }

    #[test]
    fn a_cancelled_read_is_cancelled_before_any_provider_runs() {
        let audio = scratch_path("cancelled.wav");
        write(&audio, "RIFF");
        let reader = reader_with_state(audio_state(12.0, false, 4, file_url(&audio)), None);
        let cancel = Cancel::default();
        cancel.cancel();
        let failure = reader
            .read(&context(Some(&audio), None), Budget::default(), &cancel)
            .expect_err("a cancelled read");
        assert_eq!(failure.issue.kind, IssueKind::Cancelled);
    }

    #[test]
    fn applies_only_to_audio_files_and_audio_urls_until_an_engine_is_injected() {
        let reader = AudioReader::new().with_media_sessions(Arc::new(NoSessions));
        for name in ["a.wav", "b.mp3", "c.m4a", "d.flac"] {
            let path = PathBuf::from(name);
            assert!(reader.applies(&context(Some(&path), None)), "{name}");
        }
        for name in ["a.txt", "b.rs", "c.ts", "d.mts", "e.mp4", "f.mkv"] {
            let path = PathBuf::from(name);
            assert!(!reader.applies(&context(Some(&path), None)), "{name}");
        }
        assert!(reader.applies(&context(None, Some("https://cdn.test/talk.mp3"))));
        assert!(!reader.applies(&context(None, Some("https://example.test/page"))));

        // A video needs both ports: a transcriber alone would duplicate the video reader with
        // a metadata-only audio item.
        let with_engine = AudioReader::new()
            .with_media_sessions(Arc::new(NoSessions))
            .with_transcriber(Arc::new(FixedTranscriber::new(default_transcript())));
        for name in ["e.mp4", "f.mkv"] {
            let path = PathBuf::from(name);
            assert!(!with_engine.applies(&context(Some(&path), None)), "{name}");
        }
        let complete = with_engine.with_audio_extractor(Arc::new(SourceExtractor));
        for name in ["e.mp4", "f.mkv"] {
            let path = PathBuf::from(name);
            assert!(complete.applies(&context(Some(&path), None)), "{name}");
        }
    }

    #[test]
    fn a_missing_ffmpeg_is_an_unsupported_extraction() {
        let directory = scratch_path("ffmpeg");
        let video = scratch_path("ffmpeg.mp4");
        write(&video, "not really a video");
        let extractor = FfmpegAudio::with_binary(&directory, "ffmpeg-does-not-exist");
        let issue = extractor
            .extract(&video, None, &Cancel::default())
            .expect_err("a missing ffmpeg");
        assert_eq!(issue.kind, IssueKind::Unsupported);
    }

    #[test]
    fn the_registry_mints_untrusted_audio_evidence() {
        let audio = scratch_path("registry.wav");
        write(&audio, "RIFF");
        let reader: Arc<dyn Reader> = Arc::new(reader_with_state(
            audio_state(12.0, false, 4, file_url(&audio)),
            Some(Arc::new(FixedTranscriber::new(default_transcript()))),
        ));
        let registry = crate::readers::registry::ReaderRegistry::new(vec![reader]);
        let evidence = registry
            .invoke(
                AUDIO_TOOL,
                &context(Some(&audio), None),
                Budget::default(),
                &Cancel::default(),
                None,
            )
            .expect("audio evidence");
        assert_eq!(evidence.provenance.tool, AUDIO_TOOL);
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
    }
}
