//! The usage ledger: hourly buckets, a memory-only detail ring and the hourly budget queries
//! (context supply v2 §4.1.1, §7.1, ADR-0009).
//!
//! Only counts are kept. The detail ring holds [`UsageRecord`]s in memory for the current run
//! (the "recent calls" list); the persisted half is one [`UsageBucket`] per `(hour, mode)`,
//! written through `media-manager`'s [`UsageStore`]. The point of persisting the bucket is that
//! an hourly token budget cannot be bypassed by restarting the app.
//!
//! The judge reads the same buckets through a mode-scoped view: [`Ledger::within_judge_budget`]
//! counts only [`UsageMode::Proactive`] calls, so its own cap cannot spend the dialogue side's
//! allowance.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use contracts::{Issue, UsageBucket, UsageMode, UsageOutcome, UsageRecord};
use media_manager::api::UsageStore;
use serde::Serialize;

/// How many per-call records stay in memory. The design's proposed `detail-keep` default.
pub const DEFAULT_DETAIL_KEEP: usize = 200;

/// How many hours of buckets are kept. The design's proposed `retain-days` default (30 days).
pub const DEFAULT_RETAIN_HOURS: u64 = 30 * 24;

/// The proactive judge's call cap per hour (`max-calls-per-hour`, spec §4.1.1): with the 900 s
/// interval this leaves room for early triggers and still binds before the token bucket.
pub const JUDGE_MAX_CALLS_PER_HOUR: u64 = 6;

/// The proactive judge's token cap per hour (`max-tokens-per-hour`, spec §7.1). A typical call
/// is ≈1.7k, so six calls sit around half this bucket.
pub const JUDGE_MAX_TOKENS_PER_HOUR: u64 = 20_000;

const SECONDS_PER_HOUR: u64 = 3_600;

/// The totals for one hour across modes, as the budget and the UI read them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HourTotals {
    pub calls: u64,
    pub tokens: u64,
}

/// Tokens set aside for a call that has not been charged yet. It holds the hour it was taken
/// from so a settle after midnight still releases the right bucket; a leaked reservation (a
/// worker that dies without settling) expires with its hour's pruning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reservation {
    pub at: SystemTime,
    pub mode: UsageMode,
    pub tokens: u64,
}

/// One period's counts for one mode, summed from the hourly buckets. The Settings usage view
/// reads it; only counts, never content (spec §7.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTotals {
    pub calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub images: u64,
    pub spoke: u64,
    /// Calls that ended in a tool call without visible text (step-by-step rounds).
    pub tool: u64,
    pub silent: u64,
    pub errors: u64,
    pub over_budget: u64,
}

impl UsageTotals {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    fn add_bucket(&mut self, bucket: &UsageBucket) {
        self.calls = self.calls.saturating_add(bucket.calls);
        self.input_tokens = self.input_tokens.saturating_add(bucket.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(bucket.output_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(bucket.cached_tokens);
        self.images = self.images.saturating_add(bucket.images);
        self.spoke = self.spoke.saturating_add(bucket.spoke);
        self.tool = self.tool.saturating_add(bucket.tool);
        self.silent = self.silent.saturating_add(bucket.silent);
        self.errors = self.errors.saturating_add(bucket.errors);
        self.over_budget = self.over_budget.saturating_add(bucket.over_budget);
    }
}

/// Usage accounting for model calls. Construct it with [`Ledger::open`] for a persisted
/// ledger or [`Ledger::memory`] for tests and runs that must not touch disk.
#[derive(Debug)]
pub struct Ledger {
    /// `None` means memory only: restarting forgets the buckets.
    store: Option<UsageStore>,
    buckets: BTreeMap<(u64, UsageMode), UsageBucket>,
    /// Tokens set aside for calls in flight, per `(hour, mode)`. Memory only: a reservation is
    /// only meaningful while the worker that took it is alive.
    reservations: BTreeMap<(u64, UsageMode), u64>,
    recent: VecDeque<UsageRecord>,
    detail_keep: usize,
    retain_hours: u64,
    /// `[usage] retain-days = 0`: keep only the current UTC day's hours rather than a sliding
    /// hour window.
    today_only: bool,
    /// The hour last pruned, so the once-per-hour check is not repeated on every call with a
    /// DELETE that would remove nothing.
    last_prune_hour: Option<u64>,
    issues: Vec<Issue>,
}

impl Ledger {
    /// Opens the ledger at `path`, loading persisted buckets and returning what opening or
    /// reading reported. A store this run cannot read leaves an empty memory ledger and an
    /// `Issue`, never a hard failure.
    pub fn open(path: impl Into<PathBuf>) -> (Self, Vec<Issue>) {
        Self::open_pruned(path, DEFAULT_RETAIN_HOURS, false)
    }

