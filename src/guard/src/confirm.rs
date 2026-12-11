//! Confirmation tickets: single use, bound to one action, and short-lived.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use contracts::{ActMode, ActionRequest, ConfirmTicket, Issue, IssueKind};

/// How long a ticket stays good: long enough to read the confirmation card, short enough that a
/// stale yes cannot drive a later action.
pub(crate) const TICKET_TTL: Duration = Duration::from_secs(60);

/// Everything a ticket is bound to, in one canonical string. No hashing: equality on the
/// canonical form cannot collide.
pub(crate) fn ticket_fingerprint(app: &str, mode: ActMode, request: &ActionRequest) -> String {
    serde_json::json!({
        "app": app,
        "mode": mode,
        "verb": request.verb,
        "target": request.target,
        "args": request.args,
    })
    .to_string()
}

/// The same canonical binding for a batch: every step in order, so a ticket for one batch can
/// never confirm another, and reordering the steps makes a different batch.
pub(crate) fn ticket_fingerprint_batch(
    app: &str,
    mode: ActMode,
    requests: &[ActionRequest],
) -> String {
    let steps: Vec<_> = requests
        .iter()
        .map(|request| {
            serde_json::json!({
                "verb": request.verb,
                "target": request.target,
                "args": request.args,
            })
        })
        .collect();
    serde_json::json!({
        "app": app,
        "mode": mode,
        "steps": steps,
    })
    .to_string()
}

#[derive(Debug)]
struct Pending {
    fingerprint: String,
    /// The grant the ticket was issued under, so a revoke can cancel exactly its confirmations.
    app: String,
    mode: ActMode,
    /// The verbs this ticket covers: one for an action, several for a batch.
    verbs: Vec<String>,
    expires_at: Instant,
}

#[derive(Debug, Default)]
pub(crate) struct TicketBook {
    pending: HashMap<ConfirmTicket, Pending>,
    /// Used tickets are kept until their expiry, so a replay is told it was already used rather
    /// than reported as unknown.
    used: HashMap<ConfirmTicket, Instant>,
}

impl TicketBook {
    pub(crate) fn prune(&mut self, now: Instant) {
        self.pending.retain(|_, pending| pending.expires_at > now);
        self.used.retain(|_, expires_at| *expires_at > now);
    }

    /// Cancels every outstanding confirmation. Used tickets stay until their expiry so a replay
    /// is still recognised as such.
    pub(crate) fn clear_pending(&mut self) {
        self.pending.clear();
    }

    /// Cancels the confirmations issued under the grant for `app` in `mode` covering `verbs`.
    /// An empty `verbs` covers no action verb and cancels nothing; a confirmation for another
    /// grant keeps waiting.
    pub(crate) fn clear_grant(&mut self, app: &str, mode: ActMode, verbs: &[String]) {
        if verbs.is_empty() {
            return;
        }
        self.pending.retain(|_, pending| {
            !(pending.app == app
                && pending.mode == mode
                && verbs
                    .iter()
                    .any(|verb| pending.verbs.iter().any(|covered| covered == verb)))
        });
    }

    /// A fresh unguessable ticket, so a model cannot forge one even knowing the action it asked
    /// for. Nothing is spent here.
    ///
    /// One action has at most one outstanding ticket: re-checking the same action (a UI that
    /// re-renders on every tick, or a caller polling `check`) returns the pending ticket instead
    /// of minting another, so the map cannot grow with the check rate and one user decision
    /// cannot be replayed through several live tickets. Expiry is not extended, so the first
    /// issue still starts the 60 s clock.
    pub(crate) fn issue(
        &mut self,
        fingerprint: String,
        app: &str,
        mode: ActMode,
        verb: &str,
        now: Instant,
    ) -> ConfirmTicket {
        self.issue_verbs(fingerprint, app, mode, &[verb.to_owned()], now)
    }

