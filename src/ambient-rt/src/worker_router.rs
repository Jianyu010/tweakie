//! The WorkerRouter (#196, RFC #198): schedules ambient analysis work per theme session.
//! Each theme is a serial actor — its tasks execute in submission order, so per-theme
//! state never races — while different themes run concurrently on a small thread pool
//! bounded by a global semaphore ([`WorkerConfig::max_concurrency`], default 2).
//! Submitting a task whose `(theme, fingerprint)` is already in flight cancels the
//! superseded run through `common::Cancel` (latest-wins); a superseded task's result is
//! discarded, never surfaced. Completed work comes back tagged with its theme and task id.
//!
//! std-only: a fixed pool of worker threads, a shared scheduler, and one result channel.
//! Tests drive a fake executor behind a factory, so no thread ever makes a real model
//! call and waits are condition-based (barriers, flags), never real sleeps.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use common::Cancel;
use contracts::{Issue, IssueKind, ThemeSessionId};

/// Identifies one submitted task; it rides on the result so the caller correlates it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TaskId(pub u64);

/// What the pool hands an executor: the identity of the run plus the payload to analyse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSpec {
    pub task_id: TaskId,
    pub theme: ThemeSessionId,
    pub fingerprint: String,
    pub payload: String,
}

/// A finished run, as surfaced to the caller. Cancelled and superseded tasks never
/// produce one — only completions that were still wanted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskOutcome<Output> {
    pub task_id: TaskId,
    pub theme: ThemeSessionId,
    pub fingerprint: String,
    pub output: Output,
}

/// A run that finished with an error that was not cancellation: the executor's note
/// (`Issue`) is surfaced so a caller can tell failure from "still running".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskFailure {
    pub task_id: TaskId,
    pub theme: ThemeSessionId,
    pub fingerprint: String,
    pub issue: Issue,
}

/// What the result channel carries: one report per finished run that was still wanted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskReport<Output> {
    Completed(TaskOutcome<Output>),
    Failed(TaskFailure),
}

/// The pluggable unit of work. One instance is built per theme from the factory the
/// [`WorkerRouter`] was given, so a theme's executor is its actor state: it only ever
/// runs that theme's tasks, serially, and never sees another theme. The implementation
/// polls `cancel` and returns early with `IssueKind::Cancelled` when superseded; a panic
/// is caught by the pool and reported as a `Failed` report, never as a wedged theme.
pub trait TaskExecutor: Send + 'static {
    type Output: Send + 'static;
    fn run(&mut self, spec: &TaskSpec, cancel: Cancel) -> Result<Self::Output, Issue>;
}

/// The pool's shape. `max_concurrency` is the global semaphore: at most this many themes
/// run analysis at once, whatever arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkerConfig {
    pub max_concurrency: usize,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self { max_concurrency: 2 }
    }
}

struct QueuedTask {
    spec: TaskSpec,
    cancel: Cancel,
}

struct Shared<E: TaskExecutor> {
    /// Per-theme mailbox, keyed by the session id's string; one entry per live theme, FIFO.
    /// `ThemeSessionId` carries no `Hash` (it is a contract type), so the key is its value.
    queues: Mutex<HashMap<String, VecDeque<QueuedTask>>>,
    /// Signalled on submit, completion and shutdown.
    work_available: Condvar,
    /// Theme ids with a task currently running on a worker. A theme is here iff its
    /// mailbox head is being executed, which is what serializes a theme's tasks.
    running_themes: Mutex<HashSet<String>>,
    /// In-flight runs by `(theme, fingerprint)`, with the token a newer submit cancels.
    in_flight: Mutex<HashMap<(String, String), (TaskId, Cancel)>>,
    /// One executor per theme — the actor state; created from `factory` on the theme's
    /// first task. A theme's tasks are serial, so its executor never runs concurrently
    /// with itself and never sees another theme.
    executors: Mutex<HashMap<String, Arc<Mutex<E>>>>,
    /// Builds a theme's executor on first use.
    factory: Arc<dyn Fn() -> E + Send + Sync>,
    stop: AtomicBool,
}

/// The result channel's sender side, shared with the workers; `None` once shut down.
type ResultTx<Output> = Arc<Mutex<Option<std::sync::mpsc::Sender<TaskReport<Output>>>>>;