    /// Opens the ledger with the configured `[usage] retain-days` applied *before* the first
    /// prune. A window longer than the default must not lose buckets the setting promises to
    /// keep: opening with the default and setting the longer window afterwards would already
    /// have deleted them (F2).
    pub fn open_with_retention(path: impl Into<PathBuf>, retain_days: u64) -> (Self, Vec<Issue>) {
        Self::open_pruned(path, retain_days.saturating_mul(24), retain_days == 0)
    }

    fn open_pruned(
        path: impl Into<PathBuf>,
        retain_hours: u64,
        today_only: bool,
    ) -> (Self, Vec<Issue>) {
        let (store, mut issues) = UsageStore::open_with_issues(path);
        let (buckets, load_issues) = store.load();
        issues.extend(load_issues);
        let mut ledger = Self {
            buckets: buckets
                .into_iter()
                .map(|bucket| ((bucket.hour, bucket.mode), bucket))
                .collect(),
            reservations: BTreeMap::new(),
            recent: VecDeque::new(),
            detail_keep: DEFAULT_DETAIL_KEEP,
            retain_hours,
            today_only,
            last_prune_hour: None,
            issues: Vec::new(),
            store: Some(store),
        };
        let prune_issues = ledger.prune_to(SystemTime::now());
        issues.extend(prune_issues);
        // Opening and loading issues go back to the caller; keeping a copy here would report
        // them a second time when the app drains issues after a call.
        ledger.issues = Vec::new();
        (ledger, issues)
    }

    /// A ledger that never touches disk. The in-memory buckets still gate the hourly budget
    /// for this run, but a restart starts from zero.
    pub fn memory() -> Self {
        Self {
            store: None,
            buckets: BTreeMap::new(),
            reservations: BTreeMap::new(),
            recent: VecDeque::new(),
            detail_keep: DEFAULT_DETAIL_KEEP,
            retain_hours: DEFAULT_RETAIN_HOURS,
            today_only: false,
            last_prune_hour: None,
            issues: Vec::new(),
        }
    }

    /// Where the buckets are persisted, or `None` for a memory-only ledger.
    pub fn path(&self) -> Option<&Path> {
        self.store.as_ref().map(UsageStore::path)
    }

    /// What writing, pruning or clearing reported since the last [`Self::take_issues`]. Opening
    /// and loading issues are returned by [`Self::open`].
    pub fn issues(&self) -> &[Issue] {
        &self.issues
    }

    /// Takes the issues reported since the last call, so the app can log each one once without
    /// repeating notes as the ledger keeps charging.
    pub fn take_issues(&mut self) -> Vec<Issue> {
        std::mem::take(&mut self.issues)
    }

    /// The last `detail_keep` calls, oldest first. Memory only, cleared on restart.
    pub fn recent(&self) -> &VecDeque<UsageRecord> {
        &self.recent
    }

    /// The most recent call, for the panel's one-line display.
    pub fn last(&self) -> Option<&UsageRecord> {
        self.recent.back()
    }

    /// Records one call: updates its `(hour, mode)` bucket, the detail ring, and the store.
    /// A failed write leaves the in-memory bucket intact for this run and is reported.
    pub fn charge(&mut self, record: UsageRecord) {
        let hour = hour_start(record.at);
        let delta = bucket_delta(&record, hour);

        let entry = self
            .buckets
            .entry((hour, record.mode))
            .or_insert_with(|| UsageBucket {
                hour,
                mode: record.mode,
                ..UsageBucket::default()
            });
        add_bucket(entry, &delta);

        self.recent.push_back(record);
        while self.recent.len() > self.detail_keep {
            self.recent.pop_front();
        }

        if let Some(store) = self.store.as_mut() {
            let issues = store.add(&delta);
            self.issues.extend(issues);
        }
        // `prune_before` records its own issues; do not extend with them twice.
        let _ = self.prune_to(SystemTime::now());
    }

    /// The bucket for `hour` and `mode`, or an empty one.
    pub fn bucket(&self, hour: u64, mode: UsageMode) -> UsageBucket {
        self.buckets
            .get(&(hour, mode))
            .copied()
            .unwrap_or(UsageBucket {
                hour,
                mode,
                ..UsageBucket::default()
            })
    }

