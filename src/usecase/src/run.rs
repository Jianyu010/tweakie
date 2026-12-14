//! Running one attempt of a case (spec §6.2): fixtures copied to a temp directory, apps opened and
//! brought forward through a [`Host`], the Recorder running through the OS driver, and at `ask`
//! exactly what the hotkey does (`capture_scene`: snapshot → capture → attach), then the
//! agent and the judge. No keystrokes, no tray UI.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ambient_rt::api::{
    ActTools, ActionGate, BubbleGate, Delivered, HuntInput, Judge, JudgePrompt, Lane, Ledger,
    LookHost, LookInput, LookSignals, Poll, Settlement, ToolDispatchPort, current_body_hash,
    focus_started_at, hunt,
};
use common::Cancel;
use contracts::{
    ActMode, ActionRequest, ActionTarget, AttentionClip, Budget, ContextBundle, ContextPacket,
    Issue, IssueKind, NodeId, NodeRef, SnapshotId, ToolCall, ToolCallId, TweakieTool, Verdict,
};
use driver::{
    Exclusion, OsDriver, PauseReason, SnapshotPublisher, SnapshotResolver, SnapshotStore, WatchId,
};
use engines::api::{Engines, QuietNodeEngine, quiet_rung};
use guard::api::{AuditLog, Guard, PolicyStore};
use inference::api::{JudgeInput, StructuredAgent, judge as judge_call};
use media_manager::api::EvidenceCache;
use model_call::api::{AgentOutput, AgentProvider, AskRequest};
use probe::api::{EvidenceCachePort, capture_scene};
use recorder::api::{FramePolicy, Recorder, RecorderConfig};
use rules::ProactiveRules;

use crate::expect;
use crate::judge;
use crate::live::Live;
use crate::report::{Attempt, Metrics};
use crate::tree::{Case, Step};

/// How long a step waits for its app to come to the front.
const FRONT_TIMEOUT: Duration = Duration::from_secs(8);

/// The proactive event window the harness runs with. The Recorder's retention and the ask
/// snapshot must be the same derived value, as the app does (spec §5.1); the harness constructs
/// the Recorder with the default rules, so the default proactive rules are the same source (#388).
fn attention_window() -> Duration {
    Duration::from_secs(rules::ProactiveRules::default().event_window_secs())
}

/// The interval a proactive case runs with. The rule table's floor is 60 s because it is a
/// user-facing cost trade-off; a case needs a due look inside its wall limit, so it constructs
/// the rules directly with an interval its own open/wait steps already cover.
const LOOK_EVERY_SECS: u64 = 1;

/// How long a `look` step waits for its interval, or for an event inside it, to become due.
const LOOK_WAIT: Duration = Duration::from_secs(5);

/// The look's production pieces for one proactive case. The schedule starts before the first
/// step, as the app's does at launch, so the interval the look carries is the one the case's
/// open/front/wait steps recorded; consent is granted because the case stands in for a user who
/// turned the feature on.
struct LookRun {
    rules: ProactiveRules,
    host: LookHost,
    gate: BubbleGate,
    ledger: Ledger,
}

impl LookRun {
    fn new() -> Self {
        let rules = ProactiveRules {
            enabled: true,
            look_every_secs: LOOK_EVERY_SECS,
            ..ProactiveRules::default()
        };
        let mut gate = BubbleGate::new(rules.clone());
        gate.grant_consent();
        let mut host = LookHost::new(&rules);
        let ledger = Ledger::memory();
        let now = SystemTime::now();
        // A fresh schedule's first check only starts its clock, so this call makes the interval
        // begin now rather than at the look step, after the case's activity is already past it.
        let _ = host.poll(
            &ledger,
            &gate,
            LookInput {
                now,
                signals: LookSignals::default(),
                spans: &[],
                ring_since: now,
                rules: &rules,
                paused: false,
                allowed: true,
                // The case harness has no idle sensor or attention clock; those gates are the
                // production caller's, and `None` here is "no signal" rather than "active".
                idle: None,
                focus_since: None,
                explicit_busy: false,
                epoch: 0,
                target_version: None,
            },
        );
        Self {
            rules,
            host,
            gate,
            ledger,
        }
    }
}

/// The judge port over the answering agent's structured endpoint: the same connection, model
/// and budget the app's proactive look uses (`ui::proactive::InferenceJudge`).
struct LookJudge {
    agent: Arc<dyn StructuredAgent>,
    budget: Budget,
}

impl Judge for LookJudge {
    fn judge(&self, prompt: &JudgePrompt) -> Result<Verdict, Issue> {
        judge_call(
            self.agent.as_ref(),
            &JudgeInput {
                digest: &prompt.digest,
                said_recently: &prompt.said_recently,
            },
            self.budget,
            Cancel::default(),
        )
    }

    fn model(&self) -> Option<String> {
        self.agent.model()
    }
}

/// The apps and the event loop: macOS's `open` and AppleScript in the binary, a fake in tests.
pub trait Host {
    /// Opens `file` in `app` and brings it to the front.
    fn open(&self, app: &str, file: &Path) -> Result<(), String>;
    /// Brings a running app to the front.
    fn front(&self, app: &str) -> Result<(), String>;
    /// The top-level window this run opened for `app`, when the platform names one. A live case
    /// binds only that window: the foreground app alone can be another window of the same app.
    fn launched_window(&self, _app: &str) -> Option<driver::WindowId> {
        None
    }
    /// Closes the documents of `app` at `file`, nothing else of the app. An error is a note on
    /// the attempt, never a hang: macOS asks once for Automation permission before an app can be
    /// told to close a document, and an unanswered prompt must not stall the run.
    fn close(&self, app: &str, file: &Path) -> Result<(), String>;
    /// Waits `for_` while the main run loop turns, so workspace focus changes register.
    fn pump(&self, for_: Duration);
}

/// The agent that answers and the one that judges; `None` means the run stops before them.
pub struct Agents {
    pub answer: Option<Arc<dyn AgentProvider>>,
    pub judge: Option<Arc<dyn AgentProvider>>,
}

