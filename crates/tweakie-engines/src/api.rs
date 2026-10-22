//! The facade: everything other crates may use from `tweakie-engines`.

use tweakie_contracts::{ActMode, ActionOutcome, ActionRequest, Issue};

/// An engine the Tweaker can act through: one rung of its ladder.
pub trait ActionEngine: Send + Sync {
    fn name(&self) -> &str;

    fn invoke(&self, request: &ActionRequest, mode: ActMode) -> ActionOutcome;
}

/// The engine registry. It will call Guard on every invoke; until engines exist nothing runs.
#[derive(Debug, Default)]
pub struct Engines;

impl Engines {
    pub fn invoke(&self, request: &ActionRequest, mode: ActMode) -> ActionOutcome {
        let _ = (request, mode);
        ActionOutcome::NotDone(Issue::unsupported("engines.invoke"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_runs_until_engines_exist() {
        let request = ActionRequest {
            verb: "click".into(),
            target: None,
            args: Default::default(),
        };
        assert_eq!(
            Engines.invoke(&request, ActMode::Inline),
            ActionOutcome::NotDone(Issue::unsupported("engines.invoke"))
        );
    }
}