    /// Sums one mode's buckets whose hour starts in `[from_hour, to_hour)`. The caller picks
    /// the boundaries (today, this week); the ledger only stores UTC hour starts.
    pub fn totals(&self, from_hour: u64, to_hour: u64, mode: UsageMode) -> UsageTotals {
        self.buckets
            .iter()
            .filter(|((hour, bucket_mode), _)| {
                *bucket_mode == mode && (*hour >= from_hour) && (*hour < to_hour)
            })
            .fold(UsageTotals::default(), |mut totals, (_, bucket)| {
                totals.add_bucket(bucket);
                totals
            })
    }

    /// Sums every mode for the hour containing `at`.
    pub fn hour_totals(&self, at: SystemTime) -> HourTotals {
        let hour = hour_start(at);
        self.buckets
            .values()
            .filter(|bucket| bucket.hour == hour)
            .fold(HourTotals::default(), |mut totals, bucket| {
                totals.calls = totals.calls.saturating_add(bucket.calls);
                totals.tokens = totals.tokens.saturating_add(bucket.total_tokens());
                totals
            })
    }

    /// Tokens charged in the hour containing `at`, across modes.
    pub fn hour_tokens(&self, at: SystemTime) -> u64 {
        self.hour_totals(at).tokens
    }

    /// Whether the dialogue side may spend more in the hour containing `at`. It counts every
    /// mode except the judge's [`UsageMode::Proactive`] spending, which has its own cap in
    /// [`Self::within_judge_budget`]: the limits share the buckets but never each other's
    /// allowance. The check is inclusive: a bucket already at the limit refuses another call.
    pub fn within_hour_budget(&self, at: SystemTime, max_tokens: u64) -> bool {
        let judge_tokens = self.hour_totals_for(at, UsageMode::Proactive).tokens;
        self.hour_tokens(at).saturating_sub(judge_tokens) < max_tokens
    }

    /// One mode's totals for the hour containing `at`. This is the shared-data, split-limit
    /// view: the judge and the dialogue side read the same buckets but never each other's totals.
    pub fn hour_totals_for(&self, at: SystemTime, mode: UsageMode) -> HourTotals {
        let bucket = self.bucket(hour_start(at), mode);
        HourTotals {
            calls: bucket.calls,
            tokens: bucket.total_tokens(),
        }
    }

    /// The proactive judge's spend in the hour containing `at`.
    pub fn judge_hour_totals(&self, at: SystemTime) -> HourTotals {
        self.hour_totals_for(at, UsageMode::Proactive)
    }

    /// Whether the judge may make another call in the hour containing `at`. Both caps are
    /// inclusive: an hour already at six calls or twenty thousand tokens refuses the next call.
    /// A refused look is silence, never a hard failure.
    pub fn within_judge_budget(&self, at: SystemTime) -> bool {
        let totals = self.judge_hour_totals(at);
        totals.calls < JUDGE_MAX_CALLS_PER_HOUR && totals.tokens < JUDGE_MAX_TOKENS_PER_HOUR
    }

    /// Sets `tokens` aside for the call about to start, if the hour's bucket can still afford
    /// it once the charge and every other live reservation are counted. `None` means the call
    /// must not start: a look that cannot reserve stays silent rather than overspending and
    /// reporting afterwards.
    pub fn try_reserve(
        &mut self,
        at: SystemTime,
        mode: UsageMode,
        tokens: u64,
        cap: u64,
    ) -> Option<Reservation> {
        let hour = hour_start(at);
        let spent = self.bucket(hour, mode).total_tokens();
        let held = self.reserved_tokens(hour, mode);
        if spent.saturating_add(held).saturating_add(tokens) > cap {
            return None;
        }
        *self.reservations.entry((hour, mode)).or_default() += tokens;
        Some(Reservation { at, mode, tokens })
    }

    /// Gives a reservation back. The settle path releases before it charges, so only the actual
    /// usage counts against the hour.
    pub fn release_reservation(&mut self, reservation: Reservation) {
        let hour = hour_start(reservation.at);
        let key = (hour, reservation.mode);
        if let Some(held) = self.reservations.get_mut(&key) {
            *held = held.saturating_sub(reservation.tokens);
            if *held == 0 {
                self.reservations.remove(&key);
            }
        }
    }

    /// Tokens set aside for `(hour, mode)` by calls still in flight.
    pub fn reserved_tokens(&self, hour: u64, mode: UsageMode) -> u64 {
        self.reservations.get(&(hour, mode)).copied().unwrap_or(0)
    }

