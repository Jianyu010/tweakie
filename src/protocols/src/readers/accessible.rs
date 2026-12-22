//! The generic live-text reader (issue #240, reworked by #577).
//!
//! An app without a dedicated reader still exposes its document body through one bounded read:
//! the driver's `document_text` primitive (UI Automation `TextPattern` on Windows, accessibility
//! text on macOS). WPS Writer exposes no UI Automation document, so its page is read through the
//! Word-compatible COM object model instead. This reader never walks the window tree: buttons,
//! groups and other UI elements belong to `desktop.snapshot`, `desktop.read` and `desktop.act`.
//!
//! It is the primary pass. When it produces a non-empty body, the anonymous web fetch and the
//! file parsers do not run for that ask; a login-walled page therefore never turns its HTTP
//! status into the body. An empty or refused read is an issue, never a block of window chrome.

use std::sync::Arc;
use std::time::Instant;

use common::{Cancel, redact};
use contracts::{
    Budget, Confidence, Issue, IssueKind, RedactionStatus, SideEffect, Tier, ToolManifest,
};
use driver::{DocumentText, DocumentTextMode, DocumentTextRequest, OsDriver};

use crate::adapters::word_live::content::{
    WordContentRead, WordContentReader, WordTarget, word_cursor,
};
use crate::adapters::wps::{WpsApp, wps_app};
use crate::readers::context::ReaderContext;
use crate::readers::registry::{Reader, ReaderFailure};
use crate::readers::report::{
    ContentOrigin, Freshness, PositionAlignment, ReaderKind, ReaderLocator, ReaderReport,
};
use crate::ui_tree::{MAX_TEXT_CHARS, issue_from};

/// The reader and `provenance.tool` name for the generic live-text read.
pub const SCREEN_TEXT_TOOL: &str = "screen_text_reader";

/// Why a read found no text, in the word the panel and the model both read: the app has nothing
/// to give, or the read could not happen. The two must not be reported as the same miss.
#[derive(Clone, Copy)]
enum Miss {
    /// The app reports no content: a zero-length document, an empty page, no open document.
    Empty,
    /// The read channel failed or does not exist: no text pattern, no range, a driver error.
    Unreadable,
}

impl Miss {
    fn label(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Unreadable => "unreadable",
        }
    }
}

/// Reads the captured window's live document text through the driver it was constructed with,
/// falling back to WPS Writer's COM object model when UI Automation exposes no document.
pub struct LiveTextReader {
    driver: Arc<dyn OsDriver>,
    /// The read-only WPS Writer channel. Built lazily in the sense that no COM call happens
    /// until a WPS context asks for one.
    wps: Arc<WordContentReader>,
}

impl LiveTextReader {
    pub fn new(driver: Arc<dyn OsDriver>) -> Self {
        Self {
            driver,
            wps: Arc::new(WordContentReader::wps_writer()),
        }
    }

    #[cfg(test)]
    fn with_wps(driver: Arc<dyn OsDriver>, wps: Arc<WordContentReader>) -> Self {
        Self { driver, wps }
    }

    /// Whether the captured window still exists before a COM read follows its app's active
    /// document. WPS exposes no UI Automation document, so this is the binding macOS-style
    /// window checks provide; an unverifiable platform leaves the read to the reader's refs.
    fn wps_window_issue(&self, context: &ReaderContext) -> Option<Issue> {
        let live = context.live.as_ref()?;
        let window = live.window?;
        match self.driver.window_exists(window, live.pid) {
            Ok(false) => Some(Issue::new(
                IssueKind::Downgraded,
                miss_message(Miss::Unreadable, "the captured window was closed"),
            )),
            _ => None,
        }
    }

