//! Process-lifetime resource counters for the context host (context supply v2 §7, #405).
//!
//! Two numbers, nothing else: how often the host woke up, and how many OS queries it made. The
//! spec's budget separates busy polling from planned wake-ups and OS queries; the counters use
//! the same split, and the logging site reports the deltas so `#332` can check the idle cadence.
//! Counts only: no app, title, path or content ever reaches this module.

use std::sync::atomic::{AtomicU64, Ordering};

/// One read of the counters. A snapshot is a pair of relaxed loads, so it may be off by the
/// increments racing it; the deltas over a minute are what the recipe uses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostCounters {
    pub wakeups: u64,
    pub os_queries: u64,
}

impl HostCounters {
    /// The difference from an earlier snapshot. A counter reset by a process restart cannot
    /// happen within one process, so a plain difference is also the number of events.
    pub fn since(self, earlier: Self) -> Self {
        Self {
            wakeups: self.wakeups.saturating_sub(earlier.wakeups),
            os_queries: self.os_queries.saturating_sub(earlier.os_queries),
        }
    }
}

/// A pair of counters. The process-wide instance is [`HOST`]; tests use their own so parallel
/// tests do not share state.
#[derive(Debug, Default)]
pub struct Counters {
    wakeups: AtomicU64,
    os_queries: AtomicU64,
}

impl Counters {
    pub const fn new() -> Self {
        Self {
            wakeups: AtomicU64::new(0),
            os_queries: AtomicU64::new(0),
        }
    }

    /// One scheduled or event-driven wake-up of a context loop.
    pub fn wakeup(&self) {
        self.wakeups.fetch_add(1, Ordering::Relaxed);
    }

    /// One call into the OS driver: a window enumeration, a focus read, a pause probe.
    pub fn os_query(&self) {
        self.os_queries.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> HostCounters {
        HostCounters {
            wakeups: self.wakeups.load(Ordering::Relaxed),
            os_queries: self.os_queries.load(Ordering::Relaxed),
        }
    }
}

/// The process-lifetime counters. Start at zero in every build and are never reset.
pub static HOST: Counters = Counters::new();

pub fn wakeup() {
    HOST.wakeup();
}

pub fn os_query() {
    HOST.os_query();
}

pub fn snapshot() -> HostCounters {
    HOST.snapshot()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_start_at_zero_and_count_each_call() {
        let counters = Counters::new();
        assert_eq!(counters.snapshot(), HostCounters::default());
        counters.wakeup();
        counters.wakeup();
        counters.os_query();
        assert_eq!(
            counters.snapshot(),
            HostCounters {
                wakeups: 2,
                os_queries: 1
            }
        );
    }

    #[test]
    fn a_snapshot_difference_is_the_events_in_between() {
        let counters = Counters::new();
        counters.wakeup();
        let first = counters.snapshot();
        counters.wakeup();
        counters.os_query();
        counters.os_query();
        assert_eq!(
            counters.snapshot().since(first),
            HostCounters {
                wakeups: 1,
                os_queries: 2
            }
        );
        // A later snapshot compared with an older one never underflows.
        assert_eq!(first.since(counters.snapshot()), HostCounters::default());
    }
}