pub fn attempt(
    case: &Case,
    repeat: u32,
    driver: &Arc<dyn OsDriver>,
    host: &dyn Host,
    agents: &Agents,
    runtime: &tokio::runtime::Runtime,
) -> Attempt {
    // One wall limit for the whole attempt (spec §5): steps, answer and judge share it.
    let deadline = Instant::now() + Duration::from_secs_f64(case.file.budget_minutes * 60.0);
    // A locked screen or a password prompt is the machine's state, not the case's: nothing can
    // come to the front, and the Recorder rightly records nothing (ADR-0003).
    if let Some(why) = held(driver.as_ref()) {
        return failed(
            repeat,
            &format!("BLOCKED ({why})"),
            None::<String>,
            Metrics::default(),
        );
    }
    if case.file.setup.allow.is_empty()
        || case.file.setup.allow.iter().any(|id| id.trim().is_empty())
    {
        return failed(
            repeat,
            "FAIL",
            Some("setup.allow must list non-blank stable app ids this case may capture".into()),
            Metrics::default(),
        );
    }
    driver.set_allowed_apps(case.file.setup.allow.clone());
    // A neutral name: the path shows up in the captured context (the document path, window
    // titles), and naming the case there would hint at the answer.
    static ATTEMPT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = ATTEMPT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let workdir = std::env::temp_dir().join(format!("files-{}-{n}", std::process::id()));
    let attention_window = attention_window();
    // Start the look's schedule before the recorder and the steps: the case's own activity is
    // then inside the interval, as it would be in the app between two looks.
    let mut look = case.look().is_some().then(LookRun::new);
    let recorder = case.file.setup.recent_activity.then(|| {
        // These cases pin the opt-in visual-memory track: the app's default (`NoFrames`) keeps
        // no earlier screens, while the cases check that `Keyframes` still delivers them (#412).
        let r = Recorder::with_config(
            driver.clone(),
            RecorderConfig {
                frame_policy: FramePolicy::Keyframes,
                ..Default::default()
            },
        );
        // The snapshot below can only narrow what the ring kept, so the retention itself must be
        // the window the harness reads.
        r.set_event_window(attention_window);
        r.start();
        r
    });
    let mut opened: Vec<(String, PathBuf)> = Vec::new();
    let result = steps(
        case,
        driver,
        host,
        &workdir,
        &mut opened,
        recorder.as_ref(),
        deadline,
    );
    // The look judges the ring, so it runs while the recorder is still running; the ask path's
    // capture already happened inside `steps`.
    let looked = match (&result, look.as_mut(), recorder.as_ref()) {
        (Ok(Done::Look), Some(state), Some(recorder)) => Some(look_and_check(
            LookSite {
                case,
                repeat,
                driver,
                host,
                recorder,
                agents,
                deadline,
            },
            state,
        )),
        _ => None,
    };
    if let Some(r) = &recorder {
        r.stop();
    }
    let mut notes = Vec::new();
    for (app, file) in &opened {
        if let Err(e) = host.close(app, file) {
            notes.push(format!("could not close the {app} document: {e}"));
        }
    }
    if let Err(e) = std::fs::remove_dir_all(&workdir) {
        notes.push(format!(
            "left the fixture copies at {} ({e})",
            workdir.display()
        ));
    }
    // The screen locked mid-case: blocked, not failed.
    let locked = if result.is_err() {
        held(driver.as_ref())
    } else {
        None
    };
    if let Some(why) = locked {
        let mut blocked = failed(
            repeat,
            &format!("BLOCKED ({why})"),
            result.err(),
            Metrics::default(),
        );
        blocked.notes = notes;
        return blocked;
    }
    let done = match result {
        Ok(Done::Ask(packet, metrics)) => judge_and_check(
            case,
            repeat,
            Ok((*packet, metrics)),
            agents,
            runtime,
            deadline,
        ),
        Ok(Done::Look) => looked.unwrap_or_else(|| {
            failed(
                repeat,
                "FAIL",
                Some("the look did not run; the case needs `setup.recent_activity`".into()),
                Metrics::default(),
            )
        }),
        // Every deterministic step held itself to its declared outcome; there is no answer to
        // judge and no `[expect]` to evaluate on this path.
        Ok(Done::Checks) => failed(repeat, "PASS", None::<String>, Metrics::default()),
        Err(reason) => judge_and_check(case, repeat, Err(reason), agents, runtime, deadline),
    };
    with_cleanup_notes(done, notes)
}

/// Appends the attempt's cleanup notes to the ones its run produced (the hunt's issues, for
/// example), instead of replacing them (#186 F2).
fn with_cleanup_notes(mut attempt: Attempt, notes: Vec<String>) -> Attempt {
    attempt.notes.extend(notes);
    attempt
}

fn judge_and_check(
    case: &Case,
    repeat: u32,
    result: Result<(ContextPacket, Metrics), String>,
    agents: &Agents,
    runtime: &tokio::runtime::Runtime,
    deadline: Instant,
) -> Attempt {
    let (packet, mut metrics) = match result {
        Ok(done) => done,
        Err(reason) => return failed(repeat, "FAIL", reason, Metrics::default()),
    };

    let checks = expect::evaluate(&case.file.expect, &packet);
    if let Some(bad) = checks.iter().find(|c| !c.passed()) {
        let reason = format!("expect.{} failed", bad.check);
        return Attempt {
            expect: checks,
            ..failed(repeat, "FAIL", reason, metrics)
        };
    }
    let Some(provider) = &agents.answer else {
        let verdict = if case.file.judge.is_some() {
            "BLOCKED (no agent)"
        } else {
            "PASS"
        };
        return Attempt {
            expect: checks,
            ..failed(repeat, verdict, None::<String>, metrics)
        };
    };

    let question = case.question().unwrap_or_default().to_owned();
    let left = || deadline.saturating_duration_since(Instant::now());
    // The same hunt the app runs on submit (#4, slice D/G): the packet captured above is the
    // seed and the screen rung, the Quick lane sets the budget, and the assembler fits it. What
    // the case's judge reads is therefore the production pipeline, not a v0 packet.
    let cache = Arc::new(EvidenceCache::new());
    let cache_session = cache.session();
    let hunted = hunt(
        HuntInput {
            packet: &packet,
            clip: Arc::new(AttentionClip::default()),
            question: &question,
            lane: Lane::Quick,
            supports_images: provider.supports_images(),
            recording: false,
            cache_session,
            previous: None,
            text_floor: contracts::DEFAULT_TEXT_FLOOR,
            readers: None,
            // No pre-read starts this run, so the ladder's replacement rule stands.
            keep_screen: false,
            // No app class exists any more (#417): every app takes the text fallback.
            visual_app: false,
        },
        cache,
        Cancel::default(),
    );
    let hunt_notes: Vec<String> = hunted
        .issues
        .iter()
        .map(|issue| format!("hunt: {}", issue.message))
        .collect();
    let asked = runtime.block_on(ask(provider.as_ref(), &question, hunted.bundle, left()));
    let (first, answer, total, usage) = match asked {
        Ok(done) => done,
        Err(e) => {
            let mut attempt = Attempt {
                expect: checks,
                ..failed(repeat, "FAIL", format!("agent: {e}"), metrics)
            };
            attempt.notes = hunt_notes;
            return attempt;
        }
    };
    metrics.first_token_seconds = first.map(|d| d.as_secs_f64());
    metrics.answer_seconds = Some(total.as_secs_f64());
    if let Some((input, output)) = usage {
        metrics.input_tokens = Some(input);
        metrics.output_tokens = Some(output);
    }

    let Some(rubric) = &case.file.judge else {
        return Attempt {
            repeat,
            verdict: "PASS".into(),
            reason: None,
            expect: checks,
            judge: None,
            answer: Some(answer),
            metrics,
            notes: hunt_notes,
        };
    };
    let Some(judge_agent) = &agents.judge else {
        let mut attempt = Attempt {
            expect: checks,
            answer: Some(answer),
            ..failed(repeat, "BLOCKED (judge)", None::<String>, metrics)
        };
        attempt.notes = hunt_notes;
        return attempt;
    };
    let prompt = judge::prompt(rubric, &question, &answer);
    let graded = runtime
        .block_on(ask(
            judge_agent.as_ref(),
            &prompt,
            ContextBundle::default(),
            left(),
        ))
        .and_then(|(_, reply, _, _)| judge::parse(&reply));
    match graded {
        Ok(score) => {
            let failed_why = judge::failure(&score, rubric);
            Attempt {
                repeat,
                verdict: if failed_why.is_none() { "PASS" } else { "FAIL" }.into(),
                reason: failed_why,
                expect: checks,
                judge: Some(score),
                answer: Some(answer),
                metrics,
                notes: hunt_notes,
            }
        }
        Err(e) => {
            let mut attempt = Attempt {
                expect: checks,
                answer: Some(answer),
                ..failed(repeat, "FAIL", format!("judge: {e}"), metrics)
            };
            attempt.notes = hunt_notes;
            attempt
        }
    }
}