    /// Removes buckets whose hour starts before `before_hour`, in memory and on disk.
    pub fn prune_before(&mut self, before_hour: u64) -> Vec<Issue> {
        self.buckets.retain(|(hour, _), _| *hour >= before_hour);
        self.reservations
            .retain(|(hour, _), _| *hour >= before_hour);
        let mut issues = Vec::new();
        if let Some(store) = self.store.as_mut() {
            issues.extend(store.prune(before_hour));
        }
        self.issues.extend(issues.iter().cloned());
        issues
    }

    /// Removes every bucket and detail record, in memory and on disk.
    pub fn clear(&mut self) -> Vec<Issue> {
        self.clear_counted().2
    }

    /// [`Self::clear`] plus how much it removed, so the page can say what was cleared instead of
    /// only watching the numbers disappear: hourly buckets, then per-call records.
    pub fn clear_counted(&mut self) -> (usize, usize, Vec<Issue>) {
        let buckets = self.buckets.len();
        let calls = self.recent.len();
        self.buckets.clear();
        self.reservations.clear();
        self.recent.clear();
        let mut issues = Vec::new();
        if let Some(store) = self.store.as_mut() {
            issues.extend(store.clear());
        }
        self.issues.extend(issues.iter().cloned());
        (buckets, calls, issues)
    }

    /// Runs a passive WAL checkpoint for a caller's periodic tick.
    pub fn checkpoint(&mut self) -> Vec<Issue> {
        let issues = self
            .store
            .as_mut()
            .map(UsageStore::checkpoint)
            .unwrap_or_default();
        self.issues.extend(issues.iter().cloned());
        issues
    }

    fn prune_to(&mut self, now: SystemTime) -> Vec<Issue> {
        let hour = hour_start(now);
        if self.last_prune_hour == Some(hour) {
            return Vec::new();
        }
        self.last_prune_hour = Some(hour);
        // `hour` is in seconds, so the retention window must be converted from hours too. A
        // retention of 0 days means "today", i.e. from the start of the current UTC day.
        let cutoff = if self.today_only {
            hour.saturating_sub(hour % (24 * SECONDS_PER_HOUR))
        } else {
            hour.saturating_sub(self.retain_hours.saturating_mul(SECONDS_PER_HOUR))
        };
        if cutoff == 0 {
            return Vec::new();
        }
        self.prune_before(cutoff)
    }

    /// The `[usage] detail-keep` setting: how many per-call records stay in memory. Shrinking
    /// it takes effect at once, oldest records first.
    pub fn set_detail_keep(&mut self, keep: usize) {
        self.detail_keep = keep;
        while self.recent.len() > self.detail_keep {
            self.recent.pop_front();
        }
    }

