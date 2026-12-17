//! The reader registry and the Probe-facing invocation seam (issue #225).
//!
//! A reader declares the same [`ToolManifest`] the Hunter plans with, and `invoke` has the same
//! shape as `probe::ToolRegistryPort::invoke` (`tool`, `budget`, `cancel` → one [`Evidence`] or
//! a failure carrying an [`Issue`]). The probe crate adapts this to its port; this crate cannot
//! depend on the L3 trait without breaking the downward-only layer graph.
//!
//! Readers return a [`ReaderReport`], not `Evidence`: the registry mints the drill-down handle
//! and records the wall-clock cost, so every reader uses one envelope and cannot forget the
//! trust/provenance decisions from #224. A reader failure is a note, never a failed capture.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use common::Cancel;
use contracts::{
    Budget, Evidence, EvidenceContent, EvidenceHandle, Issue, IssueKind, ReaderPart, SideEffect,
    TextBudget, Tier, ToolManifest,
};

use crate::readers::capabilities::{ContentCapability, ManifestPlatform, capability_manifest};
use crate::readers::context::ReaderContext;
use crate::readers::report::{ReaderKind, ReaderReport};

/// A failed reader call: the issue to record and what it spent before failing. The shape mirrors
/// `probe::ToolFailure`; a failed read still costs what it cost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderFailure {
    pub issue: Issue,
    pub spent: Budget,
}

/// Characters in an evidence item's content window below the reader block's `---`.
///
/// The separator is a whole line. A metadata value such as `position.title: Notes ---` must not
/// be mistaken for it: metadata lines are `field: value` one-liners, so only a bare `---` line
/// opens the content window.
fn body_chars(evidence: &Evidence) -> usize {
    match &evidence.content {
        EvidenceContent::Text(text) => {
            let mut lines = text.lines().skip_while(|line| line.trim_end() != "---");
            lines.next();
            let mut chars = 0;
            let mut any = false;
            for line in lines {
                any |= !line.trim().is_empty();
                chars += line.chars().count() + 1;
            }
            if any { chars } else { 0 }
        }
        _ => 0,
    }
}

/// The body a non-live specific reader must produce before the HTTP/file fallbacks are skipped
/// (#418): a locator-only or short body (a login wall, a JS-only page) is not a substitute for
/// the visible text. Live document text has no threshold: any non-empty body suppresses the
/// fallbacks, because it is the screen the user is actually looking at (#577).
const FALLBACK_BODY_CHARS: usize = 200;

/// The order readers run in. Live document text is the primary read; saved-file and HTTP
/// readers are fallbacks, and media stay last. Readers of the same rank keep their registration
/// order.
const fn rank(kind: ReaderKind) -> u8 {
    match kind {
        ReaderKind::ScreenText => 0,
        ReaderKind::Pdf | ReaderKind::Document => 1,
        ReaderKind::WebPage => 2,
        ReaderKind::Video => 3,
        ReaderKind::Audio => 4,
    }
}

/// Split the remaining time into the specific pass and the fallback's reserve (#418): 70% for
/// the specific readers, at least 30% kept so a slow one cannot starve the fallback.
fn split_time(limit: Duration) -> (Duration, Duration) {
    let specific = Duration::from_nanos(
        u64::try_from(limit.as_nanos().saturating_mul(7) / 10).unwrap_or(u64::MAX),
    );
    (specific, limit.saturating_sub(specific))
}

impl ReaderFailure {
    pub fn new(issue: Issue) -> Self {
        Self {
            issue,
            spent: Budget::default(),
        }
    }

    pub fn spent(issue: Issue, spent: Budget) -> Self {
        Self { issue, spent }
    }
}

impl From<Issue> for ReaderFailure {
    fn from(issue: Issue) -> Self {
        Self::new(issue)
    }
}

/// Add what one failed reader spent to the capture's running total. An unreported axis adds
/// nothing; a total that would overflow its type saturates rather than wraps.
fn add_spent(total: &mut Budget, spent: &Budget) {
    if let Some(cost) = spent.cost_micro_usd {
        total.cost_micro_usd = Some(total.cost_micro_usd.unwrap_or(0).saturating_add(cost));
    }
    if let Some(actions) = spent.actions {
        total.actions = Some(total.actions.unwrap_or(0).saturating_add(actions));
    }
}

/// Whether a capped axis of the budget is used up. An axis without a cap (`None`) never is: it
/// means unlimited, not zero.
fn exhausted(left: &Budget) -> bool {
    left.cost_micro_usd == Some(0) || left.actions == Some(0)
}

/// Take what one reader spent out of the capture's remaining budget, so the readers that follow
/// see the true remainder instead of the whole cap each. A spent amount the caller did not
/// report, or one larger than the remainder, leaves the axis at zero rather than overdrawing it.
/// An axis with no cap stays uncapped: `None` means unlimited, and subtracting from it would turn
/// the first reported spend into a zero budget for every later reader.
fn take_left(left: &mut Budget, spent: &Budget) {
    if let (Some(cap), Some(cost)) = (left.cost_micro_usd, spent.cost_micro_usd) {
        left.cost_micro_usd = Some(cap.saturating_sub(cost));
    }
    if let (Some(cap), Some(actions)) = (left.actions, spent.actions) {
        left.actions = Some(cap.saturating_sub(actions));
    }
}

/// Call reader-supplied code behind a panic boundary. A reader is third-party code, so a panic
/// in any of its trait calls is one `Failed` note naming the reader, never a failed capture; the
/// daemon's outer catch stays as the last resort for the daemon's own code.
fn guarded<T>(tool: &str, call: impl FnOnce() -> T) -> Result<T, Issue> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(call)).map_err(|_| {
        Issue::new(
            IssueKind::Failed,
            format!("{tool} panicked; its result was dropped"),
        )
    })
}

/// One read-only reader. `manifest` is what the Hunter/Probe sees; `kind` joins it to the
/// capability manifest; `applies` tells the registry whether this context is worth invoking.
pub trait Reader: Send + Sync {
    fn manifest(&self) -> ToolManifest;
    fn kind(&self) -> ReaderKind;

    /// Whether this reader can serve `context`. The default requires some source; a reader that
    /// can handle a bare selection or another source may override it.
    fn applies(&self, context: &ReaderContext) -> bool {
        context.has_source()
    }

    /// Whether this is a fallback for when live document text is unavailable. `capture` runs
    /// fallback readers unless live text produced any non-empty body, or another specific reader
    /// produced at least [`FALLBACK_BODY_CHARS`] characters (#577; #418's document/HTTP target
    /// and #240's "any content" rule are superseded). An explicit `invoke` still runs it, because
    /// the caller named it directly.
    fn fallback(&self) -> bool {
        false
    }

    /// Read the source. The registry bounds the call by `budget` and checks `cancel` before and
    /// after; a wedged reader still has to return (the Probe's own deadline drops a late result).
    fn read(
        &self,
        context: &ReaderContext,
        budget: Budget,
        cancel: &Cancel,
    ) -> Result<ReaderReport, ReaderFailure>;
}

/// A catalog entry: the manifest a consumer plans with and the content kind it belongs to.
#[derive(Debug, Clone, PartialEq)]
pub struct ReaderCatalogEntry {
    pub manifest: ToolManifest,
    pub kind: ReaderKind,
}

/// What one admitted capture's readers produced.
#[derive(Debug, Default, PartialEq)]
pub struct ReaderCapture {
    pub evidence: Vec<Evidence>,
    /// The structured report of each kept item, in the same order as `evidence`: consumers that
    /// need the body and its accounting read it here instead of parsing the rendered block.
    pub parts: Vec<ReaderPart>,
    pub issues: Vec<Issue>,
    /// Cost and actions failed readers spent before they failed. A kept item carries its own
    /// cost; this is the work that produced only a note, so a caller tracking the hunt's budget
    /// can charge it too.
    pub spent: Budget,
}

