//! The look's one reader read (spec §3.0, #322).
//!
//! The context is sampled and the readers are started before any Tweakie UI appears; submit then
//! joins that read instead of reading again, because by then the panel is frontmost and the
//! foreground gate would refuse a second look. A read that finished while the user typed updates
//! the payload so the panel's status line can show it before the question is asked.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ambient_rt::api::{Cancel, RetainedRead};
use common::tokens::text_tokens;
use contracts::{Budget, ContextPayload, Evidence, ImageConsent, Issue, TextBudget, ToolManifest};
use probe::api::{ToolFailure, ToolOutcome, ToolRegistryPort};
use protocols::api::{ReaderContext, ReaderRegistry};

/// The evidence and notes of one reader read; see [`RetainedRead`].
pub type ReaderRead = RetainedRead;

/// How long the readers get after the context sample. The same ceiling bounds a submit's join:
/// the Quick lane's reader work is part of the ask's remaining budget, not a new one.
pub const READER_BUDGET: Duration = Duration::from_secs(2);

/// How long the completion task waits past the deadline for the worker to store a result that
/// arrived just after it. Submit does not get this grace: the ask's budget is already spent.
pub const LATE_READ_GRACE: Duration = Duration::from_millis(250);

struct Done {
    read: Option<ReaderRead>,
    /// Run once the read is stored (or immediately when it already is). The panel registers an
    /// emit here, because a read that lands after the completion task's wait has no other event
    /// to take `Body reading…` off the status line.
    after: Option<Box<dyn FnOnce() + Send>>,
}

/// One look's reader read, running on its own thread and joined at submit.
pub struct ReaderJob {
    registry: Arc<ReaderRegistry>,
    context: ReaderContext,
    /// The notes the pre-UI context sample produced. Kept here, not only in the thread's result,
    /// so the fallback after a join timeout still carries them (F11).
    context_issues: Vec<Issue>,
    /// The `proactive.dialogue-body-tokens` rule this ask read: the pool and the ladder fallback
    /// both window every reader body to it (spec §2.6).
    body: TextBudget,
    cancel: Cancel,
    /// When the read must be finished by. A submit that arrives later gets whatever it found;
    /// the reader itself was bounded by the same budget and is exiting.
    deadline: Instant,
    done: Mutex<Done>,
    ready: Condvar,
    /// Set once the worker has stored its result (or its panic fallback). The panel reads this
    /// to say `reading…`; taking the result itself stays exclusively `join`'s business, because
    /// submit still needs it after the completion task has applied it.
    finished: AtomicBool,
}

