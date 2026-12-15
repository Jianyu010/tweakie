//! The Probe's reader seam (issue #225).
//!
//! A capture consults the reader registry once, after the Recorder snapshot. The registry is
//! injected as [`protocols::api::ReaderRegistry`]; this module supplies the two things that
//! cannot live in L2: reading the focused app's reader-visible context through the OS driver,
//! and adapting one invocation to the L3 [`ToolRegistryPort`] shape the Hunter already uses.
//!
//! Readers are independent: one failure is an [`Issue`], never a failed capture, and an empty
//! registry costs no driver call. The Connector's admission, debounce and lease lifecycle stay
//! exactly as they were (#194); this seam only runs for a request it admitted.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime};

use common::tokens::text_tokens;
use common::{Cancel, one_line};
use contracts::{
    Budget, CaptureMethod, Confidence, Evidence, EvidenceContent, EvidenceHandle, Issue, IssueKind,
    ObserveRequest, Provenance, Redaction, RedactionStatus, SideEffect, TextBudget, Tier,
    ToolManifest, Trust,
};
use driver::OsDriver;
use protocols::api::{
    READER_BLOCK_SCHEMA, ReaderContext, ReaderRegistry, issue_kind_name, read_reader_context,
};

use crate::connector::HighCost;
use crate::ports::{ToolFailure, ToolOutcome, ToolRegistryPort};

/// What one capture's readers produced: Evidence to merge into the bundle and notes to merge
/// into the observation's issues. Evidence never replaces the Recorder snapshot; it is appended.
#[derive(Debug, Default, PartialEq)]
pub struct ReaderExtraction {
    pub evidence: Vec<Evidence>,
    pub issues: Vec<Issue>,
    /// Cost and actions readers spent on work that failed. Kept evidence carries its own cost.
    pub spent: Budget,
}

impl ReaderExtraction {
    fn issue(issue: Issue) -> Self {
        Self {
            issues: vec![issue],
            ..Self::default()
        }
    }
}

/// Read the focused app's reader-visible context and run every applicable reader once.
///
/// The request's privacy policy and the driver's default-deny allowlist gate the context; the
/// request's deadline and time budget bound both the context read and each reader. A cancelled
/// request starts nothing, and a request whose deadline passed adds one `OverBudget` note rather
/// than a late result. The function never fails: a failed reader contributes only its issue.
pub fn capture_readers(
    registry: &ReaderRegistry,
    driver: &dyn OsDriver,
    request: &ObserveRequest,
    cancel: &Cancel,
) -> ReaderExtraction {
    capture_readers_from(
        registry,
        driver,
        request,
        cancel,
        Instant::now(),
        HighCost::Allowed,
    )
}

/// The same seam with the capture's start time and the admission lease verdict. A paused lease
/// skips the high-cost video/audio readers; the budget is narrowed by everything the capture
/// already spent (the Recorder snapshot and context extraction), not just by the readers.
pub fn capture_readers_from(
    registry: &ReaderRegistry,
    driver: &dyn OsDriver,
    request: &ObserveRequest,
    cancel: &Cancel,
    started: Instant,
    high_cost: HighCost,
) -> ReaderExtraction {
    if registry.is_empty() {
        return ReaderExtraction::default();
    }
    if cancel.is_cancelled() {
        return ReaderExtraction::issue(Issue::new(
            IssueKind::Cancelled,
            "cancelled before the readers ran",
        ));
    }
    // Check the ceilings before the context read so an already-late capture touches no OS API.
    let budget = match budget_for(request, started, SystemTime::now()) {
        Ok(budget) => budget,
        // A late capture still has a note the model may need; it is not silent either.
        Err(issue) => {
            return ReaderExtraction {
                evidence: evidence_with_status(Vec::new(), std::slice::from_ref(&issue)),
                issues: vec![issue],
                spent: Budget::default(),
            };
        }
    };

    // The context read receives the same remaining budget and cancel token, so it stops before
    // its next driver call once the capture is late or cancelled.
    let (context, context_issues) =
        read_reader_context(driver, &request.privacy_policy, budget, cancel);
    let capture_cancelled = cancel.is_cancelled();
    let mut issues: Vec<Issue> = context_issues
        .into_iter()
        .map(|issue| optional_note(issue, capture_cancelled))
        .collect();
    if capture_cancelled {
        issues.push(Issue::new(
            IssueKind::Cancelled,
            "cancelled after the reader context was read",
        ));
        return ReaderExtraction {
            evidence: Vec::new(),
            issues,
            spent: Budget::default(),
        };
    }
    let budget = match budget_for(request, started, SystemTime::now()) {
        Ok(budget) => budget,
        Err(issue) => {
            issues.push(issue);
            return ReaderExtraction {
                evidence: evidence_with_status(Vec::new(), &issues),
                issues,
                spent: Budget::default(),
            };
        }
    };

    let allow_high_cost = matches!(high_cost, HighCost::Allowed);
    let captured = registry.capture(&context, budget, cancel, allow_high_cost, None);
    let capture_cancelled = cancel.is_cancelled();
    issues.extend(
        captured
            .issues
            .into_iter()
            .map(|issue| optional_note(issue, capture_cancelled)),
    );
    // The observation's bundle is model-visible too (spec §5a), so a capture that kept no item
    // carries the same status block the hunt rung adds: a miss is never silence on either path.
    // A cancelled capture is dropped instead: its observation is not published.
    let evidence = if capture_cancelled {
        captured.evidence
    } else {
        evidence_with_status(captured.evidence, &issues)
    };
    ReaderExtraction {
        evidence,
        issues,
        spent: captured.spent,
    }
}