impl ReaderCapture {
    /// The structured part of the first item that produced a body, in capture order. An item
    /// with an empty body is the reader saying it found nothing; it is skipped as it is when the
    /// rendered block is searched for a body.
    pub fn first_body_part(&self) -> Option<&ReaderPart> {
        self.parts.iter().find(|part| !part.body.trim().is_empty())
    }
}

/// The one registry every Probe capture consults. Readers are independent siblings; only this
/// registry composes them, and only read-only manifests run.
#[derive(Default)]
pub struct ReaderRegistry {
    readers: Vec<Arc<dyn Reader>>,
    next_handle: AtomicU64,
}

impl ReaderRegistry {
    pub fn new(readers: Vec<Arc<dyn Reader>>) -> Self {
        Self {
            readers,
            next_handle: AtomicU64::new(0),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.readers.is_empty()
    }

    pub fn len(&self) -> usize {
        self.readers.len()
    }

    /// The manifests a `ToolRegistryPort`/Hunter catalog needs, in registration order. A reader
    /// whose manifest panics is left out instead of unwinding the catalog.
    pub fn catalog(&self) -> Vec<ToolManifest> {
        self.readers
            .iter()
            .filter_map(|reader| guarded("a reader", || reader.manifest()).ok())
            .collect()
    }

    pub fn catalog_entries(&self) -> Vec<ReaderCatalogEntry> {
        self.readers
            .iter()
            .filter_map(|reader| {
                let manifest = guarded("a reader", || reader.manifest()).ok()?;
                let kind = guarded(&manifest.name, || reader.kind()).ok()?;
                Some(ReaderCatalogEntry { manifest, kind })
            })
            .collect()
    }

    /// The capability rows for a registered reader's kind. This is the only availability table:
    /// the registry does not invent a second one.
    pub fn capability_for(&self, tool: &str) -> Result<Option<&'static ContentCapability>, Issue> {
        let Some(reader) = self.reader(tool)? else {
            return Ok(None);
        };
        let kind = guarded(tool, || reader.kind())?;
        Ok(capability_manifest()?.content(kind))
    }

    /// Invoke one reader by manifest name. The result is one `Evidence` text item; every failure
    /// is a [`ReaderFailure`], never a panic. The reader's own `budget.time` is a hard limit: a
    /// call that returns later is discarded and reported as `OverBudget`.
    ///
    /// `body` is how much body the caller wants for this round, applied here and not later: this
    /// is the reversal of the 11-18 conclusion, because `into_evidence` consumes the report and
    /// positions like a scroll ratio cannot be mapped to characters afterwards (spec §2.7③).
    /// `None` keeps the reader's own window.
    pub fn invoke(
        &self,
        tool: &str,
        context: &ReaderContext,
        budget: Budget,
        cancel: &Cancel,
        body: Option<TextBudget>,
    ) -> Result<Evidence, ReaderFailure> {
        let reader = match self.reader(tool) {
            Ok(Some(reader)) => reader,
            Ok(None) => return Err(ReaderFailure::new(Issue::unsupported(tool))),
            Err(issue) => return Err(ReaderFailure::new(issue)),
        };
        self.invoke_reader(reader, tool, context, budget, cancel, body)
            .map(|(evidence, _)| evidence)
    }

