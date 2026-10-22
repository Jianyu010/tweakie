//! The facade: everything other crates may use from `tweakie-guard`.

use tweakie_contracts::{ActionRequest, Issue, ToolManifest, TraceEvent};

/// What a registry asks Guard about before an invoke.
#[derive(Debug, Clone, Copy)]
pub enum Subject<'a> {
    Tool(&'a ToolManifest),
    Action(&'a ActionRequest),
}

#[derive(Debug, Default)]
pub struct Guard;

impl Guard {
    /// `Ok` when `subject` may run now. Until grants exist every check is refused with an
    /// `Unsupported` issue, so nothing runs behind an unbuilt Guard.
    pub fn check(&self, subject: Subject<'_>) -> Result<(), Issue> {
        let _ = subject;
        Err(Issue::unsupported("guard.check"))
    }

    /// Appends `event` to the audit log.
    pub fn record(&self, event: &TraceEvent) -> Result<(), Issue> {
        let _ = event;
        Err(Issue::unsupported("guard.record"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tweakie_contracts::IssueKind;

    #[test]
    fn refuses_everything_until_built() {
        let request = ActionRequest {
            verb: "click".into(),
            target: None,
            args: Default::default(),
        };
        let refused = Guard.check(Subject::Action(&request)).unwrap_err();
        assert_eq!(refused.kind, IssueKind::Unsupported);
    }
}