impl ReaderJob {
    /// Starts the read. `context` must have been sampled before any Tweakie UI appeared;
    /// `context_issues` are the notes that sample produced, so a failed identity read is visible
    /// with the reader's own notes instead of looking like an app with nothing to read.
    pub fn start(
        registry: Arc<ReaderRegistry>,
        context: ReaderContext,
        context_issues: Vec<Issue>,
        body: TextBudget,
    ) -> Arc<Self> {
        let job = Arc::new(Self {
            registry,
            context,
            context_issues: context_issues.clone(),
            body,
            cancel: Cancel::default(),
            deadline: Instant::now() + READER_BUDGET,
            done: Mutex::new(Done {
                read: None,
                after: None,
            }),
            ready: Condvar::new(),
            finished: AtomicBool::new(false),
        });
        let worker = Arc::clone(&job);
        std::thread::spawn(move || {
            // The capture gets the job's remaining time, not a fresh full budget: a reader that
            // consumes its whole budget must still return before `join`'s deadline, so the
            // result is stored in time to be applied.
            let remaining = worker
                .deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1));
            // A reader panic must not leave the panel on `reading…` forever: the worker turns it
            // into an empty read that still carries the context sample's notes.
            let captured = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                worker.registry.capture(
                    &worker.context,
                    Budget {
                        time: Some(remaining),
                        ..Budget::default()
                    },
                    &worker.cancel,
                    // The ask path has no admission lease, so the high-cost video and audio
                    // readers stay off, as they do for a port built without one (spec §2.4.1).
                    false,
                    Some(worker.body),
                )
            }));
            let read = match captured {
                Ok(captured) => ReaderRead {
                    evidence: captured.evidence,
                    issues: context_issues.into_iter().chain(captured.issues).collect(),
                },
                Err(_) => ReaderRead {
                    evidence: Vec::new(),
                    issues: context_issues,
                },
            };
            // Store the flag under the same lock: `wait` returns as soon as it sees `read`, so
            // a caller that joined successfully must also see `is_finished()`. The completion
            // callback is taken under the lock but run after it, so it cannot deadlock on
            // `try_take` or a panel snapshot.
            let after = {
                let mut done = lock(&worker.done);
                done.read = Some(read);
                worker.finished.store(true, Ordering::Release);
                done.after.take()
            };
            worker.ready.notify_all();
            if let Some(after) = after {
                after();
            }
        });
        job
    }

    /// The context the read used. The ladder fallback for an empty read runs against it, so it
    /// needs no second look at the OS.
    pub fn context(&self) -> &ReaderContext {
        &self.context
    }

    /// The sample's notes, so a fallback that never sees the read still reports them.
    pub fn context_issues(&self) -> &[Issue] {
        &self.context_issues
    }

    /// Stops the read between readers. A read that already finished keeps its result.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// The read if it already finished.
    pub fn try_take(&self) -> Option<ReaderRead> {
        lock(&self.done).read.clone()
    }

    /// Whether the worker has stored its result. Non-destructive: the result stays available to
    /// [`Self::join`], which the submit's reader rung still calls after this flag is set.
    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    /// Runs `after` once the worker has stored its result, or immediately when it already has.
    /// The panel uses this to emit one more state: a read that lands past the completion task's
    /// wait still ends `Body reading…`, and nothing else would re-render it.
    pub fn on_finished(&self, after: impl FnOnce() + Send + 'static) {
        let mut done = lock(&self.done);
        if done.read.is_some() {
            drop(done);
            after();
        } else {
            done.after = Some(Box::new(after));
        }
    }

    /// [`Self::join`], plus a short grace: a worker that stored its result a moment after the
    /// deadline is still applied, instead of the panel keeping an empty body until submit.
    pub fn join_with_grace(&self, grace: Duration) -> Option<ReaderRead> {
        self.join().or_else(|| self.wait(grace))
    }

    /// Waits for the read's remaining budget (never a fresh two seconds). `None` means the read
    /// is still inside a reader and the caller should fall back to the ladder.
    pub fn join(&self) -> Option<ReaderRead> {
        let left = self
            .deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1));
        self.wait(left)
    }

    fn wait(&self, budget: Duration) -> Option<ReaderRead> {
        let deadline = Instant::now() + budget;
        let mut done = lock(&self.done);
        loop {
            if done.read.is_some() {
                return done.read.clone();
            }
            // `wait_timeout` may return without a notification (a spurious wakeup is allowed on
            // every platform), so only the read being there or the budget running out ends this.
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            done = self
                .ready
                .wait_timeout(done, left)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }
}

/// Writes a finished read into the payload: the reader part, the image's reason once the body is
/// known, and the read's notes. Kept here so the ask's completion and submit agree. `rules` is the
/// loaded table: its floor and `[apps]` class decide the settled image reason. `supports_images`
/// is the selected provider's capability: a text-only provider never gets the mirror either.
pub fn apply_read(
    payload: &mut ContextPayload,
    read: &ReaderRead,
    rules: &rules::RuleSet,
    supports_images: bool,
    override_image: Option<bool>,
) {
    apply_bundle(
        payload,
        &read.evidence,
        &read.issues,
        rules,
        supports_images,
        override_image,
    );
}