/// Adds one item's cost to a spend total, saturating and leaving an unreported axis alone, as
/// `ReaderRegistry` does for failed readers: a cancelled rung dropped the item but the work that
/// produced it was still paid for.
fn include_spent(total: &mut Budget, spent: &Budget) {
    if let Some(cost) = spent.cost_micro_usd {
        total.cost_micro_usd = Some(total.cost_micro_usd.unwrap_or(0).saturating_add(cost));
    }
    if let Some(actions) = spent.actions {
        total.actions = Some(total.actions.unwrap_or(0).saturating_add(actions));
    }
}

/// A reader or context-read failure is optional work: it must not trip the daemon's "failed
/// capture" publish gate. The note keeps its explanation but is downgraded, like a skipped
/// adapter channel. An `Expired` locator or a reader's own `Cancelled` sub-operation is optional
/// too; only a cancellation of the capture itself keeps its kind, so the capture is not published.
fn optional_note(issue: Issue, capture_cancelled: bool) -> Issue {
    let optional = match issue.kind {
        IssueKind::Failed | IssueKind::Expired => true,
        IssueKind::Cancelled => !capture_cancelled,
        _ => false,
    };
    if optional {
        Issue::new(IssueKind::Downgraded, issue.message)
    } else {
        issue
    }
}

/// The budget left for the readers, measured from `started`. The request's own time budget and
/// its hard deadline are both ceilings; crossing either is `OverBudget`, never a late read.
fn budget_for(
    request: &ObserveRequest,
    started: Instant,
    now: SystemTime,
) -> Result<Budget, Issue> {
    // Each ceiling is measured from the clock it belongs to. The elapsed capture time narrows
    // the request budget only; `deadline - now` is already what is left, so subtracting the
    // elapsed time from it too would shortchange the readers whenever the snapshot ran long.
    let budget_left = match request.budget.time {
        Some(limit) => Some(limit.checked_sub(started.elapsed()).ok_or_else(|| {
            Issue::new(
                IssueKind::OverBudget,
                "the capture used its time budget before the readers ran",
            )
        })?),
        None => None,
    };
    let deadline_left = match request.deadline {
        Some(deadline) => Some(deadline.duration_since(now).map_err(|_| {
            Issue::new(
                IssueKind::OverBudget,
                "the observation deadline passed before the readers ran",
            )
        })?),
        None => None,
    };
    let left = match (budget_left, deadline_left) {
        (Some(budget), Some(deadline)) => Some(budget.min(deadline)),
        (budget, deadline) => budget.or(deadline),
    };
    if left.is_some_and(|left| left.is_zero()) {
        return Err(Issue::new(
            IssueKind::OverBudget,
            "no time left for the readers",
        ));
    }
    let mut budget = request.budget;
    budget.time = left;
    Ok(budget)
}

/// Split a reader evidence text into its metadata block (without the newline before the `---`
/// delimiter) and the content body. Returns `None` for legacy context text.
pub(crate) fn reader_block(text: &str) -> Option<(&str, &str)> {
    // The delimiter is a whole line of its own. Metadata values pass through `one_line`, which
    // keeps dashes, so an app-controlled URL or title ending in `---` must not split the block
    // early: the rest of the metadata would then be treated as the opaque body and skip a
    // subscriber's URL/selection filtering (or count as readable text for the floor).
    let boundary = text.find("\n---\n")?;
    let metadata = &text[..boundary];
    let schema = metadata.lines().next()?;
    if schema.strip_prefix("schema: ") != Some(READER_BLOCK_SCHEMA) {
        return None;
    }
    Some((metadata, &text[boundary + "\n---\n".len()..]))
}

/// The readable body a text item costs, in estimated tokens (spec §2.4.1②).
///
/// A reader block reports its own estimate as `content.tokens`; the metadata block is not body,
/// so an empty page cannot pass the floor on its own. A plain text item's body is all of its
/// text, estimated with the shared `common::tokens` basis. The reader report's own accounting is
/// reused rather than a second count being invented (spec §2.4.1③).
pub fn body_tokens(text: &str) -> u64 {
    match reader_block(text) {
        Some((metadata, body)) => metadata
            .lines()
            .find_map(|line| line.strip_prefix("content.tokens: "))
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or_else(|| text_tokens(body)),
        None => text_tokens(text.trim()),
    }
}