    /// The WPS page across its content slices, then its selection when the page is empty. A
    /// password refusal never reaches here: it stops the whole read.
    fn read_wps(
        &self,
        context: &ReaderContext,
        started: Instant,
        cancel: &Cancel,
    ) -> Result<ReaderReport, ReaderFailure> {
        if let Some(issue) = self.wps_window_issue(context) {
            return Err(ReaderFailure::spent(issue, spent(started)));
        }
        let page = self
            .wps
            .read(context, Some(WordTarget::Page), None, None, None, cancel)
            .map_err(|issue| ReaderFailure::spent(unreadable(issue), spent(started)))?;
        let slice = match page {
            WordContentRead::Slice(slice) if !slice.text.trim().is_empty() => slice,
            WordContentRead::Slice(_) | WordContentRead::Empty => {
                let selection = self
                    .wps
                    .read(
                        context,
                        Some(WordTarget::Selection),
                        None,
                        None,
                        None,
                        cancel,
                    )
                    .map_err(|issue| ReaderFailure::spent(unreadable(issue), spent(started)))?;
                match selection {
                    WordContentRead::Slice(slice) if !slice.text.trim().is_empty() => slice,
                    // Both the page and the selection are empty: WPS answered, and the answer
                    // is an empty document, not a failed read.
                    _ => {
                        return Err(no_text(
                            started,
                            Miss::Empty,
                            "WPS Writer's document is empty",
                        ));
                    }
                }
            }
            // No open document is nothing to read, not a read that failed.
            WordContentRead::NoDocument => {
                return Err(no_text(
                    started,
                    Miss::Empty,
                    "WPS Writer has no document open",
                ));
            }
            WordContentRead::NotWord => {
                return Err(no_text(
                    started,
                    Miss::Unreadable,
                    "the captured app exposes no document",
                ));
            }
        };
        // Follow the page slice by slice to the reader's bound: one COM page is at most a
        // content node, far below the 20k the report advertises (#577 review F5).
        let (target, mut text, mut redacted, mut next) =
            (slice.target, slice.text, slice.redacted, slice.next);
        while let Some(position) = next {
            if text.chars().count() >= MAX_TEXT_CHARS || cancel.is_cancelled() {
                break;
            }
            let cursor = word_cursor(target, position);
            match self
                .wps
                .read(context, Some(target), None, Some(&cursor), None, cancel)
            {
                Ok(WordContentRead::Slice(continued)) if !continued.text.trim().is_empty() => {
                    text.push_str(&continued.text);
                    redacted |= continued.redacted;
                    next = continued.next;
                }
                // The target ends here, so there is nothing left to truncate.
                Ok(WordContentRead::Slice(_)) | Ok(WordContentRead::Empty) => next = None,
                // A vanished document or a failed continuation keeps the body read so far; the
                // remaining position marks it truncated.
                Ok(WordContentRead::NoDocument | WordContentRead::NotWord) | Err(_) => break,
            }
        }
        if cancel.is_cancelled() {
            return Err(ReaderFailure::spent(
                Issue::new(
                    IssueKind::Cancelled,
                    format!("{SCREEN_TEXT_TOOL} was cancelled; its partial result was dropped"),
                ),
                spent(started),
            ));
        }
        // A slice that pushes the body past the bound is cut by `content_window`; mark it
        // truncated too, so the confidence matches what the block shows (#577 review F7).
        let truncated = next.is_some() || text.chars().count() > MAX_TEXT_CHARS;
        Ok(self.report(context, text, redacted, truncated))
    }

    fn report(
        &self,
        context: &ReaderContext,
        text: String,
        redacted: bool,
        truncated: bool,
    ) -> ReaderReport {
        let mut report = base_report(context)
            .content_window(text, MAX_TEXT_CHARS)
            .content_already_truncated(truncated)
            .confidence(if truncated {
                Confidence::Low
            } else {
                Confidence::High
            });
        if redacted {
            report = report.redaction(RedactionStatus::Applied {
                rule: redact::RULE.into(),
            });
        }
        report
    }

    /// The UI Automation body as one live block, with the selection when it is part of the body.
    fn uia_report(
        &self,
        context: &ReaderContext,
        text: &DocumentText,
        body: String,
    ) -> ReaderReport {
        let (body, mut redacted) = redact::redact_secrets(&body);
        let selection = text
            .selection
            .as_deref()
            .map(redact::redact_secrets)
            .filter(|(selection, _)| !selection.trim().is_empty());
        // A window read from the document end cannot contain a passage above it. The highlighted
        // text is what the user pointed at, so it becomes the body and keeps the selection anchor
        // instead of the tail silently winning; the passage still travels in full when its own
        // read was not truncated.
        let selection_outside = selection
            .as_ref()
            .is_some_and(|(selection, _)| !body.contains(selection.as_str()));
        let (body, truncated, from_end) = match selection.as_ref() {
            Some((selection, _)) if selection_outside => {
                (selection.clone(), text.selection_truncated, false)
            }
            _ => (body, text.document_truncated, text.document_from_end),
        };
        if let Some((_, masked)) = &selection {
            redacted |= *masked;
        }
        let mut report = base_report(context)
            .content_window(body, MAX_TEXT_CHARS)
            .content_already_truncated(truncated)
            // Only a window the driver really read from the document end may claim the tail; a
            // provider that ignored the direction returns a head prefix.
            .content_from_end(from_end)
            .confidence(if truncated {
                Confidence::Low
            } else {
                Confidence::High
            });
        if redacted {
            report = report.redaction(RedactionStatus::Applied {
                rule: redact::RULE.into(),
            });
        }
        if let Some((selection, _)) = selection {
            report = report.attention("selection", selection);
        }
        report
    }

    fn read_wps_or(
        &self,
        context: &ReaderContext,
        miss: Miss,
        message: &str,
        started: Instant,
        cancel: &Cancel,
    ) -> Result<ReaderReport, ReaderFailure> {
        if matches!(wps_app(context), Some(WpsApp::Writer)) {
            self.read_wps(context, started, cancel)
        } else {
            Err(no_text(started, miss, message))
        }
    }
}