/// [`apply_read`] for the hunt's outcome: whatever the reader rung read, pre-read or ladder,
/// arrives as bundle evidence and issues. `override_image` is the per-question choice, so the
/// mirror's keep/clear decision matches the final request.
pub fn apply_bundle(
    payload: &mut ContextPayload,
    evidence: &[Evidence],
    issues: &[Issue],
    rules: &rules::RuleSet,
    supports_images: bool,
    override_image: Option<bool>,
) {
    payload.reader = probe::api::first_body(evidence);
    let tokens = payload.reader.as_ref().map(|part| text_tokens(&part.body));
    if supports_images
        && probe::api::ask_sends_image(
            rules.proactive.image_consent,
            tokens,
            rules.proactive.text_floor_tokens,
            false,
            override_image,
        )
    {
        if let Some(image) = &mut payload.image {
            image.reason = probe::api::dialogue_image_reason(
                tokens,
                rules.proactive.text_floor_tokens,
                false,
                override_image,
            );
            image.consent = match override_image {
                Some(true) => ImageConsent::Always,
                _ => rules.proactive.image_consent,
            };
        }
    } else {
        // The panel and the request must agree: a body the fallback does not need (or a `never`
        // consent) leaves no image behind.
        payload.image = None;
    }
    for issue in issues {
        if !payload.sensors.capture_issues.contains(&issue.message) {
            payload.sensors.capture_issues.push(issue.message.clone());
        }
    }
}

/// The reader rung for this ask: the pre-read served as-is when it found a body, and otherwise the
/// ladder bound to the pre-UI context. `None` when there is nothing to ask.
///
/// The rung's port records the notes it reports, so the payload can take just those instead of
/// every hunt diagnostic, and only when the rung actually ran: a follow-up ask has no look and
/// therefore no reader, and must keep the reader part its payload already carries (F8).
pub fn reader_port(job: Arc<ReaderJob>) -> Option<ReaderRung> {
    let read = job.join();
    Some(rung_from(&job, read))
}

/// The rung for a read that finished, or for one that did not (`None`, the join timeout): the
/// latter is the bare ladder, with the context sample's notes carried so a failed identity read
/// is still visible (F11).
fn rung_from(job: &ReaderJob, read: Option<ReaderRead>) -> ReaderRung {
    let port = probe::api::ReaderToolPort::new(Arc::clone(&job.registry), job.context().clone())
        .with_limits(false, Some(job.body));
    // The pre-read's body lets the hunt skip a screen the fallback would strip anyway. A ladder
    // body is not known before the hunt runs, so that case still gathers the image and relies on
    // the final request filter.
    let body_tokens = read
        .as_ref()
        .and_then(|read| probe::api::first_body(&read.evidence))
        .map(|part| text_tokens(&part.body));
    let port: Arc<dyn ToolRegistryPort> = match read {
        Some(read) => {
            // Decide on a body, not on whether evidence came back: a reader that ran and found
            // nothing still returns an item, and serving it would end the ladder before the
            // URL/file/accessibility readers get their fallback attempt. The read's notes go
            // with the rung either way.
            let evidence = probe::api::first_body(&read.evidence)
                .is_some()
                .then_some(read.evidence);
            Arc::new(port.with_preloaded(evidence, read.issues))
        }
        None => Arc::new(port.with_preloaded(None, job.context_issues().to_vec())),
    };
    rung_over(port, body_tokens)
}

/// The rung for a follow-up in the same conversation: the look's retained evidence served as-is,
/// so the item travels with each follow-up without a second read or a foreground check.
pub fn retained_rung(
    registry: Arc<ReaderRegistry>,
    body: TextBudget,
    read: ReaderRead,
) -> ReaderRung {
    let body_tokens = probe::api::first_body(&read.evidence).map(|part| text_tokens(&part.body));
    // A preloaded port returns before touching the registry or the context, so an empty context
    // is enough and no live handle from the look is kept past the turn.
    let port: Arc<dyn ToolRegistryPort> = Arc::new(
        probe::api::ReaderToolPort::new(registry, ReaderContext::default())
            .with_limits(false, Some(body))
            .with_preloaded(Some(read.evidence), read.issues),
    );
    rung_over(port, body_tokens)
}

/// Wraps `port` so the rung records the evidence and notes it served for the payload update and
/// for retaining the read across follow-ups.
fn rung_over(port: Arc<dyn ToolRegistryPort>, body_tokens: Option<u64>) -> ReaderRung {
    let observed = Arc::new(Mutex::new(None));
    ReaderRung {
        port: Arc::new(ReportNotes {
            port,
            observed: Arc::clone(&observed),
        }),
        observed,
        body_tokens,
    }
}

/// What one rung invocation served, recorded in order for the payload update and retention.
#[derive(Clone)]
struct Observed {
    evidence: Vec<Evidence>,
    issues: Vec<Issue>,
}

