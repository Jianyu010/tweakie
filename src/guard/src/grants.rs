//! Per-app, per-verb grants with an exact mode. Default deny: a verb, app or mode not named by
//! a grant is refused.

use contracts::{ActMode, ActionGrant, ActionPolicy, Issue, IssueKind};

/// The mode a grant covers. `None` grants only `Inline`, never `Background`.
fn granted_mode(grant: &ActionGrant) -> ActMode {
    grant.mode.unwrap_or(ActMode::Inline)
}

fn mode_name(mode: ActMode) -> &'static str {
    match mode {
        ActMode::Inline => "inline",
        ActMode::Background => "background",
    }
}

/// The grant that covers `app` + `verb` in exactly `mode`, or the issue saying which part is
/// missing. The app and verb are policy keys, not content; neither is an argument the model
/// controls after normalization.
pub(crate) fn authorize<'a>(
    policy: &'a ActionPolicy,
    app: &str,
    verb: &str,
    mode: ActMode,
) -> Result<&'a ActionGrant, Issue> {
    if app.trim().is_empty() {
        return Err(Issue::new(
            IssueKind::PermissionDenied,
            "the action names no app to grant",
        ));
    }
    if verb.trim().is_empty() {
        return Err(Issue::new(
            IssueKind::PermissionDenied,
            "the action names no verb to grant",
        ));
    }
    let mut named = false;
    for grant in &policy.grants {
        if grant.app != app || !grant.verbs.iter().any(|candidate| candidate == verb) {
            continue;
        }
        named = true;
        if granted_mode(grant) == mode {
            return Ok(grant);
        }
    }
    if named {
        Err(Issue::new(
            IssueKind::PermissionDenied,
            format!(
                "`{app}` is not granted `{verb}` in {} mode",
                mode_name(mode)
            ),
        ))
    } else {
        Err(Issue::new(
            IssueKind::PermissionDenied,
            format!("`{app}` has no action grant for `{verb}`"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grant(app: &str, verb: &str, mode: Option<ActMode>) -> ActionGrant {
        ActionGrant {
            app: app.into(),
            verbs: vec![verb.into()],
            mode,
        }
    }

    fn policy(grants: Vec<ActionGrant>) -> ActionPolicy {
        ActionPolicy {
            grants,
            ..ActionPolicy::default()
        }
    }

    #[test]
    fn an_app_or_verb_without_a_grant_is_refused() {
        let one = policy(vec![grant("com.apple.TextEdit", "click", None)]);
        let missing_app =
            authorize(&one, "com.apple.Safari", "click", ActMode::Inline).unwrap_err();
        assert_eq!(missing_app.kind, IssueKind::PermissionDenied);
        let missing_verb =
            authorize(&one, "com.apple.TextEdit", "type", ActMode::Inline).unwrap_err();
        assert_eq!(missing_verb.kind, IssueKind::PermissionDenied);
        let none = policy(vec![]);
        assert!(authorize(&none, "com.apple.TextEdit", "click", ActMode::Inline).is_err());
    }

    #[test]
    fn a_grant_without_a_mode_covers_inline_only() {
        let policy = policy(vec![grant("com.apple.TextEdit", "click", None)]);
        assert!(authorize(&policy, "com.apple.TextEdit", "click", ActMode::Inline).is_ok());
        let background =
            authorize(&policy, "com.apple.TextEdit", "click", ActMode::Background).unwrap_err();
        assert_eq!(background.kind, IssueKind::PermissionDenied);
    }

    #[test]
    fn a_background_grant_never_accepts_an_inline_request() {
        let policy = policy(vec![grant(
            "com.apple.TextEdit",
            "click",
            Some(ActMode::Background),
        )]);
        assert!(authorize(&policy, "com.apple.TextEdit", "click", ActMode::Background).is_ok());
        let inline =
            authorize(&policy, "com.apple.TextEdit", "click", ActMode::Inline).unwrap_err();
        assert_eq!(inline.kind, IssueKind::PermissionDenied);
    }

    #[test]
    fn the_grant_must_name_the_app_exactly() {
        let policy = policy(vec![grant("TextEdit", "click", None)]);
        assert!(authorize(&policy, "com.apple.TextEdit", "click", ActMode::Inline).is_err());
        assert!(authorize(&policy, "TextEdit", "", ActMode::Inline).is_err());
        assert!(authorize(&policy, "", "click", ActMode::Inline).is_err());
    }
}