/// Why this machine cannot run a case right now, if it can't.
fn held(driver: &dyn OsDriver) -> Option<&'static str> {
    match driver.capture_pause() {
        Ok(Some(PauseReason::ScreenLocked)) => Some("screen locked"),
        Ok(Some(PauseReason::SecureInput)) => Some("a password field is active"),
        _ => None,
    }
}

fn failed(
    repeat: u32,
    verdict: &str,
    reason: impl Into<Option<String>>,
    metrics: Metrics,
) -> Attempt {
    Attempt {
        repeat,
        verdict: verdict.into(),
        reason: reason.into(),
        expect: Vec::new(),
        judge: None,
        answer: None,
        metrics,
        notes: Vec::new(),
    }
}

/// Where the steps ended: an `ask`'s captured context, or the look the case ends with.
enum Done {
    Ask(Box<ContextPacket>, Metrics),
    /// The case's own `look` step ends the steps; the caller reads its expectation from the case.
    Look,
    /// A case of deterministic checks ended with its last step; each step already held itself
    /// to its declared outcome, so there is no answer to judge.
    Checks,
}

/// Runs the steps up to and including the case's decision step: `ask`'s capture, or the `look`
/// the caller executes against the still-running recorder.
/// What the ask's capture disturbs while it runs (#553): foreground changes and pointer moves,
/// from the driver's listen-only watches. A platform without a watch leaves that count unknown
/// instead of zero, and the input hook never sees keyboard events, so blocked keys stay unknown.
struct Intrusion {
    driver: Arc<dyn OsDriver>,
    focus: Arc<AtomicUsize>,
    moves: Arc<AtomicUsize>,
    focus_watch: Option<WatchId>,
    motion_watch: Option<WatchId>,
}

impl Intrusion {
    fn start(driver: &Arc<dyn OsDriver>) -> Self {
        let focus = Arc::new(AtomicUsize::new(0));
        let moves = Arc::new(AtomicUsize::new(0));
        let counter = focus.clone();
        let focus_watch = driver
            .watch_focus(Arc::new(move |_pid| {
                counter.fetch_add(1, Ordering::Relaxed);
            }))
            .ok();
        let counter = moves.clone();
        let motion_watch = driver
            .watch_motion(Arc::new(move || {
                counter.fetch_add(1, Ordering::Relaxed);
            }))
            .ok();
        Self {
            driver: driver.clone(),
            focus,
            moves,
            focus_watch,
            motion_watch,
        }
    }

    fn focus_changes(&self) -> Option<usize> {
        self.focus_watch.map(|_| self.focus.load(Ordering::Relaxed))
    }

    fn cursor_moves(&self) -> Option<usize> {
        self.motion_watch
            .map(|_| self.moves.load(Ordering::Relaxed))
    }
}

impl Drop for Intrusion {
    fn drop(&mut self) {
        if let Some(watch) = self.focus_watch.take() {
            let _ = self.driver.unwatch_focus(watch);
        }
        if let Some(watch) = self.motion_watch.take() {
            let _ = self.driver.unwatch_motion(watch);
        }
    }
}