/// The rung and what it reported. `port` goes to the hunt; `observed` decides whether the
/// payload may be updated at all; `body_tokens` is the pre-read's estimated body cost when it
/// found one.
pub struct ReaderRung {
    port: Arc<dyn ToolRegistryPort>,
    observed: Arc<Mutex<Option<Observed>>>,
    body_tokens: Option<u64>,
}

impl ReaderRung {
    /// The port to hand [`ambient_rt::api::HuntInput::readers`].
    pub fn port(&self) -> Arc<dyn ToolRegistryPort> {
        Arc::clone(&self.port)
    }

    /// The pre-read's estimated body cost, or `None` when it found no body or did not finish in
    /// time.
    pub fn body_tokens(&self) -> Option<u64> {
        self.body_tokens
    }

    /// The notes of the rung's invocation, or `None` when the hunt never called it. Only an
    /// invocation means the bundle's reader evidence is this ask's; without one the payload keeps
    /// what it had.
    pub fn reported(&self) -> Option<Vec<Issue>> {
        lock(&self.observed)
            .as_ref()
            .map(|seen| seen.issues.clone())
    }

    /// The evidence and notes the rung served, when it produced a reader body. A follow-up
    /// serves the same read from memory instead of reading again.
    pub fn retained(&self) -> Option<ReaderRead> {
        let seen = lock(&self.observed).clone()?;
        probe::api::first_body(&seen.evidence)
            .is_some()
            .then_some(ReaderRead {
                evidence: seen.evidence,
                issues: seen.issues,
            })
    }
}

/// Records what the wrapped port serves on each invocation, for [`ReaderRung::reported`] and
/// [`ReaderRung::retained`].
struct ReportNotes {
    port: Arc<dyn ToolRegistryPort>,
    observed: Arc<Mutex<Option<Observed>>>,
}

impl ToolRegistryPort for ReportNotes {
    fn catalog(&self) -> Vec<ToolManifest> {
        self.port.catalog()
    }

    fn invoke(
        &self,
        tool: &str,
        args: &serde_json::Value,
        budget: Budget,
        cancel: &Cancel,
    ) -> Result<ToolOutcome, ToolFailure> {
        let outcome = self.port.invoke(tool, args, budget, cancel);
        let seen = match &outcome {
            Ok(outcome) => Observed {
                evidence: outcome.evidence.clone(),
                issues: outcome.issues.clone(),
            },
            Err(failure) => Observed {
                evidence: Vec::new(),
                issues: vec![failure.issue.clone()],
            },
        };
        match &mut *lock(&self.observed) {
            Some(served) => {
                served.evidence.extend(seen.evidence);
                served.issues.extend(seen.issues);
            }
            slot @ None => *slot = Some(seen),
        }
        outcome
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::SystemTime;

    use contracts::{
        ImageConsent, ImagePart, ImageReason, ImageRegion, MediaKind, MediaLocation, MediaRef, Tier,
    };
    use protocols::api::{Reader, ReaderKind, ReaderLocator, ReaderReport};

    use super::*;

    /// Above `DEFAULT_TEXT_FLOOR` (200 estimated tokens, 800 Latin characters), so carrying it
    /// is the user's own text rather than a reason to look at the screenshot.
    const LONG_BODY: &str = "This page explains the fold in enough detail that the text floor \
        is met without the screenshot. The paragraph keeps going so the body is comfortably \
        over eight hundred characters: the reader reports what the page said, the payload shows \
        how much of it survived the slice, and the image stays only as the user's own dialogue \
        turn rather than as a fallback for a read that found nothing at all. A long article \
        would normally continue with several sections, footnotes and references, and the reader \
        would keep the part nearest the user's attention; the rest stays in the document and is \
        available through an expand. The point of the long body is not to fill space but to make \
        the token estimate and the floor agree: two hundred estimated tokens are about eight \
        hundred Latin characters, so a body this length must count as enough text, whatever \
        slice the reader chose and however the payload records how it was measured. The same \
        rule holds for a page whose text is mostly prose, for a note whose paragraphs are short, \
        and for a terminal or chat log where every line is a separate piece of the same screen. \
        Keeping the estimate in one place means the reader, the payload and the settings card all \
        agree about what enough text means; a change to the estimate would be made once and the \
        comparisons would follow it without another conversion. That is why the body is stated \
        here as a plain Latin paragraph long enough to cross the floor, and why the tests below \
        ask only that its estimated token count clears the default rather than that it has some \
        particular number of characters. The paragraph therefore ends with a sentence that is \
        still ordinary prose, so the last word is not a sentinel and the slice can cut it at a \
        token boundary without changing the meaning of the case being tested here.";

    struct FakeReader {
        body: &'static str,
        calls: Arc<AtomicUsize>,
        /// How long the read holds the worker before returning.
        delay: Duration,
    }

    impl Reader for FakeReader {
        fn manifest(&self) -> contracts::ToolManifest {
            contracts::ToolManifest {
                name: "webpage_reader".into(),
                description: "fake reader".into(),
                input_schema: serde_json::json!({}),
                tier: Tier::Text,
                side_effect: contracts::SideEffect::ReadsUserState,
            }
        }

        fn kind(&self) -> ReaderKind {
            ReaderKind::WebPage
        }

        fn applies(&self, _: &ReaderContext) -> bool {
            true
        }

        fn read(
            &self,
            _: &ReaderContext,
            _: contracts::Budget,
            _: &Cancel,
        ) -> Result<ReaderReport, protocols::api::ReaderFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(self.delay);
            Ok(ReaderReport::new(
                ReaderKind::WebPage,
                ReaderLocator::url("https://example.com"),
            )
            .content_window(self.body, 16 * 1024))
        }
    }