impl Reader for LiveTextReader {
    fn manifest(&self) -> ToolManifest {
        ToolManifest {
            name: SCREEN_TEXT_TOOL.into(),
            description: "Reads the captured window's live document text (UI Automation \
                          TextPattern, accessibility text, or WPS Writer through COM). Buttons, \
                          groups and other UI elements come from the desktop tools."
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
        ReaderKind::ScreenText
    }

    /// The generic read needs an identified app; an empty context has no window to read.
    fn applies(&self, context: &ReaderContext) -> bool {
        context.app.is_some()
    }

    /// Live document text is the primary body source; the web fetch and file parsers are the
    /// fallbacks it suppresses.
    fn fallback(&self) -> bool {
        false
    }

    fn read(
        &self,
        context: &ReaderContext,
        budget: Budget,
        cancel: &Cancel,
    ) -> Result<ReaderReport, ReaderFailure> {
        let started = Instant::now();
        // The driver reads the captured window, so name the app this read belongs to: the
        // context was sampled before the read, and a focus change in between must not return
        // another app's text under this app's id (#240 review).
        let Some(pid) = context
            .live
            .as_ref()
            .map(|live| live.pid)
            .or_else(|| context.app.as_ref().and_then(|app| app.pid))
        else {
            return Err(no_text(
                started,
                Miss::Unreadable,
                "the captured app has no process id, so the read cannot be bound",
            ));
        };
        // A capture binding lets the read continue after Tweakie's own panel takes focus (#418):
        // the driver verifies the captured window and process before reading it, and refuses a
        // foreground app the user switched to.
        let request = DocumentTextRequest {
            expected_pid: pid,
            expected_window: context.live.as_ref().and_then(|live| live.window),
            expected_started_at: context
                .live
                .as_ref()
                .and_then(|live| live.process_started_at),
            max_chars: MAX_TEXT_CHARS as u32,
            // Screen text reads top to bottom, so the newest part of a chat, log or editor is at
            // the end; a long document must keep that end rather than its oldest characters.
            from_end: true,
            // A tree walk must stop before the registry would drop its result as over budget.
            time_limit: budget.time,
        };
        // One blocking driver call; the registry checks the budget and cancel before and after.
        let document = match self.driver.document_text(&request) {
            Ok(document) => document,
            Err(error) => {
                // A platform without the primitive may still reach a WPS document through COM.
                if matches!(wps_app(context), Some(WpsApp::Writer))
                    && matches!(error, driver::DriverError::Unsupported { .. })
                {
                    return self.read_wps(context, started, cancel);
                }
                return Err(ReaderFailure::spent(
                    unreadable(issue_from(error)),
                    spent(started),
                ));
            }
        };
        if cancel.is_cancelled() {
            return Err(ReaderFailure::spent(
                Issue::new(
                    IssueKind::Cancelled,
                    format!("{SCREEN_TEXT_TOOL} was cancelled; its partial result was dropped"),
                ),
                spent(started),
            ));
        }
        let Some(text) = document else {
            return self.read_wps_or(
                context,
                Miss::Unreadable,
                "the driver returned no document",
                started,
                cancel,
            );
        };
        match text.mode {
            DocumentTextMode::Password => Err(ReaderFailure::spent(
                Issue::new(
                    IssueKind::Unsupported,
                    format!(
                        "{SCREEN_TEXT_TOOL} did not read the document: a password field has focus"
                    ),
                ),
                spent(started),
            )),
            // No text pattern anywhere in the window: the channel itself is missing.
            DocumentTextMode::NoPattern => self.read_wps_or(
                context,
                Miss::Unreadable,
                "the window exposes no document text channel",
                started,
                cancel,
            ),
            // A text pattern answered. A range that exists but is empty is the app reporting an
            // empty document; a range that does not exist is a read that did not happen, and the
            // two must not share one message.
            DocumentTextMode::Text => match text.document.as_deref() {
                Some(body) if !body.trim().is_empty() => {
                    Ok(self.uia_report(context, &text, body.to_owned()))
                }
                Some(_) => self.read_wps_or(
                    context,
                    Miss::Empty,
                    "the document is empty",
                    started,
                    cancel,
                ),
                None => self.read_wps_or(
                    context,
                    Miss::Unreadable,
                    "the document text channel returned no range",
                    started,
                    cancel,
                ),
            },
        }
    }
}

fn base_report(context: &ReaderContext) -> ReaderReport {
    ReaderReport::new(ReaderKind::ScreenText, screen_text_locator(context))
        .freshness(Freshness::Live)
        .origin(ContentOrigin::AppLive)
        .position_alignment(PositionAlignment::SameSource)
}

/// The locator a screen-text read can offer: the document path when the capture named one,
/// otherwise the window title as an unsaved document's display name. The app and window title
/// already ride on the sensors item, so no position lines repeat them (#589).
fn screen_text_locator(context: &ReaderContext) -> ReaderLocator {
    if let Some(path) = context
        .document_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        return ReaderLocator::file(path);
    }
    display_name(context)
        .map(ReaderLocator::unsaved)
        .unwrap_or_else(ReaderLocator::none)
}

/// The window title with a trailing ` - <app name>` suffix stripped. `None` when no title is
/// available or only the suffix was there.
fn display_name(context: &ReaderContext) -> Option<String> {
    let app = context.app.as_ref()?;
    let title = app
        .window_title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())?;
    let title = match app
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        Some(name) => title
            .strip_suffix(name)
            .and_then(|head| head.strip_suffix(" - ").or_else(|| head.strip_suffix(" -")))
            .unwrap_or(title),
        None => title,
    };
    let title = title.trim();
    (!title.is_empty()).then(|| title.to_owned())
}