    /// [`Self::issue`] for a batch: the ticket covers every step's verb, so revoking any of them
    /// cancels the batch confirmation.
    pub(crate) fn issue_verbs(
        &mut self,
        fingerprint: String,
        app: &str,
        mode: ActMode,
        verbs: &[String],
        now: Instant,
    ) -> ConfirmTicket {
        if let Some((ticket, _)) = self
            .pending
            .iter()
            .find(|(_, pending)| pending.fingerprint == fingerprint && pending.expires_at > now)
        {
            return ticket.clone();
        }
        let ticket = ConfirmTicket(uuid::Uuid::new_v4().to_string());
        self.pending.insert(
            ticket.clone(),
            Pending {
                fingerprint,
                app: app.to_owned(),
                mode,
                verbs: verbs.to_vec(),
                expires_at: now + TICKET_TTL,
            },
        );
        ticket
    }

    /// Consumes `ticket` for exactly this action: it must be pending, unexpired and bound to
    /// `fingerprint`. A wrong-fingerprint ticket stays pending, so the right confirmation can
    /// still happen; any successful consume makes replay impossible.
    pub(crate) fn consume(
        &mut self,
        ticket: &ConfirmTicket,
        fingerprint: &str,
        now: Instant,
    ) -> Result<(), Issue> {
        if self.used.contains_key(ticket) {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "the confirmation ticket was already used",
            ));
        }
        let Some(pending) = self.pending.get(ticket) else {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "the confirmation ticket is unknown or expired",
            ));
        };
        if pending.expires_at <= now {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "the confirmation ticket has expired",
            ));
        }
        if pending.fingerprint != fingerprint {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "the confirmation ticket belongs to another action",
            ));
        }
        let expires_at = pending.expires_at;
        self.pending.remove(ticket);
        self.used.insert(ticket.clone(), expires_at);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(verb: &str, args: serde_json::Value) -> ActionRequest {
        ActionRequest {
            verb: verb.into(),
            target: None,
            args,
        }
    }

    #[test]
    fn a_ticket_is_bound_to_exactly_one_action() {
        let click = request("click", serde_json::json!({ "button": "left" }));
        let delete = request("delete", serde_json::json!({ "item": "note" }));
        let click_print = ticket_fingerprint("app", ActMode::Inline, &click);
        let mut book = TicketBook::default();
        let now = Instant::now();
        let ticket = book.issue(click_print.clone(), "app", ActMode::Inline, "click", now);
        let wrong = book
            .consume(
                &ticket,
                &ticket_fingerprint("app", ActMode::Inline, &delete),
                now,
            )
            .unwrap_err();
        assert_eq!(wrong.kind, IssueKind::PermissionDenied);
        // The wrong attempt did not spend the ticket.
        book.consume(&ticket, &click_print, now).unwrap();
    }

    #[test]
    fn a_ticket_works_once_and_not_after_it_expires() {
        let action = request("click", serde_json::json!({}));
        let print = ticket_fingerprint("app", ActMode::Inline, &action);
        let mut book = TicketBook::default();
        let now = Instant::now();
        let ticket = book.issue(print.clone(), "app", ActMode::Inline, "click", now);
        book.consume(&ticket, &print, now).unwrap();
        let replayed = book.consume(&ticket, &print, now).unwrap_err();
        assert!(replayed.message.contains("already used"));

        let later = now + TICKET_TTL + Duration::from_secs(1);
        let ticket = book.issue(print.clone(), "app", ActMode::Inline, "click", later);
        book.prune(later + TICKET_TTL + Duration::from_secs(1));
        let expired = book
            .consume(&ticket, &print, later + TICKET_TTL + Duration::from_secs(1))
            .unwrap_err();
        assert_eq!(expired.kind, IssueKind::PermissionDenied);
        assert!(expired.message.contains("expired"));
    }

    #[test]
    fn re_checking_one_action_reuses_its_pending_ticket() {
        let action = request("delete", serde_json::json!({ "item": "note" }));
        let print = ticket_fingerprint("app", ActMode::Inline, &action);
        let mut book = TicketBook::default();
        let now = Instant::now();
        let first = book.issue(print.clone(), "app", ActMode::Inline, "delete", now);
        let again = book.issue(
            print.clone(),
            "app",
            ActMode::Inline,
            "delete",
            now + Duration::from_secs(10),
        );
        assert_eq!(first, again);
        assert_eq!(book.pending.len(), 1);

        // Another action still gets its own ticket.
        let other = ticket_fingerprint(
            "app",
            ActMode::Inline,
            &request("delete", serde_json::json!({ "item": "other" })),
        );
        let other_ticket = book.issue(other, "app", ActMode::Inline, "delete", now);
        assert_ne!(first, other_ticket);
        assert_eq!(book.pending.len(), 2);

        // Once a ticket is spent, a fresh check mints a new one.
        book.consume(&first, &print, now).unwrap();
        let fresh = book.issue(print.clone(), "app", ActMode::Inline, "delete", now);
        assert_ne!(first, fresh);
        assert_eq!(book.pending.len(), 2);
    }

    #[test]
    fn revoking_a_grant_cancels_only_its_pending_confirmations() {
        let mut book = TicketBook::default();
        let now = Instant::now();
        let doomed = request("delete", serde_json::json!({ "item": "a" }));
        let kept = request("delete", serde_json::json!({ "item": "b" }));
        let other_verb = request("click", serde_json::json!({}));
        let doomed_print = ticket_fingerprint("app-a", ActMode::Inline, &doomed);
        let kept_print = ticket_fingerprint("app-b", ActMode::Inline, &kept);
        let other_print = ticket_fingerprint("app-a", ActMode::Inline, &other_verb);
        let doomed_ticket = book.issue(
            doomed_print.clone(),
            "app-a",
            ActMode::Inline,
            "delete",
            now,
        );
        let kept_ticket = book.issue(kept_print.clone(), "app-b", ActMode::Inline, "delete", now);
        let other_ticket = book.issue(other_print.clone(), "app-a", ActMode::Inline, "click", now);

        book.clear_grant("app-a", ActMode::Inline, &["delete".into()]);
        assert_eq!(book.pending.len(), 2);
        let cancelled = book
            .consume(&doomed_ticket, &doomed_print, now)
            .unwrap_err();
        assert!(cancelled.message.contains("unknown or expired"));
        // The other app's delete and the same app's click still confirm.
        book.consume(&kept_ticket, &kept_print, now).unwrap();
        book.consume(&other_ticket, &other_print, now).unwrap();
    }

    #[test]
    fn an_empty_verb_list_cancels_nothing() {
        let mut book = TicketBook::default();
        let now = Instant::now();
        for (verb, app) in [("click", "app-a"), ("delete", "app-a"), ("click", "app-b")] {
            let request = request(verb, serde_json::json!({}));
            let print = ticket_fingerprint(app, ActMode::Inline, &request);
            book.issue(print, app, ActMode::Inline, verb, now);
        }
        // A grant with no usable verb covers no action, so it owns none of these tickets.
        book.clear_grant("app-a", ActMode::Inline, &[]);
        assert_eq!(book.pending.len(), 3);
    }

    #[test]
    fn a_random_ticket_is_refused() {
        let action = request("click", serde_json::json!({}));
        let print = ticket_fingerprint("app", ActMode::Inline, &action);
        let mut book = TicketBook::default();
        let issue = book
            .consume(&ConfirmTicket("made-up".into()), &print, Instant::now())
            .unwrap_err();
        assert!(issue.message.contains("unknown or expired"));
    }

    #[test]
    fn a_fingerprint_sees_app_mode_and_arguments() {
        let action = request("click", serde_json::json!({ "x": 1 }));
        let base = ticket_fingerprint("app-a", ActMode::Inline, &action);
        assert_ne!(base, ticket_fingerprint("app-b", ActMode::Inline, &action));
        assert_ne!(
            base,
            ticket_fingerprint("app-a", ActMode::Background, &action)
        );
        assert_ne!(
            base,
            ticket_fingerprint(
                "app-a",
                ActMode::Inline,
                &request("click", serde_json::json!({ "x": 2 }))
            )
        );
        assert_eq!(
            base,
            ticket_fingerprint(
                "app-a",
                ActMode::Inline,
                &request("click", serde_json::json!({ "x": 1 }))
            )
        );
    }
}