    fn image_payload() -> ContextPayload {
        ContextPayload {
            sensors: contracts::SensorsPart::default(),
            recorder: contracts::RecorderPart::default(),
            reader: None,
            image: Some(ImagePart {
                media: MediaRef {
                    id: "media-1".into(),
                    kind: MediaKind::Screenshot,
                    location: MediaLocation::Memory,
                    ttl: None,
                    size_bytes: 3,
                    created_at: SystemTime::now(),
                    issues: Vec::new(),
                },
                width: 100,
                height: 100,
                display: 0,
                region: ImageRegion::FullDisplay,
                cursor: None,
                reason: ImageReason::TextTooShort,
                consent: ImageConsent::Fallback,
            }),
            tail: None,
        }
    }

    #[test]
    fn a_job_reads_once_and_the_payload_keeps_the_body() {
        let reader = Arc::new(FakeReader {
            body: LONG_BODY,
            calls: Arc::new(AtomicUsize::new(0)),
            delay: Duration::ZERO,
        });
        let job = ReaderJob::start(
            Arc::new(ReaderRegistry::new(vec![reader.clone()])),
            ReaderContext::default(),
            Vec::new(),
            probe::api::DIALOGUE_BODY_TOKENS,
        );
        let read = job.join().expect("the read finished inside its budget");
        assert_eq!(reader.calls.load(Ordering::SeqCst), 1);

        let mut payload = image_payload();
        apply_read(&mut payload, &read, &always_image_rules(), true, None);
        let part = payload.reader.expect("the body reaches the payload");
        assert_eq!(part.body, LONG_BODY);
        assert_eq!(
            payload.image.expect("image kept").reason,
            ImageReason::UserAsked,
            "a body at the floor is the user's own text, not a failed read"
        );
    }

    fn always_image_rules() -> rules::RuleSet {
        let mut rules = rules::RuleSet::default();
        rules.proactive.image_consent = ImageConsent::Always;
        rules
    }

    #[test]
    fn a_long_body_drops_the_fallback_image() {
        let reader = Arc::new(FakeReader {
            body: LONG_BODY,
            calls: Arc::new(AtomicUsize::new(0)),
            delay: Duration::ZERO,
        });
        let job = ReaderJob::start(
            Arc::new(ReaderRegistry::new(vec![reader])),
            ReaderContext::default(),
            Vec::new(),
            probe::api::DIALOGUE_BODY_TOKENS,
        );
        let read = job.join().expect("the read finished inside its budget");
        let mut payload = image_payload();
        apply_read(&mut payload, &read, &rules::RuleSet::default(), true, None);
        assert!(
            payload.image.is_none(),
            "fallback sends no screen once the body is sufficient"
        );
    }