fn steps(
    case: &Case,
    driver: &Arc<dyn OsDriver>,
    host: &dyn Host,
    workdir: &Path,
    opened: &mut Vec<(String, PathBuf)>,
    recorder: Option<&Recorder>,
    deadline: Instant,
) -> Result<Done, String> {
    // The same derived window `attempt` gives the Recorder's retention; the snapshot cannot
    // recover events the ring never kept, so both come from one source.
    let attention_window = attention_window();
    std::fs::create_dir_all(workdir).map_err(|e| format!("temp dir: {e}"))?;
    // The work directory's name already carries the process and attempt numbers; reuse it so a
    // copy's name is unique without another argument.
    let tag = workdir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let budget = case.file.budget_minutes;
    // One `act` ladder for the whole case: the same dispatcher, Guard and quiet engine the
    // model's tool call takes, with the run's own policy and audit files under the temp
    // directory and a store that holds no snapshot. A case can therefore prove a refusal — a
    // reference that cannot resolve — on any machine, without a test app (P6, #470).
    let act = act_tools(driver, workdir);
    // Live steps share one ladder for the case: the first one binds to the app in front and
    // copies the case's policy fixture; later steps read and act in the same tree.
    let mut live: Option<Live> = None;
    for (i, step) in case.file.steps.iter().enumerate() {
        // The steps share the attempt's wall limit with the answer and the judge.
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(format!("the {budget} min budget ran out at step {}", i + 1));
        }
        match step {
            Step::Open { app, file } => {
                let source = case.dir.join(file);
                let name = source.file_name().ok_or("fixture has no file name")?;
                // One directory per step, so two fixtures with the same name never collide; the
                // copy's name is unique to this attempt, so a window title that names it can only
                // be the copy, never the user's own file of the same name.
                let dir = workdir.join(format!("{}", i + 1));
                std::fs::create_dir_all(&dir).map_err(|e| format!("temp dir: {e}"))?;
                let copy = dir.join(copy_name(name, &tag, i));
                std::fs::copy(&source, &copy).map_err(|e| format!("copy {file}: {e}"))?;
                host.open(app, &copy)?;
                opened.push((app.clone(), copy));
                wait_front(driver, host, app)?;
            }
            Step::Front(app) => {
                host.front(app)?;
                wait_front(driver, host, app)?;
            }
            Step::Wait(seconds) => host.pump(Duration::from_secs_f64(*seconds).min(left)),
            Step::Snapshot(label) => {
                live_tools(&mut live, case, driver, host, workdir)?
                    .snapshot(label)
                    .map_err(|reason| format!("step {}: {reason}", i + 1))?;
            }
            Step::SnapshotBackground(label) => {
                live_tools(&mut live, case, driver, host, workdir)?
                    .snapshot_background(label)
                    .map_err(|reason| format!("step {}: {reason}", i + 1))?;
            }
            Step::Read {
                snapshot,
                node,
                expect,
                background,
            } => {
                live_tools(&mut live, case, driver, host, workdir)?
                    .read(snapshot, node, expect, *background)
                    .map_err(|reason| format!("step {}: {reason}", i + 1))?;
            }
            Step::Act {
                snapshot,
                node,
                verb,
                value,
                text,
                key,
                direction,
                name,
                role,
                expect_issue,
                expect_contains,
                expect,
                mode,
            } => {
                let mode = match mode.as_deref() {
                    None | Some("inline") => ActMode::Inline,
                    Some("background") => ActMode::Background,
                    Some(other) => {
                        return Err(format!("step {}: unknown act mode `{other}`", i + 1));
                    }
                };
                if case.file.setup.binding.is_some() {
                    live_tools(&mut live, case, driver, host, workdir)?
                        .act(
                            snapshot.as_deref(),
                            node,
                            verb,
                            mode,
                            value.as_deref(),
                            text.as_deref(),
                            key.as_deref(),
                            direction.as_deref(),
                            name.as_deref(),
                            role.as_deref(),
                            expect_issue.as_deref(),
                            expect_contains.as_deref(),
                            expect.as_deref(),
                        )
                        .map_err(|reason| format!("step {}: {reason}", i + 1))?;
                } else {
                    if mode != ActMode::Inline {
                        return Err(format!(
                            "step {}: a background act needs a live case with `setup.binding`",
                            i + 1
                        ));
                    }
                    let snapshot = snapshot.as_deref().ok_or_else(|| {
                        format!("step {}: a refusal act needs a literal `snapshot`", i + 1)
                    })?;
                    let expect_issue = expect_issue.as_deref().ok_or_else(|| {
                        format!("step {}: a refusal act needs `expect_issue`", i + 1)
                    })?;
                    run_act(
                        &act,
                        snapshot,
                        node,
                        verb,
                        value.as_deref(),
                        text.as_deref(),
                        key.as_deref(),
                        direction.as_deref(),
                        name.as_deref(),
                        role.as_deref(),
                        expect_issue,
                    )
                    .map_err(|reason| format!("step {}: {reason}", i + 1))?;
                }
            }
            Step::Windows {
                expect,
                expect_contains,
            } => {
                live_tools(&mut live, case, driver, host, workdir)?
                    .windows(expect, expect_contains.as_deref())
                    .map_err(|reason| format!("step {}: {reason}", i + 1))?;
            }
            Step::Batch {
                snapshot,
                steps,
                expect_issue,
                expect_contains,
                expect,
            } => {
                live_tools(&mut live, case, driver, host, workdir)?
                    .batch(
                        snapshot.as_deref(),
                        steps,
                        expect_issue.as_deref(),
                        expect_contains.as_deref(),
                        expect.as_deref(),
                    )
                    .map_err(|reason| format!("step {}: {reason}", i + 1))?;
            }
            Step::Confirm(expect) => {
                if case.file.setup.binding.is_none() {
                    return Err(format!(
                        "step {}: `confirm` needs a live case with `setup.binding`",
                        i + 1
                    ));
                }
                live_tools(&mut live, case, driver, host, workdir)?
                    .confirm(expect)
                    .map_err(|reason| format!("step {}: {reason}", i + 1))?;
            }
            Step::Ask(_) => {
                // Watches start before the timer, so registering them is not mistaken for
                // intrusion by the capture itself.
                let intrusion = Intrusion::start(driver);
                // Read the app before the capture: afterwards the count could name whichever
                // window the user switched to meanwhile. Without a pid the count stays unknown;
                // a session-wide count would blame other apps' dialogs on this ask.
                let pid = driver.focused_app().ok().and_then(|app| app.pid);
                let started = Instant::now();
                let (packet, clip) = capture_scene(driver.as_ref(), || {
                    recorder.map(|recorder| recorder.snapshot(attention_window))
                });
                let capture_seconds = started.elapsed().as_secs_f64();
                let metrics = Metrics {
                    capture_seconds: Some(capture_seconds),
                    earlier_screens: Some(packet.earlier_frames.len()),
                    clip_frames: clip.as_ref().map(|c| c.frames.len()),
                    focus_changes: intrusion.focus_changes(),
                    cursor_moves: intrusion.cursor_moves(),
                    modal_dialogs: pid.and_then(|pid| driver.modal_dialogs(Some(pid)).ok()),
                    ..Default::default()
                };
                drop(intrusion);
                return Ok(Done::Ask(Box::new(packet), metrics));
            }
            Step::Look { .. } => return Ok(Done::Look),
        }
    }
    if case.checks() {
        return Ok(Done::Checks);
    }
    Err("the case has no `ask` or `look` step".into())
}

/// The case's one live ladder, built on its first live step. The fixture app must be in front
/// by then, so the binding is the window the case opened, never another window of the app.
fn live_tools<'a>(
    live: &'a mut Option<Live>,
    case: &Case,
    driver: &Arc<dyn OsDriver>,
    host: &dyn Host,
    workdir: &Path,
) -> Result<&'a mut Live, String> {
    if live.is_none() {
        let launched = case
            .file
            .setup
            .binding
            .as_deref()
            .and_then(|app| host.launched_window(app));
        *live = Some(Live::open(case, driver, workdir, launched)?);
    }
    live.as_mut()
        .ok_or_else(|| "the live ladder did not build".into())
}

/// Everything the look runs against: the case and the attempt's live environment.
struct LookSite<'a> {
    case: &'a Case,
    repeat: u32,
    driver: &'a Arc<dyn OsDriver>,
    host: &'a dyn Host,
    recorder: &'a Recorder,
    agents: &'a Agents,
    deadline: Instant,
}

