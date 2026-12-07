//! Session and hourly action accounting: counts only, never content, app names or targets.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use contracts::{ActMode, ActionBudget, Issue, IssueKind};

const SECS_PER_HOUR: u64 = 3_600;

/// The grant whose own budget bounds an action. The key names policy identifiers only, never a
/// target or content.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct GrantKey {
    pub(crate) app: String,
    pub(crate) verb: String,
    pub(crate) mode: ActMode,
}

impl GrantKey {
    pub(crate) fn of(app: &str, verb: &str, mode: ActMode) -> Self {
        Self {
            app: app.to_owned(),
            verb: verb.to_owned(),
            mode,
        }
    }
}

/// The counters of one grant that carries its own budget.
#[derive(Debug, Clone, Copy, Default)]
struct GrantUsage {
    session_actions: u32,
    hour_actions: u32,
    hour_epoch: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Usage {
    pub(crate) session_actions: u32,
    pub(crate) hour_actions: u32,
    pub(crate) hour_epoch: u64,
    /// Counters of grants that carry their own budget. An action bounded by such a grant is
    /// never checked against the policy-wide budget, so a zero policy budget cannot refuse the
    /// authorization that was just given.
    grants: HashMap<GrantKey, GrantUsage>,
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
        for usage in self.grants.values_mut() {
            if hour > usage.hour_epoch {
                usage.hour_epoch = hour;
                usage.hour_actions = 0;
            }
        }
        // An entry with no live count carries nothing: its hourly count belongs to an older hour
        // and its session count is zero (a fresh authorization or a reset cleared it). Dropping it
        // keeps the map bounded by the grants used this hour instead of every grant ever used; a
        // later spend recreates it. An entry ahead of the clock keeps its counts (see above).
        self.grants
            .retain(|_, usage| usage.session_actions > 0 || usage.hour_actions > 0);
    }

    /// Refuses when the budget named by `grant` is spent. `None` checks the policy-wide
    /// counters; `Some` checks that grant's own counters. A zero budget allows nothing, so
    /// the default policy denies every action that falls back to it.
    pub(crate) fn check(
        &self,
        budget: &ActionBudget,
        grant: Option<&GrantKey>,
    ) -> Result<(), Issue> {
        match grant {
            Some(key) => {
                let usage = self.grants.get(key).copied().unwrap_or_default();
                refuse_if_spent(budget, usage.session_actions, usage.hour_actions)
            }
            None => refuse_if_spent(budget, self.session_actions, self.hour_actions),
        }
    }

    /// Counts one allowed action. Only an action that falls back to the policy-wide budget moves
    /// the policy-wide counters; a grant with its own budget is counted against that grant alone,
    /// so card-authorized actions never consume a hand-written grant's fallback allowance.
    pub(crate) fn spend(&mut self, grant: Option<&GrantKey>) {
        match grant {
            Some(key) => {
                let hour_epoch = self.hour_epoch;
                let usage = self.grants.entry(key.clone()).or_insert(GrantUsage {
                    hour_epoch,
                    ..GrantUsage::default()
                });
                usage.session_actions = usage.session_actions.saturating_add(1);
                usage.hour_actions = usage.hour_actions.saturating_add(1);
            }
            None => {
                self.session_actions = self.session_actions.saturating_add(1);
                self.hour_actions = self.hour_actions.saturating_add(1);
            }
        }
    }

    pub(crate) fn reset_session(&mut self) {
        self.session_actions = 0;
        for usage in self.grants.values_mut() {
            usage.session_actions = 0;
        }
    }

    /// A fresh authorization of this grant starts its session count over. The hour count stays:
    /// re-authorizing must not lift the hourly rate limit.
    pub(crate) fn reset_grant_session(&mut self, key: &GrantKey) {
        let hour_epoch = self.hour_epoch;
        let usage = self.grants.entry(key.clone()).or_insert(GrantUsage {
            hour_epoch,
            ..GrantUsage::default()
        });
        usage.session_actions = 0;
    }
}