/// Schedules per-theme analysis. `submit` is non-blocking; results are polled through
/// [`WorkerRouter::next_result`] / [`WorkerRouter::wait_result`]. `shutdown` joins every
/// worker, so no thread and no channel outlives the router.
pub struct WorkerRouter<E: TaskExecutor> {
    shared: Arc<Shared<E>>,
    workers: Vec<JoinHandle<()>>,
    /// Held to complete on shutdown, so late completions cannot send into a dead channel
    /// and the receiver side sees a clean close.
    result_tx: ResultTx<E::Output>,
    result_rx: std::sync::mpsc::Receiver<TaskReport<E::Output>>,
    next_task_id: u64,
}

impl<E: TaskExecutor> WorkerRouter<E> {
    /// Spawns the worker pool (at least one worker even for a zero config) and prepares
    /// per-theme executors built from `factory` on each theme's first task.
    pub fn new<F>(config: WorkerConfig, factory: F) -> Self
    where
        F: Fn() -> E + Send + Sync + 'static,
    {
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let result_tx = Arc::new(Mutex::new(Some(result_tx)));
        let shared = Arc::new(Shared {
            queues: Mutex::new(HashMap::new()),
            work_available: Condvar::new(),
            running_themes: Mutex::new(HashSet::new()),
            in_flight: Mutex::new(HashMap::new()),
            executors: Mutex::new(HashMap::new()),
            factory: Arc::new(factory),
            stop: AtomicBool::new(false),
        });
        let worker_count = config.max_concurrency.max(1);
        let workers = (0..worker_count)
            .map(|_| {
                let shared = Arc::clone(&shared);
                let result_tx = Arc::clone(&result_tx);
                std::thread::spawn(move || worker_loop(&shared, &result_tx))
            })
            .collect();
        Self {
            shared,
            workers,
            result_tx,
            result_rx,
            next_task_id: 0,
        }
    }

    /// Queues `payload` for `theme`. When the same `(theme, fingerprint)` is already
    /// in flight, that run is cancelled and its result discarded (latest-wins); queued
    /// duplicates of the fingerprint are dropped the same way.
    pub fn submit(
        &mut self,
        theme: ThemeSessionId,
        fingerprint: impl Into<String>,
        payload: impl Into<String>,
    ) -> Result<TaskId, Issue> {
        if self.shared.stop.load(Ordering::Relaxed) {
            return Err(Issue::new(
                IssueKind::Failed,
                "worker-router.submit: the router is shut down",
            ));
        }
        self.next_task_id += 1;
        let spec = TaskSpec {
            task_id: TaskId(self.next_task_id),
            theme: theme.clone(),
            fingerprint: fingerprint.into(),
            payload: payload.into(),
        };
        let key = (theme.0.clone(), spec.fingerprint.clone());
        let task_id = spec.task_id;

        // Latest-wins: cancel the in-flight run with the same key, if it is a different task.
        {
            let in_flight = self.shared.in_flight.lock().unwrap();
            if let Some((running_id, cancel)) = in_flight.get(&key)
                && *running_id != spec.task_id
            {
                cancel.cancel();
            }
        }
        // Drop queued duplicates of the fingerprint; they are superseded before they ran.
        {
            let mut queues = self.shared.queues.lock().unwrap();
            let queue = queues.entry(theme.0.clone()).or_default();
            queue.retain(|queued| {
                let keep = queued.spec.fingerprint != spec.fingerprint;
                if !keep {
                    queued.cancel.cancel();
                }
                keep
            });
            let cancel = Cancel::default();
            self.shared
                .in_flight
                .lock()
                .unwrap()
                .insert(key, (spec.task_id, cancel.clone()));
            queue.push_back(QueuedTask { spec, cancel });
            self.shared.work_available.notify_one();
        }
        Ok(task_id)
    }

    /// A finished run's report when one is ready, without blocking: `Completed` or
    /// `Failed`. Cancelled and superseded runs never produce a report.
    pub fn next_result(&self) -> Option<TaskReport<E::Output>> {
        self.result_rx.try_recv().ok()
    }

    /// Blocks until a report arrives or the pool is shut down and drained.
    pub fn wait_result(&self) -> Option<TaskReport<E::Output>> {
        self.result_rx.recv().ok()
    }