    /// The `[usage] retain-days` setting: how long hourly buckets are kept. A shorter window
    /// prunes at once; 0 keeps only the current UTC day's hours.
    pub fn set_retain_days(&mut self, days: u64) {
        self.retain_hours = days.saturating_mul(24);
        self.today_only = days == 0;
        self.last_prune_hour = None;
        let _ = self.prune_to(SystemTime::now());
    }
}

/// Unix seconds at the start of `at`'s hour (UTC). A pre-epoch time is treated as hour 0.
pub fn hour_start(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() - duration.as_secs() % SECONDS_PER_HOUR)
        .unwrap_or(0)
}

fn bucket_delta(record: &UsageRecord, hour: u64) -> UsageBucket {
    let mut delta = UsageBucket {
        hour,
        mode: record.mode,
        calls: u64::from(record.outcome != UsageOutcome::OverBudget),
        input_tokens: record.input_tokens,
        output_tokens: record.output_tokens,
        cached_tokens: record.cached_tokens,
        images: record.images,
        ..UsageBucket::default()
    };
    match record.outcome {
        UsageOutcome::Spoke => delta.spoke = 1,
        UsageOutcome::Tool => delta.tool = 1,
        UsageOutcome::Silent => delta.silent = 1,
        UsageOutcome::Error => delta.errors = 1,
        UsageOutcome::OverBudget => {
            delta.over_budget = 1;
            // A refused call spends nothing, whatever the caller pre-filled on the record.
            delta.input_tokens = 0;
            delta.output_tokens = 0;
            delta.cached_tokens = 0;
            delta.images = 0;
        }
    }
    delta
}

fn add_bucket(total: &mut UsageBucket, delta: &UsageBucket) {
    total.calls = total.calls.saturating_add(delta.calls);
    total.input_tokens = total.input_tokens.saturating_add(delta.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(delta.output_tokens);
    total.cached_tokens = total.cached_tokens.saturating_add(delta.cached_tokens);
    total.images = total.images.saturating_add(delta.images);
    total.spoke = total.spoke.saturating_add(delta.spoke);
    total.tool = total.tool.saturating_add(delta.tool);
    total.silent = total.silent.saturating_add(delta.silent);
    total.errors = total.errors.saturating_add(delta.errors);
    total.over_budget = total.over_budget.saturating_add(delta.over_budget);
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use super::*;

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tweakie-{tag}-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a fresh temp dir");
        dir
    }

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn record(at_secs: u64, mode: UsageMode, input: u64, output: u64) -> UsageRecord {
        UsageRecord {
            at: at(at_secs),
            mode,
            input_tokens: input,
            output_tokens: output,
            outcome: UsageOutcome::Spoke,
            ..UsageRecord::default()
        }
    }

    #[test]
    fn hours_start_on_whole_utc_hours() {
        assert_eq!(hour_start(at(0)), 0);
        assert_eq!(hour_start(at(3_599)), 0);
        assert_eq!(hour_start(at(3_600)), 3_600);
        assert_eq!(hour_start(at(7_200 + 1)), 7_200);
    }

    /// The ledger prunes old hours on open and when the hour advances, so tests charge inside
    /// the current hour.
    fn current_hour() -> u64 {
        hour_start(SystemTime::now())
    }

    #[test]
    fn a_charge_updates_its_hour_and_mode_bucket() {
        let hour = current_hour();
        let mut ledger = Ledger::memory();
        ledger.charge(record(hour + 1, UsageMode::Dialogue, 812, 28));
        ledger.charge(record(hour + 2, UsageMode::Dialogue, 100, 10));
        ledger.charge(record(hour + 3, UsageMode::Proactive, 50, 5));

        let dialogue = ledger.bucket(hour, UsageMode::Dialogue);
        assert_eq!(dialogue.calls, 2);
        assert_eq!(dialogue.input_tokens, 912);
        assert_eq!(dialogue.output_tokens, 38);
        assert_eq!(dialogue.spoke, 2);

        let totals = ledger.hour_totals(at(hour + 4));
        assert_eq!(totals.calls, 3);
        assert_eq!(totals.tokens, 912 + 38 + 50 + 5);
        assert_eq!(
            ledger.hour_tokens(at(hour + 3_600)),
            0,
            "a later hour is empty"
        );
    }

    #[test]
    fn the_dialogue_budget_ignores_the_judges_spending() {
        let hour = current_hour();
        let mut ledger = Ledger::memory();
        ledger.charge(record(hour + 1, UsageMode::Dialogue, 700, 0));
        ledger.charge(record(hour + 2, UsageMode::Proactive, 300, 0));

        // The panel's all-mode totals still show both calls; the dialogue budget sees 700.
        assert_eq!(ledger.hour_totals(at(hour + 3)).tokens, 1_000);
        assert!(ledger.within_hour_budget(at(hour + 3), 701));
        assert!(!ledger.within_hour_budget(at(hour + 3), 700));
        assert!(!ledger.within_hour_budget(at(hour + 3), 699));
        assert!(ledger.within_hour_budget(at(hour + 3_600 + 3), 1));
    }

    #[test]
    fn a_reservation_is_refused_when_the_hour_cannot_afford_it() {
        let hour = current_hour();
        let mut ledger = Ledger::memory();
        ledger.charge(record(hour + 1, UsageMode::Proactive, 17_000, 0));

        assert!(
            ledger
                .try_reserve(at(hour + 2), UsageMode::Proactive, 3_500, 20_000)
                .is_none(),
            "17k charged plus a 3.5k reservation would pass the 20k cap"
        );
        let reservation = ledger
            .try_reserve(at(hour + 2), UsageMode::Proactive, 3_000, 20_000)
            .expect("exactly at the cap still fits");
        // The reservation is not spending; the bucket still shows 17k until the call charges.
        assert_eq!(
            ledger
                .hour_totals_for(at(hour + 2), UsageMode::Proactive)
                .tokens,
            17_000
        );
        ledger.release_reservation(reservation);
        assert_eq!(
            ledger
                .hour_totals_for(at(hour + 2), UsageMode::Proactive)
                .tokens,
            17_000
        );
    }

    #[test]
    fn reservations_hold_until_released_and_expire_with_their_hour() {
        let hour = current_hour();
        let mut ledger = Ledger::memory();
        let first = ledger
            .try_reserve(at(hour + 1), UsageMode::Proactive, 3_500, 5_000)
            .expect("an empty hour affords it");
        assert!(
            ledger
                .try_reserve(at(hour + 2), UsageMode::Proactive, 2_000, 5_000)
                .is_none(),
            "the first call's hold counts against the same cap"
        );
        assert_eq!(ledger.reserved_tokens(hour, UsageMode::Proactive), 3_500);

        ledger.release_reservation(first);
        assert_eq!(ledger.reserved_tokens(hour, UsageMode::Proactive), 0);
        assert!(
            ledger
                .try_reserve(at(hour + 2), UsageMode::Proactive, 5_000, 5_000)
                .is_some(),
            "the released hold frees the cap"
        );

        // A worker that never releases leaks only its hour: pruning drops the hold.
        ledger.prune_before(hour + SECONDS_PER_HOUR);
        assert_eq!(ledger.reserved_tokens(hour, UsageMode::Proactive), 0);
    }

    #[test]
    fn the_judge_refuses_a_seventh_call_in_the_same_hour() {
        let hour = current_hour();
        let mut ledger = Ledger::memory();
        for n in 0..JUDGE_MAX_CALLS_PER_HOUR {
            assert!(ledger.within_judge_budget(at(hour + 1 + n)));
            ledger.charge(record(hour + 1 + n, UsageMode::Proactive, 100, 10));
        }

        assert_eq!(
            ledger.judge_hour_totals(at(hour + 8)).calls,
            JUDGE_MAX_CALLS_PER_HOUR
        );
        assert!(!ledger.within_judge_budget(at(hour + 8)));
        assert!(
            ledger.within_judge_budget(at(hour + 3_600 + 8)),
            "a new hour starts empty"
        );
    }

    #[test]
    fn the_judge_token_bucket_bites_before_the_call_cap() {
        let hour = current_hour();
        let mut ledger = Ledger::memory();
        ledger.charge(record(hour + 1, UsageMode::Proactive, 9_990, 10));
        assert!(ledger.within_judge_budget(at(hour + 2)));

        ledger.charge(record(hour + 2, UsageMode::Proactive, 9_990, 10));
        let totals = ledger.judge_hour_totals(at(hour + 3));
        assert_eq!(totals.tokens, JUDGE_MAX_TOKENS_PER_HOUR);
        assert!(
            totals.calls < JUDGE_MAX_CALLS_PER_HOUR,
            "the bucket, not the frequency cap, is what refused"
        );
        assert!(!ledger.within_judge_budget(at(hour + 3)));
    }

    #[test]
    fn judge_spending_leaves_the_dialogue_side_alone() {
        let hour = current_hour();
        let mut ledger = Ledger::memory();
        for n in 0..JUDGE_MAX_CALLS_PER_HOUR {
            ledger.charge(record(hour + 1 + n, UsageMode::Proactive, 3_000, 0));
        }
        assert!(!ledger.within_judge_budget(at(hour + 8)));

        assert_eq!(
            ledger.hour_totals_for(at(hour + 8), UsageMode::Dialogue),
            HourTotals::default(),
            "the judge's spending is not the dialogue side's"
        );
        assert_eq!(ledger.bucket(hour, UsageMode::Dialogue).calls, 0);
        assert!(
            ledger.within_hour_budget(at(hour + 8), 1),
            "judge spending does not fill the dialogue side's budget"
        );
        assert_eq!(
            ledger.hour_totals(at(hour + 8)).calls,
            JUDGE_MAX_CALLS_PER_HOUR,
            "both modes still share one ledger"
        );
    }

    #[test]
    fn the_judge_cap_survives_a_restart() {
        let hour = current_hour();
        let path = unique_temp_dir("ledger-judge-restart").join("usage.sqlite3");
        {
            let (mut ledger, issues) = Ledger::open(&path);
            assert!(issues.is_empty(), "{issues:?}");
            for n in 0..JUDGE_MAX_CALLS_PER_HOUR {
                ledger.charge(record(hour + 1 + n, UsageMode::Proactive, 100, 10));
            }
        }

        let (ledger, issues) = Ledger::open(&path);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(
            ledger.judge_hour_totals(at(hour + 1)).calls,
            JUDGE_MAX_CALLS_PER_HOUR
        );
        assert!(
            !ledger.within_judge_budget(at(hour + 8)),
            "restarting must not refill the judge's hourly bucket"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn an_over_budget_record_counts_no_call_and_spends_nothing() {
        let hour = current_hour();
        let mut ledger = Ledger::memory();
        ledger.charge(UsageRecord {
            at: at(hour + 1),
            mode: UsageMode::Proactive,
            outcome: UsageOutcome::OverBudget,
            input_tokens: 9_999,
            output_tokens: 9_999,
            ..UsageRecord::default()
        });

        let bucket = ledger.bucket(hour, UsageMode::Proactive);
        assert_eq!(bucket.calls, 0);
        assert_eq!(bucket.over_budget, 1);
        assert_eq!(bucket.total_tokens(), 0);
    }

    #[test]
    fn the_detail_ring_is_bounded_but_the_bucket_is_not() {
        let hour = current_hour();
        let mut ledger = Ledger::memory();
        ledger.set_detail_keep(2);
        for n in 0..5 {
            ledger.charge(record(hour + 1 + n, UsageMode::Dialogue, 10, 1));
        }

        assert_eq!(ledger.recent().len(), 2);
        assert_eq!(ledger.last().unwrap().at, at(hour + 5));
        assert_eq!(ledger.bucket(hour, UsageMode::Dialogue).calls, 5);
    }

    #[test]
    fn hourly_buckets_survive_a_restart() {
        let hour = current_hour();
        let path = unique_temp_dir("ledger-restart").join("usage.sqlite3");
        {
            let (mut ledger, issues) = Ledger::open(&path);
            assert!(issues.is_empty(), "{issues:?}");
            ledger.charge(record(hour + 1, UsageMode::Dialogue, 812, 28));
            ledger.charge(record(hour + 2, UsageMode::Dialogue, 40, 4));
        }

        let (ledger, issues) = Ledger::open(&path);
        assert!(issues.is_empty(), "{issues:?}");
        let bucket = ledger.bucket(hour, UsageMode::Dialogue);
        assert_eq!(bucket.calls, 2);
        assert_eq!(bucket.total_tokens(), 884);
        assert!(
            ledger.recent().is_empty(),
            "details are memory only; the bucket is what restart preserves"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn clear_empties_memory_and_disk() {
        let hour = current_hour();
        let path = unique_temp_dir("ledger-clear").join("usage.sqlite3");
        let mut ledger = {
            let (mut ledger, issues) = Ledger::open(&path);
            assert!(issues.is_empty(), "{issues:?}");
            ledger.charge(record(hour + 1, UsageMode::Dialogue, 812, 28));
            ledger
        };
        assert!(ledger.clear().is_empty());
        assert!(ledger.recent().is_empty());
        assert_eq!(ledger.hour_tokens(at(hour + 1)), 0);

        let (reopened, issues) = Ledger::open(&path);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(reopened.hour_tokens(at(hour + 1)), 0);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn clear_counted_reports_what_it_removed() {
        let hour = current_hour();
        let mut ledger = Ledger::memory();
        ledger.charge(record(hour + 1, UsageMode::Dialogue, 10, 1));
        ledger.charge(record(hour + 1, UsageMode::Proactive, 20, 2));
        ledger.charge(record(hour + 2, UsageMode::Dialogue, 30, 3));

        let (buckets, calls, issues) = ledger.clear_counted();
        // One hour, two modes: the two dialogue calls share a bucket, proactive has its own.
        assert_eq!((buckets, calls), (2, 3));
        assert!(issues.is_empty());
        assert!(ledger.recent().is_empty());
        assert_eq!(ledger.hour_tokens(at(hour + 1)), 0);

        let (buckets, calls, _) = ledger.clear_counted();
        assert_eq!(
            (buckets, calls),
            (0, 0),
            "a second clear finds nothing left"
        );
    }

    #[test]
    fn pruning_keeps_the_current_window() {
        let hour = current_hour();
        let mut ledger = Ledger::memory();
        ledger.charge(record(hour + 1, UsageMode::Dialogue, 10, 1));
        ledger.charge(record(hour + 3_601, UsageMode::Dialogue, 20, 2));

        assert!(ledger.prune_before(hour + 3_600).is_empty());

        assert_eq!(ledger.bucket(hour, UsageMode::Dialogue).calls, 0);
        assert_eq!(ledger.bucket(hour + 3_600, UsageMode::Dialogue).calls, 1);
    }

    #[test]
    fn retention_keeps_thirty_days_and_drops_older_hours() {
        let hour = current_hour();
        let twenty_days = 20 * 24 * SECONDS_PER_HOUR;
        let forty_days = 40 * 24 * SECONDS_PER_HOUR;
        let path = unique_temp_dir("ledger-retention").join("usage.sqlite3");
        {
            let mut store = UsageStore::open(&path);
            store.add(&UsageBucket {
                hour: hour - twenty_days,
                mode: UsageMode::Dialogue,
                calls: 1,
                ..UsageBucket::default()
            });
            store.add(&UsageBucket {
                hour: hour - forty_days,
                mode: UsageMode::Dialogue,
                calls: 1,
                ..UsageBucket::default()
            });
        }

        // Opening prunes with the 30-day window. Treating `retain_hours` as seconds would drop
        // the 20-day row too (the regression this test pins).
        let (ledger, issues) = Ledger::open(&path);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(
            ledger.bucket(hour - twenty_days, UsageMode::Dialogue).calls,
            1,
            "an hour inside the 30-day window survives a restart"
        );
        assert_eq!(
            ledger.bucket(hour - forty_days, UsageMode::Dialogue).calls,
            0,
            "an hour older than the window is pruned"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn opening_with_a_longer_retention_keeps_older_buckets() {
        let hour = current_hour();
        let forty_days = 40 * 24 * SECONDS_PER_HOUR;
        let path = unique_temp_dir("ledger-retention-open").join("usage.sqlite3");
        {
            let mut store = UsageStore::open(&path);
            store.add(&UsageBucket {
                hour: hour - forty_days,
                mode: UsageMode::Dialogue,
                calls: 1,
                ..UsageBucket::default()
            });
        }

        // The configured retention applies before the opening prune: a 60-day window keeps an
        // hour that the 30-day default would have deleted for good (F2).
        let (ledger, issues) = Ledger::open_with_retention(&path, 60);
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(
            ledger.bucket(hour - forty_days, UsageMode::Dialogue).calls,
            1,
            "an hour inside the configured window survives a restart"
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn totals_sum_one_mode_within_the_given_hours() {
        let hour = current_hour();
        let mut ledger = Ledger::memory();
        ledger.charge(record(hour + 1, UsageMode::Dialogue, 100, 10));
        ledger.charge(record(hour + 3_601, UsageMode::Dialogue, 20, 2));
        ledger.charge(record(hour + 3_602, UsageMode::Proactive, 50, 5));
        ledger.charge(UsageRecord {
            at: at(hour + 3_603),
            mode: UsageMode::Proactive,
            outcome: UsageOutcome::Silent,
            ..UsageRecord::default()
        });

        let day = ledger.totals(hour, hour + 24 * SECONDS_PER_HOUR, UsageMode::Dialogue);
        assert_eq!(day.calls, 2);
        assert_eq!(day.total_tokens(), 132);
        assert_eq!(day.spoke, 2);

        let proactive = ledger.totals(hour, hour + 24 * SECONDS_PER_HOUR, UsageMode::Proactive);
        assert_eq!(proactive.calls, 2);
        assert_eq!(proactive.spoke, 1);
        assert_eq!(proactive.silent, 1);

        // The range is half-open, so a window starting at the second hour drops the first one.
        let later = ledger.totals(hour + 3_600, hour + 7_200, UsageMode::Dialogue);
        assert_eq!(later.calls, 1);
        assert_eq!(later.input_tokens, 20);
    }

    #[test]
    fn zero_retain_days_keeps_only_todays_hours() {
        let now = SystemTime::now();
        let hour = hour_start(now);
        let day_start = hour - hour % (24 * SECONDS_PER_HOUR);
        let yesterday = day_start - SECONDS_PER_HOUR;
        let mut ledger = Ledger::memory();
        ledger.charge(record(yesterday + 1, UsageMode::Dialogue, 1, 1));
        ledger.charge(record(day_start + 1, UsageMode::Dialogue, 2, 2));

        ledger.set_retain_days(0);
        assert_eq!(
            ledger.bucket(yesterday, UsageMode::Dialogue).calls,
            0,
            "an hour from the previous UTC day is gone"
        );
        assert_eq!(
            ledger.bucket(day_start, UsageMode::Dialogue).calls,
            1,
            "today's hours stay"
        );
    }

    #[test]
    fn a_memory_ledger_has_no_path() {
        assert!(Ledger::memory().path().is_none());
    }
}