/// Runs the proactive case's one look: poll the production host until it is due, make one real
/// structured judge call, settle it as shown, and hold the outcome to the case's expectation.
/// Nothing here re-implements the look: `LookHost` schedules and gates it, `inference::judge`
/// asks it, and the ledger charges it exactly as the app does (#480).
fn look_and_check(site: LookSite<'_>, state: &mut LookRun) -> Attempt {
    let LookSite {
        case,
        repeat,
        driver,
        host,
        recorder,
        agents,
        deadline,
    } = site;
    // The caller runs this only after the steps ended with the case's `look`; load-time shape
    // validation guarantees one exists, so a miss is a harness error, not a result.
    let Some((expect, line_contains)) = case.look() else {
        return failed(
            repeat,
            "FAIL",
            Some("the case has no `look` step".into()),
            Metrics::default(),
        );
    };
    let waited = Instant::now();
    let mut ring = match recorder.look_ring(attention_window()) {
        Some(ring) => ring,
        None => {
            return failed(
                repeat,
                "FAIL",
                Some("the recorder kept no ring; the case needs `setup.recent_activity`".into()),
                Metrics::default(),
            );
        }
    };
    let look = loop {
        if deadline.saturating_duration_since(Instant::now()).is_zero() {
            return failed(
                repeat,
                "FAIL",
                Some(format!(
                    "the {} min budget ran out while waiting for the look",
                    case.file.budget_minutes
                )),
                Metrics::default(),
            );
        }
        let now = SystemTime::now();
        let allowed = driver
            .focused_app()
            .map(|app| matches!(driver.capture_policy().exclusion(&app), Exclusion::Allowed))
            .unwrap_or(false);
        let polled = state.host.poll(
            &state.ledger,
            &state.gate,
            LookInput {
                now,
                signals: LookSignals {
                    events: &ring.events,
                    body_hash: current_body_hash(&ring.spans, focus_started_at(&ring.events)),
                },
                spans: &ring.spans,
                ring_since: ring.since,
                rules: &state.rules,
                paused: ring.paused,
                allowed,
                idle: None,
                focus_since: None,
                explicit_busy: false,
                epoch: 0,
                target_version: None,
            },
        );
        match polled {
            Poll::Due(look) => break *look,
            Poll::NotDue | Poll::InFlight | Poll::Idle | Poll::Settling => {
                if waited.elapsed() >= LOOK_WAIT {
                    return failed(
                        repeat,
                        "FAIL",
                        Some(format!(
                            "the look was not due within {} s; the steps recorded no interval",
                            LOOK_WAIT.as_secs()
                        )),
                        Metrics::default(),
                    );
                }
                host.pump(Duration::from_millis(100));
                ring = match recorder.look_ring(attention_window()) {
                    Some(ring) => ring,
                    None => {
                        return failed(
                            repeat,
                            "FAIL",
                            Some("the recorder lost its ring while waiting".into()),
                            Metrics::default(),
                        );
                    }
                };
            }
            Poll::Paused => {
                return failed(
                    repeat,
                    "BLOCKED (capture paused)",
                    None::<String>,
                    Metrics::default(),
                );
            }
            Poll::Excluded => {
                return failed(
                    repeat,
                    "FAIL",
                    Some("the frontmost app is excluded from capture".into()),
                    Metrics::default(),
                );
            }
            Poll::Gated(decision) => {
                return failed(
                    repeat,
                    "FAIL",
                    Some(format!("the bubble gate refused the look: {decision:?}")),
                    Metrics::default(),
                );
            }
            Poll::OverBudget => {
                return failed(
                    repeat,
                    "FAIL",
                    Some("the proactive call or token cap is spent".into()),
                    Metrics::default(),
                );
            }
            Poll::ExplicitBusy => {
                return failed(
                    repeat,
                    "FAIL",
                    Some("an ask was in progress while the look waited".into()),
                    Metrics::default(),
                );
            }
        }
    };
    // The attempt's remaining wall limit bounds the call too: steps, wait and judge share one
    // `budget_minutes` (spec §5).
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return failed(
            repeat,
            "FAIL",
            Some(format!(
                "the {} min budget ran out before the judge call",
                case.file.budget_minutes
            )),
            Metrics::default(),
        );
    }
    // The look is due: the ring, schedule and gate have done their part, so a machine that cannot
    // judge reports BLOCKED here rather than before the poll. `--no-agent` relies on this to prove
    // the step's plumbing without spending a model call (#480).
    let blocked = |why: String| {
        let mut attempt = failed(
            repeat,
            &format!("BLOCKED ({why})"),
            None::<String>,
            Metrics::default(),
        );
        attempt.notes = vec!["the look came due; no judge call was made".into()];
        attempt
    };
    // The judge is the answering provider's own structured endpoint, the same connection the
    // app's proactive look uses. A subscription login has none, so the attempt is blocked rather
    // than failed: the machine cannot answer this case.
    let agent = match agents.answer.as_ref() {
        Some(provider) => match provider.structured() {
            Ok(agent) => agent,
            Err(issue) => return blocked(format!("no structured judge: {}", issue.message)),
        },
        None => return blocked("no agent".into()),
    };
    let budgets = rules::RuleSet::default().budgets;
    let judge = LookJudge {
        agent,
        budget: Budget {
            // A slow endpoint cannot run past the attempt's deadline either.
            time: Some(Duration::from_secs(budgets.oneshot_model_time_secs.max(1)).min(left)),
            tokens: Some(budgets.oneshot_model_max_tokens.max(1)),
            ..Budget::default()
        },
    };
    let started = Instant::now();
    let result = judge.judge(&look.prompt);
    let latency = started.elapsed();
    let outcome = state.host.settle(
        &look,
        Settlement {
            result,
            model: judge.model(),
            latency_ms: u64::try_from(latency.as_millis()).unwrap_or(u64::MAX),
            ledger: &mut state.ledger,
            gate: &mut state.gate,
            // The case stands in for the decision at the instant the look came due, so a slow
            // endpoint does not turn a successful call into an expired packet. Wall-clock
            // latency is still reported separately.
            at: look.at,
            epoch: look.epoch,
            target_version: look.target_version.clone(),
            reservation: None,
            // The case stands in for the bubble's placement so the decision's line can be
            // checked; the production settle then charges and deduplicates as it would.
            delivery: Delivered::Bubble,
        },
    );
    let metrics = Metrics {
        answer_seconds: Some(latency.as_secs_f64()),
        look_spoke: Some(outcome.spoke()),
        ..Default::default()
    };
    if let Some(issue) = &outcome.issue {
        return Attempt {
            answer: None,
            ..failed(repeat, "FAIL", format!("judge: {}", issue.message), metrics)
        };
    }
    let reason = look_failure(
        expect,
        line_contains,
        outcome.spoke(),
        outcome.line.as_deref(),
    );
    Attempt {
        repeat,
        verdict: if reason.is_none() { "PASS" } else { "FAIL" }.into(),
        reason,
        expect: Vec::new(),
        judge: None,
        answer: outcome.line,
        metrics,
        notes: Vec::new(),
    }
}

/// Why the settled look does not meet the case's expectation, or `None` when it does. The
/// expectation is about the decision, not its wording, unless the case also names substrings.
fn look_failure(
    expect: &str,
    line_contains: &[String],
    spoke: bool,
    line: Option<&str>,
) -> Option<String> {
    let decided = match expect {
        "verdict" => None,
        "spoken" => {
            (!spoke).then(|| "the judge stayed silent; the case expected a bubble".to_owned())
        }
        "silent" => spoke.then(|| "the judge spoke; the case expected silence".to_owned()),
        // Load-time shape validation rejects anything else; treat it as a case error, not a pass.
        other => Some(format!("unknown look expectation `{other}`")),
    };
    if decided.is_some() || line_contains.is_empty() {
        return decided;
    }
    let line = line.unwrap_or_default().to_lowercase();
    let missing: Vec<&str> = line_contains
        .iter()
        .filter(|wanted| !line.contains(&wanted.to_lowercase()))
        .map(String::as_str)
        .collect();
    (!missing.is_empty()).then(|| format!("the spoken line does not contain {missing:?}"))
}

/// The `act` path a case runs: a default-deny policy and an append-only audit log in the run's
/// own directory, the quiet accessibility engine, and a store that holds no snapshot. Nothing
/// here reaches the user's real files or grants; the case's reference cannot resolve, so the
/// call is refused exactly where the model's call would be (P6, #470).
fn act_tools(driver: &Arc<dyn OsDriver>, workdir: &Path) -> ActTools {
    let guard_dir = workdir.join("guard");
    let (policy, note) = PolicyStore::open(guard_dir.join("policy.json"));
    // A missing policy file is the default deny and carries no note; an unreadable one does,
    // and every act the case runs is refused with that issue anyway.
    if let Some(note) = note {
        eprintln!("guard: {}", note.message);
    }
    let guard = Arc::new(Guard::new(
        Arc::new(policy),
        Arc::new(AuditLog::open(guard_dir.join("audit.jsonl"))),
    ));
    let store = Arc::new(SnapshotStore::new());
    let snapshots: Arc<dyn SnapshotResolver> = Arc::clone(&store) as Arc<dyn SnapshotResolver>;
    let publisher: Arc<dyn SnapshotPublisher> = Arc::clone(&store) as Arc<dyn SnapshotPublisher>;
    let engines = Arc::new(Engines::new(
        guard,
        vec![Box::new(QuietNodeEngine::new(
            Arc::clone(driver),
            Arc::clone(&snapshots),
            quiet_rung(),
        ))],
    ));
    let gate = ActionGate::new(Arc::clone(driver), driver.capture_policy(), None);
    ActTools::new(engines, gate, publisher, Arc::new(Mutex::new(None)))
}