    #[test]
    fn never_drops_the_image_even_without_a_body() {
        let mut rules = rules::RuleSet::default();
        rules.proactive.image_consent = ImageConsent::Never;
        let mut payload = image_payload();
        apply_bundle(&mut payload, &[], &[], &rules, true, None);
        assert!(payload.image.is_none());
    }

    #[test]
    fn an_explicit_include_keeps_the_image_under_a_never_policy() {
        let mut rules = rules::RuleSet::default();
        rules.proactive.image_consent = ImageConsent::Never;
        let mut payload = image_payload();
        apply_bundle(&mut payload, &[], &[], &rules, true, Some(true));
        let image = payload.image.expect("explicit include keeps the mirror");
        assert_eq!(image.reason, ImageReason::UserAsked);
        assert_eq!(image.consent, ImageConsent::Always);
    }

    #[test]
    fn an_explicit_exclude_drops_the_image_under_an_always_policy() {
        let mut payload = image_payload();
        apply_bundle(
            &mut payload,
            &[],
            &[],
            &always_image_rules(),
            true,
            Some(false),
        );
        assert!(payload.image.is_none());
    }

    #[test]
    fn a_text_only_provider_drops_the_panel_image() {
        let mut payload = image_payload();
        apply_bundle(&mut payload, &[], &[], &always_image_rules(), false, None);
        assert!(
            payload.image.is_none(),
            "the panel mirror must agree with a request that sends no image"
        );
    }

    #[test]
    fn the_question_body_limit_reaches_the_reader() {
        let reader = Arc::new(FakeReader {
            body: LONG_BODY,
            calls: Arc::new(AtomicUsize::new(0)),
            delay: Duration::ZERO,
        });
        let job = ReaderJob::start(
            Arc::new(ReaderRegistry::new(vec![reader])),
            ReaderContext::default(),
            Vec::new(),
            TextBudget::from_tokens(10),
        );
        let read = job.join().expect("the read finished inside its budget");
        let body = probe::api::first_body(&read.evidence)
            .expect("the read produced a body")
            .body;
        assert_eq!(body.chars().count(), 40);
    }

    #[test]
    fn the_rung_reports_the_pre_read_body_for_the_hunt_image_decision() {
        let reader = Arc::new(FakeReader {
            body: LONG_BODY,
            calls: Arc::new(AtomicUsize::new(0)),
            delay: Duration::ZERO,
        });
        let job = ReaderJob::start(
            Arc::new(ReaderRegistry::new(vec![reader])),
            ReaderContext::default(),
            Vec::new(),
            probe::api::DIALOGUE_BODY_TOKENS,
        );
        let rung = reader_port(job).expect("the pre-read supplies a rung");
        assert_eq!(rung.body_tokens(), Some(text_tokens(LONG_BODY)));
    }

    #[test]
    fn the_finished_flag_never_consumes_the_read() {
        let reader = Arc::new(FakeReader {
            body: LONG_BODY,
            calls: Arc::new(AtomicUsize::new(0)),
            delay: Duration::ZERO,
        });
        let job = ReaderJob::start(
            Arc::new(ReaderRegistry::new(vec![reader])),
            ReaderContext::default(),
            Vec::new(),
            probe::api::DIALOGUE_BODY_TOKENS,
        );
        let joined = job.join().expect("the read finished inside its budget");
        assert!(job.is_finished(), "the panel can leave `reading…`");
        assert_eq!(
            job.try_take(),
            Some(joined.clone()),
            "the display check did not take the result"
        );
        assert_eq!(
            job.join_with_grace(LATE_READ_GRACE),
            Some(joined.clone()),
            "the completion task's grace still sees the read"
        );
        assert_eq!(
            job.join(),
            Some(joined),
            "submit can still join the same read"
        );
    }