/// The `provenance.tool` of the status item a capture with no evidence at all keeps. It names no
/// reader, so `first_body`/`reader_part` never treat it as one.
const STATUS_TOOL: &str = "capture";
/// How many notes the status item carries; the panel shows them all, the model needs the reason.
const STATUS_NOTES: usize = 3;
/// One note in the status item, bounded like a reader block's issue line.
const STATUS_NOTE_CHARS: usize = 200;

static STATUS_HANDLE: AtomicU64 = AtomicU64::new(0);

/// The model-visible answer to a capture that kept no evidence, added by both the observation
/// seam and the hunt rung: one compact reader block with the same notes the panel shows, so the
/// model can say whether the app had nothing to read or the read failed. The block's body is
/// zero-length (`content.included_chars: 0`), so the fallback floor, the image reason and the
/// hunt's stop rules still see nothing read; only the metadata and issue lines reach the model.
/// Adds the status block to a capture that kept no evidence. A cancelled capture is not
/// decorated: its observation is not published, so its notes need no model-visible copy.
fn evidence_with_status(mut evidence: Vec<Evidence>, issues: &[Issue]) -> Vec<Evidence> {
    if evidence.is_empty()
        && let Some(status) = status_item(issues)
    {
        evidence.push(status);
    }
    evidence
}

fn status_item(notes: &[Issue]) -> Option<Evidence> {
    let mut unique: Vec<&Issue> = Vec::new();
    for note in notes {
        if !unique.iter().any(|kept| kept.message == note.message) {
            unique.push(note);
        }
    }
    if unique.is_empty() {
        return None;
    }
    // The documented fixed fields are all present with neutral defaults, so a consumer that
    // parses the block by contract sees its usual shape; only the body is empty.
    let mut text = format!(
        "schema: {READER_BLOCK_SCHEMA}\n\
         kind: {STATUS_TOOL}\n\
         source.saved: unknown\n\
         source.dirty_source: none\n\
         locator.type: none\n\
         locator.value: \n\
         locator.confidence: low\n\
         position: unknown\n\
         attention: unknown\n\
         content.freshness: unknown\n\
         content.origin: none\n\
         content.position_alignment: unknown\n\
         content.chars: 0\n\
         content.included_chars: 0\n\
         content.truncated: false\n"
    );
    for (index, note) in unique.iter().take(STATUS_NOTES).enumerate() {
        let _ = writeln!(
            text,
            "issue.{index}.{}: {}",
            issue_kind_name(note.kind),
            one_line(&note.message, STATUS_NOTE_CHARS)
        );
    }
    if unique.len() > STATUS_NOTES {
        let _ = writeln!(text, "issues.more: {}", unique.len() - STATUS_NOTES);
    }
    text.push_str("---\n");
    Some(Evidence {
        handle: EvidenceHandle(format!(
            "reader-status-{}",
            STATUS_HANDLE.fetch_add(1, Ordering::Relaxed)
        )),
        tier: Tier::Text,
        content: EvidenceContent::Text(text),
        provenance: Provenance {
            tool: STATUS_TOOL.into(),
            source: None,
            at: SystemTime::now(),
            method: CaptureMethod::Adapter,
            confidence: Confidence::Low,
        },
        trust: Trust::Untrusted,
        redaction: Redaction {
            status: RedactionStatus::None,
        },
        cost: Budget::default(),
        estimate_tokens: None,
    })
}

/// The one hunt rung that runs every reader (spec §2.4.1①).
///
/// Every reader declares `Tier::Text`, and the ladder takes only the first tool on a rung, so
/// one manifest per reader would schedule only one of them. This rung names every reader
/// instead: one manifest, and its invocation runs them all through `ReaderRegistry::capture`.
pub const READERS_TOOL: &str = "readers";

/// One reader registry bound to one capture's context, in the `ToolRegistryPort` shape.
///
/// The Hunter's tools are asked by manifest name with a JSON argument object; this rung takes no
/// arguments, so `args` is accepted and ignored. Build a port from an `Arc` registry and a
/// finished context, then hand it to [`crate::api::Ports`] like any other L2 tool set.
pub struct ReaderToolPort {
    registry: Arc<ReaderRegistry>,
    context: ReaderContext,
    allow_high_cost: bool,
    body: Option<TextBudget>,
    /// A read that already ran before the panel appeared (spec §3.0). The rung serves it as-is
    /// instead of reading again: at submit the panel is frontmost, and a second read would be
    /// refused by the foreground gate. `None` means the rung reads now (the ladder fallback).
    preloaded: Option<Vec<Evidence>>,
    /// The notes the pre-read collected (a failed identity read, a reader's failure). They are
    /// reported with the rung's outcome whichever path it takes, so a walk of the ladder does
    /// not turn a known failure into silence.
    preloaded_issues: Vec<Issue>,
}