/// One `act` through the dispatcher, held to the issue kind the case names (spec §5.1). The
/// target never resolves in a case run, so the call cannot dispatch; the step passes only when
/// the result carries exactly one issue, of that kind. A refusal is one issue by contract, so a
/// second issue of any kind means the result is not the refusal the case claims.
/// Arguments are built exactly as the live path builds them, so a `type`, `key`, scroll or
/// scroll-to case that loads also reaches the engine with the verb's own fields.
#[allow(clippy::too_many_arguments)] // one call site already holds the case's fields
fn run_act(
    tools: &ActTools,
    snapshot: &str,
    node: &str,
    verb: &str,
    value: Option<&str>,
    text: Option<&str>,
    key: Option<&str>,
    direction: Option<&str>,
    name: Option<&str>,
    role: Option<&str>,
    expect_issue: &str,
) -> Result<(), String> {
    let expected: IssueKind =
        serde_json::from_value(serde_json::Value::String(expect_issue.to_owned()))
            .map_err(|_| format!("`expect_issue` {expect_issue:?} is not an issue kind"))?;
    let mut args = serde_json::Map::new();
    if let Some(value) = value {
        args.insert("value".into(), value.into());
    }
    if let Some(text) = text {
        args.insert("text".into(), text.into());
    }
    if let Some(key) = key {
        args.insert("key".into(), key.into());
    }
    if let Some(direction) = direction {
        args.insert("direction".into(), direction.into());
    }
    if let Some(name) = name {
        args.insert("name".into(), name.into());
    }
    if let Some(role) = role {
        args.insert("role".into(), role.into());
    }
    let request = ActionRequest {
        verb: verb.to_owned(),
        target: Some(ActionTarget::Node(NodeRef {
            snapshot: SnapshotId(snapshot.to_owned()),
            node: NodeId(node.to_owned()),
        })),
        args: serde_json::Value::Object(args),
    };
    let call = ToolCall {
        id: ToolCallId("usecase".into()),
        tool: TweakieTool::DesktopAct {
            request,
            mode: ActMode::Inline,
        },
    };
    let result = tools.call(&call, &Cancel::default());
    if result
        .action
        .as_ref()
        .is_some_and(|summary| summary.dispatched)
    {
        return Err(format!("the {verb} act was dispatched; it must be refused"));
    }
    let issue = only_issue(&result.issues, expect_issue)?;
    if issue.kind != expected {
        let kind = serde_json::to_value(issue.kind)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_else(|| format!("{:?}", issue.kind));
        return Err(format!(
            "the act was refused as `{kind}`, not `{expect_issue}`"
        ));
    }
    Ok(())
}

/// The one issue a refusal must carry. A refusal is one issue by contract, so zero issues means
/// the call was not refused and a second issue — of any kind — means the result is more than the
/// refusal the case claims; either way the step fails instead of passing on the first match.
fn only_issue<'a>(issues: &'a [Issue], expect_issue: &str) -> Result<&'a Issue, String> {
    let [issue] = issues else {
        return Err(format!(
            "the act returned {} issues; it must be refused as `{expect_issue}` alone",
            issues.len()
        ));
    };
    Ok(issue)
}

/// The copy's name: the fixture's stem plus the run's tag and the step, same extension. Unique
/// across a run, so a window title that names it can only be the copy, not the user's own file.
fn copy_name(name: &std::ffi::OsStr, tag: &str, step: usize) -> std::ffi::OsString {
    let path = Path::new(name);
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let extension = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    format!("{stem}-{tag}-{}{extension}", step + 1).into()
}

fn wait_front(driver: &Arc<dyn OsDriver>, host: &dyn Host, app: &str) -> Result<(), String> {
    let started = Instant::now();
    let mut last_ask: Option<Instant> = None;
    // Why the last `front` ask failed, if it did. A match on the app name alone is not proof
    // that the launched copy is front — the user's own window of the same app can be.
    let mut last_error = None;
    loop {
        // Ask on the cadence even when the app already matches, so the window the host launched
        // — not just any window of the app — is the one brought forward.
        if last_ask.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
            last_ask = Some(Instant::now());
            last_error = host.front(app).err();
        }
        if last_error.is_none()
            && driver
                .focused_app()
                .ok()
                .is_some_and(|focused| front_is(app, &focused))
        {
            return Ok(());
        }
        if started.elapsed() > FRONT_TIMEOUT {
            return Err(last_error.unwrap_or_else(|| format!("{app} did not come to the front")));
        }
        host.pump(Duration::from_millis(100));
    }
}

/// Whether the frontmost app is `app`: its display name (macOS and Windows), its executable's
/// stem, or its full path. Windows cases name the executable (`notepad.exe`) while the driver
/// reports the version resource's name ("Notepad").
pub(crate) fn front_is(app: &str, focused: &driver::FocusedApp) -> bool {
    // Both separators, because the case tree is checked on Linux too, where `Path` treats only
    // `/` as one and a Windows path's "file name" is the whole string.
    fn key(s: &str) -> String {
        let lower = s.trim().to_lowercase();
        let file = lower.rsplit(['/', '\\']).next().unwrap_or(&lower);
        file.strip_suffix(".exe").unwrap_or(file).to_owned()
    }
    let wanted = key(app);
    if wanted.is_empty() {
        return false;
    }
    focused.name.as_deref().is_some_and(|n| key(n) == wanted)
        || focused.id.as_deref().is_some_and(|id| key(id) == wanted)
}

/// Sends one question with `bundle`; returns time to first text, the whole answer, total time,
/// and the token usage the backend reported, if it did.
pub(crate) async fn ask(
    provider: &dyn AgentProvider,
    question: &str,
    bundle: ContextBundle,
    limit: Duration,
) -> Result<(Option<Duration>, String, Duration, Option<(u64, u64)>), String> {
    ask_request(
        provider,
        AskRequest {
            question: question.to_owned(),
            bundle,
            history: Vec::new(),
        },
        limit,
    )
    .await
}

/// Sends a fully built request (the evaluation's two-turn runs keep the earlier turns and the
/// previous bundle's question on it). Same collection and limit as [`ask`].
pub(crate) async fn ask_request(
    provider: &dyn AgentProvider,
    request: AskRequest,
    limit: Duration,
) -> Result<(Option<Duration>, String, Duration, Option<(u64, u64)>), String> {
    let started = Instant::now();
    let collect = async {
        let mut stream = provider.ask(request);
        let mut first = None;
        let mut text = String::new();
        let mut usage = None;
        while let Some(item) = stream.next().await {
            match item.map_err(|e| e.to_string())? {
                AgentOutput::Text(chunk) => {
                    first.get_or_insert_with(|| started.elapsed());
                    text += &chunk;
                }
                AgentOutput::Status(_) => {}
                // The evaluation asks single-turn; a tool call is not part of this lane (#430).
                AgentOutput::ToolCall(_) => {}
                AgentOutput::Usage {
                    input_tokens,
                    output_tokens,
                } => usage = Some((input_tokens, output_tokens)),
            }
        }
        Ok::<_, String>((first, text, usage))
    };
    let (first, text, usage) = tokio::time::timeout(limit, collect)
        .await
        .map_err(|_| format!("no full answer within {} s", limit.as_secs()))??;
    if text.trim().is_empty() {
        return Err("the answer was empty".into());
    }
    Ok((first, text, started.elapsed(), usage))
}

