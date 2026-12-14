//! The facade: everything other crates may use from `guard`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use std::time::{Instant, SystemTime};

use contracts::{
    ActMode, ActionBudget, ActionGrant, ActionPolicy, ActionRequest, ConfirmTicket, Issue,
    IssueKind, ToolManifest, TraceEvent,
};

use crate::audit;
use crate::budgets::{GrantKey, Usage};
use crate::confirm::{TicketBook, ticket_fingerprint};
use crate::grants;
pub use crate::store::{AuditLog, PolicyStore};

/// The bounded budget every panel authorization carries. It is Guard's own default, not a policy
/// the user edits: the authorization card states it, and the grant enforces it. Three actions
/// per conversation, fifteen per hour.
pub const DEFAULT_AUTHORIZATION_BUDGET: ActionBudget = ActionBudget {
    per_session: 3,
    per_hour: 15,
};

/// The largest budget a stored authorization may carry. Guard only ever writes
/// [`DEFAULT_AUTHORIZATION_BUDGET`]; the bound keeps a programming error from persisting an
/// effectively unlimited grant.
pub const MAX_AUTHORIZATION_BUDGET: ActionBudget = ActionBudget {
    per_session: 20,
    per_hour: 100,
};

/// How long the user's authorization lasts: the current conversation, or until revoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorizationScope {
    /// Held in Guard's book and cleared by the e-stop or a new conversation.
    Session,
    /// Written to the policy file; a restart keeps it.
    Always,
}

impl AuthorizationScope {
    pub fn name(self) -> &'static str {
        match self {
            Self::Session => "this conversation",
            Self::Always => "always",
        }
    }
}

/// What Guard decides about one subject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardVerdict {
    /// The action may run now; one action has been spent from the budget.
    Allow,
    /// An irreversible action: the user must confirm this ticket in the panel. Nothing is spent
    /// until the confirmed retry.
    NeedsConfirmation(ConfirmTicket),
    /// No grant covers this action: the panel offers the user a session or always authorization.
    /// Nothing was spent.
    NeedsAuthorization,
}

/// What a caller asks Guard about.
#[derive(Debug, Clone, Copy)]
pub enum Subject<'a> {
    /// A tool manifest a registry is about to offer. Not gated in P6: tool-manifest policy is
    /// not designed, so asking stays refused rather than silently allowed.
    Tool(&'a ToolManifest),
    /// An action about to run. The caller resolves the stable app id from the target and passes
    /// the mode it will use; Guard performs no I/O and never reads `args`.
    Action {
        request: &'a ActionRequest,
        app: &'a str,
        mode: ActMode,
    },
    /// A bounded batch about to run under one confirmation. Every step must be covered by the
    /// same app's grant; the batch issues one ticket for the steps as a whole, and each executed
    /// step spends its own budget.
    Batch {
        requests: &'a [ActionRequest],
        app: &'a str,
        mode: ActMode,
    },
}

/// The local policy Guard reads, and the writes it needs: the e-stop, standing grants, and their
/// revocation.
pub trait ActionPolicyPort: Send + Sync {
    fn policy(&self) -> ActionPolicy;

    /// Persists the e-stop flag, so a restart agrees with the runtime. An implementation that
    /// cannot persist returns an issue; `stop` has still taken effect in this process.
    fn set_stopped(&self, stopped: bool) -> Result<(), Issue>;

    /// Persists one "always" authorization, replacing the grant that covered the same app, verb
    /// and mode. On success the next [`Self::policy`] call must already include it.
    /// A policy source that cannot store grants returns an issue, and an "always" card is
    /// refused rather than silently downgraded to a session grant.
    fn set_grant(&self, _grant: &ActionGrant) -> Result<(), Issue> {
        Err(Issue::new(
            IssueKind::Unsupported,
            "this action policy source cannot store grants",
        ))
    }

    /// Removes `verbs` from the standing grant for `app` in `mode`, and removes the grant when no
    /// verb is left. An empty `verbs` removes the matching grant that has no usable verb, so a
    /// hand-written grant with no usable verb can still be withdrawn without touching another
    /// grant for the same app and mode. Returns whether a stored grant changed: `false` means no
    /// grant matched, so the caller must not report a revocation that did not happen. The write
    /// must take effect for the next [`Self::policy`] call; a source that cannot edit grants
    /// returns an issue.
    fn revoke_grant(&self, _app: &str, _verbs: &[String], _mode: ActMode) -> Result<bool, Issue> {
        Err(Issue::new(
            IssueKind::Unsupported,
            "this action policy source cannot revoke grants",
        ))
    }

    /// Why the policy now in force is the fail-closed default, if it is. Display only: the gate
    /// never depends on it. A port that keeps no note simply has none.
    fn note(&self) -> Option<String> {
        None
    }

    /// Whether the live policy is the fail-closed default because its source could not be read
    /// or parsed. The gate refuses every action in that state instead of treating the empty
    /// default as a policy that merely grants nothing. A port that always has a policy reports
    /// `false`.
    fn fail_closed(&self) -> bool {
        false
    }
}

/// The append-only audit log. Guard only appends; where the lines are kept is the port's
/// business.
pub trait AuditPort: Send + Sync {
    fn append(&self, event: TraceEvent) -> Result<(), Issue>;
}

#[derive(Debug, Default)]
struct Book {
    usage: Usage,
    tickets: TicketBook,
    /// "This conversation" authorizations. They are never persisted and the e-stop clears them;
    /// "always" grants go through the policy port instead.
    session_grants: Vec<ActionGrant>,
}

/// What an e-stop switch achieved, reported step by step because the steps can fail apart: a
/// stop can be in force while its stored copy or its audit line is not. `issue` is the first
/// failure, if any.
#[derive(Clone, Debug)]
pub struct SwitchOutcome {
    /// The requested state is in force in this process.
    pub in_force: bool,
    /// The requested state is stored, so a restart agrees.
    pub persisted: bool,
    /// This request's audit line was written.
    pub audited: bool,
    pub issue: Option<Issue>,
}

/// What a grant revoke achieved. The store write and its audit line can fail apart: once the
/// store changed, a failed audit line does not undo it, so `issue` is reported separately rather
/// than as a failed revoke.
#[derive(Clone, Debug)]
pub struct RevokeOutcome {
    /// A stored grant changed.
    pub changed: bool,
    /// The audit line could not be written; the revocation still stands.
    pub issue: Option<Issue>,
}

/// The one policy gate every action invoke passes (P6, ADR-0004). The default policy grants
/// nothing, so an unconfigured Guard refuses every action.
pub struct Guard {
    policy: Arc<dyn ActionPolicyPort>,
    audit: Arc<dyn AuditPort>,
    stop: AtomicBool,
    /// Counts stops. A resume that was requested before the latest stop is refused, so a resume
    /// thread that merely acquires the lock later cannot clear a newer stop.
    stop_rev: AtomicU64,
    /// Counts session resets (a new or resumed conversation, and the e-stop that clears session
    /// grants). An authorization names the generation its card was offered in, so a click that
    /// arrives after the conversation moved on cannot grant into the new one.
    session_generation: AtomicU64,
    /// Serializes stop and resume.
    estop: Mutex<()>,
    /// Budget counters and tickets share one lock: consuming a ticket and spending its budget
    /// is one atomic step, and concurrent confirms cannot both succeed.
    book: Mutex<Book>,
}

impl Guard {
    pub fn new(policy: Arc<dyn ActionPolicyPort>, audit: Arc<dyn AuditPort>) -> Self {
        Self {
            policy,
            audit,
            stop: AtomicBool::new(false),
            stop_rev: AtomicU64::new(0),
            session_generation: AtomicU64::new(0),
            estop: Mutex::new(()),
            book: Mutex::new(Book::default()),
        }
    }

    /// The policy Guard is currently reading. Display only: the gate re-reads it on every call.
    pub fn policy(&self) -> ActionPolicy {
        self.policy.policy()
    }