    #[test]
    fn a_notice_fires_once_the_read_is_stored() {
        let reader = Arc::new(FakeReader {
            body: LONG_BODY,
            calls: Arc::new(AtomicUsize::new(0)),
            delay: Duration::from_millis(100),
        });
        let job = ReaderJob::start(
            Arc::new(ReaderRegistry::new(vec![reader])),
            ReaderContext::default(),
            Vec::new(),
            probe::api::DIALOGUE_BODY_TOKENS,
        );
        // Registered while the reader still runs: the worker fires it after storing, not before.
        // `join` can return before the notice runs, so the channel is what waits for it.
        let seen = Arc::new(Mutex::new(None));
        let notice = Arc::clone(&job);
        let seen_in_notice = Arc::clone(&seen);
        let (ran, ran_rx) = std::sync::mpsc::channel();
        job.on_finished(move || {
            *lock(&seen_in_notice) = Some(notice.is_finished());
            let _ = ran.send(());
        });
        job.join().expect("the read finished inside its budget");
        ran_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the notice runs once the read is stored");
        assert_eq!(
            *lock(&seen),
            Some(true),
            "the panel's emit sees the stored read and can leave `reading…`"
        );
        assert!(
            job.is_finished(),
            "the notice does not consume the result submit still joins"
        );
    }

    #[test]
    fn a_notice_registered_after_the_read_runs_immediately() {
        let reader = Arc::new(FakeReader {
            body: LONG_BODY,
            calls: Arc::new(AtomicUsize::new(0)),
            delay: Duration::ZERO,
        });
        let job = ReaderJob::start(
            Arc::new(ReaderRegistry::new(vec![reader])),
            ReaderContext::default(),
            Vec::new(),
            probe::api::DIALOGUE_BODY_TOKENS,
        );
        let joined = job.join().expect("the read finished inside its budget");
        let fired = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&fired);
        job.on_finished(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(fired.load(Ordering::SeqCst), 1, "no worker left to notify");
        assert_eq!(job.try_take(), Some(joined), "the read is still there");
    }

    #[test]
    fn a_short_body_leaves_the_screenshot_as_the_fallback_reason() {
        let mut payload = image_payload();
        apply_bundle(
            &mut payload,
            &[],
            &[],
            &rules::RuleSet::default(),
            true,
            None,
        );
        assert!(payload.reader.is_none());
        assert_eq!(
            payload.image.expect("image kept").reason,
            ImageReason::TextTooShort
        );
    }

    #[test]
    fn a_timed_out_pre_read_still_carries_the_sample_notes() {
        let reader = Arc::new(FakeReader {
            body: LONG_BODY,
            calls: Arc::new(AtomicUsize::new(0)),
            delay: Duration::ZERO,
        });
        let job = ReaderJob::start(
            Arc::new(ReaderRegistry::new(vec![reader])),
            ReaderContext::default(),
            vec![Issue::new(
                contracts::IssueKind::Failed,
                "the identity read failed",
            )],
            probe::api::DIALOGUE_BODY_TOKENS,
        );
        // The read itself is not waited on: `None` is what a join timeout hands the rung.
        let rung = rung_from(&job, None);
        let outcome = rung
            .port()
            .invoke(
                probe::api::READERS_TOOL,
                &serde_json::json!({}),
                contracts::Budget::default(),
                &Cancel::default(),
            )
            .expect("the ladder runs");
        assert!(
            outcome
                .issues
                .iter()
                .any(|issue| issue.message == "the identity read failed"),
            "the fallback still reports a failed identity read: {:?}",
            outcome.issues
        );
    }

    #[test]
    fn a_retained_read_builds_a_preloaded_rung_without_reading_again() {
        let calls = Arc::new(AtomicUsize::new(0));
        let reader = Arc::new(FakeReader {
            body: LONG_BODY,
            calls: Arc::clone(&calls),
            delay: Duration::ZERO,
        });
        let registry = Arc::new(ReaderRegistry::new(vec![reader]));
        let note = Issue::new(
            contracts::IssueKind::Downgraded,
            "document_reader skipped: live document text was read",
        );
        let job = ReaderJob::start(
            Arc::clone(&registry),
            ReaderContext::default(),
            vec![note.clone()],
            probe::api::DIALOGUE_BODY_TOKENS,
        );
        let rung = reader_port(job).expect("the pre-read supplies a rung");
        assert!(
            rung.retained().is_none(),
            "nothing is retained until the hunt invokes the rung"
        );
        let served = rung
            .port()
            .invoke(
                probe::api::READERS_TOOL,
                &serde_json::json!({}),
                contracts::Budget::default(),
                &Cancel::default(),
            )
            .expect("the pre-read is served");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let retained = rung.retained().expect("the served evidence is retained");
        assert_eq!(retained.evidence, served.evidence);
        assert_eq!(retained.issues, served.issues);

        let follow_up = retained_rung(registry, probe::api::DIALOGUE_BODY_TOKENS, retained.clone());
        assert!(
            follow_up
                .port()
                .catalog()
                .iter()
                .any(|tool| tool.tier == Tier::Text),
            "the follow-up catalog offers the text tier"
        );
        assert_eq!(follow_up.body_tokens(), Some(text_tokens(LONG_BODY)));
        let served_again = follow_up
            .port()
            .invoke(
                probe::api::READERS_TOOL,
                &serde_json::json!({}),
                contracts::Budget::default(),
                &Cancel::default(),
            )
            .expect("the retained evidence is served");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the follow-up serves the look's read without reading again"
        );
        assert_eq!(served_again.evidence, retained.evidence);
        assert_eq!(served_again.issues, retained.issues);
        assert_eq!(follow_up.reported(), Some(served_again.issues.clone()));