impl ReaderToolPort {
    /// The high-cost readers stay off until [`Self::with_limits`] passes the capture's admission
    /// verdict: a port built without one must not run the video and audio readers, matching the
    /// default-deny lease the capture path uses.
    pub fn new(registry: Arc<ReaderRegistry>, context: ReaderContext) -> Self {
        Self {
            registry,
            context,
            allow_high_cost: false,
            body: None,
            preloaded: None,
            preloaded_issues: Vec::new(),
        }
    }

    /// The capture's admission verdict and requested body length, when the caller has them. The
    /// rung applies both to every reader it runs.
    pub fn with_limits(mut self, allow_high_cost: bool, body: Option<TextBudget>) -> Self {
        self.allow_high_cost = allow_high_cost;
        self.body = body;
        self
    }

    /// Serve a read that already ran instead of running the readers again (spec §3.0). `evidence`
    /// is passed only when that read produced a body; an empty pre-read passes `None` so the rung
    /// still walks the ladder and the URL/file readers can be tried. `issues` is reported either
    /// way.
    pub fn with_preloaded(mut self, evidence: Option<Vec<Evidence>>, issues: Vec<Issue>) -> Self {
        self.preloaded = evidence;
        self.preloaded_issues = issues;
        self
    }
}

impl ToolRegistryPort for ReaderToolPort {
    fn catalog(&self) -> Vec<ToolManifest> {
        if self.registry.is_empty() {
            return Vec::new();
        }
        vec![ToolManifest {
            name: READERS_TOOL.into(),
            description: "the text the focused app shows, read by every reader that applies \
                          (web, document, PDF, video, audio, accessibility)"
                .into(),
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
            tier: Tier::Text,
            side_effect: SideEffect::ReadsUserState,
        }]
    }

