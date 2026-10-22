//! The facade: everything other crates may use from `tweakie-tweaker`.

use tweakie_contracts::{ActMode, ActionOutcome, ActionRequest, Budget, ConfirmTicket, Issue};

pub use crate::ports::{EngineRegistryPort, Ports, SensorPort};

pub struct Tweaker {
    #[expect(dead_code, reason = "read once the stages are built (#53)")]
    ports: Ports,
}

impl Tweaker {
    pub fn new(ports: Ports) -> Self {
        Self { ports }
    }

    /// Normalize → route → execute → verify. Not built: nothing changes, and the outcome says
    /// so.
    pub fn act(&self, request: ActionRequest, mode: ActMode, budget: Budget) -> ActionOutcome {
        let _ = (request, mode, budget);
        ActionOutcome::NotDone(Issue::unsupported("tweaker.act"))
    }

    /// Runs an action the user confirmed. Not built.
    pub fn confirm(&self, ticket: ConfirmTicket) -> ActionOutcome {
        let _ = ticket;
        ActionOutcome::NotDone(Issue::unsupported("tweaker.confirm"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tweakie_contracts::ContextPacket;

    use super::*;

    /// Fake L2s (spec §6 rule 13).
    struct Fake;

    impl EngineRegistryPort for Fake {
        fn invoke(&self, _: &ActionRequest, _: ActMode) -> ActionOutcome {
            ActionOutcome::NotDone(Issue::unsupported("fake.invoke"))
        }
    }

    impl SensorPort for Fake {
        fn capture(&self) -> ContextPacket {
            ContextPacket::default()
        }
    }

    #[test]
    fn act_and_confirm_change_nothing() {
        let fake = Arc::new(Fake);
        let t = Tweaker::new(Ports {
            engines: fake.clone(),
            sensors: fake,
        });
        let request = ActionRequest {
            verb: "click".into(),
            target: None,
            args: Default::default(),
        };
        assert_eq!(
            t.act(request, ActMode::Inline, Budget::default()),
            ActionOutcome::NotDone(Issue::unsupported("tweaker.act"))
        );
        assert_eq!(
            t.confirm(ConfirmTicket("t1".into())),
            ActionOutcome::NotDone(Issue::unsupported("tweaker.confirm"))
        );
    }
}