    /// Whether the e-stop is set, from the runtime flag or the persisted policy. Display only:
    /// the gate re-reads both on every call.
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst) || self.policy.policy().stopped
    }

    /// Why the policy currently in force is the fail-closed default, if it is. Display only:
    /// the gate never depends on it.
    pub fn policy_note(&self) -> Option<String> {
        self.policy.note()
    }

    /// The user's answer to a `NeedsAuthorization` card. Grants `app` + `verb` in exactly
    /// `mode` with [`DEFAULT_AUTHORIZATION_BUDGET`], either for this conversation or always
    /// (persisted through the policy port). Outstanding confirmation tickets die with any
    /// re-authorization, and the grant's session count starts over; its hourly count does not.
    ///
    /// The card is refused, never half-applied: the stop is re-checked under the book lock, the
    /// audit line is written before the grant is stored, and an "always" store that fails is
    /// audited and returns an error, so a standing grant never appears without its audit line.
    /// An idempotent retry leaves one grant, not two.
    pub fn authorize(
        &self,
        app: &str,
        verb: &str,
        mode: ActMode,
        scope: AuthorizationScope,
    ) -> Result<ActionGrant, Issue> {
        self.authorize_in(
            app,
            verb,
            mode,
            scope,
            self.session_generation.load(Ordering::SeqCst),
        )
    }

    /// [`Self::authorize`] for a card offered in conversation `generation`: the click is refused
    /// if the conversation moved on while the card was visible, so its session grant never lands
    /// in a conversation that did not grant it.
    pub fn authorize_in(
        &self,
        app: &str,
        verb: &str,
        mode: ActMode,
        scope: AuthorizationScope,
        generation: u64,
    ) -> Result<ActionGrant, Issue> {
        self.authorize_verbs_in(app, &[verb.to_owned()], mode, scope, generation)
    }

    /// [`Self::authorize_in`] for a batch: one click grants every verb the batch uses, so the
    /// previewed steps need no second authorization card.
    pub fn authorize_verbs_in(
        &self,
        app: &str,
        verbs: &[String],
        mode: ActMode,
        scope: AuthorizationScope,
        generation: u64,
    ) -> Result<ActionGrant, Issue> {
        if app.trim().is_empty() {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "the action names no app to authorize",
            ));
        }
        if verbs.is_empty() || verbs.iter().any(|verb| verb.trim().is_empty()) {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "the action names no verb to authorize",
            ));
        }
        let mut seen = std::collections::HashSet::new();
        let mut verbs = verbs.to_vec();
        verbs.retain(|verb| seen.insert(verb.clone()));
        self.refuse_unavailable()?;
        let policy = self.policy.policy();
        self.refuse_while_stopped(&policy)?;
        let grant = ActionGrant {
            app: app.to_owned(),
            verbs: verbs.clone(),
            mode: Some(mode),
            budget: Some(DEFAULT_AUTHORIZATION_BUDGET),
        };
        {
            let mut book = self.book();
            // Re-read under the lock, like `check`: a stop that landed after the fast-path read
            // above must not be granted through. The audit and the stored grant happen here so
            // a stop cannot interleave between the check and the effect.
            if self.stop.load(Ordering::SeqCst) || policy.stopped {
                return Err(stopped_issue());
            }
            // Read under the book lock this reset moves the generation under: a reset that lands
            // after this check finds the grant here and clears it, and one that lands before
            // refuses this click.
            if self.session_generation.load(Ordering::SeqCst) != generation {
                return Err(Issue::new(
                    IssueKind::PermissionDenied,
                    "the conversation changed before the authorization was answered",
                ));
            }
            let named = verbs
                .iter()
                .map(|verb| format!("`{verb}`"))
                .collect::<Vec<_>>()
                .join(", ");
            self.audit_event(&format!(
                "the user authorized {named} for `{app}` in {} mode ({}, {} per conversation / {} per hour)",
                grants::mode_name(mode),
                scope.name(),
                DEFAULT_AUTHORIZATION_BUDGET.per_session,
                DEFAULT_AUTHORIZATION_BUDGET.per_hour,
            ))?;
            if scope == AuthorizationScope::Always
                && let Err(issue) = self.policy.set_grant(&grant)
            {
                let _ = self
                    .audit_event("the standing authorization was not stored; the card is refused");
                return Err(issue);
            }
            book.tickets.clear_pending();
            for verb in &verbs {
                book.usage
                    .reset_grant_session(&GrantKey::of(app, verb, mode));
            }
            if scope == AuthorizationScope::Session {
                book.session_grants.retain(|existing| {
                    !(existing.app == app
                        && existing
                            .verbs
                            .iter()
                            .any(|candidate| verbs.iter().any(|verb| verb == candidate))
                        && grants::granted_mode(existing) == mode)
                });
                book.session_grants.push(grant.clone());
            }
        }
        Ok(grant)
    }

    /// Withdraws `verbs` from the standing grant for `app` in `mode`; an empty `verbs` withdraws
    /// the grant that has no usable verb. The policy write happens
    /// under the book lock so it cannot interleave with a check: the next action sees the grant
    /// gone, its outstanding confirmation dies with it, and a session grant for the same verbs is
    /// dropped too. Executed actions are not touched. The e-stop state is independent.
    /// `Ok` reports whether a stored grant changed; the audit names a no-op as such instead of
    /// claiming a revocation. An audit failure is returned in the outcome, never as a failed
    /// revoke, because the store write already happened.
    pub fn revoke_grant(
        &self,
        app: &str,
        verbs: &[String],
        mode: ActMode,
    ) -> Result<RevokeOutcome, Issue> {
        if app.trim().is_empty() || verbs.iter().any(|verb| verb.trim().is_empty()) {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "the revoke names an empty app or verb",
            ));
        }
        let mut book = self.book();
        let what = if verbs.is_empty() {
            "the whole grant".to_owned()
        } else {
            format!("`{}`", verbs.join("`, `"))
        };
        let changed = match self.policy.revoke_grant(app, verbs, mode) {
            Ok(changed) => changed,
            Err(issue) => {
                // The grant is still in force; say so, so the audit does not read as a revocation.
                let _ = self.audit_event("the standing grant was not revoked");
                return Err(issue);
            }
        };
        let audit = if changed {
            self.audit_event(&format!(
                "the user revoked {what} for `{app}` in {} mode",
                grants::mode_name(mode),
            ))
        } else {
            // A repeated revoke, or one whose verb the grant no longer covers, changed nothing:
            // the audit must not claim a withdrawal the store did not make.
            self.audit_event(&format!(
                "the user's revoke of {what} for `{app}` in {} mode matched no standing grant",
                grants::mode_name(mode),
            ))
        };
        // The store already removed the grant; the in-memory copies die with it even if the
        // audit cannot be written, so a failed audit never leaves a revoke half applied.
        book.tickets.clear_grant(app, mode, verbs);
        book.session_grants.retain_mut(|existing| {
            if existing.app != app || grants::granted_mode(existing) != mode {
                return true;
            }
            if verbs.is_empty() {
                // A grant with no usable verb covers no action, so no session copy of it can
                // exist; another grant for the same app and mode is not this row's to drop.
                return true;
            }
            let before = existing.verbs.len();
            existing
                .verbs
                .retain(|verb| !verbs.iter().any(|revoked| revoked == verb));
            // Only a copy this revoke changed can be emptied; an untouched one is not its to drop.
            existing.verbs.len() == before
                || !existing.verbs.iter().all(|verb| verb.trim().is_empty())
        });
        Ok(RevokeOutcome {
            changed,
            issue: audit.err(),
        })
    }

    /// May `subject` run now? `Allow` spends one action; `NeedsConfirmation` issues a ticket and
    /// spends nothing until the confirmed retry; `NeedsAuthorization` spends nothing and asks the
    /// user to grant the app and verb first.
    pub fn check(&self, subject: Subject<'_>) -> Result<GuardVerdict, Issue> {
        self.check_at(subject, SystemTime::now())
    }

    /// The runtime-only retry after the user confirmed a ticket. The model-facing `act` tool
    /// never receives a ticket and never calls this path.
    pub fn check_confirmed(
        &self,
        subject: Subject<'_>,
        ticket: &ConfirmTicket,
    ) -> Result<GuardVerdict, Issue> {
        self.check_confirmed_at(subject, ticket, SystemTime::now())
    }

    /// Appends the will-act line. An audit that cannot write refuses the dispatch (fail closed),
    /// and an e-stop set since `check` also refuses here.
    pub fn preflight(&self, event: &TraceEvent) -> Result<(), Issue> {
        self.refuse_unavailable()?;
        self.refuse_while_stopped(&self.policy.policy())?;
        self.audit.append(event.clone())
    }

    /// Appends the result line. A failure here cannot undo an action that already ran; the
    /// caller must surface it rather than pretend nothing happened.
    pub fn record(&self, event: &TraceEvent) -> Result<(), Issue> {
        self.audit.append(event.clone())
    }

    /// Ends the conversation: its share of the budget, its grants and its pending confirmations.
    /// The hour counters keep following the hour epoch, so a new conversation cannot lift a rate
    /// limit. A persisted "always" grant is untouched. The session generation moves, so a card
    /// offered in the old conversation cannot be answered into the new one.
    pub fn reset_session(&self) {
        let mut book = self.book();
        book.usage.reset_session();
        book.tickets.clear_pending();
        book.session_grants.clear();
        self.session_generation.fetch_add(1, Ordering::SeqCst);
    }

    /// The conversation generation a card's authorization belongs to; see [`Self::reset_session`].
    pub fn session_generation(&self) -> u64 {
        self.session_generation.load(Ordering::SeqCst)
    }

    /// The e-stop: set the runtime flag, cancel outstanding confirmations, persist the stop and
    /// audit it. The stop holds even when a step fails, and the outcome says which step did.
    /// Serialized with `resume`, so a resume cannot overwrite a newer stop.
    pub fn stop(&self) -> SwitchOutcome {
        // Publish the stop before taking any lock, so an action that starts after this call is
        // refused immediately, even while another thread holds the book or a port is slow.
        self.stop.store(true, Ordering::SeqCst);
        let _estop = self.estop();
        // Republish under the estop lock: a resume that was already inside its critical section
        // may have cleared the fast-path store above.
        self.stop.store(true, Ordering::SeqCst);
        self.stop_rev.fetch_add(1, Ordering::SeqCst);
        {
            // Only `resume` clears the flag, and it holds the estop lock, so the flag stays true
            // here. The pending-ticket clear is under the book lock that `check` takes before it
            // spends or issues anything. Session grants die with the stop: after a resume the
            // user authorizes again, while a persisted "always" grant stays their standing
            // choice.
            let mut book = self.book();
            book.tickets.clear_pending();
            book.session_grants.clear();
            self.session_generation.fetch_add(1, Ordering::SeqCst);
        }
        let persisted = self.policy.set_stopped(true);
        let audited = self.audit_event("the action e-stop is set");
        SwitchOutcome {
            in_force: true,
            persisted: persisted.is_ok(),
            audited: audited.is_ok(),
            issue: persisted.and(audited).err(),
        }
    }

    /// The user's explicit resume. The lift is audited before anything changes and the runtime
    /// flag opens last, under the book lock, so a failed audit or a failed persisted clear
    /// leaves the e-stop set; a failed clear is itself audited when the log still accepts lines.
    /// A stop requested after this resume but served first refuses the resume rather than being
    /// cleared by it.
    pub fn resume(&self) -> SwitchOutcome {
        let seen = self.stop_rev.load(Ordering::SeqCst);
        self.resume_after(seen)
    }

    fn resume_after(&self, seen: u64) -> SwitchOutcome {
        let refused = |issue: Issue, audited: bool| SwitchOutcome {
            in_force: false,
            persisted: false,
            audited,
            issue: Some(issue),
        };
        let _estop = self.estop();
        if self.stop_rev.load(Ordering::SeqCst) != seen {
            return refused(
                Issue::new(
                    IssueKind::PermissionDenied,
                    "a newer e-stop was set after this resume was requested",
                ),
                false,
            );
        }
        if let Err(issue) = self.audit_event("the action e-stop clear is requested") {
            return refused(issue, false);
        }
        if let Err(issue) = self.policy.set_stopped(false) {
            let _ = self.audit_event("the action e-stop stays set: the clear could not be stored");
            return refused(issue, true);
        }
        {
            let _book = self.book();
            self.stop.store(false, Ordering::SeqCst);
        }
        SwitchOutcome {
            in_force: true,
            persisted: true,
            audited: true,
            issue: None,
        }
    }

    fn check_at(&self, subject: Subject<'_>, now: SystemTime) -> Result<GuardVerdict, Issue> {
        self.check_at_instant(subject, now, Instant::now())
    }

    fn check_at_instant(
        &self,
        subject: Subject<'_>,
        now: SystemTime,
        ticket_now: Instant,
    ) -> Result<GuardVerdict, Issue> {
        if let Subject::Batch {
            requests,
            app,
            mode,
        } = subject
        {
            return self.check_batch_at_instant(requests, app, mode, now, ticket_now);
        }
        self.refuse_unavailable()?;
        let (request, app, mode) = action_parts(subject)?;
        // An input verb types only in the foreground. Refuse another mode before any grant or
        // card, so no session grant and no ticket can carry it into the engine.
        if contracts::always_confirmed(&request.verb) && mode != ActMode::Inline {
            return Err(Issue::new(
                IssueKind::Unsupported,
                "the input verb runs only inline, in the foreground",
            ));
        }
        refuse_background_verb(request, mode)?;
        let mut book = self.book();
        // Read the policy under the book lock: a revoke holds the same lock while it writes and
        // clears, so this check cannot resume on a grant the user just withdrew. The port call
        // here keeps the book-then-port order `authorize` and `revoke_grant` use.
        let policy = self.policy.policy();
        // The runtime e-stop is re-read with the fresh policy: `stop` sets the flag before it
        // clears pending tickets under this lock, so a stop that landed cannot be spent through,
        // and a ticket issued here cannot outlive it.
        if self.stop.load(Ordering::SeqCst) || policy.stopped {
            return Err(stopped_issue());
        }
        let (budget, grant) =
            match covering(&policy, &book.session_grants, app, &request.verb, mode)? {
                grants::Lookup::Granted(grant) => (
                    grant.budget.unwrap_or(policy.budget),
                    grant.budget.map(|_| GrantKey::of(app, &request.verb, mode)),
                ),
                // An empty app or verb is malformed (denied above); a real pair nobody granted is
                // exactly what the authorization card is for. Nothing is spent until it is granted.
                grants::Lookup::Missing => return Ok(GuardVerdict::NeedsAuthorization),
            };
        book.usage.begin_hour(now);
        book.usage.check(&budget, grant.as_ref())?;
        // An input verb is confirmed by contract even when no policy names it, so a policy edit
        // can never turn a standing grant into a silent write.
        if contracts::always_confirmed(&request.verb)
            || policy.irreversible.iter().any(|verb| verb == &request.verb)
        {
            book.tickets.prune(ticket_now);
            let ticket = book.tickets.issue(
                ticket_fingerprint(app, mode, request),
                app,
                mode,
                &request.verb,
                ticket_now,
            );
            return Ok(GuardVerdict::NeedsConfirmation(ticket));
        }
        book.usage.spend(grant.as_ref());
        Ok(GuardVerdict::Allow)
    }

    fn check_confirmed_at(
        &self,
        subject: Subject<'_>,
        ticket: &ConfirmTicket,
        now: SystemTime,
    ) -> Result<GuardVerdict, Issue> {
        self.check_confirmed_at_instant(subject, ticket, now, Instant::now())
    }

    /// A batch's first verdict. Every step must be granted; nothing is spent until the user
    /// confirms. A batch always asks for one confirmation, even when every step is granted and
    /// reversible, because the card is where the user sees the steps as one run.
    fn check_batch_at_instant(
        &self,
        requests: &[ActionRequest],
        app: &str,
        mode: ActMode,
        now: SystemTime,
        ticket_now: Instant,
    ) -> Result<GuardVerdict, Issue> {
        self.refuse_unavailable()?;
        check_batch_steps(requests)?;
        check_background_steps(requests, mode)?;
        let mut book = self.book();
        let policy = self.policy.policy();
        if self.stop.load(Ordering::SeqCst) || policy.stopped {
            return Err(stopped_issue());
        }
        check_batch_cap(requests, &policy)?;
        let step_grants: Vec<Option<(ActionBudget, Option<GrantKey>)>> = requests
            .iter()
            .map(|request| step_grant(&policy, &book.session_grants, app, request, mode))
            .collect::<Result<_, _>>()?;
        if step_grants.iter().any(Option::is_none) {
            // An ungranted step is the authorization card; the user's click grants every step's
            // verb, then this check runs again under the new grant.
            return Ok(GuardVerdict::NeedsAuthorization);
        }
        book.usage.begin_hour(now);
        for (index, (budget, grant)) in step_grants.into_iter().flatten().enumerate() {
            if let Err(issue) = book.usage.check(&budget, grant.as_ref()) {
                return Err(step_issue(index, requests.len(), issue));
            }
        }
        let verbs: Vec<String> = requests
            .iter()
            .map(|request| request.verb.clone())
            .collect();
        book.tickets.prune(ticket_now);
        let ticket = book.tickets.issue_verbs(
            crate::confirm::ticket_fingerprint_batch(app, mode, requests),
            app,
            mode,
            &verbs,
            ticket_now,
        );
        Ok(GuardVerdict::NeedsConfirmation(ticket))
    }

    fn check_confirmed_at_instant(
        &self,
        subject: Subject<'_>,
        ticket: &ConfirmTicket,
        now: SystemTime,
        ticket_now: Instant,
    ) -> Result<GuardVerdict, Issue> {
        if let Subject::Batch {
            requests,
            app,
            mode,
        } = subject
        {
            return self.check_confirmed_batch(requests, app, mode, ticket, now, ticket_now);
        }
        self.refuse_unavailable()?;
        let (request, app, mode) = action_parts(subject)?;
        // A ticket for an input verb can only have been issued for the foreground; enforcing it
        // again here keeps a hand-built or replayed background ticket out of the engine.
        if contracts::always_confirmed(&request.verb) && mode != ActMode::Inline {
            return Err(Issue::new(
                IssueKind::Unsupported,
                "the input verb runs only inline, in the foreground",
            ));
        }
        refuse_background_verb(request, mode)?;
        let mut book = self.book();
        // Read the policy under the book lock, like `check_at_instant`, so a confirmation
        // cannot run on a grant a concurrent revoke just withdrew.
        let policy = self.policy.policy();
        if self.stop.load(Ordering::SeqCst) || policy.stopped {
            return Err(stopped_issue());
        }
        let (budget, grant) =
            match covering(&policy, &book.session_grants, app, &request.verb, mode)? {
                grants::Lookup::Granted(grant) => (
                    grant.budget.unwrap_or(policy.budget),
                    grant.budget.map(|_| GrantKey::of(app, &request.verb, mode)),
                ),
                // The card the user confirmed was issued under a grant; if the grant vanished (an
                // e-stop, a session reset or a hand edit), the ticket cannot run it.
                grants::Lookup::Missing => {
                    return Err(Issue::new(
                        IssueKind::PermissionDenied,
                        "the grant covering this action was withdrawn",
                    ));
                }
            };
        book.usage.begin_hour(now);
        book.usage.check(&budget, grant.as_ref())?;
        book.tickets.prune(ticket_now);
        book.tickets
            .consume(ticket, &ticket_fingerprint(app, mode, request), ticket_now)?;
        book.usage.spend(grant.as_ref());
        Ok(GuardVerdict::Allow)
    }

    /// The retry behind the batch's one card. Every step's grant, every step's budget and the
    /// batch ticket must still agree. Nothing is spent here: each executed step spends its own
    /// share, so a batch that stops early leaves the remaining steps unspent.
    fn check_confirmed_batch(
        &self,
        requests: &[ActionRequest],
        app: &str,
        mode: ActMode,
        ticket: &ConfirmTicket,
        now: SystemTime,
        ticket_now: Instant,
    ) -> Result<GuardVerdict, Issue> {
        self.refuse_unavailable()?;
        check_batch_steps(requests)?;
        check_background_steps(requests, mode)?;
        let mut book = self.book();
        let policy = self.policy.policy();
        if self.stop.load(Ordering::SeqCst) || policy.stopped {
            return Err(stopped_issue());
        }
        check_batch_cap(requests, &policy)?;
        let step_grants: Vec<Option<(ActionBudget, Option<GrantKey>)>> = requests
            .iter()
            .map(|request| step_grant(&policy, &book.session_grants, app, request, mode))
            .collect::<Result<_, _>>()?;
        if step_grants.iter().any(Option::is_none) {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "the grant covering this action was withdrawn",
            ));
        }
        book.usage.begin_hour(now);
        for (index, (budget, grant)) in step_grants.into_iter().flatten().enumerate() {
            if let Err(issue) = book.usage.check(&budget, grant.as_ref()) {
                return Err(step_issue(index, requests.len(), issue));
            }
        }
        book.tickets.prune(ticket_now);
        book.tickets.consume(
            ticket,
            &crate::confirm::ticket_fingerprint_batch(app, mode, requests),
            ticket_now,
        )?;
        Ok(GuardVerdict::Allow)
    }

    /// Spends one executed step of a confirmed batch. The grant and the budget are re-read under
    /// the book lock, so a revoke or an exhausted budget after the card was confirmed refuses
    /// this step instead of being spent through.
    pub fn spend_batch_step(
        &self,
        request: &ActionRequest,
        app: &str,
        mode: ActMode,
    ) -> Result<(), Issue> {
        self.refuse_unavailable()?;
        let mut book = self.book();
        let policy = self.policy.policy();
        if self.stop.load(Ordering::SeqCst) || policy.stopped {
            return Err(stopped_issue());
        }
        let Some((budget, grant)) = step_grant(&policy, &book.session_grants, app, request, mode)?
        else {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "the grant covering this action was withdrawn",
            ));
        };
        book.usage.begin_hour(SystemTime::now());
        book.usage.check(&budget, grant.as_ref())?;
        book.usage.spend(grant.as_ref());
        Ok(())
    }

    fn refuse_while_stopped(&self, policy: &ActionPolicy) -> Result<(), Issue> {
        if self.stop.load(Ordering::SeqCst) || policy.stopped {
            return Err(stopped_issue());
        }
        Ok(())
    }

    /// A policy file that could not be read or parsed is not "a policy that grants nothing":
    /// the empty default would otherwise turn every action into an authorization card, hiding
    /// the persisted e-stop and irreversible list it failed to load.
    fn refuse_unavailable(&self) -> Result<(), Issue> {
        if self.policy.fail_closed() {
            return Err(Issue::new(
                IssueKind::PermissionDenied,
                "the action policy could not be read, so every action is refused",
            ));
        }
        Ok(())
    }

    fn audit_event(&self, message: &str) -> Result<(), Issue> {
        self.audit.append(audit::event(message))
    }

    fn estop(&self) -> MutexGuard<'_, ()> {
        self.estop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn book(&self) -> MutexGuard<'_, Book> {
        self.book
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn stopped_issue() -> Issue {
    Issue::new(IssueKind::PermissionDenied, "the action e-stop is set")
}