        let mut payload = image_payload();
        apply_bundle(
            &mut payload,
            &served_again.evidence,
            &served_again.issues,
            &rules::RuleSet::default(),
            true,
            None,
        );
        apply_bundle(
            &mut payload,
            &served_again.evidence,
            &served_again.issues,
            &rules::RuleSet::default(),
            true,
            None,
        );
        assert_eq!(
            payload.reader.expect("the body reaches the payload").body,
            LONG_BODY
        );
        assert_eq!(
            payload.sensors.capture_issues,
            vec![note.message.clone()],
            "a follow-up's notes merge without repeating"
        );
    }

    #[test]
    fn a_bodyless_pre_read_retains_nothing() {
        let calls = Arc::new(AtomicUsize::new(0));
        let reader = Arc::new(FakeReader {
            body: "",
            calls: Arc::clone(&calls),
            delay: Duration::ZERO,
        });
        let registry = Arc::new(ReaderRegistry::new(vec![reader]));
        let job = ReaderJob::start(
            registry,
            ReaderContext::default(),
            Vec::new(),
            probe::api::DIALOGUE_BODY_TOKENS,
        );
        let rung = reader_port(job).expect("a rung for the ask");
        rung.port()
            .invoke(
                probe::api::READERS_TOOL,
                &serde_json::json!({}),
                contracts::Budget::default(),
                &Cancel::default(),
            )
            .expect("the ladder runs");
        assert!(
            rung.retained().is_none(),
            "a read without a body has nothing for a follow-up to preload"
        );
    }

    #[test]
    fn an_empty_pre_read_still_walks_the_ladder() {
        let reader = Arc::new(FakeReader {
            body: "",
            calls: Arc::new(AtomicUsize::new(0)),
            delay: Duration::ZERO,
        });
        let job = ReaderJob::start(
            Arc::new(ReaderRegistry::new(vec![reader.clone()])),
            ReaderContext::default(),
            vec![Issue::new(
                contracts::IssueKind::Failed,
                "the identity read failed",
            )],
            probe::api::DIALOGUE_BODY_TOKENS,
        );
        let pre = job.join().expect("the pre-read finished");
        assert_eq!(
            pre.evidence.len(),
            1,
            "a reader that found nothing still returns an item, which is why the choice is by body"
        );
        let rung = reader_port(job).expect("a rung for the ask");
        assert!(
            rung.reported().is_none(),
            "nothing is reported before the hunt runs the rung, so a payload update keeps what it had"
        );
        let outcome = rung
            .port()
            .invoke(
                probe::api::READERS_TOOL,
                &serde_json::json!({}),
                contracts::Budget::default(),
                &Cancel::default(),
            )
            .expect("the ladder runs");
        assert_eq!(
            reader.calls.load(Ordering::SeqCst),
            2,
            "a read that found no body leaves the ladder its fallback attempt"
        );
        assert!(
            outcome
                .issues
                .iter()
                .any(|issue| issue.message == "the identity read failed"),
            "the pre-read's notes survive the ladder walk: {:?}",
            outcome.issues
        );
        assert_eq!(
            rung.reported().expect("the invocation is recorded"),
            outcome.issues,
            "the payload takes exactly what the rung reported, not every hunt diagnostic"
        );
    }
}