    fn invoke(
        &self,
        tool: &str,
        _args: &serde_json::Value,
        budget: Budget,
        cancel: &Cancel,
    ) -> Result<ToolOutcome, ToolFailure> {
        if tool != READERS_TOOL {
            return Err(Issue::unsupported("probe.readers.invoke").into());
        }
        // The ask's read already ran while the user was typing (spec §3.0): the rung reuses it
        // instead of reading a second time, which the foreground gate would refuse once the
        // panel is frontmost. It costs nothing new, so nothing is charged.
        // The pre-read's notes are reported whichever path this invocation takes, downgraded like
        // any optional reader note: a failed identity read must not fail the rung.
        let cancelled = cancel.is_cancelled();
        let mut notes: Vec<Issue> = self
            .preloaded_issues
            .iter()
            .cloned()
            .map(|issue| optional_note(issue, cancelled))
            .collect();
        if let Some(preloaded) = &self.preloaded {
            return Ok(ToolOutcome {
                evidence: preloaded.clone(),
                issues: notes,
                spent: Budget::default(),
            });
        }
        let captured = self.registry.capture(
            &self.context,
            budget,
            cancel,
            self.allow_high_cost,
            self.body,
        );
        // A cancelled hunt stops mid-rung: partial evidence is dropped and the step fails with
        // `Cancelled`, so a cancelled capture is never presented as an answered step (the same
        // rule as `capture_readers_from`). What the readers spent before the cancellation still
        // counts against the hunt, including the cost of the evidence being dropped here.
        let capture_cancelled = cancel.is_cancelled();
        if capture_cancelled {
            let mut spent = captured.spent;
            for item in &captured.evidence {
                include_spent(&mut spent, &item.cost);
            }
            return Err(ToolFailure::spent(
                Issue::new(
                    IssueKind::Cancelled,
                    "cancelled while the readers were running",
                ),
                spent,
            ));
        }
        // A reader that failed is one item's absence, not a failed step: its issue is reported as
        // a downgraded note, as it is when the readers run outside a hunt.
        // A pre-read that found nothing still has notes worth keeping; the ladder's own notes
        // follow them.
        notes.extend(
            captured
                .issues
                .into_iter()
                .map(|issue| optional_note(issue, capture_cancelled)),
        );
        let mut evidence = captured.evidence;
        // A capture that kept no item is not silence: the panel already shows the notes, and
        // without a model-visible item the model cannot tell an empty document from a failed
        // read. The status block has a zero-length body, so the stored evidence is unchanged
        // for every body measurement above.
        if evidence.is_empty()
            && let Some(status) = status_item(&notes)
        {
            evidence.push(status);
        }
        Ok(ToolOutcome {
            evidence,
            issues: notes,
            // What failed readers spent still counts against the hunt, as a failed step's own
            // spend does (`ToolFailure::spent`).
            spent: captured.spent,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use contracts::{EvidenceContent, IssueKind, PrivacyPolicy, SideEffect, Tier};
    use driver::{
        CursorPosition, DisplayId, DriverError, FocusedApp, HotKey, HotKeyCallback, HotKeyId,
        InputAction, Permission, PermissionStatus, Platform, Screenshot, ScreenshotRequest, UiNode,
        UiTreeRequest,
    };
    use protocols::api::{Reader, ReaderFailure, ReaderKind, ReaderLocator, ReaderReport};

    use super::*;

    struct FakeReader {
        name: &'static str,
        behavior: Behavior,
        calls: Arc<AtomicUsize>,
    }

    enum Behavior {
        Ok,
        Fail,
        Expire,
        Sleep(Duration),
    }

    impl FakeReader {
        fn new(name: &'static str, behavior: Behavior) -> Self {
            Self {
                name,
                behavior,
                calls: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl Reader for FakeReader {
        fn manifest(&self) -> ToolManifest {
            ToolManifest {
                name: self.name.into(),
                description: "fake reader".into(),
                input_schema: serde_json::json!({}),
                tier: Tier::Text,
                side_effect: SideEffect::ReadsUserState,
            }
        }

        fn kind(&self) -> ReaderKind {
            ReaderKind::Pdf
        }

        fn applies(&self, _: &ReaderContext) -> bool {
            true
        }

        fn read(
            &self,
            _: &ReaderContext,
            _: Budget,
            _: &Cancel,
        ) -> Result<ReaderReport, ReaderFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.behavior {
                Behavior::Ok => Ok(ReaderReport::new(
                    ReaderKind::Pdf,
                    ReaderLocator::file("C:\\docs\\paper.pdf"),
                )
                .content_window("page 1", 1024)),
                Behavior::Fail => Err(Issue::new(IssueKind::Failed, "fake reader failed").into()),
                Behavior::Expire => {
                    Err(Issue::new(IssueKind::Expired, "fake locator is stale").into())
                }
                Behavior::Sleep(duration) => {
                    std::thread::sleep(duration);
                    Ok(ReaderReport::new(
                        ReaderKind::Pdf,
                        ReaderLocator::file("C:\\docs\\paper.pdf"),
                    )
                    .content_window("late", 1024))
                }
            }
        }
    }

    struct FakeDriver {
        focused_calls: AtomicUsize,
        app: driver::Result<FocusedApp>,
    }

    impl Default for FakeDriver {
        fn default() -> Self {
            Self {
                focused_calls: AtomicUsize::new(0),
                app: Ok(FocusedApp {
                    name: Some("Reader".into()),
                    id: Some("reader.exe".into()),
                    pid: Some(7),
                    window_title: Some("paper.pdf".into()),
                    document_path: Some("C:\\docs\\paper.pdf".into()),
                    display: Some(DisplayId(1)),
                    window: None,
                }),
            }
        }
    }

    impl OsDriver for FakeDriver {
        fn platform(&self) -> Platform {
            Platform::Windows
        }
        fn permissions(&self) -> Vec<PermissionStatus> {
            vec![]
        }
        fn request_permission(&self, _: Permission) -> driver::Result<()> {
            Ok(())
        }
        fn focused_app(&self) -> driver::Result<FocusedApp> {
            self.focused_calls.fetch_add(1, Ordering::SeqCst);
            self.app.clone()
        }
        fn selected_text(&self, _: Option<&FocusedApp>) -> driver::Result<Option<String>> {
            Ok(None)
        }
        fn browser_url(&self, _: &FocusedApp) -> driver::Result<Option<String>> {
            Ok(None)
        }
        fn cursor(&self) -> driver::Result<CursorPosition> {
            Ok(CursorPosition {
                display: DisplayId(1),
                x: 0.0,
                y: 0.0,
            })
        }
        fn screenshot(&self, _: &ScreenshotRequest) -> driver::Result<Screenshot> {
            Err(DriverError::unsupported("screenshot", Platform::Windows))
        }
        fn ui_tree(&self, _: &UiTreeRequest) -> driver::Result<UiNode> {
            Err(DriverError::unsupported("ui_tree", Platform::Windows))
        }
        fn perform(&self, _: &InputAction) -> driver::Result<()> {
            Ok(())
        }
        fn register_hotkey(&self, _: HotKey, _: HotKeyCallback) -> driver::Result<HotKeyId> {
            Ok(HotKeyId(1))
        }
        fn unregister_hotkey(&self, _: HotKeyId) -> driver::Result<()> {
            Ok(())
        }
        fn secret_get(&self, _: &str) -> driver::Result<Option<String>> {
            Ok(None)
        }
        fn secret_set(&self, _: &str, _: &str) -> driver::Result<()> {
            Ok(())
        }
        fn secret_delete(&self, _: &str) -> driver::Result<()> {
            Ok(())
        }
        fn is_excluded(&self, _: &FocusedApp) -> bool {
            false
        }
        fn capture_pause(&self) -> driver::Result<Option<driver::PauseReason>> {
            Ok(None)
        }
    }

    fn request() -> ObserveRequest {
        ObserveRequest {
            request_id: "r1".into(),
            session_id: "s1".into(),
            trigger: contracts::ProbeTrigger::Hotkey,
            occurred_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
            deadline: None,
            budget: Budget::default(),
            privacy_policy: PrivacyPolicy::default(),
            video_enabled: false,
            video_duration_secs: 0,
            screenshot_duration_mins: 10,
        }
    }

    fn registry(reader: Arc<FakeReader>) -> ReaderRegistry {
        ReaderRegistry::new(vec![reader])
    }

    #[test]
    fn an_empty_registry_cost_nothing() {
        let driver = FakeDriver::default();
        let out = capture_readers(
            &ReaderRegistry::default(),
            &driver,
            &request(),
            &Cancel::default(),
        );
        assert!(out.evidence.is_empty());
        assert!(out.issues.is_empty());
        assert_eq!(driver.focused_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn an_admitted_capture_appends_reader_evidence_and_reads_context_once() {
        let reader = Arc::new(FakeReader::new("pdf_reader", Behavior::Ok));
        let driver = FakeDriver::default();
        let out = capture_readers(
            &registry(reader.clone()),
            &driver,
            &request(),
            &Cancel::default(),
        );
        assert_eq!(out.evidence.len(), 1);
        assert_eq!(out.evidence[0].tier, Tier::Text);
        assert!(matches!(out.evidence[0].content, EvidenceContent::Text(_)));
        assert!(out.issues.is_empty(), "{:?}", out.issues);
        assert_eq!(reader.calls.load(Ordering::SeqCst), 1);
        assert_eq!(driver.focused_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_pre_cancelled_capture_does_not_touch_the_driver() {
        let reader = Arc::new(FakeReader::new("pdf_reader", Behavior::Ok));
        let driver = FakeDriver::default();
        let cancel = Cancel::default();
        cancel.cancel();
        let out = capture_readers(&registry(reader.clone()), &driver, &request(), &cancel);
        assert!(out.evidence.is_empty());
        assert_eq!(out.issues[0].kind, IssueKind::Cancelled);
        assert_eq!(reader.calls.load(Ordering::SeqCst), 0);
        assert_eq!(driver.focused_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_passed_deadline_starts_no_reader() {
        let reader = Arc::new(FakeReader::new("pdf_reader", Behavior::Ok));
        let driver = FakeDriver::default();
        let mut request = request();
        request.deadline = Some(SystemTime::UNIX_EPOCH);
        let out = capture_readers(
            &registry(reader.clone()),
            &driver,
            &request,
            &Cancel::default(),
        );
        // No reader ran, so the capture keeps only the status block naming the over-budget note.
        assert_eq!(out.evidence.len(), 1);
        assert!(crate::api::first_body(&out.evidence).is_none());
        assert_eq!(out.issues[0].kind, IssueKind::OverBudget);
        assert_eq!(reader.calls.load(Ordering::SeqCst), 0);
        assert_eq!(driver.focused_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_slow_reader_is_dropped_at_the_time_budget() {
        let reader = Arc::new(FakeReader::new(
            "pdf_reader",
            Behavior::Sleep(Duration::from_millis(25)),
        ));
        let driver = FakeDriver::default();
        let mut request = request();
        request.budget.time = Some(Duration::from_millis(5));
        let out = capture_readers(&registry(reader), &driver, &request, &Cancel::default());
        // No reader body survives, so the capture keeps only its status block.
        assert_eq!(out.evidence.len(), 1);
        assert!(crate::api::first_body(&out.evidence).is_none());
        // The same 5 ms bounds the context read and the reader, so the note is `OverBudget`
        // whether the budget ran out before the reader or while it slept; the call count would be
        // timing-dependent and is covered deterministically by the registry's own late-reader
        // test.
        assert!(
            out.issues
                .iter()
                .any(|issue| issue.kind == IssueKind::OverBudget),
            "{:?}",
            out.issues
        );
    }

    #[test]
    fn a_failed_reader_only_adds_an_issue_and_a_status_item() {
        let reader = Arc::new(FakeReader::new("pdf_reader", Behavior::Fail));
        let driver = FakeDriver::default();
        let out = capture_readers(&registry(reader), &driver, &request(), &Cancel::default());
        // The observation bundle is model-visible, so the failure is not silence: the one kept
        // item is the zero-body status block naming the note.
        assert_eq!(out.evidence.len(), 1);
        let EvidenceContent::Text(text) = &out.evidence[0].content else {
            panic!("a text status block: {:?}", out.evidence[0].content);
        };
        assert!(text.contains("kind: capture"), "{text}");
        assert!(
            text.contains("issue.0.downgraded: fake reader failed"),
            "{text}"
        );
        assert!(crate::api::first_body(&out.evidence).is_none());
        assert_eq!(out.issues.len(), 1);
        assert_eq!(
            out.issues[0].kind,
            IssueKind::Downgraded,
            "an optional reader failure must not suppress publishing"
        );
    }

    #[test]
    fn an_expired_reader_note_still_lets_the_capture_publish() {
        // A stale locator is optional work: it must not trip the daemon's publish gate.
        let reader = Arc::new(FakeReader::new("pdf_reader", Behavior::Expire));
        let driver = FakeDriver::default();
        let out = capture_readers(&registry(reader), &driver, &request(), &Cancel::default());
        assert_eq!(out.evidence.len(), 1);
        assert!(crate::api::first_body(&out.evidence).is_none());
        assert_eq!(out.issues.len(), 1);
        assert_eq!(out.issues[0].kind, IssueKind::Downgraded);
    }

    #[test]
    fn optional_notes_keep_only_the_captures_own_cancellation() {
        for kind in [IssueKind::Failed, IssueKind::Expired, IssueKind::Cancelled] {
            assert_eq!(
                optional_note(Issue::new(kind, "optional work"), false).kind,
                IssueKind::Downgraded,
                "{kind:?} from an optional read must not stop publishing"
            );
        }
        assert_eq!(
            optional_note(Issue::new(IssueKind::Cancelled, "capture cancelled"), true).kind,
            IssueKind::Cancelled,
            "a cancelled capture must stay unpublishable"
        );
    }

    #[test]
    fn a_future_deadline_is_not_shortened_by_the_elapsed_capture_time() {
        // The snapshot already spent 100 ms; the deadline is still 200 ms away. Measuring the
        // remaining time from the deadline and then subtracting the elapsed time again would
        // leave only 100 ms.
        let started = Instant::now() - Duration::from_millis(100);
        let now = SystemTime::now();
        let mut request = request();
        request.deadline = Some(now + Duration::from_millis(200));
        let budget = budget_for(&request, started, now).expect("the deadline is still ahead");
        assert_eq!(budget.time, Some(Duration::from_millis(200)));
    }

    #[test]
    fn the_port_offers_one_composite_rung_for_every_reader() {
        // Six readers all declare `Tier::Text` and the ladder takes one tool per rung, so the
        // port must offer a single rung, not one per reader.
        let reader = Arc::new(FakeReader::new("pdf_reader", Behavior::Ok));
        let port = ReaderToolPort::new(Arc::new(registry(reader)), ReaderContext::default());
        let catalog = port.catalog();
        assert_eq!(catalog.len(), 1, "{catalog:?}");
        assert_eq!(catalog[0].name, READERS_TOOL);
        assert_eq!(catalog[0].tier, Tier::Text);
        assert_eq!(catalog[0].side_effect, SideEffect::ReadsUserState);

        let empty = ReaderToolPort::new(
            Arc::new(ReaderRegistry::default()),
            ReaderContext::default(),
        );
        assert!(empty.catalog().is_empty(), "no readers means no rung");
    }

    #[test]
    fn a_preloaded_read_is_served_without_reading_again() {
        let reader = Arc::new(FakeReader::new("pdf_reader", Behavior::Ok));
        let first =
            ReaderToolPort::new(Arc::new(registry(reader.clone())), ReaderContext::default());
        let capture = first
            .invoke(
                READERS_TOOL,
                &serde_json::json!({}),
                Budget::default(),
                &Cancel::default(),
            )
            .unwrap();
        assert_eq!(reader.calls.load(Ordering::SeqCst), 1);

        let port =
            ReaderToolPort::new(Arc::new(registry(reader.clone())), ReaderContext::default())
                .with_preloaded(Some(capture.evidence.clone()), Vec::new());
        let outcome = port
            .invoke(
                READERS_TOOL,
                &serde_json::json!({}),
                Budget::default(),
                &Cancel::default(),
            )
            .unwrap();
        assert_eq!(
            reader.calls.load(Ordering::SeqCst),
            1,
            "the ask's read runs once; submit reuses it instead of reading a second time"
        );
        assert_eq!(outcome.evidence, capture.evidence);
        assert_eq!(outcome.spent, Budget::default());
        assert!(outcome.issues.is_empty());
    }

    #[test]
    fn a_preloaded_read_with_no_body_reports_its_notes_with_the_ladder() {
        let reader = Arc::new(FakeReader::new("pdf_reader", Behavior::Ok));
        let note = Issue::new(IssueKind::Failed, "the identity read failed");
        let port =
            ReaderToolPort::new(Arc::new(registry(reader.clone())), ReaderContext::default())
                .with_preloaded(None, vec![note.clone()]);
        let outcome = port
            .invoke(
                READERS_TOOL,
                &serde_json::json!({}),
                Budget::default(),
                &Cancel::default(),
            )
            .unwrap();
        assert_eq!(
            reader.calls.load(Ordering::SeqCst),
            1,
            "an empty pre-read leaves the ladder its chance"
        );
        assert!(
            outcome
                .issues
                .iter()
                .any(|issue| issue.message == note.message),
            "the pre-read's note survives the ladder walk: {:?}",
            outcome.issues
        );
    }

    #[test]
    fn a_capture_with_no_evidence_keeps_one_model_visible_status_item() {
        // The panel already shows the note; without this item the model sees an empty capture
        // and cannot tell an empty document from a failed read (issue #581).
        let reader = Arc::new(FakeReader::new("pdf_reader", Behavior::Fail));
        let port = ReaderToolPort::new(Arc::new(registry(reader)), ReaderContext::default());
        let outcome = port
            .invoke(
                READERS_TOOL,
                &serde_json::json!({}),
                Budget::default(),
                &Cancel::default(),
            )
            .unwrap();
        assert_eq!(outcome.evidence.len(), 1, "{:?}", outcome.issues);
        let EvidenceContent::Text(text) = &outcome.evidence[0].content else {
            panic!("the status item is text");
        };
        assert!(
            text.starts_with(&format!("schema: {READER_BLOCK_SCHEMA}")),
            "{text}"
        );
        assert!(text.contains("kind: capture"), "{text}");
        assert!(
            text.contains("issue.0.downgraded: fake reader failed"),
            "the model reads the same note as the panel: {text}"
        );
        assert!(
            text.contains("content.included_chars: 0"),
            "the block declares no body: {text}"
        );
        assert_eq!(body_tokens(text), 0, "it never counts as a body: {text}");
        assert!(
            crate::api::first_body(&outcome.evidence).is_none(),
            "it never becomes the payload's reader part"
        );
    }

    #[test]
    fn the_status_item_caps_and_dedupes_its_notes() {
        let note = |kind, message: &str| Issue::new(kind, message);
        let notes = vec![
            note(IssueKind::Downgraded, "empty (unreadable): first"),
            note(IssueKind::Downgraded, "empty (unreadable): first"),
            note(IssueKind::Failed, "second"),
            note(IssueKind::OverBudget, "third"),
            note(IssueKind::Cancelled, "fourth"),
        ];
        let item = status_item(&notes).expect("a status item");
        let EvidenceContent::Text(text) = &item.content else {
            panic!("text");
        };
        assert_eq!(text.matches("issue.").count(), 3, "three notes: {text}");
        assert!(
            text.contains("issues.more: 1"),
            "the rest is counted: {text}"
        );
        assert_eq!(
            text.matches("empty (unreadable): first").count(),
            1,
            "a repeated note is kept once: {text}"
        );
    }

    #[test]
    fn one_invocation_runs_every_reader_and_keeps_every_item() {
        let first = Arc::new(FakeReader::new("pdf_reader", Behavior::Ok));
        let second = Arc::new(FakeReader::new("webpage_reader", Behavior::Ok));
        let failing = Arc::new(FakeReader::new("broken_reader", Behavior::Fail));
        let port = ReaderToolPort::new(
            Arc::new(ReaderRegistry::new(vec![
                first.clone(),
                second.clone(),
                failing,
            ])),
            ReaderContext::default(),
        );
        let outcome = port
            .invoke(
                READERS_TOOL,
                &serde_json::json!({}),
                Budget::default(),
                &Cancel::default(),
            )
            .unwrap();
        assert_eq!(first.calls.load(Ordering::SeqCst), 1);
        assert_eq!(second.calls.load(Ordering::SeqCst), 1);
        assert!(!outcome.evidence.is_empty());
        assert!(outcome.evidence.iter().all(|item| item.tier == Tier::Text));
        // The failed reader is a note, not a failed rung: a `Failed` issue from one optional
        // reader must not reach the hunt with that kind, as it does not outside one (F6).
        assert!(!outcome.issues.is_empty());
        assert!(
            outcome
                .issues
                .iter()
                .all(|issue| issue.kind == IssueKind::Downgraded),
            "{:?}",
            outcome.issues
        );

        // A cancelled hunt fails the step and drops the partial evidence, so it is not presented
        // as answered (F11).
        let cancel = Cancel::default();
        cancel.cancel();
        let cancelled = port
            .invoke(
                READERS_TOOL,
                &serde_json::json!({}),
                Budget::default(),
                &cancel,
            )
            .unwrap_err();
        assert_eq!(cancelled.issue.kind, IssueKind::Cancelled);

        let unknown = port
            .invoke(
                "missing",
                &serde_json::json!({}),
                Budget::default(),
                &Cancel::default(),
            )
            .unwrap_err();
        assert_eq!(unknown.issue.kind, IssueKind::Unsupported);
    }

    #[test]
    fn the_reader_evidence_never_needs_a_screenshot() {
        // The fake driver's screenshot returns Unsupported; a successful capture proves the
        // reader path never asks for a second screen.
        let reader = Arc::new(FakeReader::new("pdf_reader", Behavior::Ok));
        let driver = FakeDriver::default();
        let out = capture_readers(&registry(reader), &driver, &request(), &Cancel::default());
        assert_eq!(out.evidence.len(), 1);
    }

    #[test]
    fn a_cancelled_capture_drops_the_readers_result() {
        let reader = Arc::new(FakeReader::new(
            "pdf_reader",
            Behavior::Sleep(Duration::from_millis(20)),
        ));
        let driver = FakeDriver::default();
        let cancel = Cancel::default();
        let trip = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            trip.cancel();
        });
        let out = capture_readers(&registry(reader), &driver, &request(), &cancel);
        assert!(out.evidence.is_empty());
        assert!(
            out.issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Cancelled),
            "{:?}",
            out.issues
        );
    }
}