/// The grant covering the action across the persisted policy and this conversation's grants.
/// A missing pair is the authorization card; a grant naming another mode is still a refusal.
fn covering<'a>(
    policy: &'a ActionPolicy,
    session: &'a [ActionGrant],
    app: &str,
    verb: &str,
    mode: ActMode,
) -> Result<grants::Lookup<'a>, Issue> {
    match grants::lookup(&policy.grants, app, verb, mode) {
        Ok(grants::Lookup::Granted(grant)) => Ok(grants::Lookup::Granted(grant)),
        Ok(grants::Lookup::Missing) => grants::lookup(session, app, verb, mode),
        // A persisted grant for the same pair in another mode is a refusal, but it must not
        // hide an exact session grant the user gave for this mode.
        Err(issue) => match grants::lookup(session, app, verb, mode) {
            Ok(grants::Lookup::Granted(grant)) => Ok(grants::Lookup::Granted(grant)),
            _ => Err(issue),
        },
    }
}

fn action_parts(subject: Subject<'_>) -> Result<(&ActionRequest, &str, ActMode), Issue> {
    match subject {
        Subject::Action { request, app, mode } => Ok((request, app, mode)),
        Subject::Batch { .. } => Err(Issue::new(
            IssueKind::Unsupported,
            "a batch is checked by its own path, not as one action",
        )),
        Subject::Tool(_) => Err(Issue::new(
            IssueKind::Unsupported,
            "guard does not gate tool manifests yet; P6 checks actions",
        )),
    }
}