/// The one wording of a miss: the panel shows it and the model reads it, so the status word is
/// part of the message rather than a separate field no consumer joins.
fn miss_message(miss: Miss, message: &str) -> String {
    format!(
        "{SCREEN_TEXT_TOOL} found no text ({}): {message}",
        miss.label()
    )
}

fn no_text(started: Instant, miss: Miss, message: &str) -> ReaderFailure {
    ReaderFailure::spent(
        Issue::new(IssueKind::Downgraded, miss_message(miss, message)),
        spent(started),
    )
}

/// A channel failure wrapped with the miss word but keeping its kind: a driver or COM error is
/// a read that could not happen, never evidence that the document is empty. A cancellation or a
/// spent budget is the caller's stop, not a failed channel, so it keeps its own wording.
fn unreadable(issue: Issue) -> Issue {
    match issue.kind {
        IssueKind::Cancelled | IssueKind::OverBudget => issue,
        _ => Issue::new(issue.kind, miss_message(Miss::Unreadable, &issue.message)),
    }
}

fn spent(started: Instant) -> Budget {
    Budget {
        time: Some(started.elapsed()),
        ..Budget::default()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use contracts::{BodyAnchor, EvidenceContent};
    use driver::{
        CursorPosition, DisplayId, DriverError, FocusedApp, HotKey, HotKeyCallback, HotKeyId,
        InputAction, Permission, PermissionStatus, Platform, Result as DriverResult, Screenshot,
        ScreenshotRequest, UiNode, UiTreeRequest,
    };

    use super::*;
    use crate::adapters::word_live::content::{
        WordChannel, WordContentBackend, WordContentSnapshot,
    };
    use crate::readers::context::ReaderApp;
    use crate::readers::freshness::LiveHandle;
    use crate::readers::report::READER_BLOCK_SCHEMA;
    use contracts::EvidenceHandle;
    use contracts::TextBudget;

    #[test]
    fn the_manifest_is_the_primary_read_only_text_reader() {
        let reader = reader(text(None, "body"));
        let manifest = reader.manifest();
        assert_eq!(manifest.name, SCREEN_TEXT_TOOL);
        assert_eq!(manifest.tier, Tier::Text);
        assert_eq!(manifest.side_effect, SideEffect::ReadsUserState);
        assert!(!reader.fallback());
        assert_eq!(reader.kind(), ReaderKind::ScreenText);
    }

    #[test]
    fn a_document_becomes_one_live_reader_block_and_never_walks_the_tree() {
        let driver = Arc::new(FakeDriver::new(Ok(Some(text(None, "Page body")))));
        let report = LiveTextReader::new(driver.clone())
            .read(&context(), Budget::default(), &Cancel::default())
            .expect("a report");
        let evidence = report.into_evidence(EvidenceHandle("h".into()), Duration::ZERO);
        let EvidenceContent::Text(text) = &evidence.content else {
            panic!("expected text evidence");
        };
        assert!(
            text.contains(&format!("schema: {READER_BLOCK_SCHEMA}")),
            "{text}"
        );
        assert!(text.contains("locator.type: unsaved"), "{text}");
        assert!(text.contains("locator.value: Untitled"), "{text}");
        assert!(text.contains("content.freshness: live"), "{text}");
        assert!(!text.contains("position."), "{text}");
        assert!(!text.contains("content.origin"), "{text}");
        assert!(text.contains("Page body"), "{text}");
        assert!(!text.contains("Button"), "{text}");
        assert_eq!(evidence.provenance.tool, SCREEN_TEXT_TOOL);
        assert_eq!(driver.tree_calls(), 0);
    }

    #[test]
    fn a_selection_inside_the_body_rides_along_redacted() {
        let report = reader(text(
            Some("sk-1234567890abcdef"),
            "Page sk-1234567890abcdef body",
        ))
        .read(&context(), Budget::default(), &Cancel::default())
        .expect("a report");
        let text = report.render();
        assert!(
            text.contains("attention.selection: [redacted token]"),
            "{text}"
        );
        assert!(!text.contains("sk-1234567890abcdef"), "{text}");
        let evidence = report.into_evidence(EvidenceHandle("h".into()), Duration::ZERO);
        assert!(matches!(
            evidence.redaction.status,
            RedactionStatus::Applied { .. }
        ));
    }

    #[test]
    fn a_selection_above_the_tail_window_becomes_the_body() {
        // The driver read only the document end; the highlighted passage is earlier. The
        // selection is what the user pointed at, so it wins instead of the tail.
        let mut document = text(Some("older highlighted line"), "newest tail text");
        document.document_from_end = true;
        document.document_truncated = true;
        let mut report = reader(document)
            .read(&context(), Budget::default(), &Cancel::default())
            .expect("a report");
        assert_eq!(report.preferred_anchor(), BodyAnchor::Selection);
        assert_eq!(report.content(), "older highlighted line");
        let (body, anchor) = report.slice_body(BodyAnchor::Selection, TextBudget::from_tokens(25));
        assert_eq!(anchor, BodyAnchor::Selection);
        assert_eq!(body, "older highlighted line");
        let rendered = report.render();
        assert!(rendered.contains("content.anchor: selection"), "{rendered}");
        assert!(!rendered.contains("newest tail text"), "{rendered}");
    }

    #[test]
    fn a_password_focus_refuses_the_read_and_never_falls_back_to_com() {
        let driver = Arc::new(FakeDriver::new(Ok(Some(password()))));
        let wps = FakeWps::new(Some(wps_snapshot()));
        let reader = LiveTextReader::with_wps(driver, wps.reader());
        let failure = reader
            .read(&wps_context(), Budget::default(), &Cancel::default())
            .expect_err("a password field is not evidence");
        assert_eq!(failure.issue.kind, IssueKind::Unsupported);
        assert!(failure.issue.message.contains("password"), "{failure:?}");
        assert_eq!(wps.calls(), 0);
    }

    #[test]
    fn a_wps_presentation_window_is_not_read_through_the_writer_com_channel() {
        let driver = Arc::new(FakeDriver::new(Ok(Some(no_pattern()))));
        let wps = FakeWps::new(Some(wps_snapshot()));
        let reader = LiveTextReader::with_wps(driver, wps.reader());
        let mut context = wps_context();
        context.app.as_mut().unwrap().id =
            Some(r"C:\Program Files\WPS Office\12\office6\wps.exe".into());
        context.app.as_mut().unwrap().name = Some("WPS Office".into());
        context.app.as_mut().unwrap().window_title = Some("deck.pptx - WPS Office".into());
        let failure = reader
            .read(&context, Budget::default(), &Cancel::default())
            .expect_err("a presentation window has no Writer body");
        assert_eq!(failure.issue.kind, IssueKind::Downgraded);
        assert!(
            failure.issue.message.contains("no document text"),
            "{failure:?}"
        );
        assert_eq!(wps.calls(), 0);
    }

    #[test]
    fn a_wps_writer_page_is_read_through_com_when_uia_has_no_document() {
        let driver = Arc::new(FakeDriver::new(Ok(Some(no_pattern()))));
        let wps = FakeWps::new(Some(wps_snapshot()));
        let reader = LiveTextReader::with_wps(driver, wps.reader());
        let report = reader
            .read(&wps_context(), Budget::default(), &Cancel::default())
            .expect("a report");
        let text = report.render();
        assert!(!text.contains("position.channel"), "{text}");
        assert!(text.contains("locator.type: unsaved"), "{text}");
        assert!(text.contains("wps page body"), "{text}");
        assert!(text.contains("content.freshness: live"), "{text}");
        assert_eq!(wps.calls(), 1);
    }

    #[test]
    fn an_empty_uia_read_on_a_wps_app_falls_back_to_its_page() {
        let driver = Arc::new(FakeDriver::new(Ok(Some(text(None, "   ")))));
        let wps = FakeWps::new(Some(wps_snapshot()));
        let reader = LiveTextReader::with_wps(driver, wps.reader());
        let report = reader
            .read(&wps_context(), Budget::default(), &Cancel::default())
            .expect("a report");
        assert!(report.render().contains("wps page body"));
        assert!(!report.render().contains("position.channel"));
        assert_eq!(wps.calls(), 1);
    }

    #[test]
    fn a_long_wps_page_is_followed_to_the_reader_bound() {
        let mut snapshot = wps_snapshot();
        snapshot.text = format!("{}{}", "A".repeat(FAKE_WPS_NODE), "B".repeat(FAKE_WPS_NODE));
        let driver = Arc::new(FakeDriver::new(Ok(Some(no_pattern()))));
        let wps = FakeWps::new(Some(snapshot));
        let reader = LiveTextReader::with_wps(driver, wps.reader());
        let report = reader
            .read(&wps_context(), Budget::default(), &Cancel::default())
            .expect("a report");
        assert_eq!(report.content().chars().count(), 2 * FAKE_WPS_NODE);
        assert!(report.content().ends_with('B'));
        assert!(!report.render().contains("content.truncated: true"));
        assert_eq!(wps.calls(), 2);
    }

    #[test]
    fn a_wps_body_past_the_bound_is_marked_truncated() {
        let mut snapshot = wps_snapshot();
        // A whole number of fake nodes past the bound, so the last read ends the page and only
        // the accumulated length can mark the cut.
        snapshot.text = "A".repeat(MAX_TEXT_CHARS / FAKE_WPS_NODE * FAKE_WPS_NODE + FAKE_WPS_NODE);
        let driver = Arc::new(FakeDriver::new(Ok(Some(no_pattern()))));
        let wps = FakeWps::new(Some(snapshot));
        let reader = LiveTextReader::with_wps(driver, wps.reader());
        let report = reader
            .read(&wps_context(), Budget::default(), &Cancel::default())
            .expect("a report");
        assert!(report.render().contains("content.truncated: true"));
        let evidence = report.into_evidence(contracts::EvidenceHandle("h".into()), Duration::ZERO);
        assert_eq!(evidence.provenance.confidence, Confidence::Low);
    }

    #[test]
    fn a_wps_read_after_its_captured_window_closed_is_refused() {
        let driver = Arc::new(FakeDriver::new(Ok(Some(no_pattern()))).with_window_alive(Ok(false)));
        let wps = FakeWps::new(Some(wps_snapshot()));
        let reader = LiveTextReader::with_wps(driver, wps.reader());
        let failure = reader
            .read(&wps_context(), Budget::default(), &Cancel::default())
            .expect_err("a closed window is not read");
        assert_eq!(failure.issue.kind, IssueKind::Downgraded);
        assert!(failure.issue.message.contains("closed"), "{failure:?}");
        assert_eq!(wps.calls(), 0);
    }

    #[test]
    fn a_wps_app_without_a_document_is_an_issue() {
        let driver = Arc::new(FakeDriver::new(Ok(Some(no_pattern()))));
        let wps = FakeWps::new(None);
        let reader = LiveTextReader::with_wps(driver, wps.reader());
        let failure = reader
            .read(&wps_context(), Budget::default(), &Cancel::default())
            .expect_err("nothing to publish");
        assert_eq!(failure.issue.kind, IssueKind::Downgraded);
        assert!(
            failure.issue.message.contains("no document open"),
            "{failure:?}"
        );
        assert!(
            failure.issue.message.contains("(empty)"),
            "no open document is nothing to read: {failure:?}"
        );
    }

    #[test]
    fn a_non_wps_empty_read_is_a_downgraded_note() {
        let failure = reader(no_pattern())
            .read(&context(), Budget::default(), &Cancel::default())
            .expect_err("an empty read is not evidence");
        assert_eq!(failure.issue.kind, IssueKind::Downgraded);
        assert!(
            failure.issue.message.contains("no document text"),
            "{failure:?}"
        );
        assert!(
            failure.issue.message.contains("(unreadable)"),
            "a missing text channel is not an empty document: {failure:?}"
        );
        assert!(failure.spent.time.is_some());
    }

    #[test]
    fn an_empty_uia_document_is_reported_as_empty_not_unreadable() {
        // The driver found a text pattern and its range is zero-length: the app answered, and
        // the answer is "nothing here". A reader that called this unreadable would send the
        // model looking for a failure that did not happen.
        let failure = reader(text(None, "   "))
            .read(&context(), Budget::default(), &Cancel::default())
            .expect_err("an empty read is not evidence");
        assert!(failure.issue.message.contains("(empty)"), "{failure:?}");
        assert!(
            !failure.issue.message.contains("(unreadable)"),
            "{failure:?}"
        );
    }

    #[test]
    fn a_uia_range_that_does_not_exist_is_unreadable() {
        // The text pattern exists but `DocumentRange`/`GetText` failed: no range was read at
        // all, which is a failed read rather than an empty document.
        let failure = reader(text_without_range())
            .read(&context(), Budget::default(), &Cancel::default())
            .expect_err("a missing range is not evidence");
        assert!(
            failure.issue.message.contains("(unreadable)"),
            "{failure:?}"
        );
        assert!(!failure.issue.message.contains("(empty)"), "{failure:?}");
    }

    #[test]
    fn a_truncated_read_marks_the_block_and_lowers_confidence() {
        let mut cut = text(None, "body");
        cut.document_truncated = true;
        let report = reader(cut)
            .read(&context(), Budget::default(), &Cancel::default())
            .expect("a report");
        assert!(report.render().contains("content.truncated: true"));
        let evidence = report.into_evidence(EvidenceHandle("h".into()), Duration::ZERO);
        assert_eq!(evidence.provenance.confidence, Confidence::Low);
    }

    #[test]
    fn a_driver_error_is_a_reader_issue() {
        let failure = reader_err(DriverError::unsupported("document_text", Platform::Windows))
            .read(&context(), Budget::default(), &Cancel::default())
            .expect_err("no report");
        assert_eq!(failure.issue.kind, IssueKind::Unsupported);
        assert!(
            failure.issue.message.contains("document_text"),
            "{failure:?}"
        );
        // A channel that failed is `unreadable`, never an empty document (#581).
        assert!(
            failure.issue.message.contains("(unreadable)"),
            "{failure:?}"
        );
        assert!(failure.spent.time.is_some());
    }

    #[test]
    fn the_read_is_bound_to_the_context_app_and_window() {
        let driver = Arc::new(FakeDriver::new(Ok(Some(text(None, "body")))));
        let limit = std::time::Duration::from_millis(750);
        LiveTextReader::new(driver.clone())
            .read(
                &context(),
                Budget {
                    time: Some(limit),
                    ..Budget::default()
                },
                &Cancel::default(),
            )
            .expect("a report");
        let request = driver.request.lock().unwrap().expect("a request");
        assert_eq!(request.expected_pid, 42);
        // A tree-walking driver must stop before the registry would drop a late result.
        assert_eq!(request.time_limit, Some(limit));
        // #418: the capture binding rides along, so the driver can read the captured window
        // while Tweakie's own panel is frontmost and revalidate it first.
        assert_eq!(request.expected_window, Some(driver::WindowId(7)));
        assert_eq!(request.expected_started_at, Some(900));
        assert_eq!(request.max_chars, MAX_TEXT_CHARS as u32);
        // The newest screen text is at the document end, so the read asks for it.
        assert!(request.from_end);
    }

    #[test]
    fn a_driver_tail_read_prefers_the_tail_and_a_head_read_does_not() {
        let tail = reader(text(None, "newest body"))
            .read(&context(), Budget::default(), &Cancel::default())
            .expect("a report");
        assert_eq!(tail.preferred_anchor(), BodyAnchor::Tail);

        let mut head = text(None, "oldest body");
        head.document_from_end = false;
        let head = reader(head)
            .read(&context(), Budget::default(), &Cancel::default())
            .expect("a report");
        assert_eq!(head.preferred_anchor(), BodyAnchor::Head);
    }

    #[test]
    fn a_wps_page_read_stays_at_the_head() {
        let driver = Arc::new(FakeDriver::new(Ok(Some(no_pattern()))));
        let wps = FakeWps::new(Some(wps_snapshot()));
        let reader = LiveTextReader::with_wps(driver, wps.reader());
        let report = reader
            .read(&wps_context(), Budget::default(), &Cancel::default())
            .expect("a report");
        assert_eq!(report.preferred_anchor(), BodyAnchor::Head);
    }

    #[test]
    fn an_app_without_a_pid_is_not_read() {
        let driver = Arc::new(FakeDriver::new(Ok(Some(text(None, "body")))));
        let mut context = context();
        context.app.as_mut().unwrap().pid = None;
        context.live = None;
        let failure = LiveTextReader::new(driver.clone())
            .read(&context, Budget::default(), &Cancel::default())
            .expect_err("an unbound read is refused");
        assert_eq!(failure.issue.kind, IssueKind::Downgraded);
        assert!(failure.issue.message.contains("process id"), "{failure:?}");
        assert!(driver.request.lock().unwrap().is_none());
    }

    #[test]
    fn a_permission_error_keeps_its_kind() {
        let failure = reader_err(DriverError::PermissionDenied(Permission::Accessibility))
            .read(&context(), Budget::default(), &Cancel::default())
            .expect_err("no report");
        assert_eq!(failure.issue.kind, IssueKind::PermissionDenied);
        assert!(
            failure.issue.message.contains("(unreadable)"),
            "{failure:?}"
        );
    }

    #[test]
    fn a_stop_is_not_relabelled_as_an_unreadable_channel() {
        for kind in [IssueKind::Cancelled, IssueKind::OverBudget] {
            let issue = unreadable(Issue::new(kind, "stopped"));
            assert_eq!(issue.kind, kind);
            assert_eq!(issue.message, "stopped");
        }
    }

    fn context() -> ReaderContext {
        ReaderContext {
            app: Some(ReaderApp {
                id: Some("test.exe".into()),
                name: Some("Test".into()),
                pid: Some(42),
                window_title: Some("Untitled".into()),
            }),
            live: Some(LiveHandle {
                app_id: Some("test.exe".into()),
                pid: 42,
                window: Some(driver::WindowId(7)),
                process_started_at: Some(900),
            }),
            ..ReaderContext::default()
        }
    }

    fn wps_context() -> ReaderContext {
        ReaderContext {
            app: Some(ReaderApp {
                id: Some(r"C:\Program Files\Kingsoft\WPS Office\wps.exe".into()),
                name: Some("WPS Writer".into()),
                pid: Some(43),
                window_title: Some("notes.wps - WPS Writer".into()),
            }),
            live: Some(LiveHandle {
                app_id: Some("wps.exe".into()),
                pid: 43,
                window: Some(driver::WindowId(8)),
                process_started_at: Some(901),
            }),
            ..ReaderContext::default()
        }
    }

    fn text(selection: Option<&str>, document: &str) -> DocumentText {
        DocumentText {
            mode: DocumentTextMode::Text,
            selection: selection.map(str::to_owned),
            selection_truncated: false,
            document: Some(document.to_owned()),
            document_truncated: false,
            // The screen-text read asks the driver for the document's end.
            document_from_end: true,
        }
    }

    fn no_pattern() -> DocumentText {
        DocumentText {
            mode: DocumentTextMode::NoPattern,
            selection: None,
            selection_truncated: false,
            document: None,
            document_truncated: false,
            document_from_end: false,
        }
    }

    fn text_without_range() -> DocumentText {
        DocumentText {
            mode: DocumentTextMode::Text,
            selection: None,
            selection_truncated: false,
            document: None,
            document_truncated: false,
            document_from_end: false,
        }
    }

    fn password() -> DocumentText {
        DocumentText {
            mode: DocumentTextMode::Password,
            selection: None,
            selection_truncated: false,
            document: None,
            document_truncated: false,
            document_from_end: false,
        }
    }

    fn wps_snapshot() -> WordContentSnapshot {
        WordContentSnapshot {
            full_name: r"C:\Users\example\notes.wps".into(),
            path_hint: r"C:\Users\example".into(),
            name: "notes.wps".into(),
            saved: Some(true),
            start: 0,
            end: 120,
            from: 0,
            text: "wps page body".into(),
            before: String::new(),
            before_story_start: true,
            story: 1,
            protected: false,
            read_only: true,
            anchor: None,
        }
    }

    fn reader(text: DocumentText) -> LiveTextReader {
        LiveTextReader::new(Arc::new(FakeDriver::new(Ok(Some(text)))))
    }

    fn reader_err(error: DriverError) -> LiveTextReader {
        LiveTextReader::new(Arc::new(FakeDriver::new(Err(error))))
    }

    struct FakeDriver {
        text: Mutex<DriverResult<Option<DocumentText>>>,
        request: Mutex<Option<DocumentTextRequest>>,
        window_alive: Mutex<DriverResult<bool>>,
        tree_calls: AtomicUsize,
    }

    impl FakeDriver {
        fn new(text: DriverResult<Option<DocumentText>>) -> Self {
            Self {
                text: Mutex::new(text),
                request: Mutex::new(None),
                window_alive: Mutex::new(Err(DriverError::unsupported(
                    "window_exists",
                    Platform::Windows,
                ))),
                tree_calls: AtomicUsize::new(0),
            }
        }

        fn with_window_alive(self, result: DriverResult<bool>) -> Self {
            *self.window_alive.lock().unwrap() = result;
            self
        }

        fn tree_calls(&self) -> usize {
            self.tree_calls.load(Ordering::SeqCst)
        }
    }

    impl OsDriver for FakeDriver {
        fn platform(&self) -> Platform {
            Platform::Windows
        }
        fn permissions(&self) -> Vec<PermissionStatus> {
            Vec::new()
        }
        fn request_permission(&self, _: Permission) -> DriverResult<()> {
            Ok(())
        }
        fn focused_app(&self) -> DriverResult<FocusedApp> {
            Err(DriverError::unsupported("focused_app", Platform::Windows))
        }
        fn selected_text(&self, _: Option<&FocusedApp>) -> DriverResult<Option<String>> {
            Ok(None)
        }
        fn browser_url(&self, _: &FocusedApp) -> DriverResult<Option<String>> {
            Ok(None)
        }
        fn cursor(&self) -> DriverResult<CursorPosition> {
            Ok(CursorPosition {
                display: DisplayId(1),
                x: 0.0,
                y: 0.0,
            })
        }
        fn screenshot(&self, _: &ScreenshotRequest) -> DriverResult<Screenshot> {
            Err(DriverError::unsupported("screenshot", Platform::Windows))
        }
        fn document_text(
            &self,
            request: &DocumentTextRequest,
        ) -> DriverResult<Option<DocumentText>> {
            *self.request.lock().unwrap() = Some(*request);
            self.text.lock().unwrap().clone()
        }
        fn window_exists(&self, _: driver::WindowId, _: u32) -> DriverResult<bool> {
            self.window_alive.lock().unwrap().clone()
        }
        fn ui_tree(&self, _: &UiTreeRequest) -> DriverResult<UiNode> {
            // Reading the body must never walk the window tree (#577).
            self.tree_calls.fetch_add(1, Ordering::SeqCst);
            Ok(UiNode::default())
        }
        fn perform(&self, _: &InputAction) -> DriverResult<()> {
            Ok(())
        }
        fn register_hotkey(&self, _: HotKey, _: HotKeyCallback) -> DriverResult<HotKeyId> {
            Ok(HotKeyId(1))
        }
        fn unregister_hotkey(&self, _: HotKeyId) -> DriverResult<()> {
            Ok(())
        }
        fn secret_get(&self, _: &str) -> DriverResult<Option<String>> {
            Ok(None)
        }
        fn secret_set(&self, _: &str, _: &str) -> DriverResult<()> {
            Ok(())
        }
        fn secret_delete(&self, _: &str) -> DriverResult<()> {
            Ok(())
        }
        fn capture_pause(&self) -> DriverResult<Option<driver::PauseReason>> {
            Ok(None)
        }
    }

    struct FakeWps {
        snapshot: Mutex<Option<WordContentSnapshot>>,
        calls: AtomicUsize,
    }

    impl FakeWps {
        fn new(snapshot: Option<WordContentSnapshot>) -> Arc<Self> {
            Arc::new(Self {
                snapshot: Mutex::new(snapshot),
                calls: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn reader(self: &Arc<Self>) -> Arc<WordContentReader> {
            Arc::new(WordContentReader::with_channel(
                WordChannel::WpsWriter,
                Arc::clone(self) as Arc<dyn WordContentBackend>,
            ))
        }
    }

    /// One content node, like the COM backend: a read continues at `from` and yields at most
    /// 1500 characters, so a longer page exercises the reader's cursor loop.
    const FAKE_WPS_NODE: usize = 1_500;

    impl WordContentBackend for FakeWps {
        fn read(
            &self,
            _: WordTarget,
            from: Option<u32>,
            _: Option<Instant>,
            _: &Cancel,
        ) -> Result<Option<WordContentSnapshot>, Issue> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let Some(mut snapshot) = self.snapshot.lock().unwrap().clone() else {
                return Ok(None);
            };
            let body = snapshot.text.clone();
            let units = body.encode_utf16().count() as u32;
            let end = snapshot.start.saturating_add(units);
            let from = from.unwrap_or(snapshot.start).clamp(snapshot.start, end);
            let lo = from as usize;
            let hi = (from as usize + FAKE_WPS_NODE).min(end as usize);
            snapshot.text = body[lo..hi].to_owned();
            snapshot.end = end;
            snapshot.from = from;
            Ok(Some(snapshot))
        }
    }
}