    /// Invoke this exact registered reader. `capture` uses it so two readers that share a
    /// manifest name each run once instead of the first one running twice.
    fn invoke_reader(
        &self,
        reader: &Arc<dyn Reader>,
        tool: &str,
        context: &ReaderContext,
        budget: Budget,
        cancel: &Cancel,
        body: Option<TextBudget>,
    ) -> Result<(Evidence, ReaderPart), ReaderFailure> {
        let manifest = match guarded(tool, || reader.manifest()) {
            Ok(manifest) => manifest,
            Err(issue) => return Err(ReaderFailure::new(issue)),
        };
        if manifest.name != tool {
            return Err(ReaderFailure::new(Issue::unsupported(tool)));
        }
        if manifest.side_effect > SideEffect::ReadsUserState || manifest.tier != Tier::Text {
            return Err(ReaderFailure::new(Issue::new(
                IssueKind::Unsupported,
                format!("{tool} is not a read-only text reader"),
            )));
        }
        match guarded(tool, || reader.applies(context)) {
            Ok(true) => {}
            Ok(false) => {
                return Err(ReaderFailure::new(Issue::new(
                    IssueKind::Unsupported,
                    format!("{tool} does not apply to the focused app"),
                )));
            }
            Err(issue) => return Err(ReaderFailure::new(issue)),
        }
        if cancel.is_cancelled() {
            return Err(ReaderFailure::new(Issue::new(
                IssueKind::Cancelled,
                format!("{tool} was cancelled before it started"),
            )));
        }
        if budget.time == Some(Duration::ZERO) {
            return Err(ReaderFailure::new(Issue::new(
                IssueKind::OverBudget,
                format!("no time left for {tool}"),
            )));
        }

        let started = Instant::now();
        let result = match guarded(tool, || reader.read(context, budget, cancel)) {
            Ok(result) => result,
            Err(issue) => Err(issue.into()),
        };
        let elapsed = started.elapsed();
        if cancel.is_cancelled() {
            return Err(ReaderFailure::spent(
                Issue::new(
                    IssueKind::Cancelled,
                    format!("{tool} was cancelled; its partial result was dropped"),
                ),
                Budget {
                    time: Some(elapsed),
                    ..Budget::default()
                },
            ));
        }
        if let Some(limit) = budget.time
            && elapsed > limit
        {
            return Err(ReaderFailure::spent(
                Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "{tool} took {} ms, over its {} ms budget; its result was dropped",
                        elapsed.as_millis(),
                        limit.as_millis()
                    ),
                ),
                Budget {
                    time: Some(elapsed),
                    ..Budget::default()
                },
            ));
        }
        match result {
            Ok(report) => {
                // Apply the shared freshness rules even when a reader forgot them: the focused
                // window's unsaved marker can downgrade a file result to stale, and a report
                // that already claims app-live content gets the context's live handle.
                let report = report
                    .source_title(
                        context
                            .app
                            .as_ref()
                            .and_then(|app| app.window_title.as_deref()),
                    )
                    .live_from_context(context);
                // The block carries the app id, provenance for opaque reader evidence; the app
                // allowlist itself is enforced before any read.
                let report = match context.app_id() {
                    Some(id) => report.app_id(id),
                    None => report,
                };
                let handle = EvidenceHandle(format!(
                    "reader-{}-{tool}",
                    self.next_handle.fetch_add(1, Ordering::Relaxed)
                ));
                // Slice before `into_evidence`, while the report still owns its body and the
                // anchor labels that name a position in it.
                let mut report = report;
                if let Some(body) = body {
                    let anchor = report.preferred_anchor();
                    let _ = report.slice_body(anchor, body);
                }
                let part = report.part();
                Ok((report.into_evidence(handle, elapsed), part))
            }
            Err(failure) => Err(failure),
        }
    }

    /// Run every applicable read-only reader once, stopping at cancellation or the overall time
    /// budget. A failed reader contributes only its issue; the others still run.
    /// `body` is passed to every reader invocation (see [`Self::invoke`]); a capture that wants
    /// each body windowed to one budget for the round passes it here.
    pub fn capture(
        &self,
        context: &ReaderContext,
        budget: Budget,
        cancel: &Cancel,
        allow_high_cost: bool,
        body: Option<TextBudget>,
    ) -> ReaderCapture {
        let mut out = ReaderCapture::default();
        let started = Instant::now();
        let deadline = budget.time.and_then(|limit| started.checked_add(limit));
        // What the readers have not spent yet. Each one is offered the remainder, not the whole
        // cap: several readers in one capture cannot each spend up to the hunt's full budget.
        let mut left = budget;

        // Every reader-supplied call is third-party code; a panic is one note here, never a
        // failed capture. Classify each reader once: the fallback pass must not repeat the
        // pre-check notes the specific pass already recorded.
        struct Candidate {
            reader: Arc<dyn Reader>,
            manifest: ToolManifest,
            kind: ReaderKind,
            fallback: bool,
        }

        let mut candidates: Vec<Candidate> = Vec::with_capacity(self.readers.len());
        for reader in &self.readers {
            let manifest = match guarded("a reader", || reader.manifest()) {
                Ok(manifest) => manifest,
                Err(issue) => {
                    out.issues.push(issue);
                    continue;
                }
            };
            if manifest.side_effect > SideEffect::ReadsUserState || manifest.tier != Tier::Text {
                out.issues.push(Issue::new(
                    IssueKind::Unsupported,
                    format!("{} is not a read-only text reader", manifest.name),
                ));
                continue;
            }
            let kind = match guarded(&manifest.name, || reader.kind()) {
                Ok(kind) => kind,
                Err(issue) => {
                    out.issues.push(issue);
                    continue;
                }
            };
            let fallback = match guarded(&manifest.name, || reader.fallback()) {
                Ok(fallback) => fallback,
                Err(issue) => {
                    out.issues.push(issue);
                    continue;
                }
            };
            match guarded(&manifest.name, || reader.applies(context)) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(issue) => {
                    out.issues.push(issue);
                    continue;
                }
            }
            candidates.push(Candidate {
                reader: Arc::clone(reader),
                manifest,
                kind,
                fallback,
            });
        }
        // Stable sort: the fixed content priority, registration order within a rank (#418).
        candidates.sort_by_key(|candidate| rank(candidate.kind));

        // A cap the caller already spent leaves nothing to run: say so rather than returning an
        // empty capture that looks like a clean miss.
        let mut ran_out = exhausted(&left);
        if ran_out {
            out.issues.push(Issue::new(
                IssueKind::OverBudget,
                "the capture's budget was already spent; no reader was tried",
            ));
        }
        // Live document text runs first. A fallback reader (HTTP/file parsing) only runs when
        // live text did not produce any body, or another specific reader produced at least
        // `FALLBACK_BODY_CHARS` (#577: live text is the screen the user is reading, so even a
        // short body is authoritative and a login wall never reaches the HTTP path).
        //
        // #418: only 70% of the remaining time goes to the specific pass, so a slow live read
        // cannot leave the fallback without time to read the saved file or public URL.
        let specific_deadline = budget
            .time
            .map(|limit| split_time(limit).0)
            .and_then(|specific| started.checked_add(specific));
        let mut produced: Vec<(ReaderKind, usize)> = Vec::new();
        for fallback_pass in [false, true] {
            if ran_out {
                break;
            }
            let pass_deadline = if fallback_pass {
                deadline
            } else {
                specific_deadline
            };
            if fallback_pass {
                if cancel.is_cancelled()
                    || deadline.is_some_and(|deadline| Instant::now() >= deadline)
                {
                    break;
                }
                // A locator-only or failed live report is still useful evidence, but it is not a
                // replacement for the saved file or public URL the fallback can parse (a login
                // wall, a JS-only page or a failed fetch all return that shape). The fallback runs
                // in that case and the live report stays in the capture.
                let live = produced
                    .iter()
                    .any(|(kind, chars)| *kind == ReaderKind::ScreenText && *chars > 0);
                let longest = produced.iter().map(|(_, chars)| *chars).max().unwrap_or(0);
                let skip = if live {
                    Some("live document text was read".to_owned())
                } else if longest >= FALLBACK_BODY_CHARS {
                    Some(format!(
                        "a specific reader produced at least {FALLBACK_BODY_CHARS} characters"
                    ))
                } else {
                    None
                };
                if let Some(why) = skip {
                    for candidate in candidates.iter().filter(|candidate| candidate.fallback) {
                        out.issues.push(Issue::new(
                            IssueKind::Downgraded,
                            format!("{} skipped: {why}", candidate.manifest.name),
                        ));
                    }
                    break;
                }
            }

            for candidate in &candidates {
                if candidate.fallback != fallback_pass {
                    continue;
                }
                let manifest = &candidate.manifest;
                let reader = &candidate.reader;
                if !allow_high_cost
                    && matches!(candidate.kind, ReaderKind::Video | ReaderKind::Audio)
                {
                    out.issues.push(Issue::new(
                        IssueKind::Downgraded,
                        format!(
                            "{} skipped: high-cost capture is paused until the next heartbeat",
                            manifest.name
                        ),
                    ));
                    continue;
                }
                if cancel.is_cancelled() {
                    out.issues.push(Issue::new(
                        IssueKind::Cancelled,
                        format!("cancelled before {}", manifest.name),
                    ));
                    break;
                }
                if pass_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    out.issues.push(Issue::new(
                        IssueKind::OverBudget,
                        format!("the reader deadline passed before {}", manifest.name),
                    ));
                    break;
                }
                // A reader that spent the last of a capped axis leaves nothing for the rest: the
                // next reader would be handed a zero cap, and reader code is not trusted to
                // refuse it, so the capture stops as the executor does.
                if exhausted(&left) {
                    out.issues.push(Issue::new(
                        IssueKind::OverBudget,
                        format!(
                            "the capture's budget is spent; {} was not tried",
                            manifest.name
                        ),
                    ));
                    ran_out = true;
                    break;
                }
                let narrowed = Budget {
                    time: pass_deadline
                        .map(|deadline| deadline.saturating_duration_since(Instant::now())),
                    ..left
                };
                match self.invoke_reader(reader, &manifest.name, context, narrowed, cancel, body) {
                    Ok((evidence, part)) => {
                        take_left(&mut left, &evidence.cost);
                        produced.push((candidate.kind, body_chars(&evidence)));
                        out.evidence.push(evidence);
                        out.parts.push(part);
                    }
                    Err(failure) => {
                        // Only the capture's own limits stop the remaining readers: a reader that
                        // cancelled its internal sub-operation or reported its own `OverBudget`
                        // contributes its note, like any other optional failure, and the next reader
                        // still runs while the capture has time left.
                        let out_of_time =
                            pass_deadline.is_some_and(|deadline| Instant::now() >= deadline);
                        let stop = cancel.is_cancelled()
                            || (failure.issue.kind == IssueKind::OverBudget && out_of_time);
                        take_left(&mut left, &failure.spent);
                        add_spent(&mut out.spent, &failure.spent);
                        out.issues.push(failure.issue);
                        if stop {
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    /// The registry's capability view for a platform, used by the connector's status surface. A
    /// reader whose manifest or kind panics is left out rather than unwinding the caller.
    pub fn capabilities(&self, platform: ManifestPlatform) -> Result<CapabilityView, Issue> {
        let manifest = capability_manifest()?;
        let readers = self
            .readers
            .iter()
            .filter_map(|reader| {
                let tool = guarded("a reader", || reader.manifest()).ok()?.name;
                let kind = guarded(&tool, || reader.kind()).ok()?;
                let statuses = manifest
                    .openers(kind)
                    .iter()
                    .filter(|opener| opener.available_on(platform))
                    .map(|opener| opener.status)
                    .collect();
                Some(ReaderAvailability {
                    tool,
                    kind,
                    statuses,
                })
            })
            .collect();
        Ok(CapabilityView { platform, readers })
    }

    /// Find a reader by manifest name. The name comes from reader code, so the lookup is guarded:
    /// an unrelated panicking manifest is skipped, and the failure is returned only when no
    /// reader matched, so a healthy lookup is never broken by a neighbour.
    fn reader(&self, tool: &str) -> Result<Option<&Arc<dyn Reader>>, Issue> {
        let mut panic = None;
        for reader in &self.readers {
            match guarded("a reader", || reader.manifest()) {
                Ok(manifest) if manifest.name == tool => return Ok(Some(reader)),
                Ok(_) => {}
                Err(issue) => panic = panic.or(Some(issue)),
            }
        }
        match panic {
            Some(issue) => Err(issue),
            None => Ok(None),
        }
    }
}

/// One registered reader's capability rows for a platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReaderAvailability {
    pub tool: String,
    pub kind: ReaderKind,
    /// Every status the manifest has for this kind and platform; empty means no manifest entry.
    pub statuses: Vec<crate::readers::capabilities::SupportStatus>,
}

/// The connector-facing status surface derived from the #224 manifest, never a second table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityView {
    pub platform: ManifestPlatform,
    pub readers: Vec<ReaderAvailability>,
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use contracts::{
        Budget, CaptureMethod, Confidence, EvidenceContent, IssueKind, RedactionStatus, Tier,
    };

    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Behaviour {
        Ok,
        File,
        Live,
        Long,
        /// A non-empty body below [`FALLBACK_BODY_CHARS`].
        Short,
        LocatorOnly,
        /// A public URL the server answers with a 404 and no body.
        NotFound,
        Fail,
        Panic,
        CancelInternally,
        OverBudget,
        /// Fails after spending `cost` micro-USD, as a reader that paid for a request and then
        /// could not read the answer.
        FailSpending(u64),
        Sleep(Duration),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PanicAt {
        Manifest,
        Kind,
        Applies,
    }

    struct FakeReader {
        name: String,
        kind: ReaderKind,
        side_effect: SideEffect,
        applies: bool,
        fallback: bool,
        behaviour: Behaviour,
        panic_at: Option<PanicAt>,
        calls: Arc<AtomicU64>,
        /// The cost cap each read was offered, so a test can see what one reader left the next.
        seen_cost: Arc<Mutex<Vec<Option<u64>>>>,
    }

    impl FakeReader {
        fn new(name: &str, kind: ReaderKind) -> Self {
            Self {
                name: name.into(),
                kind,
                side_effect: SideEffect::ReadsUserState,
                applies: true,
                fallback: false,
                behaviour: Behaviour::Ok,
                panic_at: None,
                calls: Arc::new(AtomicU64::new(0)),
                seen_cost: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl Reader for FakeReader {
        fn manifest(&self) -> ToolManifest {
            assert_ne!(
                self.panic_at,
                Some(PanicAt::Manifest),
                "fake manifest panic"
            );
            ToolManifest {
                name: self.name.clone(),
                description: "fake reader".into(),
                input_schema: serde_json::json!({}),
                tier: Tier::Text,
                side_effect: self.side_effect,
            }
        }

        fn kind(&self) -> ReaderKind {
            assert_ne!(self.panic_at, Some(PanicAt::Kind), "fake kind panic");
            self.kind
        }

        fn applies(&self, _: &ReaderContext) -> bool {
            assert_ne!(self.panic_at, Some(PanicAt::Applies), "fake applies panic");
            self.applies
        }

        fn fallback(&self) -> bool {
            self.fallback
        }

        fn read(
            &self,
            _: &ReaderContext,
            budget: Budget,
            _cancel: &Cancel,
        ) -> Result<ReaderReport, ReaderFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.seen_cost.lock().unwrap().push(budget.cost_micro_usd);
            match self.behaviour {
                Behaviour::Ok => Ok(ReaderReport::new(
                    self.kind,
                    crate::readers::report::ReaderLocator::url("https://example.test"),
                )
                .content_window("body", 1024)),
                Behaviour::File => Ok(ReaderReport::new(
                    self.kind,
                    crate::readers::report::ReaderLocator::file("C:\\docs\\a.docx"),
                )
                .origin(crate::readers::report::ContentOrigin::File)
                .content_window("saved bytes", 1024)),
                Behaviour::Live => Ok(ReaderReport::new(
                    self.kind,
                    crate::readers::report::ReaderLocator::none(),
                )
                .origin(crate::readers::report::ContentOrigin::AppLive)
                .content_window("live text", 1024)),
                Behaviour::Long => Ok(ReaderReport::new(
                    self.kind,
                    crate::readers::report::ReaderLocator::url("https://example.test"),
                )
                .content_window("x".repeat(2_000), 4_096)),
                Behaviour::Short => Ok(ReaderReport::new(
                    self.kind,
                    crate::readers::report::ReaderLocator::url("https://example.test"),
                )
                .content_window("short body", 1024)),
                Behaviour::LocatorOnly => Ok(ReaderReport::new(
                    self.kind,
                    crate::readers::report::ReaderLocator::url("https://example.test/private"),
                )
                .issue(Issue::new(
                    IssueKind::Downgraded,
                    "the page needs a login; no content was read",
                ))),
                Behaviour::NotFound => Ok(ReaderReport::new(
                    self.kind,
                    crate::readers::report::ReaderLocator::url("https://example.test/private"),
                )
                .position("http.status", "404")
                .issue(Issue::new(
                    IssueKind::Downgraded,
                    "the server returned HTTP 404; no content was read",
                ))),
                Behaviour::Fail => Err(Issue::new(IssueKind::Failed, "fake failure").into()),
                Behaviour::Panic => panic!("the fake reader panicked"),
                Behaviour::CancelInternally => Err(Issue::new(
                    IssueKind::Cancelled,
                    "the reader cancelled its internal sub-operation",
                )
                .into()),
                Behaviour::OverBudget => {
                    Err(Issue::new(IssueKind::OverBudget, "the reader timed itself out").into())
                }
                Behaviour::FailSpending(cost) => Err(ReaderFailure::spent(
                    Issue::new(IssueKind::Failed, "the reader paid and failed"),
                    Budget {
                        cost_micro_usd: Some(cost),
                        ..Budget::default()
                    },
                )),
                Behaviour::Sleep(duration) => {
                    std::thread::sleep(duration);
                    Ok(ReaderReport::new(
                        self.kind,
                        crate::readers::report::ReaderLocator::url("https://example.test"),
                    )
                    .content_window("late", 1024))
                }
            }
        }
    }

    fn context() -> ReaderContext {
        ReaderContext {
            app: Some(crate::readers::context::ReaderApp {
                id: Some("test.exe".into()),
                name: Some("Test".into()),
                pid: Some(1),
                window_title: Some("Test".into()),
            }),
            ..ReaderContext::default()
        }
    }

    fn capture_one(behaviour: Behaviour, context: &ReaderContext) -> String {
        let mut reader = FakeReader::new("document_reader", ReaderKind::Document);
        reader.behaviour = behaviour;
        let registry = ReaderRegistry::new(vec![Arc::new(reader)]);
        let out = registry.capture(context, Budget::default(), &Cancel::default(), true, None);
        assert_eq!(out.evidence.len(), 1, "{:?}", out.issues);
        match &out.evidence[0].content {
            EvidenceContent::Text(text) => text.clone(),
            other => panic!("expected text evidence, got {other:?}"),
        }
    }

    #[test]
    fn a_dirty_focused_title_makes_a_file_reader_stale() {
        let mut context = context();
        context.app.as_mut().unwrap().window_title = Some("a.docx * - Writer".into());
        let text = capture_one(Behaviour::File, &context);
        assert!(!text.contains("source."), "{text}");
        assert!(text.contains("content.freshness: stale"), "{text}");
        assert!(text.contains(crate::readers::report::STALE_NOTE), "{text}");
    }

    #[test]
    fn a_clean_focused_title_does_not_make_a_file_reader_saved() {
        let text = capture_one(Behaviour::File, &context());
        assert!(!text.contains("source."), "{text}");
        assert!(text.contains("content.freshness: unknown"), "{text}");
    }

    #[test]
    fn a_live_reader_gets_the_context_handle_and_a_file_reader_does_not() {
        let mut context = context();
        context.live = Some(crate::readers::freshness::LiveHandle {
            app_id: Some("test.exe".into()),
            pid: 1,
            window: Some(driver::WindowId(9)),
            process_started_at: Some(100),
        });
        let live = capture_one(Behaviour::Live, &context);
        assert!(!live.contains("handle.live."), "{live}");
        assert!(live.contains("content.freshness: live"), "{live}");

        let file = capture_one(Behaviour::File, &context);
        assert!(!file.contains("handle.live."), "{file}");
        assert!(!file.contains("content.freshness: live"), "{file}");
    }

    #[test]
    fn a_catalog_entry_is_discoverable_with_its_kind() {
        let registry = ReaderRegistry::new(vec![Arc::new(FakeReader::new(
            "pdf_reader",
            ReaderKind::Pdf,
        ))]);
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.catalog()[0].name, "pdf_reader");
        assert_eq!(registry.catalog_entries()[0].kind, ReaderKind::Pdf);
        assert_eq!(
            registry.capability_for("pdf_reader").unwrap().unwrap().kind,
            ReaderKind::Pdf
        );
    }

    #[test]
    fn one_invocation_returns_text_evidence_with_a_minted_handle() {
        let registry = ReaderRegistry::new(vec![Arc::new(FakeReader::new(
            "webpage_reader",
            ReaderKind::WebPage,
        ))]);
        let evidence = registry
            .invoke(
                "webpage_reader",
                &context(),
                Budget::default(),
                &Cancel::default(),
                None,
            )
            .unwrap();
        assert_eq!(evidence.tier, Tier::Text);
        assert_eq!(evidence.provenance.method, CaptureMethod::Adapter);
        assert_eq!(evidence.provenance.tool, "webpage_reader");
        assert_eq!(evidence.redaction.status, RedactionStatus::None);
        assert_eq!(evidence.provenance.confidence, Confidence::High);
        assert!(matches!(evidence.content, EvidenceContent::Text(_)));
        assert!(evidence.handle.0.starts_with("reader-0-webpage_reader"));
    }

    #[test]
    fn a_requested_token_budget_slices_the_body_before_into_evidence() {
        let mut reader = FakeReader::new("document_reader", ReaderKind::Document);
        reader.behaviour = Behaviour::Long;
        let registry = ReaderRegistry::new(vec![Arc::new(reader)]);
        let evidence = registry
            .invoke(
                "document_reader",
                &context(),
                Budget::default(),
                &Cancel::default(),
                Some(TextBudget::from_tokens(100)),
            )
            .unwrap();
        let EvidenceContent::Text(text) = evidence.content else {
            panic!("expected text evidence");
        };
        let body = text.split_once("\n---\n").unwrap().1;
        assert_eq!(body.chars().count(), 400);
        // The total stays the document's own count; only the included window changed.
        assert!(text.contains("content.chars: 2000"), "{text}");
        assert!(text.contains("content.truncated: true"), "{text}");
        assert!(!text.contains("content.included_chars"), "{text}");
    }

    #[test]
    fn a_capture_carries_the_structured_part_beside_each_evidence() {
        let mut reader = FakeReader::new("document_reader", ReaderKind::Document);
        reader.behaviour = Behaviour::Long;
        let registry = ReaderRegistry::new(vec![Arc::new(reader)]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            false,
            Some(TextBudget::from_tokens(100)),
        );
        assert_eq!(captured.parts.len(), captured.evidence.len());
        let part = captured.first_body_part().expect("a body part");
        assert_eq!(part.tool, "document_reader");
        assert_eq!(part.body.chars().count(), 400);
        assert_eq!(part.total_chars, 2_000);
        assert!(part.truncated);
    }

    #[test]
    fn capture_runs_each_applicable_reader_once() {
        let first = Arc::new(FakeReader::new("pdf_reader", ReaderKind::Pdf));
        let second = Arc::new(FakeReader {
            applies: false,
            ..FakeReader::new("audio_analyzer", ReaderKind::Audio)
        });
        let calls = first.calls.clone();
        let registry = ReaderRegistry::new(vec![first, second]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(captured.evidence.len(), 1);
        assert!(captured.issues.is_empty(), "{:?}", captured.issues);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    fn text_of(evidence: &Evidence) -> &str {
        match &evidence.content {
            EvidenceContent::Text(text) => text,
            other => panic!("expected text evidence, got {other:?}"),
        }
    }

    #[test]
    fn a_short_live_body_suppresses_the_http_fallback_and_keeps_its_status_out() {
        // Live text is the screen the user is reading (#577): even a body below the old
        // 200-character threshold suppresses the HTTP read, so a login wall or 404 never
        // enters the evidence.
        let live = Arc::new(FakeReader {
            behaviour: Behaviour::Short,
            ..FakeReader::new("screen_text_reader", ReaderKind::ScreenText)
        });
        let http = Arc::new(FakeReader {
            fallback: true,
            behaviour: Behaviour::NotFound,
            ..FakeReader::new("webpage_reader", ReaderKind::WebPage)
        });
        let http_calls = http.calls.clone();
        // Registered first on purpose: the HTTP fallback must not run before live text.
        let registry = ReaderRegistry::new(vec![http, live]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(captured.evidence.len(), 1, "{:?}", captured.issues);
        assert_eq!(http_calls.load(Ordering::SeqCst), 0);
        let text = text_of(&captured.evidence[0]);
        assert!(text.contains("short body"), "{text}");
        assert!(!text.contains("404"), "{text}");
        assert!(!text.contains("http.status"), "{text}");
        assert!(
            captured.issues.iter().any(|issue| issue
                .message
                .contains("webpage_reader skipped: live document text was read")),
            "{:?}",
            captured.issues
        );
    }

    #[test]
    fn a_live_body_suppresses_every_file_and_http_fallback() {
        let live = Arc::new(FakeReader::new(
            "screen_text_reader",
            ReaderKind::ScreenText,
        ));
        let pdf = Arc::new(FakeReader {
            fallback: true,
            ..FakeReader::new("pdf_reader", ReaderKind::Pdf)
        });
        let document = Arc::new(FakeReader {
            fallback: true,
            ..FakeReader::new("document_reader", ReaderKind::Document)
        });
        let http = Arc::new(FakeReader {
            fallback: true,
            ..FakeReader::new("webpage_reader", ReaderKind::WebPage)
        });
        let pdf_calls = pdf.calls.clone();
        let document_calls = document.calls.clone();
        let http_calls = http.calls.clone();
        let registry = ReaderRegistry::new(vec![pdf, document, http, live]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(captured.evidence.len(), 1, "{:?}", captured.issues);
        assert_eq!(pdf_calls.load(Ordering::SeqCst), 0);
        assert_eq!(document_calls.load(Ordering::SeqCst), 0);
        assert_eq!(http_calls.load(Ordering::SeqCst), 0);
        for name in ["pdf_reader", "document_reader", "webpage_reader"] {
            assert!(
                captured.issues.iter().any(|issue| issue
                    .message
                    .contains(&format!("{name} skipped: live document text was read"))),
                "{name}: {:?}",
                captured.issues
            );
        }
    }

    #[test]
    fn a_live_report_without_a_body_runs_the_http_fallback() {
        // A login wall returns a locator and a note, no body: that is a live miss, so the HTTP
        // reader runs and both reports stay in the capture.
        let live = Arc::new(FakeReader {
            behaviour: Behaviour::LocatorOnly,
            ..FakeReader::new("screen_text_reader", ReaderKind::ScreenText)
        });
        let http = Arc::new(FakeReader {
            fallback: true,
            behaviour: Behaviour::NotFound,
            ..FakeReader::new("webpage_reader", ReaderKind::WebPage)
        });
        let http_calls = http.calls.clone();
        let registry = ReaderRegistry::new(vec![live, http]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(captured.evidence.len(), 2, "{:?}", captured.issues);
        assert_eq!(http_calls.load(Ordering::SeqCst), 1);
        assert_eq!(block_kind(&captured.evidence[0]), "screen-text");
        assert_eq!(block_kind(&captured.evidence[1]), "webpage");
        let http_text = text_of(&captured.evidence[1]);
        assert!(http_text.contains("http.status: 404"), "{http_text}");
        // The live miss keeps its own note inside its block, next to the fallback's answer.
        let live_text = text_of(&captured.evidence[0]);
        assert!(
            live_text.contains("the page needs a login; no content was read"),
            "{live_text}"
        );
    }

    #[test]
    fn a_live_failure_and_an_http_404_keep_the_honest_note() {
        let live = Arc::new(FakeReader {
            behaviour: Behaviour::Fail,
            ..FakeReader::new("screen_text_reader", ReaderKind::ScreenText)
        });
        let http = Arc::new(FakeReader {
            fallback: true,
            behaviour: Behaviour::NotFound,
            ..FakeReader::new("webpage_reader", ReaderKind::WebPage)
        });
        let registry = ReaderRegistry::new(vec![live, http]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(captured.evidence.len(), 1, "{:?}", captured.issues);
        let text = text_of(&captured.evidence[0]);
        assert!(text.contains("http.status: 404"), "{text}");
        assert!(
            text.split_once("---\n").unwrap().1.is_empty(),
            "no body was read: {text}"
        );
        assert!(!text.contains("content.chars"), "{text}");
        assert!(
            text.contains("the server returned HTTP 404; no content was read"),
            "{text}"
        );
        assert!(
            captured
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::Failed
                    && issue.message.contains("fake failure")),
            "{:?}",
            captured.issues
        );
    }

    fn block_kind(evidence: &Evidence) -> String {
        ReaderKind::from_tool_name(&evidence.provenance.tool)
            .map(|kind| kind.as_str().to_owned())
            .unwrap_or_default()
    }

    #[test]
    fn readers_run_in_content_priority_order() {
        // Registered media-first on purpose: live text must run first, then the PDF and page
        // fallbacks, then the media, whichever order Settings built the registry in (#418, #577).
        let readers: Vec<Arc<dyn Reader>> = vec![
            Arc::new(FakeReader::new("audio_analyzer", ReaderKind::Audio)),
            Arc::new(FakeReader::new("webpage_reader", ReaderKind::WebPage)),
            Arc::new(FakeReader {
                behaviour: Behaviour::Long,
                ..FakeReader::new("pdf_reader", ReaderKind::Pdf)
            }),
            Arc::new(FakeReader::new(
                "screen_text_reader",
                ReaderKind::ScreenText,
            )),
        ];
        let registry = ReaderRegistry::new(readers);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        let kinds: Vec<String> = captured.evidence.iter().map(block_kind).collect();
        assert_eq!(kinds, ["screen-text", "pdf", "webpage", "audio"]);
    }

    #[test]
    fn a_short_non_live_body_still_runs_the_fallback() {
        let specific = Arc::new(FakeReader::new("webpage_reader", ReaderKind::WebPage));
        let fallback = Arc::new(FakeReader {
            fallback: true,
            ..FakeReader::new("screen_text_reader", ReaderKind::ScreenText)
        });
        let fallback_calls = fallback.calls.clone();
        let registry = ReaderRegistry::new(vec![specific, fallback]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(captured.evidence.len(), 2, "{:?}", captured.issues);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_long_non_live_body_suppresses_the_fallback() {
        // A non-live specific reader (media or an injected source) still needs the 200-character
        // threshold; only live text is authoritative at any length.
        let specific = Arc::new(FakeReader {
            behaviour: Behaviour::Long,
            ..FakeReader::new("webpage_reader", ReaderKind::WebPage)
        });
        let fallback = Arc::new(FakeReader {
            fallback: true,
            ..FakeReader::new("screen_text_reader", ReaderKind::ScreenText)
        });
        let fallback_calls = fallback.calls.clone();
        let registry = ReaderRegistry::new(vec![specific, fallback]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(captured.evidence.len(), 1);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 0);
        assert!(
            captured.issues.iter().any(|issue| issue
                .message
                .contains("a specific reader produced at least 200 characters")),
            "{:?}",
            captured.issues
        );
    }

    #[test]
    fn the_specific_pass_keeps_thirty_percent_for_the_fallback() {
        assert_eq!(
            split_time(Duration::from_millis(100)),
            (Duration::from_millis(70), Duration::from_millis(30))
        );
        assert_eq!(split_time(Duration::ZERO), (Duration::ZERO, Duration::ZERO));
    }

    #[test]
    fn a_metadata_value_ending_in_dashes_is_not_a_content_window() {
        let report = ReaderReport::new(
            ReaderKind::WebPage,
            crate::readers::report::ReaderLocator::url("https://example.test/private"),
        )
        .position("title", "Notes ---")
        .issue(Issue::new(
            IssueKind::Downgraded,
            "the page needs a login; no content was read",
        ));
        let evidence = report.into_evidence(
            EvidenceHandle("reader-0-webpage_reader".into()),
            Duration::ZERO,
        );
        assert_eq!(body_chars(&evidence), 0);
    }

    #[test]
    fn a_failed_reader_only_adds_an_issue() {
        let failure = Arc::new(FakeReader {
            behaviour: Behaviour::Fail,
            ..FakeReader::new("pdf_reader", ReaderKind::Pdf)
        });
        let success = Arc::new(FakeReader::new("webpage_reader", ReaderKind::WebPage));
        let registry = ReaderRegistry::new(vec![failure, success]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(captured.evidence.len(), 1);
        assert_eq!(captured.issues.len(), 1);
        assert_eq!(captured.issues[0].kind, IssueKind::Failed);
    }

    #[test]
    fn a_reader_panicking_outside_read_is_also_one_note() {
        let readers: Vec<Arc<dyn Reader>> = vec![
            Arc::new(FakeReader {
                panic_at: Some(PanicAt::Manifest),
                ..FakeReader::new("manifest_reader", ReaderKind::Pdf)
            }),
            Arc::new(FakeReader {
                panic_at: Some(PanicAt::Applies),
                ..FakeReader::new("applies_reader", ReaderKind::WebPage)
            }),
            Arc::new(FakeReader {
                panic_at: Some(PanicAt::Kind),
                ..FakeReader::new("kind_reader", ReaderKind::Document)
            }),
            Arc::new(FakeReader::new("pdf_reader", ReaderKind::Pdf)),
        ];
        let registry = ReaderRegistry::new(readers);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            false,
            None,
        );
        assert_eq!(captured.evidence.len(), 1, "the healthy reader still runs");
        assert_eq!(captured.issues.len(), 3);
        assert!(
            captured
                .issues
                .iter()
                .all(|issue| issue.kind == IssueKind::Failed),
            "{:?}",
            captured.issues
        );
    }

    #[test]
    fn pre_check_notes_are_not_repeated_when_the_fallback_pass_runs() {
        // No specific reader produces evidence, so the fallback pass runs. Classification
        // happens once, before either pass, so a broken or mutating reader gets one note.
        let broken = Arc::new(FakeReader {
            panic_at: Some(PanicAt::Manifest),
            ..FakeReader::new("broken_reader", ReaderKind::Pdf)
        });
        let mutating = Arc::new(FakeReader {
            side_effect: SideEffect::Mutates,
            ..FakeReader::new("mutating_reader", ReaderKind::Pdf)
        });
        let failing = Arc::new(FakeReader {
            behaviour: Behaviour::Fail,
            ..FakeReader::new("failing_reader", ReaderKind::Pdf)
        });
        let fallback = Arc::new(FakeReader {
            fallback: true,
            behaviour: Behaviour::Fail,
            ..FakeReader::new("fallback_reader", ReaderKind::ScreenText)
        });
        let failing_calls = failing.calls.clone();
        let fallback_calls = fallback.calls.clone();
        let registry = ReaderRegistry::new(vec![broken, mutating, failing, fallback]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        assert!(captured.evidence.is_empty());
        assert_eq!(
            captured
                .issues
                .iter()
                .filter(|issue| issue.kind == IssueKind::Failed)
                .count(),
            3,
            "one broken-manifest, one failing and one fallback note: {:?}",
            captured.issues
        );
        assert_eq!(
            captured
                .issues
                .iter()
                .filter(|issue| issue.kind == IssueKind::Unsupported)
                .count(),
            1,
            "the mutating reader is one note: {:?}",
            captured.issues
        );
        assert_eq!(failing_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fallback_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn catalog_and_capabilities_skip_a_reader_whose_manifest_panics() {
        let registry = ReaderRegistry::new(vec![
            Arc::new(FakeReader {
                panic_at: Some(PanicAt::Manifest),
                ..FakeReader::new("broken_reader", ReaderKind::Pdf)
            }),
            Arc::new(FakeReader::new("pdf_reader", ReaderKind::Pdf)),
        ]);
        let catalog = registry.catalog();
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog[0].name, "pdf_reader");
        assert_eq!(registry.catalog_entries().len(), 1);
        let view = registry.capabilities(ManifestPlatform::Windows).unwrap();
        assert_eq!(view.readers.len(), 1);
        assert_eq!(view.readers[0].tool, "pdf_reader");
        // The healthy reader stays reachable even though an earlier manifest panicked.
        assert!(
            registry
                .invoke(
                    "pdf_reader",
                    &context(),
                    Budget::default(),
                    &Cancel::default(),
                    None
                )
                .is_ok()
        );
    }

    #[test]
    fn a_lookup_that_matches_nothing_surfaces_a_panicking_manifest_as_a_failure() {
        let registry = ReaderRegistry::new(vec![Arc::new(FakeReader {
            panic_at: Some(PanicAt::Manifest),
            ..FakeReader::new("broken_reader", ReaderKind::Pdf)
        })]);
        let failure = registry
            .invoke(
                "missing",
                &context(),
                Budget::default(),
                &Cancel::default(),
                None,
            )
            .unwrap_err();
        assert_eq!(failure.issue.kind, IssueKind::Failed);
        assert!(registry.capability_for("missing").is_err());
    }

    #[test]
    fn a_panicking_reader_is_one_note_and_later_readers_still_run() {
        let panicking = Arc::new(FakeReader {
            behaviour: Behaviour::Panic,
            ..FakeReader::new("pdf_reader", ReaderKind::Pdf)
        });
        let later = Arc::new(FakeReader::new("webpage_reader", ReaderKind::WebPage));
        let later_calls = later.calls.clone();
        let registry = ReaderRegistry::new(vec![panicking, later]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(captured.issues.len(), 1);
        assert_eq!(captured.issues[0].kind, IssueKind::Failed);
        assert_eq!(captured.evidence.len(), 1, "the capture itself survives");
        assert_eq!(later_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_pre_cancelled_call_runs_nothing() {
        let reader = Arc::new(FakeReader::new("pdf_reader", ReaderKind::Pdf));
        let calls = reader.calls.clone();
        let registry = ReaderRegistry::new(vec![reader]);
        let cancel = Cancel::default();
        cancel.cancel();
        let captured = registry.capture(&context(), Budget::default(), &cancel, true, None);
        assert!(captured.evidence.is_empty());
        assert_eq!(captured.issues[0].kind, IssueKind::Cancelled);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_cancel_while_the_reader_runs_drops_its_result() {
        let reader = Arc::new(FakeReader {
            behaviour: Behaviour::Sleep(Duration::from_millis(30)),
            ..FakeReader::new("pdf_reader", ReaderKind::Pdf)
        });
        let registry = Arc::new(ReaderRegistry::new(vec![reader]));
        let cancel = Cancel::default();
        let trip = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            trip.cancel();
        });
        let captured = registry.capture(&context(), Budget::default(), &cancel, true, None);
        assert!(captured.evidence.is_empty());
        assert_eq!(captured.issues[0].kind, IssueKind::Cancelled);
    }

    #[test]
    fn a_late_reader_is_dropped_and_the_budget_is_reported() {
        let reader = Arc::new(FakeReader {
            behaviour: Behaviour::Sleep(Duration::from_millis(25)),
            ..FakeReader::new("pdf_reader", ReaderKind::Pdf)
        });
        let registry = ReaderRegistry::new(vec![reader]);
        let captured = registry.capture(
            &context(),
            Budget {
                time: Some(Duration::from_millis(5)),
                ..Budget::default()
            },
            &Cancel::default(),
            true,
            None,
        );
        assert!(captured.evidence.is_empty());
        assert_eq!(captured.issues[0].kind, IssueKind::OverBudget);
    }

    #[test]
    fn a_mutating_reader_never_runs() {
        let reader = Arc::new(FakeReader {
            side_effect: SideEffect::Mutates,
            ..FakeReader::new("pdf_reader", ReaderKind::Pdf)
        });
        let calls = reader.calls.clone();
        let registry = ReaderRegistry::new(vec![reader]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        assert!(captured.evidence.is_empty());
        assert_eq!(captured.issues[0].kind, IssueKind::Unsupported);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_paused_lease_skips_only_the_high_cost_readers() {
        let video = Arc::new(FakeReader::new("video_watcher", ReaderKind::Video));
        let audio = Arc::new(FakeReader::new("audio_analyzer", ReaderKind::Audio));
        let pdf = Arc::new(FakeReader::new("pdf_reader", ReaderKind::Pdf));
        let video_calls = video.calls.clone();
        let audio_calls = audio.calls.clone();
        let pdf_calls = pdf.calls.clone();
        let registry = ReaderRegistry::new(vec![video, audio, pdf]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            false,
            None,
        );
        assert_eq!(captured.evidence.len(), 1);
        assert_eq!(video_calls.load(Ordering::SeqCst), 0);
        assert_eq!(audio_calls.load(Ordering::SeqCst), 0);
        assert_eq!(pdf_calls.load(Ordering::SeqCst), 1);
        assert_eq!(captured.issues.len(), 2);
        assert!(
            captured
                .issues
                .iter()
                .all(|issue| issue.kind == IssueKind::Downgraded)
        );
    }

    #[test]
    fn a_reader_cancelling_its_own_sub_operation_does_not_stop_later_readers() {
        let cancelling = Arc::new(FakeReader {
            behaviour: Behaviour::CancelInternally,
            ..FakeReader::new("pdf_reader", ReaderKind::Pdf)
        });
        let later = Arc::new(FakeReader::new("webpage_reader", ReaderKind::WebPage));
        let later_calls = later.calls.clone();
        let registry = ReaderRegistry::new(vec![cancelling, later]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(captured.issues.len(), 1);
        assert_eq!(captured.issues[0].kind, IssueKind::Cancelled);
        assert_eq!(
            captured.evidence.len(),
            1,
            "the reader after the one that cancelled itself still runs"
        );
        assert_eq!(later_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_reader_reporting_its_own_over_budget_does_not_stop_later_readers() {
        let limited = Arc::new(FakeReader {
            behaviour: Behaviour::OverBudget,
            ..FakeReader::new("pdf_reader", ReaderKind::Pdf)
        });
        let later = Arc::new(FakeReader::new("webpage_reader", ReaderKind::WebPage));
        let later_calls = later.calls.clone();
        let registry = ReaderRegistry::new(vec![limited, later]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(captured.issues.len(), 1);
        assert_eq!(captured.issues[0].kind, IssueKind::OverBudget);
        assert_eq!(
            captured.evidence.len(),
            1,
            "the capture still had time, so the next reader runs"
        );
        assert_eq!(later_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_block_records_the_app_for_subscriber_deny_filters() {
        let registry = ReaderRegistry::new(vec![Arc::new(FakeReader::new(
            "pdf_reader",
            ReaderKind::Pdf,
        ))]);
        let evidence = registry
            .invoke(
                "pdf_reader",
                &context(),
                Budget::default(),
                &Cancel::default(),
                None,
            )
            .unwrap();
        let EvidenceContent::Text(text) = &evidence.content else {
            panic!("expected text")
        };
        assert!(!text.contains("app.id"), "{text}");
        assert!(text.contains("locator.type:"), "{text}");
    }

    #[test]
    fn two_readers_sharing_a_manifest_name_each_run_once() {
        let first = Arc::new(FakeReader::new("pdf_reader", ReaderKind::Pdf));
        let second = Arc::new(FakeReader::new("pdf_reader", ReaderKind::Document));
        let first_calls = first.calls.clone();
        let second_calls = second.calls.clone();
        let registry = ReaderRegistry::new(vec![first, second]);
        let captured = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(captured.evidence.len(), 2);
        assert!(captured.issues.is_empty(), "{:?}", captured.issues);
        assert_eq!(first_calls.load(Ordering::SeqCst), 1);
        assert_eq!(second_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn capabilities_do_not_list_a_channel_the_platform_cannot_run() {
        let registry = ReaderRegistry::new(vec![Arc::new(FakeReader::new(
            "audio_analyzer",
            ReaderKind::Audio,
        ))]);
        let linux = registry.capabilities(ManifestPlatform::Linux).unwrap();
        assert_eq!(
            linux.readers[0].statuses,
            vec![
                crate::readers::capabilities::SupportStatus::Untested,
                crate::readers::capabilities::SupportStatus::Tested,
            ],
            "only the project connector and the platform-neutral file parser remain on Linux"
        );
        let windows = registry.capabilities(ManifestPlatform::Windows).unwrap();
        assert!(windows.readers[0].statuses.len() > linux.readers[0].statuses.len());
    }

    #[test]
    fn a_reader_is_offered_only_what_the_capture_has_left() {
        // One reader in a capture cannot spend the whole cap and leave the next the same cap:
        // what it reports having spent is taken out before the next reader runs.
        let mut first = FakeReader::new("first_reader", ReaderKind::Document);
        first.behaviour = Behaviour::FailSpending(60);
        let second = FakeReader::new("second_reader", ReaderKind::Document);
        let seen = Arc::clone(&second.seen_cost);
        let registry = ReaderRegistry::new(vec![Arc::new(first), Arc::new(second)]);
        let out = registry.capture(
            &context(),
            Budget {
                cost_micro_usd: Some(100),
                ..Budget::default()
            },
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [Some(40)],
            "the second reader sees the remainder"
        );
        assert_eq!(out.spent.cost_micro_usd, Some(60));
        assert_eq!(out.evidence.len(), 1);
    }

    #[test]
    fn a_capture_that_starts_with_a_spent_cap_says_so() {
        // Nothing runs, and the empty capture is explained: it is a spent budget, not a miss.
        let reader = FakeReader::new("first_reader", ReaderKind::Document);
        let calls = Arc::clone(&reader.calls);
        let registry = ReaderRegistry::new(vec![Arc::new(reader)]);
        let out = registry.capture(
            &context(),
            Budget {
                cost_micro_usd: Some(0),
                ..Budget::default()
            },
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(
            out.issues
                .iter()
                .any(|issue| issue.kind == IssueKind::OverBudget
                    && issue.message.contains("already spent")),
            "{:?}",
            out.issues
        );
    }

    #[test]
    fn a_spent_cost_cap_stops_the_readers_that_follow() {
        // The first reader spends the whole cost cap and fails. Reader code is third-party and is
        // not trusted to refuse a zero budget, so the capture stops instead of handing the next
        // reader nothing and letting it work anyway (F13).
        let mut first = FakeReader::new("first_reader", ReaderKind::Document);
        first.behaviour = Behaviour::FailSpending(100);
        let second = FakeReader::new("second_reader", ReaderKind::Document);
        let calls = Arc::clone(&second.calls);
        let seen = Arc::clone(&second.seen_cost);
        let registry = ReaderRegistry::new(vec![Arc::new(first), Arc::new(second)]);
        let out = registry.capture(
            &context(),
            Budget {
                cost_micro_usd: Some(100),
                ..Budget::default()
            },
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "the second reader never runs"
        );
        assert!(seen.lock().unwrap().is_empty());
        assert!(
            out.issues
                .iter()
                .any(|issue| issue.kind == IssueKind::OverBudget
                    && issue.message.contains("second_reader")),
            "{:?}",
            out.issues
        );
    }

    #[test]
    fn an_uncapped_budget_stays_uncapped_after_a_reader_spends() {
        // `None` means unlimited. Subtracting from it would turn the first reported spend into a
        // zero cap and starve every later reader in the capture.
        let mut first = FakeReader::new("first_reader", ReaderKind::Document);
        first.behaviour = Behaviour::FailSpending(60);
        let second = FakeReader::new("second_reader", ReaderKind::Document);
        let seen = Arc::clone(&second.seen_cost);
        let registry = ReaderRegistry::new(vec![Arc::new(first), Arc::new(second)]);
        let out = registry.capture(
            &context(),
            Budget::default(),
            &Cancel::default(),
            true,
            None,
        );
        assert_eq!(seen.lock().unwrap().as_slice(), [None]);
        assert_eq!(out.spent.cost_micro_usd, Some(60));
        assert_eq!(out.evidence.len(), 1);
    }

    #[test]
    fn capabilities_come_from_the_manifest_for_the_platform() {
        let registry = ReaderRegistry::new(vec![Arc::new(FakeReader::new(
            "pdf_reader",
            ReaderKind::Pdf,
        ))]);
        let view = registry.capabilities(ManifestPlatform::Windows).unwrap();
        assert_eq!(view.platform, ManifestPlatform::Windows);
        assert_eq!(view.readers.len(), 1);
        assert!(
            view.readers[0]
                .statuses
                .contains(&crate::readers::capabilities::SupportStatus::Tested)
        );
    }
}