/// A batch's structural rules Guard enforces itself: non-empty, within the contract ceiling,
/// and semantic verbs only. Input verbs need the foreground and the user's idle state, so they
/// stay one action per call.
fn check_batch_steps(requests: &[ActionRequest]) -> Result<(), Issue> {
    if requests.is_empty() {
        return Err(Issue::new(
            IssueKind::Unsupported,
            "a batch needs at least one action",
        ));
    }
    if requests.len() > contracts::MAX_ACTIONS_PER_RUN as usize {
        return Err(Issue::new(
            IssueKind::Unsupported,
            format!(
                "a batch carries at most {} actions",
                contracts::MAX_ACTIONS_PER_RUN
            ),
        ));
    }
    if let Some(request) = requests
        .iter()
        .find(|request| contracts::always_confirmed(&request.verb))
    {
        return Err(Issue::new(
            IssueKind::Unsupported,
            format!(
                "`{}` cannot run in a batch; input verbs run one call at a time",
                request.verb
            ),
        ));
    }
    Ok(())
}

/// The active policy's per-run limit, re-read at the gate. A batch offered under a higher cap
/// (or dispatched straight through the registry) cannot outlive a lowering of it.
fn check_batch_cap(requests: &[ActionRequest], policy: &ActionPolicy) -> Result<(), Issue> {
    let cap = policy.actions_per_run();
    if requests.len() as u32 > cap {
        return Err(Issue::new(
            IssueKind::PermissionDenied,
            format!(
                "the action policy allows at most {cap} action(s) per run; the batch of {} was \
                 not run",
                requests.len()
            ),
        ));
    }
    Ok(())
}

