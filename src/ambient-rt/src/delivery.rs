//! What a settled look does with the text it bought: say one short line, keep a bounded draft in
//! the tray, or stay silent. The judge chooses between the two text channels; this module owns
//! the rules that keep a delayed answer from landing on the wrong workspace.
//!
//! Only one draft waits at a time. It is anchored to the attention epoch it was written for, so
//! the tray can name the workspace it belongs to, and it expires: a draft from a look the user
//! has moved past is not shown later. Nothing here calls a model or the live editor; a draft is
//! generated from the same single packet and never enters an agent loop.

use std::time::{Duration, SystemTime};

use contracts::{
    DraftPayload, MAX_DRAFT_CHARS, MAX_DRAFT_COMMENTARY_CHARS, MAX_DRAFT_FIELD_CHARS, Verdict,
};

/// How long an undelivered draft stays available in the tray.
pub const DRAFT_TTL: Duration = Duration::from_secs(60);

/// Which channel a verdict asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// Nothing to show.
    Silent,
    /// One short line over the current workspace.
    Bubble,
    /// Bounded text for the tray, never an interruption.
    Draft,
}

/// The channel a verdict asks for. An explicit bubble wins over a draft: a model that fills both
/// asked for an interruption, and a tray copy of a spoken line would deliver the look twice.
pub fn route(verdict: &Verdict) -> Route {
    if verdict.speak && !verdict.line.trim().is_empty() {
        Route::Bubble
    } else if !verdict.draft.is_empty() {
        Route::Draft
    } else {
        Route::Silent
    }
}

/// Where a pending draft came from: the judge asked for a draft, or a line the judge wanted to
/// speak was kept back because the user had left or the bubble surface would not take it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftSource {
    Routed,
    Degraded,
}

/// A draft waiting in the tray.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub draft: DraftPayload,
    /// The attention epoch the draft was written for; the workspace it belongs to.
    pub epoch: u64,
    pub topic: String,
    /// The stable app id the call authorized, when it named one. Opening the draft re-checks it
    /// against the allowlist; the tray never displays it.
    pub workspace: Option<String>,
    pub source: DraftSource,
    pub created: SystemTime,
    pub expires: SystemTime,
}

impl Draft {
    pub fn expired(&self, at: SystemTime) -> bool {
        at >= self.expires
    }
}

/// The one pending draft, if any. Memory only and session-scoped: a draft is a glance-sized
/// convenience, not saved history.
#[derive(Debug, Clone, Default)]
pub struct DraftLane {
    pending: Option<Draft>,
}

impl DraftLane {
    pub fn new() -> Self {
        Self::default()
    }

    /// Offer a draft and replace any draft already waiting: the newest look is the current
    /// workspace, and keeping older text would offer a remark about a window the user left twice.
    /// Returns whether the text had anything visible to keep.
    pub fn offer(
        &mut self,
        at: SystemTime,
        epoch: u64,
        topic: &str,
        workspace: Option<String>,
        draft: DraftPayload,
        source: DraftSource,
    ) -> bool {
        let draft = sanitize(draft);
        if draft.is_empty() {
            return false;
        }
        self.pending = Some(Draft {
            draft,
            epoch,
            topic: topic.to_owned(),
            workspace,
            source,
            created: at,
            expires: at + DRAFT_TTL,
        });
        true
    }

    /// The live draft at `at`, if one is waiting and has not expired. The tray names it; it is
    /// never shown automatically.
    pub fn live(&self, at: SystemTime) -> Option<&Draft> {
        self.pending.as_ref().filter(|draft| !draft.expired(at))
    }

    /// Takes the live draft. A consumed draft is not offered twice.
    pub fn take(&mut self, at: SystemTime) -> Option<Draft> {
        self.prune(at);
        self.pending.take()
    }

    /// Drops an expired draft. Returns whether one was removed, so the caller updates the tray
    /// only when its state actually changed.
    pub fn prune(&mut self, at: SystemTime) -> bool {
        if self.pending.as_ref().is_some_and(|draft| draft.expired(at)) {
            self.pending = None;
            true
        } else {
            false
        }
    }

    /// Drops the pending draft for any reason (the user turned proactive off, or the draft was
    /// delivered). Returns whether one was present.
    pub fn discard(&mut self) -> bool {
        self.pending.take().is_some()
    }
}

/// Enforce the tray's bounds independently of the judge: one look's draft cannot grow past the
/// body, field or commentary limits, and an empty or invisible body is not a draft at all.
fn sanitize(draft: DraftPayload) -> DraftPayload {
    let body = bounded(&draft.body, MAX_DRAFT_CHARS);
    if body.is_empty() {
        return DraftPayload::default();
    }
    DraftPayload {
        body,
        subject: bounded(&draft.subject, MAX_DRAFT_FIELD_CHARS),
        recipient: bounded(&draft.recipient, MAX_DRAFT_FIELD_CHARS),
        context: bounded(&draft.context, MAX_DRAFT_FIELD_CHARS),
        source: bounded(&draft.source, MAX_DRAFT_FIELD_CHARS),
        commentary: bounded(&draft.commentary, MAX_DRAFT_COMMENTARY_CHARS),
    }
}