    /// Drops a theme's executor so a retired theme session releases its state; the
    /// runtime calls this with the ids `ThemeRouter::reap` returned. A theme with a
    /// running or queued task is left alone — its next task would otherwise rebuild
    /// state mid-flight.
    pub fn retire(&mut self, theme: ThemeSessionId) {
        // Lock order matters: the scheduler holds `queues` while it takes `running_themes`,
        // so this must too — never the reverse — or a reap beside a busy worker can
        // deadlock the pool.
        let queues = self.shared.queues.lock().unwrap();
        let active = self
            .shared
            .running_themes
            .lock()
            .unwrap()
            .contains(&theme.0)
            || queues.get(&theme.0).is_some_and(|queue| !queue.is_empty());
        if active {
            return;
        }
        self.shared
            .executors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&theme.0);
    }

    /// Stops the workers (queued work is abandoned, in-flight runs are cancelled), joins
    /// every thread and closes the result channel: no dangling senders, no live thread.
    pub fn shutdown(&mut self) {
        {
            let in_flight = self.shared.in_flight.lock().unwrap();
            for (_, cancel) in in_flight.values() {
                cancel.cancel();
            }
        }
        self.shared.stop.store(true, Ordering::Relaxed);
        {
            let _queues = self.shared.queues.lock().unwrap();
            self.shared.work_available.notify_all();
        }
        self.result_tx.lock().unwrap().take();
        // The loop catches executor panics, so a join error means the worker itself
        // panicked outside the run; the router is shutting down either way, and Drop
        // must never panic.
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

impl<E: TaskExecutor> Drop for WorkerRouter<E> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Runs one task on its theme's executor. The executor is created from the factory on
/// the theme's first task; a panicking factory or run becomes a `Failed` note, never an
/// unwind into the scheduler, and the executor maps tolerate a poisoned lock so one bad
/// theme cannot take down every worker.
fn run_task<E: TaskExecutor>(shared: &Shared<E>, task: &QueuedTask) -> Result<E::Output, Issue> {
    let executor = {
        let mut executors = shared
            .executors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match executors.get(&task.spec.theme.0) {
            Some(executor) => Arc::clone(executor),
            None => {
                let created =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (shared.factory)()))
                        .map_err(|_| {
                        Issue::new(
                            IssueKind::Failed,
                            "worker-router: the executor factory panicked",
                        )
                    })?;
                let executor = Arc::new(Mutex::new(created));
                executors.insert(task.spec.theme.0.clone(), Arc::clone(&executor));
                executor
            }
        }
    };
    let mut executor = executor
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        executor.run(&task.spec, task.cancel.clone())
    }))
    .unwrap_or_else(|_| {
        Err(Issue::new(
            IssueKind::Failed,
            "worker-router: the executor panicked",
        ))
    })
}