/// Guard enforces the background allowlist itself, not just the act handler: only the
/// focus-independent pattern verbs may run outside the foreground, and an unknown verb is
/// refused rather than assumed safe. No policy, grant or ticket can widen it.
fn refuse_background_verb(request: &ActionRequest, mode: ActMode) -> Result<(), Issue> {
    if mode == ActMode::Background
        && !contracts::NodeVerb::parse(&request.verb)
            .is_some_and(contracts::NodeVerb::background_allowed)
    {
        return Err(Issue::new(
            IssueKind::Unsupported,
            format!("`{}` runs only inline, in the foreground", request.verb),
        ));
    }
    Ok(())
}

fn check_background_steps(requests: &[ActionRequest], mode: ActMode) -> Result<(), Issue> {
    for (index, request) in requests.iter().enumerate() {
        refuse_background_verb(request, mode)
            .map_err(|issue| step_issue(index, requests.len(), issue))?;
    }
    Ok(())
}

/// One step's effective budget and grant counter, or `None` when no grant covers it. The values
/// are owned, so the caller can spend from the same book without holding the grant borrow.
fn step_grant(
    policy: &ActionPolicy,
    session: &[ActionGrant],
    app: &str,
    request: &ActionRequest,
    mode: ActMode,
) -> Result<Option<(ActionBudget, Option<GrantKey>)>, Issue> {
    match covering(policy, session, app, &request.verb, mode)? {
        grants::Lookup::Granted(grant) => Ok(Some((
            grant.budget.unwrap_or(policy.budget),
            grant.budget.map(|_| GrantKey::of(app, &request.verb, mode)),
        ))),
        grants::Lookup::Missing => Ok(None),
    }
}