fn refuse_if_spent(
    budget: &ActionBudget,
    session_actions: u32,
    hour_actions: u32,
) -> Result<(), Issue> {
    if session_actions >= budget.per_session {
        return Err(Issue::new(
            IssueKind::OverBudget,
            "the session's action budget is spent",
        ));
    }
    if hour_actions >= budget.per_hour {
        return Err(Issue::new(
            IssueKind::OverBudget,
            "this hour's action budget is spent",
        ));
    }
    Ok(())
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
        let issue = usage.check(&ActionBudget::default(), None).unwrap_err();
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
        usage.check(&budget, None).unwrap();
        usage.spend(None);
        // The hour is spent even though the session has room.
        assert_eq!(
            usage.check(&budget, None).unwrap_err().kind,
            IssueKind::OverBudget
        );
        usage.begin_hour(at(10_000 + SECS_PER_HOUR));
        usage.check(&budget, None).unwrap();
        usage.spend(None);
        // The session's second action is now spent too.
        assert_eq!(
            usage.check(&budget, None).unwrap_err().kind,
            IssueKind::OverBudget
        );
        usage.begin_hour(at(10_000 + 2 * SECS_PER_HOUR));
        assert_eq!(
            usage.check(&budget, None).unwrap_err().kind,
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
        usage.spend(None);
        assert!(usage.check(&budget, None).is_err());
        usage.begin_hour(at(1_000 + SECS_PER_HOUR));
        assert_eq!(usage.hour_actions, 0);
        assert!(usage.check(&budget, None).is_ok());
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
        usage.spend(None);
        assert!(usage.check(&budget, None).is_err());
        // The clock moves back an hour: the count stays, so the hour cannot be exceeded.
        usage.begin_hour(at(SECS_PER_HOUR + 10));
        assert_eq!(usage.hour_actions, 1);
        assert!(usage.check(&budget, None).is_err());
        // The next real hour rolls over.
        usage.begin_hour(at(3 * SECS_PER_HOUR + 20));
        assert_eq!(usage.hour_actions, 0);
        assert!(usage.check(&budget, None).is_ok());
    }

    #[test]
    fn reset_session_clears_only_the_session_count() {
        let mut usage = Usage::default();
        let budget = ActionBudget {
            per_session: 2,
            per_hour: 2,
        };
        usage.begin_hour(at(1_000));
        usage.spend(None);
        usage.spend(None);
        usage.reset_session();
        assert_eq!(usage.session_actions, 0);
        assert_eq!(usage.hour_actions, 2);
        // The hour is still spent.
        assert!(usage.check(&budget, None).is_err());
    }

    fn key(verb: &str) -> GrantKey {
        GrantKey::of("com.apple.TextEdit", verb, ActMode::Inline)
    }

    #[test]
    fn a_grants_own_budget_is_independent_of_the_policy_budget() {
        let mut usage = Usage::default();
        let zero = ActionBudget::default();
        let granted = ActionBudget {
            per_session: 2,
            per_hour: 10,
        };
        usage.begin_hour(at(1_000));
        let click = key("click");
        // The zero policy budget refuses an action that falls back to it...
        assert_eq!(
            usage.check(&zero, None).unwrap_err().kind,
            IssueKind::OverBudget
        );
        // ...but never the grant that carries its own budget.
        usage.check(&granted, Some(&click)).unwrap();
        usage.spend(Some(&click));
        usage.check(&granted, Some(&click)).unwrap();
        usage.spend(Some(&click));
        assert_eq!(
            usage.check(&granted, Some(&click)).unwrap_err().kind,
            IssueKind::OverBudget
        );
        // Another grant's counters are untouched.
        let type_key = key("type");
        usage.check(&granted, Some(&type_key)).unwrap();
    }

    #[test]
    fn a_grants_hour_resets_with_the_hour_and_its_session_count_does_not() {
        let mut usage = Usage::default();
        let budget = ActionBudget {
            per_session: 1,
            per_hour: 1,
        };
        let click = key("click");
        usage.begin_hour(at(1_000));
        usage.spend(Some(&click));
        assert!(usage.check(&budget, Some(&click)).is_err());
        usage.begin_hour(at(1_000 + SECS_PER_HOUR));
        // The hour is fresh, but the grant's session action is still spent.
        assert!(usage.check(&budget, Some(&click)).is_err());
        usage.reset_grant_session(&click);
        assert!(usage.check(&budget, Some(&click)).is_ok());
    }

    #[test]
    fn reauthorizing_keeps_the_hourly_count() {
        let mut usage = Usage::default();
        let budget = ActionBudget {
            per_session: 5,
            per_hour: 1,
        };
        let click = key("click");
        usage.begin_hour(at(1_000));
        usage.spend(Some(&click));
        usage.reset_grant_session(&click);
        // The session count is refilled, the hour is not.
        assert!(usage.check(&budget, Some(&click)).is_err());
    }

    #[test]
    fn a_budgeted_grant_does_not_consume_the_policy_wide_allowance() {
        let mut usage = Usage::default();
        let policy = ActionBudget {
            per_session: 2,
            per_hour: 10,
        };
        let granted = ActionBudget {
            per_session: 1,
            per_hour: 10,
        };
        let click = key("click");
        usage.begin_hour(at(1_000));
        usage.spend(Some(&click));
        // The hand-written grant that falls back to the policy budget still has both actions.
        usage.check(&policy, None).unwrap();
        usage.spend(None);
        usage.check(&policy, None).unwrap();
        usage.spend(None);
        assert!(usage.check(&policy, None).is_err());
        // The policy-wide counters saw only the fallback actions.
        assert_eq!(usage.session_actions, 2);
        assert_eq!(usage.hour_actions, 2);
        assert_eq!(
            usage.check(&granted, Some(&click)).unwrap_err().kind,
            IssueKind::OverBudget
        );
    }

    #[test]
    fn the_next_hour_drops_grants_that_no_longer_count_anything() {
        let mut usage = Usage::default();
        usage.begin_hour(at(1_000));
        let authorized = key("click");
        usage.reset_grant_session(&authorized);
        let spent = key("type");
        usage.spend(Some(&spent));
        usage.begin_hour(at(1_000 + SECS_PER_HOUR));
        // An authorization that was never used carries nothing; a spent grant keeps its
        // session count until a reset clears it.
        assert!(!usage.grants.contains_key(&authorized));
        assert!(usage.grants.contains_key(&spent));
        assert_eq!(usage.grants.get(&spent).unwrap().session_actions, 1);
    }

    #[test]
    fn reset_session_refills_every_grants_session_count() {
        let mut usage = Usage::default();
        let budget = ActionBudget {
            per_session: 1,
            per_hour: 5,
        };
        let click = key("click");
        usage.begin_hour(at(1_000));
        usage.spend(Some(&click));
        usage.reset_session();
        assert!(usage.check(&budget, Some(&click)).is_ok());
    }
}
