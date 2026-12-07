//! Per-app, per-verb grants with an exact mode. Default deny: a verb, app or mode not named by
//! a grant is refused.

use contracts::{ActMode, ActionGrant, Issue, IssueKind};

/// The mode a grant covers. `None` grants only `Inline`, never `Background`.
pub(crate) fn granted_mode(grant: &ActionGrant) -> ActMode {
    grant.mode.unwrap_or(ActMode::Inline)
}

pub(crate) fn mode_name(mode: ActMode) -> &'static str {
    match mode {
        ActMode::Inline => "inline",
        ActMode::Background => "background",
    }
}

/// What a search over a grant list found.
#[derive(Debug)]
pub(crate) enum Lookup<'a> {
    /// A grant covers the app and verb in exactly this mode.
    Granted(&'a ActionGrant),
    /// No grant names the app and verb at all: the user may authorize it (A1.6). A grant that
    /// names them in another mode is not missing; it is a refusal.
    Missing,
}

/// The grant covering `app` + `verb` in exactly `mode`. The app and verb are policy keys, not
/// content; neither is an argument the model controls after normalization. An empty key is
/// malformed and never becomes an authorization card.
pub(crate) fn lookup<'a>(
    grants: &'a [ActionGrant],
    app: &str,
    verb: &str,
    mode: ActMode,
) -> Result<Lookup<'a>, Issue> {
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
    for grant in grants {
        if grant.app != app || !grant.verbs.iter().any(|candidate| candidate == verb) {
            continue;
        }
        named = true;
        if granted_mode(grant) == mode {
            return Ok(Lookup::Granted(grant));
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
        Ok(Lookup::Missing)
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
            budget: None,
        }
    }

    fn granted(grants: &[ActionGrant], app: &str, verb: &str, mode: ActMode) -> bool {
        matches!(
            lookup(grants, app, verb, mode),
            Ok(Lookup::Granted(grant)) if grant.app == app
        )
    }

    #[test]
    fn an_app_or_verb_without_a_grant_is_missing_not_denied() {
        let one = [grant("com.apple.TextEdit", "click", None)];
        assert!(matches!(
            lookup(&one, "com.apple.Safari", "click", ActMode::Inline),
            Ok(Lookup::Missing)
        ));
        assert!(matches!(
            lookup(&one, "com.apple.TextEdit", "type", ActMode::Inline),
            Ok(Lookup::Missing)
        ));
        assert!(matches!(
            lookup(&[], "com.apple.TextEdit", "click", ActMode::Inline),
            Ok(Lookup::Missing)
        ));
    }

    #[test]
    fn a_grant_without_a_mode_covers_inline_only() {
        let one = [grant("com.apple.TextEdit", "click", None)];
        assert!(granted(
            &one,
            "com.apple.TextEdit",
            "click",
            ActMode::Inline
        ));
        let background =
            lookup(&one, "com.apple.TextEdit", "click", ActMode::Background).unwrap_err();
        assert_eq!(background.kind, IssueKind::PermissionDenied);
        assert!(background.message.contains("background"));
    }

    #[test]
    fn a_background_grant_never_accepts_an_inline_request() {
        let one = [grant(
            "com.apple.TextEdit",
            "click",
            Some(ActMode::Background),
        )];
        assert!(granted(
            &one,
            "com.apple.TextEdit",
            "click",
            ActMode::Background
        ));
        let inline = lookup(&one, "com.apple.TextEdit", "click", ActMode::Inline).unwrap_err();
        assert_eq!(inline.kind, IssueKind::PermissionDenied);
    }

    #[test]
    fn the_grant_must_name_the_app_exactly() {
        let one = [grant("TextEdit", "click", None)];
        assert!(matches!(
            lookup(&one, "com.apple.TextEdit", "click", ActMode::Inline),
            Ok(Lookup::Missing)
        ));
        assert!(lookup(&one, "TextEdit", "", ActMode::Inline).is_err());
        assert!(lookup(&one, "", "click", ActMode::Inline).is_err());
    }
}