/// Names the step a batch-wide refusal belongs to, so the receipt and the model can tell which
/// step stopped the run without exposing its arguments.
fn step_issue(index: usize, total: usize, issue: Issue) -> Issue {
    Issue::new(
        issue.kind,
        format!("step {} of {total}: {}", index + 1, issue.message),
    )
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant, UNIX_EPOCH};

    use super::*;
    use crate::budgets::Usage;

    struct TestPolicy {
        policy: Mutex<ActionPolicy>,
        fail_persist: AtomicBool,
        fail_closed: AtomicBool,
        persisted: Mutex<Vec<bool>>,
    }

    impl TestPolicy {
        fn new(policy: ActionPolicy) -> Self {
            Self {
                policy: Mutex::new(policy),
                fail_persist: AtomicBool::new(false),
                fail_closed: AtomicBool::new(false),
                persisted: Mutex::new(Vec::new()),
            }
        }

        fn set_fail_closed(&self, value: bool) {
            self.fail_closed.store(value, Ordering::SeqCst);
        }

        fn take_persisted(&self) -> Vec<bool> {
            std::mem::take(&mut *self.persisted.lock().unwrap())
        }
    }

    impl ActionPolicyPort for TestPolicy {
        fn policy(&self) -> ActionPolicy {
            self.policy.lock().unwrap().clone()
        }

        fn fail_closed(&self) -> bool {
            self.fail_closed.load(Ordering::SeqCst)
        }

        fn set_stopped(&self, stopped: bool) -> Result<(), Issue> {
            if self.fail_persist.load(Ordering::SeqCst) {
                return Err(Issue::new(IssueKind::Failed, "policy could not be written"));
            }
            self.policy.lock().unwrap().stopped = stopped;
            self.persisted.lock().unwrap().push(stopped);
            Ok(())
        }

        fn set_grant(&self, grant: &contracts::ActionGrant) -> Result<(), Issue> {
            if self.fail_persist.load(Ordering::SeqCst) {
                return Err(Issue::new(IssueKind::Failed, "policy could not be written"));
            }
            let mut policy = self.policy.lock().unwrap();
            policy.grants.push(grant.clone());
            Ok(())
        }

        fn revoke_grant(&self, app: &str, verbs: &[String], mode: ActMode) -> Result<bool, Issue> {
            if self.fail_persist.load(Ordering::SeqCst) {
                return Err(Issue::new(IssueKind::Failed, "policy could not be written"));
            }
            let mut policy = self.policy.lock().unwrap();
            let before = policy.grants.clone();
            policy.grants.retain_mut(|grant| {
                if grant.app != app || grants::granted_mode(grant) != mode {
                    return true;
                }
                if verbs.is_empty() {
                    return !grant.verbs.iter().all(|verb| verb.trim().is_empty());
                }
                let before = grant.verbs.len();
                grant
                    .verbs
                    .retain(|verb| !verbs.iter().any(|revoked| revoked == verb));
                grant.verbs.len() == before
                    || !grant.verbs.iter().all(|verb| verb.trim().is_empty())
            });
            Ok(policy.grants != before)
        }
    }

    #[derive(Default)]
    struct TestAudit {
        events: Mutex<Vec<TraceEvent>>,
        fail: AtomicBool,
    }

    impl AuditPort for TestAudit {
        fn append(&self, event: TraceEvent) -> Result<(), Issue> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(Issue::new(IssueKind::Failed, "the audit log is unwritable"));
            }
            self.events.lock().unwrap().push(event);
            Ok(())
        }
    }

    fn t0() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(100_000)
    }

    fn click_request() -> ActionRequest {
        ActionRequest {
            verb: "click".into(),
            target: None,
            args: serde_json::json!({ "button": "left" }),
        }
    }

    fn delete_request(item: &str) -> ActionRequest {
        ActionRequest {
            verb: "delete".into(),
            target: None,
            args: serde_json::json!({ "item": item }),
        }
    }

    fn grant(verbs: &[&str]) -> contracts::ActionGrant {
        contracts::ActionGrant {
            app: "com.apple.TextEdit".into(),
            verbs: verbs.iter().map(|verb| (*verb).into()).collect(),
            mode: None,
            budget: None,
        }
    }

    fn policy(verbs: &[&str], budget: contracts::ActionBudget) -> ActionPolicy {
        ActionPolicy {
            grants: vec![grant(verbs)],
            budget,
            irreversible: vec!["delete".into()],
            stopped: false,
            max_actions_per_run: 1,
        }
    }

    fn budget(per_session: u32, per_hour: u32) -> contracts::ActionBudget {
        contracts::ActionBudget {
            per_session,
            per_hour,
        }
    }

    fn guard(policy: ActionPolicy) -> (Guard, Arc<TestPolicy>, Arc<TestAudit>) {
        let policy_port = Arc::new(TestPolicy::new(policy));
        let audit = Arc::new(TestAudit::default());
        (
            Guard::new(policy_port.clone(), audit.clone()),
            policy_port,
            audit,
        )
    }

    fn action<'a>(request: &'a ActionRequest, mode: ActMode) -> Subject<'a> {
        Subject::Action {
            request,
            app: "com.apple.TextEdit",
            mode,
        }
    }

    #[test]
    fn the_default_policy_offers_authorization_instead_of_refusing() {
        let (guard, _, _) = guard(ActionPolicy::default());
        let request = click_request();
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::NeedsAuthorization
        );
        // Nothing was spent: the authorization itself is what makes room.
        assert_eq!(
            guard
                .authorize(
                    "com.apple.TextEdit",
                    "click",
                    ActMode::Inline,
                    AuthorizationScope::Session
                )
                .unwrap()
                .budget,
            Some(DEFAULT_AUTHORIZATION_BUDGET)
        );
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::Allow
        );
    }

    #[test]
    fn an_unreadable_policy_refuses_instead_of_offering_authorization() {
        let (guard, policy_port, _) = guard(ActionPolicy::default());
        policy_port.set_fail_closed(true);
        let request = click_request();
        // The empty fallback is not a policy that merely grants nothing: the gate must not turn
        // it into an authorization card over a lost e-stop and irreversible list.
        let issue = guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::PermissionDenied);
        let issue = guard
            .authorize(
                "com.apple.TextEdit",
                "click",
                ActMode::Inline,
                AuthorizationScope::Session,
            )
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::PermissionDenied);
    }

    #[test]
    fn a_card_answered_after_the_conversation_moved_on_grants_nothing() {
        let (guard, _, audit) = guard(ActionPolicy::default());
        let offered_in = guard.session_generation();
        guard.reset_session();
        let issue = guard
            .authorize_in(
                "com.apple.TextEdit",
                "click",
                ActMode::Inline,
                AuthorizationScope::Session,
                offered_in,
            )
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::PermissionDenied);
        // Nothing was granted and nothing was written to the audit log as an authorization.
        let request = click_request();
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::NeedsAuthorization
        );
        assert!(audit.events.lock().unwrap().is_empty());
    }

    #[test]
    fn a_mode_outside_the_grant_is_refused() {
        let (guard, _, _) = guard(policy(&["set-value"], budget(5, 5)));
        let request = ActionRequest {
            verb: "set-value".into(),
            target: None,
            args: serde_json::json!({ "value": "x" }),
        };
        let issue = guard
            .check_at(action(&request, ActMode::Background), t0())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::PermissionDenied);
        assert!(issue.message.contains("background"));
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::Allow
        );
    }

    #[test]
    fn an_allowed_action_spends_one_from_each_budget() {
        let (guard, _, _) = guard(policy(&["click"], budget(2, 1)));
        let request = click_request();
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::Allow
        );
        let spent = guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap_err();
        assert_eq!(spent.kind, IssueKind::OverBudget);
        // The next hour lifts the hourly limit; the session still has one action left.
        assert_eq!(
            guard
                .check_at(
                    action(&request, ActMode::Inline),
                    t0() + Duration::from_secs(3_600)
                )
                .unwrap(),
            GuardVerdict::Allow
        );
        let session_spent = guard
            .check_at(
                action(&request, ActMode::Inline),
                t0() + Duration::from_secs(7_200),
            )
            .unwrap_err();
        assert_eq!(session_spent.kind, IssueKind::OverBudget);
    }

    #[test]
    fn an_irreversible_verb_issues_a_ticket_and_spends_nothing_yet() {
        let (guard, _, _) = guard(policy(&["delete"], budget(1, 1)));
        let request = delete_request("note");
        let GuardVerdict::NeedsConfirmation(ticket) = guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap()
        else {
            panic!("an irreversible verb must need confirmation");
        };
        // The ticket did not spend the one action.
        assert_eq!(
            guard
                .check_confirmed_at(action(&request, ActMode::Inline), &ticket, t0())
                .unwrap(),
            GuardVerdict::Allow
        );
        let budget_spent = guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap_err();
        assert_eq!(budget_spent.kind, IssueKind::OverBudget);
    }

    #[test]
    fn an_input_verb_needs_confirmation_even_when_no_policy_names_it() {
        // A standing grant covers `type`, but the contract still asks the user every time; a
        // policy file that omits the irreversible list cannot make the write silent.
        let mut policy = policy(&["type"], budget(1, 1));
        policy.irreversible.clear();
        let (guard, _, _) = guard(policy);
        let request = ActionRequest {
            verb: "type".into(),
            target: None,
            args: serde_json::json!({ "text": "hello" }),
        };
        let GuardVerdict::NeedsConfirmation(ticket) = guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap()
        else {
            panic!("an input verb must need confirmation");
        };
        assert_eq!(
            guard
                .check_confirmed_at(action(&request, ActMode::Inline), &ticket, t0())
                .unwrap(),
            GuardVerdict::Allow
        );
    }

    #[test]
    fn a_background_input_verb_is_refused_before_any_ticket() {
        // No grant, session grant or card lets an input verb run outside the foreground.
        let (guard, _, _) = guard(policy(&["type"], budget(1, 1)));
        let request = ActionRequest {
            verb: "type".into(),
            target: None,
            args: serde_json::json!({ "text": "hello" }),
        };
        let issue = guard
            .check_at(action(&request, ActMode::Background), t0())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Unsupported);
    }

    #[test]
    fn repeated_checks_of_one_irreversible_action_share_a_ticket() {
        let (guard, _, _) = guard(policy(&["delete"], budget(5, 5)));
        let request = delete_request("note");
        let GuardVerdict::NeedsConfirmation(first) = guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap()
        else {
            panic!("an irreversible verb must need confirmation");
        };
        // A UI that re-checks on every tick must not mint a new live ticket each time.
        let GuardVerdict::NeedsConfirmation(again) = guard
            .check_at(
                action(&request, ActMode::Inline),
                t0() + Duration::from_secs(5),
            )
            .unwrap()
        else {
            panic!("an irreversible verb must need confirmation");
        };
        assert_eq!(first, again);
        // The shared ticket still confirms exactly once.
        guard
            .check_confirmed_at(
                action(&request, ActMode::Inline),
                &first,
                t0() + Duration::from_secs(6),
            )
            .unwrap();
        let replay = guard
            .check_confirmed_at(
                action(&request, ActMode::Inline),
                &first,
                t0() + Duration::from_secs(7),
            )
            .unwrap_err();
        assert_eq!(replay.kind, IssueKind::PermissionDenied);
    }

    #[test]
    fn a_confirmed_ticket_works_once() {
        let (guard, _, _) = guard(policy(&["delete"], budget(5, 5)));
        let request = delete_request("note");
        let GuardVerdict::NeedsConfirmation(ticket) = guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap()
        else {
            panic!("an irreversible verb must need confirmation");
        };
        guard
            .check_confirmed_at(action(&request, ActMode::Inline), &ticket, t0())
            .unwrap();
        let replay = guard
            .check_confirmed_at(action(&request, ActMode::Inline), &ticket, t0())
            .unwrap_err();
        assert_eq!(replay.kind, IssueKind::PermissionDenied);
        assert!(replay.message.contains("already used"));
    }

    #[test]
    fn an_expired_ticket_is_refused_and_spends_nothing() {
        let (guard, _, _) = guard(policy(&["delete", "click"], budget(1, 1)));
        let request = delete_request("note");
        let base = Instant::now();
        let GuardVerdict::NeedsConfirmation(ticket) = guard
            .check_at_instant(action(&request, ActMode::Inline), t0(), base)
            .unwrap()
        else {
            panic!("an irreversible verb must need confirmation");
        };
        let expired = guard
            .check_confirmed_at_instant(
                action(&request, ActMode::Inline),
                &ticket,
                t0(),
                base + crate::confirm::TICKET_TTL + Duration::from_secs(1),
            )
            .unwrap_err();
        assert_eq!(expired.kind, IssueKind::PermissionDenied);
        // The budget is intact: a different allowed action still runs.
        assert_eq!(
            guard
                .check_at(action(&click_request(), ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::Allow
        );
    }

    #[test]
    fn a_ticket_cannot_be_reused_for_other_arguments() {
        let (guard, _, _) = guard(policy(&["delete"], budget(5, 5)));
        let original = delete_request("note-a");
        let other = delete_request("note-b");
        let GuardVerdict::NeedsConfirmation(ticket) = guard
            .check_at(action(&original, ActMode::Inline), t0())
            .unwrap()
        else {
            panic!("an irreversible verb must need confirmation");
        };
        let wrong = guard
            .check_confirmed_at(action(&other, ActMode::Inline), &ticket, t0())
            .unwrap_err();
        assert!(wrong.message.contains("another action"));
        // The ticket is still good for the action the user actually confirmed.
        guard
            .check_confirmed_at(action(&original, ActMode::Inline), &ticket, t0())
            .unwrap();
    }

    #[test]
    fn the_confirmed_path_cannot_bypass_the_budget() {
        let (guard, _, _) = guard(policy(&["delete", "click"], budget(1, 1)));
        let request = delete_request("note");
        let GuardVerdict::NeedsConfirmation(ticket) = guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap()
        else {
            panic!("an irreversible verb must need confirmation");
        };
        // Another action spends the session budget while the card is up.
        assert_eq!(
            guard
                .check_at(action(&click_request(), ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::Allow
        );
        let over = guard
            .check_confirmed_at(action(&request, ActMode::Inline), &ticket, t0())
            .unwrap_err();
        assert_eq!(over.kind, IssueKind::OverBudget);
    }

    #[test]
    fn only_one_of_two_concurrent_confirms_succeeds() {
        let (guard, _, _) = guard(policy(&["delete"], budget(5, 5)));
        let guard = Arc::new(guard);
        let request = delete_request("note");
        let GuardVerdict::NeedsConfirmation(ticket) = guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap()
        else {
            panic!("an irreversible verb must need confirmation");
        };
        let results = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..2)
                .map(|_| {
                    let guard = Arc::clone(&guard);
                    let ticket = ticket.clone();
                    let request = &request;
                    scope.spawn(move || {
                        guard.check_confirmed_at(action(request, ActMode::Inline), &ticket, t0())
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect::<Vec<_>>()
        });
        let allowed = results.iter().filter(|result| result.is_ok()).count();
        assert_eq!(allowed, 1, "{results:?}");
    }

    #[test]
    fn the_e_stop_refuses_from_either_source() {
        let (guard, policy_port, _) = guard(policy(&["click"], budget(5, 5)));
        let request = click_request();
        // The persisted flag alone (e.g. restored after a restart).
        policy_port.policy.lock().unwrap().stopped = true;
        let persisted = guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap_err();
        assert_eq!(persisted.kind, IssueKind::PermissionDenied);
        assert!(persisted.message.contains("e-stop"));
        policy_port.policy.lock().unwrap().stopped = false;

        // The runtime stop alone.
        guard.stop();
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap_err()
                .kind,
            IssueKind::PermissionDenied
        );
        assert!(guard.preflight(&audit::event("will act")).is_err());
        guard.resume();
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::Allow
        );
    }

    #[test]
    fn stop_and_resume_persist_and_are_audited() {
        let (guard, policy_port, audit) = guard(policy(&["click"], budget(5, 5)));
        guard.stop();
        guard.resume();
        assert_eq!(policy_port.take_persisted(), vec![true, false]);
        let events = audit.events.lock().unwrap();
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|event| event.source == "guard"));
        assert!(events[0].message.contains("set"));
        assert!(events[1].message.contains("clear"));
    }

    #[test]
    fn a_resume_that_cannot_persist_stays_stopped() {
        let (guard, policy_port, audit) = guard(policy(&["click"], budget(5, 5)));
        guard.stop();
        policy_port.fail_persist.store(true, Ordering::SeqCst);
        assert!(guard.resume().issue.is_some());
        let request = click_request();
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap_err()
                .kind,
            IssueKind::PermissionDenied
        );
        // The failed clear is audited, and the persisted stop is untouched by the failed write.
        assert!(policy_port.policy.lock().unwrap().stopped);
        assert!(
            audit
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event.message.contains("stays set"))
        );
    }

    #[test]
    fn a_resume_that_cannot_be_audited_stays_stopped() {
        let (guard, policy_port, audit) = guard(policy(&["click"], budget(5, 5)));
        guard.stop();
        audit.fail.store(true, Ordering::SeqCst);
        assert!(guard.resume().issue.is_some());
        // Neither stop source opened: the runtime flag stayed set, and the persisted stop was
        // restored so a restart also stays stopped.
        let request = click_request();
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap_err()
                .kind,
            IssueKind::PermissionDenied
        );
        assert!(policy_port.policy.lock().unwrap().stopped);
    }

    #[test]
    fn the_e_stop_cancels_outstanding_tickets() {
        let (guard, _, _) = guard(policy(&["delete"], budget(5, 5)));
        let request = delete_request("note");
        let GuardVerdict::NeedsConfirmation(ticket) = guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap()
        else {
            panic!("an irreversible verb must need confirmation");
        };
        guard.stop();
        guard.resume();
        // The pre-stop ticket died with the e-stop, even though it is still within its TTL.
        let cancelled = guard
            .check_confirmed_at(action(&request, ActMode::Inline), &ticket, t0())
            .unwrap_err();
        assert_eq!(cancelled.kind, IssueKind::PermissionDenied);
        assert!(cancelled.message.contains("unknown or expired"));
    }

    #[test]
    fn an_unwritable_audit_fails_preflight_closed() {
        let (guard, _, audit) = guard(policy(&["click"], budget(5, 5)));
        let event = audit::event("will click");
        guard.preflight(&event).unwrap();
        assert_eq!(audit.events.lock().unwrap().len(), 1);

        audit.fail.store(true, Ordering::SeqCst);
        assert!(guard.preflight(&event).is_err());
        assert!(guard.record(&event).is_err());
    }

    #[test]
    fn tool_subjects_stay_refused() {
        let (guard, _, _) = guard(ActionPolicy::default());
        let manifest = ToolManifest {
            name: "act".into(),
            description: "x".into(),
            input_schema: serde_json::json!({}),
            tier: contracts::Tier::UiTree,
            side_effect: contracts::SideEffect::Mutates,
        };
        let issue = guard.check(Subject::Tool(&manifest)).unwrap_err();
        assert_eq!(issue.kind, IssueKind::Unsupported);
    }

    #[test]
    fn a_resume_requested_before_a_newer_stop_is_refused() {
        let (guard, policy_port, _) = guard(policy(&["click"], budget(5, 5)));
        guard.stop();
        // The resume read the stop revision before this later stop; it must not clear it.
        assert!(guard.resume_after(0).issue.is_some());
        let request = click_request();
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap_err()
                .kind,
            IssueKind::PermissionDenied
        );
        assert!(policy_port.policy.lock().unwrap().stopped);
        // A fresh resume requested after the stop does open it.
        guard.resume();
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::Allow
        );
    }

    #[test]
    fn reset_session_clears_the_session_budget_only() {
        let (guard, _, _) = guard(policy(&["click"], budget(2, 3)));
        let request = click_request();
        guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap();
        guard.reset_session();
        // The session has two again...
        guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap();
        guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap();
        // ...but the hour's three are spent.
        let over = guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap_err();
        assert_eq!(over.kind, IssueKind::OverBudget);
    }

    #[test]
    fn a_session_authorization_bounds_the_grant_by_its_own_budget() {
        let (guard, _, _) = guard(ActionPolicy::default());
        let request = click_request();
        guard
            .authorize(
                "com.apple.TextEdit",
                "click",
                ActMode::Inline,
                AuthorizationScope::Session,
            )
            .unwrap();
        // The default budget is three per conversation, and the zero policy budget no longer
        // applies to this grant: the first write after one authorization is not refused.
        for _ in 0..DEFAULT_AUTHORIZATION_BUDGET.per_session {
            assert_eq!(
                guard
                    .check_at(action(&request, ActMode::Inline), t0())
                    .unwrap(),
                GuardVerdict::Allow
            );
        }
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap_err()
                .kind,
            IssueKind::OverBudget
        );
    }

    #[test]
    fn a_new_conversation_clears_a_session_authorization() {
        let (guard, _, _) = guard(ActionPolicy::default());
        let request = click_request();
        guard
            .authorize(
                "com.apple.TextEdit",
                "click",
                ActMode::Inline,
                AuthorizationScope::Session,
            )
            .unwrap();
        guard.reset_session();
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::NeedsAuthorization
        );
    }

    #[test]
    fn the_e_stop_clears_a_session_authorization() {
        let (guard, _, _) = guard(ActionPolicy::default());
        let request = click_request();
        guard.stop();
        assert!(
            guard
                .authorize(
                    "com.apple.TextEdit",
                    "click",
                    ActMode::Inline,
                    AuthorizationScope::Session
                )
                .is_err()
        );
        guard.resume();
        guard
            .authorize(
                "com.apple.TextEdit",
                "click",
                ActMode::Inline,
                AuthorizationScope::Session,
            )
            .unwrap();
        guard.stop();
        guard.resume();
        // The pre-stop authorization did not survive the resume; the user grants again.
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::NeedsAuthorization
        );
    }

    #[test]
    fn reauthorizing_refills_the_grants_session_count() {
        let (guard, _, _) = guard(ActionPolicy::default());
        let request = click_request();
        guard
            .authorize(
                "com.apple.TextEdit",
                "click",
                ActMode::Inline,
                AuthorizationScope::Session,
            )
            .unwrap();
        for _ in 0..DEFAULT_AUTHORIZATION_BUDGET.per_session {
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap();
        }
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap_err()
                .kind,
            IssueKind::OverBudget
        );
        guard
            .authorize(
                "com.apple.TextEdit",
                "click",
                ActMode::Inline,
                AuthorizationScope::Session,
            )
            .unwrap();
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::Allow
        );
    }

    #[test]
    fn an_always_authorization_is_persisted_and_survives_a_new_conversation() {
        let (guard, policy_port, _) = guard(ActionPolicy::default());
        let request = click_request();
        guard
            .authorize(
                "com.apple.TextEdit",
                "click",
                ActMode::Inline,
                AuthorizationScope::Always,
            )
            .unwrap();
        let stored = policy_port.policy();
        assert!(stored.grants.iter().any(|grant| {
            grant.app == "com.apple.TextEdit"
                && grant.verbs.iter().any(|verb| verb == "click")
                && grant.budget == Some(DEFAULT_AUTHORIZATION_BUDGET)
        }));
        guard.reset_session();
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::Allow
        );
    }

    #[test]
    fn an_always_authorization_that_cannot_be_stored_is_refused() {
        let (guard, policy_port, _) = guard(ActionPolicy::default());
        policy_port.fail_persist.store(true, Ordering::SeqCst);
        assert!(
            guard
                .authorize(
                    "com.apple.TextEdit",
                    "click",
                    ActMode::Inline,
                    AuthorizationScope::Always
                )
                .is_err()
        );
        let request = click_request();
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::NeedsAuthorization
        );
    }

    #[test]
    fn a_wrong_mode_is_denied_not_offered_for_authorization() {
        let (guard, _, _) = guard(ActionPolicy::default());
        guard
            .authorize(
                "com.apple.TextEdit",
                "set-value",
                ActMode::Inline,
                AuthorizationScope::Session,
            )
            .unwrap();
        let request = ActionRequest {
            verb: "set-value".into(),
            target: None,
            args: serde_json::json!({ "value": "x" }),
        };
        let issue = guard
            .check_at(action(&request, ActMode::Background), t0())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::PermissionDenied);
        assert!(issue.message.contains("background"));
    }

    #[test]
    fn a_persisted_wrong_mode_grant_does_not_hide_an_exact_session_grant() {
        let policy = ActionPolicy {
            grants: vec![contracts::ActionGrant {
                app: "com.apple.TextEdit".into(),
                verbs: vec!["invoke".into()],
                mode: Some(ActMode::Background),
                budget: None,
            }],
            ..ActionPolicy::default()
        };
        let (guard, _, _) = guard(policy);
        guard
            .authorize(
                "com.apple.TextEdit",
                "invoke",
                ActMode::Inline,
                AuthorizationScope::Session,
            )
            .unwrap();
        let request = ActionRequest {
            verb: "invoke".into(),
            target: None,
            args: serde_json::json!({}),
        };
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::Allow
        );
        // The other mode is still the hand-written grant's business: it falls back to the
        // zero policy budget, and the session card does not widen it.
        assert_eq!(
            guard
                .check_at(action(&request, ActMode::Background), t0())
                .unwrap_err()
                .kind,
            IssueKind::OverBudget
        );
    }

    #[test]
    fn an_authorization_is_audited() {
        let (guard, _, audit) = guard(ActionPolicy::default());
        guard
            .authorize(
                "com.apple.TextEdit",
                "click",
                ActMode::Inline,
                AuthorizationScope::Session,
            )
            .unwrap();
        let events = audit.events.lock().unwrap();
        let last = events.last().expect("the authorization is audited");
        assert_eq!(last.source, "guard");
        assert!(last.message.contains("authorized"), "{}", last.message);
        assert!(last.message.contains("click"), "{}", last.message);
    }

    #[test]
    fn an_authorized_irreversible_verb_still_needs_its_ticket() {
        let policy = ActionPolicy {
            irreversible: vec!["delete".into()],
            ..ActionPolicy::default()
        };
        let (guard, _, _) = guard(policy);
        let request = delete_request("note");
        guard
            .authorize(
                "com.apple.TextEdit",
                "delete",
                ActMode::Inline,
                AuthorizationScope::Session,
            )
            .unwrap();
        let GuardVerdict::NeedsConfirmation(ticket) = guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap()
        else {
            panic!("an irreversible verb must still need confirmation");
        };
        assert_eq!(
            guard
                .check_confirmed_at(action(&request, ActMode::Inline), &ticket, t0())
                .unwrap(),
            GuardVerdict::Allow
        );
    }

    #[test]
    fn a_confirmed_ticket_without_its_grant_is_refused() {
        let (guard, policy_port, _) = guard(policy(&["delete"], budget(5, 5)));
        let request = delete_request("note");
        let GuardVerdict::NeedsConfirmation(ticket) = guard
            .check_at(action(&request, ActMode::Inline), t0())
            .unwrap()
        else {
            panic!("an irreversible verb must need confirmation");
        };
        // The user revokes the grant by hand while the card is up.
        policy_port.policy.lock().unwrap().grants.clear();
        let issue = guard
            .check_confirmed_at(action(&request, ActMode::Inline), &ticket, t0())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::PermissionDenied);
        assert!(issue.message.contains("withdrawn"));
    }

    #[test]
    fn a_revoke_withdraws_the_standing_grant_its_session_copy_and_its_ticket() {
        let (guard, policy_port, audit) = guard(policy(&["click", "delete"], budget(5, 5)));
        // A "this conversation" grant for the same app+mode exists beside the standing one.
        guard
            .authorize(
                "com.apple.TextEdit",
                "click",
                ActMode::Inline,
                AuthorizationScope::Session,
            )
            .unwrap();
        let click = click_request();
        let delete = delete_request("note");
        let GuardVerdict::NeedsConfirmation(ticket) = guard
            .check_at(action(&delete, ActMode::Inline), t0())
            .unwrap()
        else {
            panic!("an irreversible verb must need confirmation");
        };

        assert!(
            guard
                .revoke_grant(
                    "com.apple.TextEdit",
                    &["click".into(), "delete".into()],
                    ActMode::Inline,
                )
                .unwrap()
                .changed
        );

        // The standing grant is gone from the store, and so is the session copy, so the next
        // action asks again instead of running on either.
        assert!(policy_port.policy.lock().unwrap().grants.is_empty());
        assert_eq!(
            guard
                .check_at(action(&click, ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::NeedsAuthorization
        );
        // The confirmation for the revoked grant cannot run.
        let issue = guard
            .check_confirmed_at(action(&delete, ActMode::Inline), &ticket, t0())
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::PermissionDenied);
        assert!(issue.message.contains("withdrawn"));
        // Revoking one mode leaves the other, and an already-absent grant is a no-op.
        assert!(
            !guard
                .revoke_grant("com.apple.TextEdit", &["click".into()], ActMode::Background)
                .unwrap()
                .changed
        );
        assert!(
            !guard
                .revoke_grant("com.apple.TextEdit", &["click".into()], ActMode::Inline)
                .unwrap()
                .changed
        );
        let events = audit.events.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|event| event.message.contains("the user revoked"))
        );
        // The no-ops are not audited as revocations.
        assert!(
            events
                .iter()
                .any(|event| event.message.contains("matched no standing grant"))
        );
    }

    #[test]
    fn an_empty_verb_list_removes_only_a_grant_with_no_usable_verb() {
        let mut stored = policy(&["click"], budget(5, 5));
        stored.grants.push(contracts::ActionGrant {
            app: "com.apple.TextEdit".into(),
            verbs: vec![String::new()],
            mode: None,
            budget: None,
        });
        let (guard, policy_port, _) = guard(stored);
        guard
            .revoke_grant("com.apple.TextEdit", &[], ActMode::Inline)
            .unwrap();
        // The usable grant for the same app and mode is not what the user selected.
        let left = policy_port.policy();
        assert_eq!(left.grants.len(), 1);
        assert_eq!(left.grants[0].verbs, ["click"]);
        // A blank app is still not a grant to withdraw.
        let issue = guard.revoke_grant("  ", &[], ActMode::Inline).unwrap_err();
        assert_eq!(issue.kind, IssueKind::PermissionDenied);
    }

    #[test]
    fn a_revoke_that_cannot_be_stored_is_refused_and_says_so_in_the_audit() {
        let (guard, policy_port, audit) = guard(policy(&["click"], budget(5, 5)));
        policy_port.fail_persist.store(true, Ordering::SeqCst);
        let issue = guard
            .revoke_grant("com.apple.TextEdit", &["click".into()], ActMode::Inline)
            .unwrap_err();
        assert_eq!(issue.kind, IssueKind::Failed);
        // The grant is still in force and the audit does not claim otherwise.
        assert!(
            policy_port
                .policy()
                .grants
                .iter()
                .any(|grant| grant.verbs == ["click"])
        );
        assert!(
            audit
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event.message.contains("not revoked"))
        );
    }

    #[test]
    fn a_failed_revoke_audit_still_drops_the_session_copy_and_the_ticket() {
        let (guard, policy_port, audit) = guard(policy(&["click", "delete"], budget(5, 5)));
        guard
            .authorize(
                "com.apple.TextEdit",
                "click",
                ActMode::Inline,
                AuthorizationScope::Session,
            )
            .unwrap();
        let click = click_request();
        let delete = delete_request("note");
        let GuardVerdict::NeedsConfirmation(ticket) = guard
            .check_at(action(&delete, ActMode::Inline), t0())
            .unwrap()
        else {
            panic!("an irreversible verb must still need confirmation");
        };

        audit.fail.store(true, Ordering::SeqCst);
        let outcome = guard
            .revoke_grant(
                "com.apple.TextEdit",
                &["click".into(), "delete".into()],
                ActMode::Inline,
            )
            .unwrap();
        assert!(outcome.changed);
        assert_eq!(outcome.issue.unwrap().kind, IssueKind::Failed);

        // The policy write already happened, so the in-memory copies must die with it even
        // though the revoke reports the audit failure.
        assert!(policy_port.policy().grants.is_empty());
        assert_eq!(
            guard
                .check_at(action(&click, ActMode::Inline), t0())
                .unwrap(),
            GuardVerdict::NeedsAuthorization
        );
        let issue = guard
            .check_confirmed_at(action(&delete, ActMode::Inline), &ticket, t0())
            .unwrap_err();
        assert!(issue.message.contains("withdrawn"));
    }

    #[test]
    fn the_hour_counter_is_utc_hours() {
        assert_eq!(Usage::hour_of(t0()), 100_000 / 3_600);
        assert_eq!(
            Usage::hour_of(t0() + Duration::from_secs(3_600)),
            100_000 / 3_600 + 1
        );
    }
}