#[cfg(test)]
mod tests {
    use super::*;
    use driver::*;
    use std::ffi::{OsStr, OsString};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn a_driver_without_watches_leaves_intrusiveness_unknown() {
        let driver: Arc<dyn OsDriver> = Arc::new(UnsupportedDriver);
        let intrusion = Intrusion::start(&driver);
        assert_eq!(intrusion.focus_changes(), None);
        assert_eq!(intrusion.cursor_moves(), None);
        assert_eq!(driver.modal_dialogs(None).ok(), None);
    }

    #[test]
    fn intrusiveness_counts_watched_events_and_releases_the_watches() {
        let mac = Arc::new(FakeMac::default());
        mac.watches.store(true, Ordering::Relaxed);
        let driver: Arc<dyn OsDriver> =
            Arc::new(FakeDriver(mac.clone(), false, CapturePolicy::default()));
        let intrusion = Intrusion::start(&driver);
        let focus = mac.focus_watch.lock().unwrap().clone().unwrap();
        let motion = mac.motion_watch.lock().unwrap().clone().unwrap();
        focus(Some(7));
        motion();
        motion();
        assert_eq!(intrusion.focus_changes(), Some(1));
        assert_eq!(intrusion.cursor_moves(), Some(2));
        drop(intrusion);
        assert_eq!(mac.released.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn cleanup_notes_keep_the_hunts_notes() {
        let mut attempt = failed(1, "FAIL", "nothing".to_string(), Metrics::default());
        attempt.notes.push("hunt: dropped the screen".into());
        let attempt = with_cleanup_notes(attempt, vec!["could not close the document".into()]);
        assert_eq!(
            attempt.notes,
            ["hunt: dropped the screen", "could not close the document"]
        );
    }

    #[test]
    fn a_copy_gets_a_unique_name_and_keeps_its_extension() {
        assert_eq!(
            copy_name(OsStr::new("relation.txt"), "files-7-3", 0),
            OsString::from("relation-files-7-3-1.txt")
        );
        assert_eq!(
            copy_name(OsStr::new("README"), "files-0-0", 1),
            OsString::from("README-files-0-0-2")
        );
    }

    /// A screen where `open`/`front` change the frontmost app, as macOS would.
    #[derive(Default)]
    struct FakeMac {
        front: Mutex<String>,
        opened: Mutex<Vec<String>>,
        closed: Mutex<Vec<String>>,
        /// Whether focus and motion watches are supported; the recorder tests rely on the
        /// default, unsupported, fallback.
        watches: AtomicBool,
        /// The watch callbacks, kept so a test can fire them.
        focus_watch: Mutex<Option<FocusCallback>>,
        motion_watch: Mutex<Option<MotionCallback>>,
        released: AtomicUsize,
    }

    impl Host for FakeMac {
        fn open(&self, app: &str, file: &Path) -> std::result::Result<(), String> {
            assert!(file.is_file(), "opens the copy");
            self.opened.lock().unwrap().push(app.into());
            *self.front.lock().unwrap() = app.into();
            Ok(())
        }
        fn front(&self, app: &str) -> std::result::Result<(), String> {
            *self.front.lock().unwrap() = app.into();
            Ok(())
        }
        fn close(&self, app: &str, _: &Path) -> std::result::Result<(), String> {
            self.closed.lock().unwrap().push(app.into());
            Ok(())
        }
        fn pump(&self, for_: Duration) {
            std::thread::sleep(for_);
        }
    }

    struct FakeDriver(Arc<FakeMac>, bool, CapturePolicy);

    impl OsDriver for FakeDriver {
        fn platform(&self) -> Platform {
            Platform::MacOs
        }
        fn set_allowed_apps(&self, apps: Vec<String>) {
            self.2.set(apps);
        }
        fn capture_policy(&self) -> CapturePolicy {
            self.2.clone()
        }
        fn permissions(&self) -> Vec<PermissionStatus> {
            vec![]
        }
        fn request_permission(&self, _: Permission) -> Result<()> {
            Ok(())
        }
        fn focused_app(&self) -> Result<FocusedApp> {
            let app = self.0.front.lock().unwrap().clone();
            Ok(FocusedApp {
                window_title: Some(format!("{app} window")),
                name: Some(app.clone()),
                id: Some(format!("com.apple.{app}")),
                pid: Some(7),
                ..Default::default()
            })
        }
        fn selected_text(&self, _: Option<&FocusedApp>) -> Result<Option<String>> {
            Ok(None)
        }
        fn browser_url(&self, _: &FocusedApp) -> Result<Option<String>> {
            Ok(None)
        }
        fn cursor(&self) -> Result<CursorPosition> {
            Ok(CursorPosition {
                display: DisplayId(1),
                x: 0.5,
                y: 0.5,
            })
        }
        fn screenshot(&self, _: &ScreenshotRequest) -> Result<Screenshot> {
            let app = self.0.front.lock().unwrap().clone();
            Ok(Screenshot {
                jpeg: app.into_bytes(),
                width: 1,
                height: 1,
                display: DisplayId(1),
                cursor_crop: None,
            })
        }
        fn ui_tree(&self, _: &UiTreeRequest) -> Result<UiNode> {
            Err(DriverError::unsupported("ui_tree", Platform::MacOs))
        }
        fn perform(&self, _: &InputAction) -> Result<()> {
            Ok(())
        }
        fn register_hotkey(&self, _: HotKey, _: HotKeyCallback) -> Result<HotKeyId> {
            Ok(HotKeyId(1))
        }
        fn unregister_hotkey(&self, _: HotKeyId) -> Result<()> {
            Ok(())
        }
        fn secret_get(&self, _: &str) -> Result<Option<String>> {
            Ok(None)
        }
        fn secret_set(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn secret_delete(&self, _: &str) -> Result<()> {
            Ok(())
        }
        fn capture_pause(&self) -> Result<Option<PauseReason>> {
            Ok(self.1.then_some(PauseReason::ScreenLocked))
        }
        fn watch_input(&self, _: InputEventCallback) -> Result<WatchId> {
            Ok(WatchId(1))
        }
        fn watch_focus(&self, on_change: FocusCallback) -> Result<WatchId> {
            if !self.0.watches.load(Ordering::Relaxed) {
                return Err(DriverError::unsupported("watch_focus", self.platform()));
            }
            *self.0.focus_watch.lock().unwrap() = Some(on_change);
            Ok(WatchId(2))
        }
        fn watch_motion(&self, on_move: MotionCallback) -> Result<WatchId> {
            if !self.0.watches.load(Ordering::Relaxed) {
                return Err(DriverError::unsupported("watch_motion", self.platform()));
            }
            *self.0.motion_watch.lock().unwrap() = Some(on_move);
            Ok(WatchId(3))
        }
        fn unwatch_focus(&self, _: WatchId) -> Result<()> {
            self.0.released.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn unwatch_motion(&self, _: WatchId) -> Result<()> {
            self.0.released.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }

    #[test]
    fn an_act_step_is_refused_on_the_issue_kind_it_names() {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("usecase-act-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mac = Arc::new(FakeMac::default());
        let driver: Arc<dyn OsDriver> = Arc::new(FakeDriver(mac, false, CapturePolicy::default()));
        let tools = act_tools(&driver, &dir);
        // The store holds no snapshot, so every ref expires before a rung runs.
        assert!(
            run_act(
                &tools,
                "snapshot-absent",
                "uia:1.1",
                "set-value",
                Some("x"),
                None,
                None,
                None,
                None,
                None,
                "expired"
            )
            .is_ok()
        );
        let wrong = run_act(
            &tools,
            "snapshot-absent",
            "uia:1.1",
            "set-value",
            None,
            None,
            None,
            None,
            None,
            None,
            "ambiguous",
        )
        .unwrap_err();
        assert!(wrong.contains("expired"), "{wrong}");
        assert!(
            run_act(
                &tools,
                "s",
                "n",
                "set-value",
                None,
                None,
                None,
                None,
                None,
                None,
                "gone"
            )
            .is_err()
        );
        // A scroll-to case keeps its name and direction on the refusal path too.
        assert!(
            run_act(
                &tools,
                "snapshot-absent",
                "uia:1.1",
                "scroll-to",
                None,
                None,
                None,
                Some("down"),
                Some("Target"),
                Some("ListItem"),
                "expired"
            )
            .is_ok()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_look_expectation_judges_the_decision_and_optional_wording() {
        assert_eq!(look_failure("verdict", &[], false, None), None);
        assert_eq!(
            look_failure("verdict", &[], true, Some("Due tomorrow")),
            None
        );
        assert!(look_failure("spoken", &[], false, None).is_some());
        assert_eq!(look_failure("silent", &[], false, None), None);
        assert!(look_failure("silent", &[], true, Some("Due tomorrow")).is_some());
        assert_eq!(
            look_failure(
                "spoken",
                &["due".into(), "TOMORROW".into()],
                true,
                Some("Due tomorrow")
            ),
            None,
            "substrings are case-insensitive"
        );
        let missing = look_failure(
            "verdict",
            &["tomorrow".into(), "12 December".into()],
            true,
            Some("Due tomorrow at noon"),
        )
        .unwrap();
        assert!(missing.contains("12 December"), "{missing}");
        assert!(
            look_failure("mystery", &[], false, None)
                .unwrap()
                .contains("unknown"),
            "an unknown expectation is a case error, not a pass"
        );
    }

    #[test]
    fn a_refusal_must_be_exactly_one_issue_of_the_named_kind() {
        let expired = Issue::new(IssueKind::Expired, "the node reference expired");
        assert!(only_issue(&[], "expired").is_err());
        assert_eq!(
            only_issue(std::slice::from_ref(&expired), "expired")
                .unwrap()
                .kind,
            IssueKind::Expired
        );
        let two = [expired, Issue::new(IssueKind::PermissionDenied, "no grant")];
        let wrong = only_issue(&two, "expired").unwrap_err();
        assert!(wrong.contains("2 issues"), "{wrong}");
    }

    #[test]
    fn before_switch_passes_its_deterministic_checks_without_an_agent() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../usecases");
        let case = crate::tree::load(&root)
            .unwrap()
            .into_iter()
            .find(|c| c.id() == "recent-activity/before-switch")
            .unwrap();
        let mac = Arc::new(FakeMac::default());
        let policy = CapturePolicy::default();
        policy.set(vec![
            "com.apple.textedit".into(),
            "com.apple.preview".into(),
        ]);
        let driver: Arc<dyn OsDriver> = Arc::new(FakeDriver(mac.clone(), false, policy));
        let agents = Agents {
            answer: None,
            judge: None,
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let a = attempt(&case, 1, &driver, mac.as_ref(), &agents, &rt);
        assert!(
            a.expect.iter().all(|c| c.passed()) && !a.expect.is_empty(),
            "{:#?}",
            a.expect
        );
        assert_eq!(
            a.verdict, "BLOCKED (no agent)",
            "it has a judge, which needs an agent"
        );
        // One or two: the switch to Preview has an earlier screen only when the keyframe sampler
        // caught a TextEdit screen first, which depends on timing. The case's own checks (at
        // least one, and the newest shows Preview) passed above.
        assert!(
            matches!(a.metrics.earlier_screens, Some(1 | 2)),
            "{:?}",
            a.metrics.earlier_screens
        );
        assert_eq!(*mac.opened.lock().unwrap(), ["TextEdit", "Preview"]);
        assert_eq!(
            *mac.closed.lock().unwrap(),
            ["TextEdit", "Preview"],
            "only what it opened"
        );
    }

    #[test]
    fn an_app_matches_by_name_or_executable() {
        let focused = |name: Option<&str>, id: Option<&str>| driver::FocusedApp {
            name: name.map(str::to_owned),
            id: id.map(str::to_owned),
            ..Default::default()
        };
        let notepad = focused(Some("Notepad"), Some(r"C:\Windows\System32\notepad.exe"));
        assert!(front_is("Notepad", &notepad));
        assert!(front_is("notepad.exe", &notepad));
        assert!(front_is(r"C:\Windows\System32\NOTEPAD.EXE", &notepad));
        let edge = focused(Some("Microsoft Edge"), Some(r"C:\Edge\msedge.exe"));
        assert!(front_is("Microsoft Edge", &edge));
        assert!(front_is("msedge.exe", &edge));
        assert!(front_is("C:/Edge/MSEDGE.EXE", &edge));
        assert!(!front_is("chrome.exe", &edge));
        assert!(!front_is("", &edge));
    }

    #[test]
    fn a_case_without_a_usable_allowlist_fails_before_opening_anything() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../usecases");
        for allow in [vec![], vec!["  ".into()]] {
            let mut case = crate::tree::load(&root)
                .unwrap()
                .into_iter()
                .find(|c| c.id() == "recent-activity/before-switch")
                .unwrap();
            case.file.setup.allow = allow;
            let mac = Arc::new(FakeMac::default());
            let driver: Arc<dyn OsDriver> =
                Arc::new(FakeDriver(mac.clone(), false, CapturePolicy::default()));
            let agents = Agents {
                answer: None,
                judge: None,
            };
            let rt = tokio::runtime::Runtime::new().unwrap();
            let attempt = attempt(&case, 1, &driver, mac.as_ref(), &agents, &rt);
            assert_eq!(attempt.verdict, "FAIL");
            assert!(
                attempt
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("setup.allow"))
            );
            assert!(mac.opened.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn a_locked_screen_blocks_the_case_instead_of_failing_it() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../usecases");
        let case = crate::tree::load(&root)
            .unwrap()
            .into_iter()
            .find(|c| c.id() == "read-screen/picture-subject")
            .unwrap();
        let mac = Arc::new(FakeMac::default());
        let driver: Arc<dyn OsDriver> =
            Arc::new(FakeDriver(mac.clone(), true, CapturePolicy::default()));
        let agents = Agents {
            answer: None,
            judge: None,
        };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let a = attempt(&case, 1, &driver, mac.as_ref(), &agents, &rt);
        assert_eq!(a.verdict, "BLOCKED (screen locked)");
        assert!(mac.opened.lock().unwrap().is_empty(), "nothing is opened");
    }
}