fn worker_loop<E: TaskExecutor>(shared: &Shared<E>, result_tx: &ResultTx<E::Output>) {
    loop {
        let task = {
            let mut queues = shared.queues.lock().unwrap();
            loop {
                if shared.stop.load(Ordering::Relaxed) {
                    return;
                }
                if let Some((theme, queued)) = queues
                    .iter_mut()
                    .filter(|(theme, queue)| {
                        !queue.is_empty() && !shared.running_themes.lock().unwrap().contains(*theme)
                    })
                    .min_by_key(|(theme, _)| (*theme).clone())
                    .map(|(theme, queue)| (theme.clone(), queue.pop_front().unwrap()))
                {
                    shared.running_themes.lock().unwrap().insert(theme.clone());
                    // Keep the mailbox so a submit during the run can still enqueue behind it.
                    if queues.get(&theme).is_some_and(|q| q.is_empty()) {
                        queues.remove(&theme);
                    }
                    break queued;
                }
                queues = shared.work_available.wait(queues).unwrap();
            }
        };

        let output = run_task(shared, &task);

        // Latest-wins bookkeeping and the cancellation decision happen under one lock,
        // after the run: a run surfaces a report only if it is still the registered task
        // for its key when it finishes, and the token is re-read after that check so a
        // cancel that landed with it cannot be missed. Once the entry is removed, no new
        // cancel can target this run.
        let registered = {
            let key = (task.spec.theme.0.clone(), task.spec.fingerprint.clone());
            let mut in_flight = shared.in_flight.lock().unwrap();
            let registered = in_flight
                .get(&key)
                .is_some_and(|(id, _)| *id == task.spec.task_id);
            if registered {
                in_flight.remove(&key);
            }
            registered
        };
        shared
            .running_themes
            .lock()
            .unwrap()
            .remove(&task.spec.theme.0);
        shared.work_available.notify_one();

        let was_cancelled = !registered
            || task.cancel.is_cancelled()
            || shared.stop.load(Ordering::Relaxed)
            || matches!(&output, Err(issue) if issue.kind == IssueKind::Cancelled);

        if !was_cancelled {
            let report = match output {
                Ok(output) => TaskReport::Completed(TaskOutcome {
                    task_id: task.spec.task_id,
                    theme: task.spec.theme.clone(),
                    fingerprint: task.spec.fingerprint.clone(),
                    output,
                }),
                Err(issue) => TaskReport::Failed(TaskFailure {
                    task_id: task.spec.task_id,
                    theme: task.spec.theme.clone(),
                    fingerprint: task.spec.fingerprint.clone(),
                    issue,
                }),
            };
            if let Some(tx) = result_tx.lock().unwrap().as_ref()
                && tx.send(report).is_err()
            {
                return; // the router is gone; nothing left to report to
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize};
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use std::time::Duration;

    /// A deterministic pool whose every side effect lands in shared counters the test
    /// reads back. No sleeps: waits are condition spins with a bounded iteration count,
    /// and cross-theme rendezvous uses real `Barrier`s.
    #[derive(Clone)]
    struct FakeState {
        /// Serial-number every run takes on entry, and releases on exit; a theme running
        /// twice concurrently would show as a serial of 2.
        serial: Arc<AtomicUsize>,
        /// Highest serial observed; per-theme serialization means it never exceeds 1
        /// when only one theme runs.
        max_serial: Arc<AtomicUsize>,
        /// (theme, task_id) of every started run, in start order.
        started: Arc<Mutex<Vec<(String, u64)>>>,
        /// (theme, task_id) of every finished run, in finish order.
        finished: Arc<Mutex<Vec<(String, u64)>>>,
        /// Runs asked to wait until `release` reaches their ticket, then finish.
        gated: bool,
        release: Arc<AtomicU64>,
        started_count: Arc<AtomicUsize>,
        /// Set when a run observes its own cancellation.
        saw_cancel: Arc<AtomicBool>,
        /// When set, the first two runs rendezvous here — a reusable arrival count, so a
        /// later run sees the rendezvous already satisfied and passes through.
        rendezvous: Option<Arc<AtomicUsize>>,
        /// Every run fails with this note (failures must surface, not vanish).
        fail: bool,
        /// A run whose payload equals this panics (a panic must not wedge the theme).
        panic_payload: Option<String>,
        /// (theme, executor instance id) of every run, to prove per-theme executors.
        executor_ids: Arc<Mutex<Vec<(String, u64)>>>,
        /// Issues the next executor's instance id.
        next_instance: Arc<AtomicUsize>,
    }

    struct FakeExecutor {
        state: FakeState,
        instance_id: u64,
    }

    impl TaskExecutor for FakeExecutor {
        type Output = String;

        fn run(&mut self, spec: &TaskSpec, cancel: Cancel) -> Result<Self::Output, Issue> {
            let theme = spec.theme.0.clone();
            let id = spec.task_id.0;
            {
                let serial = self.state.serial.fetch_add(1, Ordering::SeqCst) + 1;
                let mut max = self.state.max_serial.load(Ordering::SeqCst);
                while serial > max {
                    match self.state.max_serial.compare_exchange(
                        max,
                        serial,
                        Ordering::SeqCst,
                        Ordering::SeqCst,
                    ) {
                        Ok(_) => break,
                        Err(current) => max = current,
                    }
                }
                self.state.started.lock().unwrap().push((theme.clone(), id));
                self.state
                    .executor_ids
                    .lock()
                    .unwrap()
                    .push((theme.clone(), self.instance_id));
                self.state.started_count.fetch_add(1, Ordering::SeqCst);
            }
            if self.state.panic_payload.as_deref() == Some(spec.payload.as_str()) {
                panic!("injected executor panic for {theme}/{id}");
            }
            let result = (|| {
                if let Some(arrived) = &self.state.rendezvous {
                    // Both first runs wait until the other is on the pool; later runs
                    // find the count already at two and pass straight through.
                    arrived.fetch_add(1, Ordering::SeqCst);
                    spin_until(|| arrived.load(Ordering::SeqCst) >= 2);
                }
                if self.state.gated {
                    let ticket = id; // tickets are submission order within a theme
                    let mut spins = 0;
                    while self.state.release.load(Ordering::SeqCst) < ticket {
                        if cancel.is_cancelled() {
                            self.state.saw_cancel.store(true, Ordering::SeqCst);
                            return Err(Issue::new(IssueKind::Cancelled, "superseded"));
                        }
                        spins += 1;
                        if spins > 10_000_000 {
                            panic!("gate never released for task {id}");
                        }
                        std::hint::spin_loop();
                    }
                }
                if cancel.is_cancelled() {
                    self.state.saw_cancel.store(true, Ordering::SeqCst);
                    return Err(Issue::new(IssueKind::Cancelled, "superseded"));
                }
                if self.state.fail {
                    return Err(Issue::new(IssueKind::Failed, "analysis failed"));
                }
                Ok(format!("done-{theme}-{id}"))
            })();
            self.state.serial.fetch_sub(1, Ordering::SeqCst);
            self.state.finished.lock().unwrap().push((theme, id));
            result
        }
    }

    fn state() -> FakeState {
        FakeState {
            serial: Arc::new(AtomicUsize::new(0)),
            max_serial: Arc::new(AtomicUsize::new(0)),
            started: Arc::new(Mutex::new(Vec::new())),
            finished: Arc::new(Mutex::new(Vec::new())),
            gated: false,
            release: Arc::new(AtomicU64::new(u64::MAX)),
            started_count: Arc::new(AtomicUsize::new(0)),
            saw_cancel: Arc::new(AtomicBool::new(false)),
            rendezvous: None,
            fail: false,
            panic_payload: None,
            executor_ids: Arc::new(Mutex::new(Vec::new())),
            next_instance: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn spin_until(cond: impl Fn() -> bool) {
        let mut spins = 0;
        while !cond() {
            spins += 1;
            if spins > 10_000_000 {
                panic!("condition never met");
            }
            std::hint::spin_loop();
        }
    }

    fn theme(name: &str) -> ThemeSessionId {
        ThemeSessionId(name.into())
    }

    fn pool(config: WorkerConfig, state: &FakeState) -> WorkerRouter<FakeExecutor> {
        let state = state.clone();
        WorkerRouter::new(config, move || FakeExecutor {
            state: state.clone(),
            instance_id: state.next_instance.fetch_add(1, Ordering::SeqCst) as u64 + 1,
        })
    }

    /// Unwrap a report that must be a completion.
    fn expect_done(report: TaskReport<String>) -> TaskOutcome<String> {
        match report {
            TaskReport::Completed(outcome) => outcome,
            TaskReport::Failed(failure) => panic!("expected a completion, got {failure:?}"),
        }
    }

    #[test]
    fn one_themes_tasks_run_in_submission_order_while_another_theme_interleaves() {
        let mut st = state();
        st.gated = true;
        st.release.store(0, Ordering::SeqCst);
        let mut router = pool(WorkerConfig { max_concurrency: 2 }, &st);

        // Two themes interleave: A blocks until B's first run has started, so A's tasks
        // would reorder if the mailbox did not serialize them.
        for id in 1..=4 {
            router
                .submit(theme("a"), format!("f{id}"), format!("payload-{id}"))
                .unwrap();
        }
        for id in 1..=2 {
            router
                .submit(theme("b"), format!("f{id}"), format!("payload-{id}"))
                .unwrap();
        }

        // Let A's runs finish one at a time, in order; B proceeds freely.
        spin_until(|| st.started_count.load(Ordering::SeqCst) >= 2);
        for ticket in 1..=4u64 {
            st.release.store(ticket, Ordering::SeqCst);
            spin_until(|| {
                st.finished
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(t, _)| t == "a")
                    .count()
                    >= ticket as usize
            });
        }
        // Release B.
        st.release.store(u64::MAX, Ordering::SeqCst);
        spin_until(|| st.finished.lock().unwrap().len() == 6);

        let a_order = st
            .finished
            .lock()
            .unwrap()
            .iter()
            .filter(|(t, _)| t == "a")
            .map(|(_, id)| *id)
            .collect::<Vec<_>>();
        assert_eq!(
            a_order,
            vec![1, 2, 3, 4],
            "theme a must finish in submission order"
        );
        assert!(
            st.max_serial.load(Ordering::SeqCst) >= 2,
            "two themes ran concurrently"
        );
        // Every one of the six results arrives, tagged with its theme and task id.
        let mut results = Vec::new();
        for _ in 0..6 {
            results.push(expect_done(
                router.wait_result().expect("all six tasks complete"),
            ));
        }
        spin_until(|| st.started_count.load(Ordering::SeqCst) == st.finished.lock().unwrap().len());
        assert!(router.next_result().is_none());
        assert!(
            results
                .iter()
                .all(|o| o.output == format!("done-{}-{}", o.theme.0, o.task_id.0))
        );
        router.shutdown();
    }

    #[test]
    fn cross_theme_concurrency_reaches_but_never_exceeds_the_limit() {
        let mut st = state();
        st.gated = true;
        st.release.store(0, Ordering::SeqCst);
        // Two themes rendezvous on arrival: both are on the pool simultaneously.
        let st2 = {
            let mut s = st.clone();
            s.rendezvous = Some(Arc::new(AtomicUsize::new(0)));
            s
        };
        let mut router = pool(WorkerConfig { max_concurrency: 2 }, &st2);

        for name in ["x", "y", "z"] {
            router.submit(theme(name), "f1", "payload").unwrap();
        }

        // Exactly two start; the third waits for a slot.
        spin_until(|| st.started_count.load(Ordering::SeqCst) == 2);
        assert_eq!(
            st.max_serial.load(Ordering::SeqCst),
            2,
            "the limit is reached but not exceeded"
        );

        // Free one slot: exactly one more run starts.
        st.release.store(1, Ordering::SeqCst);
        spin_until(|| !st.finished.lock().unwrap().is_empty());
        spin_until(|| st.started_count.load(Ordering::SeqCst) == 3);
        assert_eq!(st.started_count.load(Ordering::SeqCst), 3);
        st.release.store(u64::MAX, Ordering::SeqCst);
        spin_until(|| st.finished.lock().unwrap().len() == 3);
        router.shutdown();
    }

    #[test]
    fn a_superseded_in_flight_task_observes_cancellation_and_surfaced_no_result() {
        let mut st = state();
        st.gated = true;
        st.release.store(0, Ordering::SeqCst);
        let mut router = pool(WorkerConfig::default(), &st);

        let first = router.submit(theme("v"), "f1", "first analysis").unwrap();
        // Wait until the first run is actually on the pool, then supersede it.
        spin_until(|| st.started_count.load(Ordering::SeqCst) == 1);
        let second = router.submit(theme("v"), "f1", "better analysis").unwrap();
        assert_ne!(first, second);

        // Only the second task's result surfaces, tagged with its theme and id.
        st.release.store(u64::MAX, Ordering::SeqCst);
        let outcome = expect_done(router.wait_result().expect("the surviving task completes"));
        assert_eq!(outcome.theme, theme("v"));
        assert_eq!(outcome.task_id, second);
        assert_eq!(outcome.output, format!("done-v-{}", second.0));
        spin_until(|| st.finished.lock().unwrap().len() == 2);
        assert!(
            router.next_result().is_none(),
            "the superseded task surfaces nothing"
        );
        assert!(st.saw_cancel.load(Ordering::SeqCst));
        router.shutdown();
    }

    #[test]
    fn a_queued_duplicate_is_dropped_before_it_runs() {
        let mut st = state();
        st.gated = true;
        st.release.store(0, Ordering::SeqCst);
        let mut router = pool(WorkerConfig::default(), &st);

        router.submit(theme("c"), "f1", "one").unwrap();
        spin_until(|| st.started_count.load(Ordering::SeqCst) == 1);
        // Second submission supersedes in-flight; third queues, then is itself superseded
        // by a fourth before the pool reaches it.
        router.submit(theme("c"), "f1", "two").unwrap();
        router.submit(theme("c"), "f1", "three").unwrap();
        router.submit(theme("c"), "f1", "four").unwrap();

        st.release.store(u64::MAX, Ordering::SeqCst);
        // Exactly one outcome is ever sent — the surviving task's. Wait for it, then
        // assert the pool went quiet with nothing else surfaced.
        let outcome = expect_done(router.wait_result().expect("the surviving task completes"));
        assert!(
            outcome.output.ends_with("-4"),
            "only the latest task survives, got {outcome:?}"
        );
        spin_until(|| st.started_count.load(Ordering::SeqCst) == st.finished.lock().unwrap().len());
        assert!(router.next_result().is_none());
        router.shutdown();
    }

    #[test]
    fn shutdown_joins_workers_closes_the_channel_and_refuses_new_work() {
        let mut st = state();
        st.gated = true;
        st.release.store(0, Ordering::SeqCst);
        let mut router = pool(WorkerConfig::default(), &st);
        router.submit(theme("s"), "f1", "blocked").unwrap();
        spin_until(|| st.started_count.load(Ordering::SeqCst) == 1);

        router.shutdown();
        // The blocked run observed cancellation and no result is pending.
        spin_until(|| st.saw_cancel.load(Ordering::SeqCst));
        assert!(router.next_result().is_none());
        assert!(router.wait_result().is_none());
        let err = router.submit(theme("s"), "f2", "too late").unwrap_err();
        assert_eq!(err.kind, IssueKind::Failed);
    }

    #[test]
    fn drop_shuts_the_pool_down_and_cancels_the_in_flight_run() {
        let mut st = state();
        st.gated = true;
        st.release.store(0, Ordering::SeqCst);
        let (tx, rx) = channel::<()>();
        {
            let mut router = pool(WorkerConfig::default(), &st);
            router.submit(theme("d"), "f1", "payload").unwrap();
            spin_until(|| st.started_count.load(Ordering::SeqCst) == 1);
            std::thread::spawn(move || {
                drop(router);
                tx.send(()).unwrap();
            });
        }
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(()) => {}
            Err(RecvTimeoutError::Timeout) => panic!("drop did not shut the pool down"),
            Err(RecvTimeoutError::Disconnected) => unreachable!(),
        }
        // The drop-joined shutdown cancelled the in-flight run before joining.
        assert!(st.saw_cancel.load(Ordering::SeqCst));
    }

    #[test]
    fn a_failed_run_is_surfaced_as_a_failure_report() {
        let mut st = state();
        st.fail = true;
        let mut router = pool(WorkerConfig::default(), &st);

        let id = router.submit(theme("f"), "f1", "payload").unwrap();
        let report = router.wait_result().expect("a failed run still reports");
        let TaskReport::Failed(failure) = report else {
            panic!("expected a failure report, got {report:?}");
        };
        assert_eq!(failure.task_id, id);
        assert_eq!(failure.theme, theme("f"));
        assert_eq!(failure.fingerprint, "f1");
        assert_eq!(failure.issue.kind, IssueKind::Failed);
        router.shutdown();
    }

    #[test]
    fn an_executor_panic_is_caught_and_the_theme_keeps_working() {
        let mut st = state();
        st.panic_payload = Some("boom".into());
        let mut router = pool(WorkerConfig::default(), &st);

        router.submit(theme("p"), "f1", "boom").unwrap();
        let report = router.wait_result().expect("the panic still reports");
        let TaskReport::Failed(failure) = report else {
            panic!("a panic must surface as a failure report, got {report:?}");
        };
        assert!(failure.issue.message.contains("panicked"));

        // The failure report is sent after the scheduler cleared the run's bookkeeping,
        // so the theme is not wedged: its next task runs to completion.
        router.submit(theme("p"), "f2", "fine").unwrap();
        let outcome = expect_done(router.wait_result().expect("the theme recovers"));
        assert_eq!(outcome.output, "done-p-2");
        router.shutdown();
    }

    #[test]
    fn executors_are_kept_per_theme() {
        let st = state();
        let mut router = pool(WorkerConfig { max_concurrency: 2 }, &st);

        router.submit(theme("t1"), "f1", "one").unwrap();
        router.submit(theme("t2"), "f1", "one").unwrap();
        router.submit(theme("t1"), "f2", "two").unwrap();
        for _ in 0..3 {
            expect_done(router.wait_result().expect("all tasks complete"));
        }
        let runs = st.executor_ids.lock().unwrap();
        let executor_of = |theme: &str| {
            runs.iter()
                .filter(|(t, _)| t == theme)
                .map(|(_, id)| *id)
                .collect::<Vec<_>>()
        };
        // Every run of one theme saw exactly one executor instance — the theme's own
        // actor state — whatever worker thread carried it.
        for name in ["t1", "t2"] {
            let ids = executor_of(name);
            assert!(
                ids.windows(2).all(|pair| pair[0] == pair[1]),
                "theme {name} must keep one executor, saw {ids:?}"
            );
        }
        assert_eq!(runs.len(), 3);
        router.shutdown();
    }

    #[test]
    fn a_zero_concurrency_config_still_runs_work() {
        let st = state();
        let mut router = pool(WorkerConfig { max_concurrency: 0 }, &st);

        router.submit(theme("z"), "f1", "payload").unwrap();
        let outcome = expect_done(router.wait_result().expect("the task runs"));
        assert_eq!(outcome.output, "done-z-1");
        router.shutdown();
    }

    #[test]
    fn a_panicking_factory_reports_and_the_pool_keeps_working() {
        let st = state();
        let attempts = Arc::new(AtomicUsize::new(0));
        let attempts_in_factory = Arc::clone(&attempts);
        let state_in_factory = st.clone();
        let mut router = WorkerRouter::new(WorkerConfig::default(), move || {
            if attempts_in_factory.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("factory boom");
            }
            FakeExecutor {
                state: state_in_factory.clone(),
                instance_id: 1,
            }
        });

        router.submit(theme("ff"), "f1", "one").unwrap();
        let report = router.wait_result().expect("the factory panic reports");
        let TaskReport::Failed(failure) = report else {
            panic!("a factory panic must surface as a failure report, got {report:?}");
        };
        assert!(failure.issue.message.contains("factory"));
        // The pool is not wedged: the theme's next task builds a fresh executor.
        router.submit(theme("ff"), "f2", "two").unwrap();
        let outcome = expect_done(router.wait_result().expect("the pool recovers"));
        assert_eq!(outcome.output, "done-ff-2");
        router.shutdown();
    }

    #[test]
    fn retire_drops_the_themes_executor_for_reuse() {
        let st = state();
        let mut router = pool(WorkerConfig::default(), &st);

        router.submit(theme("r1"), "f1", "one").unwrap();
        let first = expect_done(router.wait_result().expect("the first task runs"));
        assert_eq!(first.output, "done-r1-1");
        let instance_before = st.executor_ids.lock().unwrap()[0].1;

        router.retire(theme("r1"));
        router.submit(theme("r1"), "f2", "two").unwrap();
        let second = expect_done(router.wait_result().expect("the theme runs after retire"));
        assert_eq!(second.output, "done-r1-2");
        let instance_after = st.executor_ids.lock().unwrap()[1].1;
        assert_ne!(
            instance_before, instance_after,
            "retire must drop the executor so the theme rebuilds state"
        );
        router.shutdown();
    }

    #[test]
    fn retire_runs_beside_a_busy_pool_without_wedging_it() {
        let mut st = state();
        st.gated = true;
        st.release.store(0, Ordering::SeqCst);
        let mut router = pool(WorkerConfig { max_concurrency: 2 }, &st);
        // A running theme, a queued one, and a stream of reaps beside them. The reap
        // takes queues before running_themes — the scheduler's own order — so this must
        // finish; the old inverted order deadlocked here.
        router.submit(theme("busy-1"), "f1", "blocked").unwrap();
        router.submit(theme("busy-2"), "f1", "blocked").unwrap();
        spin_until(|| st.started_count.load(Ordering::SeqCst) == 2);
        for i in 0..50 {
            router.retire(theme(&format!("retired-{i}")));
            router.retire(theme("busy-1"));
        }
        st.release.store(u64::MAX, Ordering::SeqCst);
        spin_until(|| st.finished.lock().unwrap().len() == 2);
        expect_done(router.wait_result().expect("busy-1 completes"));
        expect_done(router.wait_result().expect("busy-2 completes"));
        router.shutdown();
    }
}
