//! Session and hourly action accounting: counts only, never content, app names or targets.

use std::time::{SystemTime, UNIX_EPOCH};

use contracts::{ActionBudget, Issue, IssueKind};

const SECS_PER_HOUR: u64 = 3_600;

#[derive(Debug, Default)]
pub(crate) struct Usage {
    pub(crate) session_actions: u32,
    pub(crate) hour_actions: u32,
    pub(crate) hour_epoch: u64,
}

impl Usage {
    /// The UTC hour `now` falls in.
    pub(crate) fn hour_of(now: SystemTime) -> u64 {
        now.duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() / SECS_PER_HOUR)
            .unwrap_or(0)
    }

    /// Moves to `now`'s hour, clearing the hourly count when the hour advanced. The session
    /// count is untouched. A backward clock step (manual change, NTP, VM restore) keeps the
    /// count: granting a fresh hour there would let `per_hour` be exceeded within the same real
    /// hour.
    pub(crate) fn begin_hour(&mut self, now: SystemTime) {
        let hour = Self::hour_of(now);
        if hour > self.hour_epoch {
            self.hour_epoch = hour;
            self.hour_actions = 0;
        }
    }

    /// Refuses when either budget is spent. A zero budget allows nothing, so the default policy
    /// denies every action.
    pub(crate) fn check(&self, budget: &ActionBudget) -> Result<(), Issue> {
        if self.session_actions >= budget.per_session {
            return Err(Issue::new(
                IssueKind::OverBudget,
                "the session's action budget is spent",
            ));
        }
        if self.hour_actions >= budget.per_hour {
            return Err(Issue::new(
                IssueKind::OverBudget,
                "this hour's action budget is spent",
            ));
        }
        Ok(())
    }

    /// Counts one allowed action against both budgets.
    pub(crate) fn spend(&mut self) {
        self.session_actions = self.session_actions.saturating_add(1);
        self.hour_actions = self.hour_actions.saturating_add(1);
    }

    pub(crate) fn reset_session(&mut self) {
        self.session_actions = 0;
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn at(secs: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(secs)
    }

    #[test]
    fn a_zero_budget_allows_nothing() {
        let usage = Usage::default();
        let issue = usage.check(&ActionBudget::default()).unwrap_err();
        assert_eq!(issue.kind, IssueKind::OverBudget);
    }

    #[test]
    fn spending_counts_against_both_budgets() {
        let mut usage = Usage::default();
        let budget = ActionBudget {
            per_session: 2,
            per_hour: 1,
        };
        usage.begin_hour(at(10_000));
        usage.check(&budget).unwrap();
        usage.spend();
        // The hour is spent even though the session has room.
        assert_eq!(
            usage.check(&budget).unwrap_err().kind,
            IssueKind::OverBudget
        );
        usage.begin_hour(at(10_000 + SECS_PER_HOUR));
        usage.check(&budget).unwrap();
        usage.spend();
        // The session's second action is now spent too.
        assert_eq!(
            usage.check(&budget).unwrap_err().kind,
            IssueKind::OverBudget
        );
        usage.begin_hour(at(10_000 + 2 * SECS_PER_HOUR));
        assert_eq!(
            usage.check(&budget).unwrap_err().kind,
            IssueKind::OverBudget
        );
    }

    #[test]
    fn the_hour_counter_resets_on_the_utc_hour() {
        let mut usage = Usage::default();
        let budget = ActionBudget {
            per_session: 10,
            per_hour: 1,
        };
        usage.begin_hour(at(1_000));
        usage.spend();
        assert!(usage.check(&budget).is_err());
        usage.begin_hour(at(1_000 + SECS_PER_HOUR));
        assert_eq!(usage.hour_actions, 0);
        assert!(usage.check(&budget).is_ok());
        assert_eq!(usage.session_actions, 1);
    }

    #[test]
    fn a_backward_clock_step_does_not_grant_a_fresh_hour() {
        let mut usage = Usage::default();
        let budget = ActionBudget {
            per_session: 10,
            per_hour: 1,
        };
        usage.begin_hour(at(2 * SECS_PER_HOUR + 10));
        usage.spend();
        assert!(usage.check(&budget).is_err());
        // The clock moves back an hour: the count stays, so the hour cannot be exceeded.
        usage.begin_hour(at(SECS_PER_HOUR + 10));
        assert_eq!(usage.hour_actions, 1);
        assert!(usage.check(&budget).is_err());
        // The next real hour rolls over.
        usage.begin_hour(at(3 * SECS_PER_HOUR + 20));
        assert_eq!(usage.hour_actions, 0);
        assert!(usage.check(&budget).is_ok());
    }

    #[test]
    fn reset_session_clears_only_the_session_count() {
        let mut usage = Usage::default();
        let budget = ActionBudget {
            per_session: 2,
            per_hour: 2,
        };
        usage.begin_hour(at(1_000));
        usage.spend();
        usage.spend();
        usage.reset_session();
        assert_eq!(usage.session_actions, 0);
        assert_eq!(usage.hour_actions, 2);
        // The hour is still spent.
        assert!(usage.check(&budget).is_err());
    }
}