fn bounded(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    let mut bounded: String = trimmed.chars().take(limit).collect();
    if trimmed.chars().count() > limit {
        bounded.push('…');
    }
    bounded
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(secs)
    }

    fn payload(body: &str) -> DraftPayload {
        DraftPayload {
            body: body.into(),
            ..DraftPayload::default()
        }
    }

    fn verdict(speak: bool, line: &str, draft: &str) -> Verdict {
        Verdict {
            speak,
            line: line.into(),
            why: "test".into(),
            draft: payload(draft),
        }
    }

    #[test]
    fn one_verdict_asks_for_one_channel() {
        assert_eq!(route(&verdict(true, "a line", "")), Route::Bubble);
        assert_eq!(route(&verdict(false, "", "a draft")), Route::Draft);
        assert_eq!(route(&verdict(false, "", "  ")), Route::Silent);
        assert_eq!(
            route(&verdict(true, "a line", "a draft")),
            Route::Bubble,
            "an explicit interruption wins; the look still delivers once"
        );
        assert_eq!(
            route(&verdict(false, "a stale line", "a draft")),
            Route::Draft,
            "a silent verdict never carries a line"
        );
    }

    #[test]
    fn a_draft_is_bounded_and_an_empty_one_is_not_kept() {
        let mut lane = DraftLane::new();
        assert!(!lane.offer(
            at(0),
            1,
            "topic",
            None,
            payload("  \n "),
            DraftSource::Routed
        ));
        assert!(lane.live(at(0)).is_none());

        let long = "字".repeat(MAX_DRAFT_CHARS + 20);
        assert!(lane.offer(
            at(0),
            1,
            "topic",
            Some("word".into()),
            payload(&long),
            DraftSource::Routed
        ));
        let draft = lane.live(at(0)).expect("a live draft");
        assert_eq!(draft.draft.body.chars().count(), MAX_DRAFT_CHARS + 1);
        assert!(draft.draft.body.ends_with('…'));
        assert_eq!(draft.workspace.as_deref(), Some("word"));
    }

    #[test]
    fn a_new_draft_replaces_the_waiting_one() {
        let mut lane = DraftLane::new();
        assert!(lane.offer(
            at(0),
            1,
            "first",
            None,
            payload("older"),
            DraftSource::Routed
        ));
        assert!(lane.offer(
            at(1),
            2,
            "second",
            None,
            payload("newer"),
            DraftSource::Degraded
        ));
        let draft = lane.live(at(1)).expect("the newest draft");
        assert_eq!(draft.draft.body, "newer");
        assert_eq!(draft.topic, "second");
        assert_eq!(draft.source, DraftSource::Degraded);
    }

    #[test]
    fn a_draft_keeps_its_fields_separate_and_needs_a_body() {
        let mut lane = DraftLane::new();
        assert!(lane.offer(
            at(0),
            1,
            "topic",
            None,
            DraftPayload {
                body: "See you at noon.".into(),
                recipient: "Sam".into(),
                commentary: "A short reply.".into(),
                ..DraftPayload::default()
            },
            DraftSource::Routed
        ));
        let draft = lane.live(at(0)).expect("a live draft");
        assert_eq!(draft.draft.body, "See you at noon.");
        assert_eq!(draft.draft.recipient, "Sam");
        assert_eq!(draft.draft.commentary, "A short reply.");

        assert!(
            !lane.offer(
                at(1),
                2,
                "topic",
                None,
                DraftPayload {
                    commentary: "Only a note.".into(),
                    ..DraftPayload::default()
                },
                DraftSource::Routed
            ),
            "metadata without a body is not a card"
        );
    }

    #[test]
    fn a_draft_expires_and_is_never_shown_afterwards() {
        let mut lane = DraftLane::new();
        lane.offer(
            at(0),
            1,
            "topic",
            None,
            payload("text"),
            DraftSource::Routed,
        );
        assert!(lane.live(at(59)).is_some());
        assert!(lane.live(at(60)).is_none(), "the TTL has passed");
        assert!(lane.take(at(60)).is_none());
        assert!(
            !lane.prune(at(60)),
            "an expired draft is gone, not removed twice"
        );
    }

    #[test]
    fn a_consumed_draft_is_not_offered_twice() {
        let mut lane = DraftLane::new();
        lane.offer(
            at(0),
            1,
            "topic",
            None,
            payload("text"),
            DraftSource::Routed,
        );
        let taken = lane.take(at(1)).expect("the draft");
        assert_eq!(taken.draft.body, "text");
        assert!(lane.take(at(2)).is_none());
        assert!(!lane.discard());
    }

    #[test]
    fn prune_reports_only_a_real_removal() {
        let mut lane = DraftLane::new();
        assert!(!lane.prune(at(0)));
        lane.offer(
            at(0),
            1,
            "topic",
            None,
            payload("text"),
            DraftSource::Routed,
        );
        assert!(!lane.prune(at(10)));
        assert!(lane.discard());
        assert!(!lane.discard());
    }
}
