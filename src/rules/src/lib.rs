//! L0 Rules (Data) (RFC #198, issue #192): the declarative configuration every sub-system
//! reads instead of hard-coded `if-else` branches — activation triggers, debounce windows,
//! cooldowns, token/time budgets, Persona quotas and the privacy deny list.
//!
//! Tables are plain serde values ([`RuleSet`]) loadable from TOML or JSON data files
//! ([`RuleSet::from_toml`], [`RuleSet::from_json`]); partial files fall back to the documented
//! defaults ([`RuleSet::default`]). The trigger vocabulary reuses `contracts::ProbeTrigger` so
//! a rule and a Probe observation always name the same event.

mod tables;

pub use tables::{
    ActivationResponse, ActivationRule, ActivationRules, AppClass, AppRules, BudgetRules,
    DebounceRules, PersonaRules, PrivacyRules, ProactiveRules, RuleError, RuleSet, RuleViolation,
    UsageRules,
};
