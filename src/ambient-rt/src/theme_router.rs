//! The ThemeRouter (#196, RFC #198): matches an incoming `ObservationEvent` (or a bare
//! `RoutingEvidence` built from one user input) to a `RouteDecision` — the ongoing
//! `ThemeSessionId` it belongs to, a new session, or `Pending` when the deterministic
//! layer is ambiguous. Matching is hierarchical and data-driven: deterministic matchers
//! first (URL identity, document/project identity, focus-chain continuity, content-reference
//! overlap, explicit click), and only when the top candidates fall within a small margin
//! does the router consult the pluggable [`AmbiguityResolver`] — the embedding / small-model
//! slot, which `inference` implements in a later wave. Sessions live in a registry keyed
//! by `ThemeSessionId`, retired by [`ThemeRouter::reap`] once idle past the rule's quiet
//! window. Everything takes `now` from the caller: the router never reads the wall clock,
//! so tests are deterministic.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::SystemTime;

use contracts::{
    EvidenceContent, ObservationEvent, RouteDecision, RoutingEvidence, ThemeSessionId,
};
use rules::RuleSet;

/// Two candidate sessions whose scores differ by at most this much are ambiguous: the
/// deterministic layer cannot separate them and the [`AmbiguityResolver`] is asked.
pub const AMBIGUITY_MARGIN: u32 = 10;

/// At most this many content references are kept per session; older ones are dropped,
/// bounding a long-lived session's memory and matching cost.
pub const MAX_STORED_CONTENT_REFS: usize = 64;

/// The embedding / small-model slot behind `RouteDecision::Pending`. The deterministic
/// matchers could not separate the candidates; this resolver picks one (or declines,
/// leaving the decision pending). `inference` implements it in a later wave — unit tests
/// inject a fake and never make a real model call.
pub trait AmbiguityResolver: Send + Sync {
    fn resolve(
        &self,
        evidence: &RoutingEvidence,
        candidates: &[ThemeSessionId],
    ) -> Option<ThemeSessionId>;
}

/// What one deterministic matcher saw when it scored a session: the matcher's name, the
/// points it awarded, and the detail a human reads. Kept on the router's last route so a
/// caller can explain a decision without re-running the matchers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchExplanation {
    pub matcher: &'static str,
    pub points: u32,
    pub detail: String,
}

/// One ongoing theme and the identity the session was created from, for the matchers to
/// compare against. `last_active` comes from the caller's clock on every route.
#[derive(Debug, Clone)]
struct ThemeSession {
    identity: RoutingEvidence,
    last_active: SystemTime,
}

/// Routes events to theme sessions. Deterministic, clock-injected, data-driven from
/// `rules` (only the reap window today; the matcher ladder is the RFC's fixed hierarchy).
pub struct ThemeRouter {
    rules: RuleSet,
    resolver: Arc<dyn AmbiguityResolver>,
    /// Live sessions by the session id's string (`ThemeSessionId` carries no `Hash`; it is
    /// a contract type).
    sessions: HashMap<String, ThemeSession>,
    next_id: u64,
    last_explanations: Vec<(ThemeSessionId, u32, Vec<MatchExplanation>)>,
}

impl ThemeRouter {
    pub fn new(rules: RuleSet, resolver: Arc<dyn AmbiguityResolver>) -> Self {
        Self {
            rules,
            resolver,
            sessions: HashMap::new(),
            next_id: 0,
            last_explanations: Vec::new(),
        }
    }

    /// The sessions the deterministic matchers scored on the last [`ThemeRouter::route`],
    /// each with its total score and per-matcher explanations, best first.
    pub fn last_explanations(&self) -> &[(ThemeSessionId, u32, Vec<MatchExplanation>)] {
        &self.last_explanations
    }

    /// Where `evidence` belongs. Existing sessions are scored by the deterministic
    /// matchers; a clear winner is returned and touched, a new session is created when
    /// nothing matches, and an ambiguous top pair goes to the resolver.
    pub fn route(&mut self, evidence: &RoutingEvidence, now: SystemTime) -> RouteDecision {
        let scored = self.score_sessions(evidence);
        self.last_explanations = scored
            .iter()
            .map(|(id, score, hits)| (id.clone(), *score, hits.clone()))
            .collect();

        let best = match scored.first() {
            Some((id, score, _)) if *score > 0 => (id.clone(), *score),
            _ => return self.new_session(evidence, now),
        };
        let ambiguous = scored
            .iter()
            .skip(1)
            .take_while(|(_, score, _)| best.1.saturating_sub(*score) <= AMBIGUITY_MARGIN)
            .map(|(id, _, _)| id.clone())
            .collect::<Vec<_>>();

        if !ambiguous.is_empty() {
            let mut candidates = vec![best.0.clone()];
            candidates.extend(ambiguous);
            if let Some(chosen) = self.resolver.resolve(evidence, &candidates)
                && candidates.iter().any(|candidate| candidate == &chosen)
            {
                return self.touch(chosen, evidence, now);
            }
            return RouteDecision::Pending(candidates);
        }
        self.touch(best.0, evidence, now)
    }

    /// Retires sessions whose last strong interaction is older than the rule's quiet
    /// window (`budgets.session-quiet-after-secs`); returns the retired ids.
    pub fn reap(&mut self, now: SystemTime) -> Vec<ThemeSessionId> {
        let quiet_after =
            std::time::Duration::from_secs(self.rules.budgets.session_quiet_after_secs);
        let retired = self
            .sessions
            .iter()
            .filter(|(_, session)| {
                now.duration_since(session.last_active)
                    .is_ok_and(|idle| idle >= quiet_after)
            })
            .map(|(id, _)| ThemeSessionId(id.clone()))
            .collect::<Vec<_>>();
        for id in &retired {
            self.sessions.remove(&id.0);
        }
        retired
    }

    /// Every live session, for a caller that must present or reap them.
    pub fn sessions(&self) -> Vec<ThemeSessionId> {
        self.sessions
            .keys()
            .map(|id| ThemeSessionId(id.clone()))
            .collect()
    }

    fn new_session(&mut self, evidence: &RoutingEvidence, now: SystemTime) -> RouteDecision {
        self.next_id += 1;
        let id = ThemeSessionId(format!("theme-{}", self.next_id));
        self.sessions.insert(
            id.0.clone(),
            ThemeSession {
                identity: evidence.clone(),
                last_active: now,
            },
        );
        RouteDecision::NewSession
    }

    fn touch(
        &mut self,
        id: ThemeSessionId,
        evidence: &RoutingEvidence,
        now: SystemTime,
    ) -> RouteDecision {
        if let Some(session) = self.sessions.get_mut(&id.0) {
            session.last_active = now;
            session.identity.focus_chain = evidence.focus_chain.clone();
            for reference in &evidence.content_refs {
                // Refresh recency on a hit: the list is ordered by last seen, not first
                // seen, so a core reference observed on every event survives the cap.
                session
                    .identity
                    .content_refs
                    .retain(|stored| stored != reference);
                session.identity.content_refs.push(reference.clone());
            }
            // Keep only the most recent references, so a long-lived session's memory
            // and the per-event matching cost stay bounded.
            let excess = session
                .identity
                .content_refs
                .len()
                .saturating_sub(MAX_STORED_CONTENT_REFS);
            if excess > 0 {
                session.identity.content_refs.drain(..excess);
            }
        }
        RouteDecision::Existing(id)
    }

    /// Scores every session against `evidence`, best first, skipping zero scores.
    fn score_sessions(
        &self,
        evidence: &RoutingEvidence,
    ) -> Vec<(ThemeSessionId, u32, Vec<MatchExplanation>)> {
        let mut scored = self
            .sessions
            .iter()
            .filter_map(|(id, session)| {
                let (points, hits) = score_session(&session.identity, evidence);
                (points > 0).then_some((ThemeSessionId(id.clone()), points, hits))
            })
            .collect::<Vec<_>>();
        scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.0.cmp(&b.0.0)));
        scored
    }
}

/// The deterministic matcher ladder: each matcher compares the incoming evidence with one
/// session's stored identity and explains what it saw. Explicit click is the strongest
/// single signal; URL identity is the strongest identity.
fn score_session(
    identity: &RoutingEvidence,
    evidence: &RoutingEvidence,
) -> (u32, Vec<MatchExplanation>) {
    let mut points = 0;
    let mut identity_hit = false;
    let mut hits = Vec::new();
    let mut award = |matcher: &'static str, p: u32, detail: String| {
        points += p;
        hits.push(MatchExplanation {
            matcher,
            points: p,
            detail,
        });
    };

    if let (Some(stored), Some(url)) = (&identity.url, &evidence.url)
        && stored == url
    {
        identity_hit = true;
        award("url-identity", 40, format!("same url {url}"));
    } else if let (Some(stored), Some(url)) = (&identity.url, &evidence.url)
        && same_origin(stored, url)
    {
        identity_hit = true;
        award("url-identity", 15, format!("same origin as {url}"));
    }
    if let (Some(stored), Some(path)) = (&identity.document_path, &evidence.document_path)
        && stored == path
    {
        identity_hit = true;
        award(
            "document-identity",
            30,
            format!("same document {}", path.display()),
        );
    }
    if let (Some(stored), Some(project)) = (&identity.project, &evidence.project)
        && stored == project
    {
        identity_hit = true;
        award("project-identity", 20, format!("same project {project}"));
    }
    // Temporal: the newest focus item continues a chain the session was already on. A
    // bare focus match never decides routing on its own — it only strengthens a session
    // that already matched on identity.
    if identity_hit
        && let (Some(last), Some(newest)) =
            (identity.focus_chain.last(), evidence.focus_chain.last())
        && last == newest
    {
        award(
            "focus-chain-continuity",
            10,
            format!("focus stayed on {newest}"),
        );
    }
    let shared_refs = evidence
        .content_refs
        .iter()
        .filter(|r| identity.content_refs.contains(r))
        .cloned()
        .collect::<Vec<_>>();
    if !shared_refs.is_empty() {
        award(
            "content-reference-overlap",
            15,
            format!("shares {}", shared_refs.join(", ")),
        );
    }
    if evidence.explicit_click && identity_hit {
        // The user pointed at this theme: the strongest signal, but only over a session
        // the click could actually identify — a click on something no identity matcher
        // recognised is a new topic, not a match for every session at once.
        award(
            "explicit-click",
            60,
            "the user pointed at this theme".into(),
        );
    }
    (points, hits)
}

/// Scheme + authority equality, so `https://x.test/a` and `https://x.test/b` are one site
/// but different pages, `http://` never matches `https://`, and URLs without an authority
/// (`file:///…`) never match by origin at all.
fn same_origin(a: &str, b: &str) -> bool {
    fn origin(url: &str) -> Option<(&str, &str)> {
        let (scheme, rest) = url.split_once("://")?;
        let authority = rest.split(['/', '?', '#']).next()?;
        (!authority.is_empty()).then_some((scheme, authority))
    }
    match (origin(a), origin(b)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

/// The first URL token in a prose text item: whitespace-separated, with surrounding
/// punctuation trimmed, so a sentence that merely *contains* a link contributes the link,
/// not the whole sentence.
fn first_url_in(text: &str) -> Option<String> {
    const TRIM: &[char] = &[
        '<', '>', '(', '.', ',', ';', ':', '!', '?', ')', ']', '}', '"', '\'',
    ];
    text.split_whitespace()
        .find(|token| token.contains("://"))
        .map(|token| token.trim_matches(TRIM).to_string())
        .filter(|token| !token.is_empty())
}

/// Best-effort evidence from an observation: the first URL-shaped text in the bundle is
/// the page, provenance sources stand in for the focus chain. Content references need an
/// adapter's read and stay empty here; a caller that has them builds the evidence itself.
pub fn evidence_from_event(event: &ObservationEvent) -> RoutingEvidence {
    let url = event
        .bundle
        .evidence
        .iter()
        .find_map(|item| match &item.content {
            EvidenceContent::Text(text) => first_url_in(text),
            _ => None,
        });
    let focus_chain = event
        .bundle
        .evidence
        .iter()
        .filter_map(|item| item.provenance.source.clone())
        .collect();
    RoutingEvidence {
        app: None,
        url,
        document_path: None,
        project: None,
        focus_chain,
        content_refs: Vec::new(),
        explicit_click: matches!(
            event.trigger,
            contracts::ProbeTrigger::Hotkey | contracts::ProbeTrigger::Explicit
        ),
        occurred_at: event.occurred_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::ProbeTrigger;
    use std::time::Duration;

    /// The tests' stand-in for the embedding/small-model slot: a scripted choice, never a
    /// real model call.
    struct FakeResolver {
        chosen: Option<ThemeSessionId>,
    }

    impl AmbiguityResolver for FakeResolver {
        fn resolve(
            &self,
            _evidence: &RoutingEvidence,
            _candidates: &[ThemeSessionId],
        ) -> Option<ThemeSessionId> {
            self.chosen.clone()
        }
    }

    fn resolver(chosen: Option<&str>) -> Arc<dyn AmbiguityResolver> {
        Arc::new(FakeResolver {
            chosen: chosen.map(|id| ThemeSessionId(id.into())),
        })
    }

    fn evidence(url: &str, refs: &[&str], occurred_at: SystemTime) -> RoutingEvidence {
        RoutingEvidence {
            app: Some("Safari".into()),
            url: Some(url.into()),
            document_path: None,
            project: None,
            focus_chain: vec!["Safari".into()],
            content_refs: refs.iter().map(|r| r.to_string()).collect(),
            explicit_click: false,
            occurred_at,
        }
    }

    /// The RFC scenario: video V, chat C, typing T, agent project A, back to the same video.
    #[test]
    fn returning_to_the_same_video_routes_to_its_existing_session() {
        let mut router = ThemeRouter::new(RuleSet::default(), resolver(None));
        let t0 = SystemTime::UNIX_EPOCH;

        let video = router.route(&evidence("https://v.test/watch?id=9", &["vid-9"], t0), t0);
        let RouteDecision::NewSession = video else {
            panic!("first sight of the video starts a session");
        };
        let t1 = t0 + Duration::from_secs(60);
        let _chat = router.route(&evidence("https://chat.test/room/1", &["msg-3"], t1), t1);
        let t2 = t1 + Duration::from_secs(30);
        let _project = router.route(
            &evidence("file:///work/agent-project", &["agent.log"], t2),
            t2,
        );

        // Back on the same video page, carrying its content reference.
        let t3 = t2 + Duration::from_secs(120);
        let home = router.route(&evidence("https://v.test/watch?id=9", &["vid-9"], t3), t3);
        let RouteDecision::Existing(id) = home else {
            panic!("the return must resolve to the video's session, got {home:?}");
        };
        let (_, score, hits) = router
            .last_explanations()
            .iter()
            .find(|(candidate, _, _)| candidate == &id)
            .expect("the video session is scored");
        assert!(
            *score >= 55,
            "url identity (40) plus content reference (15) must separate it, got {score}"
        );
        assert!(hits.iter().any(|h| h.matcher == "url-identity"));
        assert!(
            hits.iter()
                .any(|h| h.matcher == "content-reference-overlap")
        );
    }

    #[test]
    fn a_new_url_with_no_shared_evidence_starts_a_new_session() {
        let mut router = ThemeRouter::new(RuleSet::default(), resolver(None));
        let t0 = SystemTime::UNIX_EPOCH;
        router.route(&evidence("https://a.test/1", &["a"], t0), t0);
        let t1 = t0 + Duration::from_secs(10);
        let decision = router.route(&evidence("https://b.test/2", &["b"], t1), t1);
        assert_eq!(decision, RouteDecision::NewSession);
        assert_eq!(router.sessions().len(), 2);
    }

    #[test]
    fn an_ambiguous_top_pair_goes_pending_then_through_the_resolver() {
        let mut router = ThemeRouter::new(RuleSet::default(), resolver(None));
        let t0 = SystemTime::UNIX_EPOCH;
        router.route(&evidence("https://a.test/1", &["r1"], t0), t0);
        let t1 = t0 + Duration::from_secs(5);
        router.route(&evidence("https://b.test/2", &["r2"], t1), t1);

        // The event references both sessions' content but matches no identity: both
        // score the content-reference overlap alone (15), within the margin.
        let t2 = t1 + Duration::from_secs(5);
        let decision = router.route(&evidence("https://c.test/3", &["r1", "r2"], t2), t2);
        let RouteDecision::Pending(candidates) = decision else {
            panic!("an ambiguous match must stay pending, got {decision:?}");
        };
        assert_eq!(candidates.len(), 2);

        // The resolver picks one: existing, and no session is created.
        let chosen = candidates[1].clone();
        let mut router = ThemeRouter::new(RuleSet::default(), resolver(Some(&chosen.0)));
        let t0 = SystemTime::UNIX_EPOCH;
        router.route(&evidence("https://a.test/1", &["r1"], t0), t0);
        let t1 = t0 + Duration::from_secs(5);
        router.route(&evidence("https://b.test/2", &["r2"], t1), t1);
        let t2 = t1 + Duration::from_secs(5);
        let decision = router.route(&evidence("https://c.test/3", &["r1", "r2"], t2), t2);
        assert_eq!(decision, RouteDecision::Existing(chosen));
        assert_eq!(router.sessions().len(), 2);
    }

    #[test]
    fn reap_retires_only_sessions_idle_past_the_quiet_window() {
        let mut router = ThemeRouter::new(RuleSet::default(), resolver(None));
        let t0 = SystemTime::UNIX_EPOCH;
        router.route(&evidence("https://a.test/1", &["a"], t0), t0);
        let t1 = t0 + Duration::from_secs(30);
        router.route(&evidence("https://b.test/2", &["b"], t1), t1);

        let quiet = RuleSet::default().budgets.session_quiet_after_secs;
        // Just inside the window nothing is retired.
        let t_early = t0 + Duration::from_secs(quiet - 1);
        assert!(router.reap(t_early).is_empty());

        // Past it, only the session idle that long goes: theme-1 (quiet + 1), not
        // theme-2 (quiet - 29).
        let t2 = t0 + Duration::from_secs(quiet + 1);
        assert_eq!(router.reap(t2), vec![ThemeSessionId("theme-1".into())]);
        assert_eq!(router.sessions(), vec![ThemeSessionId("theme-2".into())]);

        // Touching theme-2 restarts its window: it survives just under it...
        router.route(&evidence("https://b.test/2", &["b"], t2), t2);
        let t3 = t2 + Duration::from_secs(quiet - 1);
        assert!(router.reap(t3).is_empty());
        // ...and retires once idle past it again.
        assert_eq!(
            router.reap(t3 + Duration::from_secs(2)),
            vec![ThemeSessionId("theme-2".into())]
        );
    }

    #[test]
    fn explicit_click_is_the_strongest_matcher() {
        let mut router = ThemeRouter::new(RuleSet::default(), resolver(None));
        let t0 = SystemTime::UNIX_EPOCH;
        router.route(&evidence("https://v.test/1", &[], t0), t0);

        // Same-origin-only URL (15) plus the click (60) must beat nothing else.
        let t1 = t0 + Duration::from_secs(5);
        let mut pointed = evidence("https://v.test/2", &[], t1);
        pointed.explicit_click = true;
        let decision = router.route(&pointed, t1);
        assert!(matches!(decision, RouteDecision::Existing(_)));
        let (_, _, hits) = &router.last_explanations()[0];
        let click = hits.iter().find(|h| h.matcher == "explicit-click").unwrap();
        let url = hits.iter().find(|h| h.matcher == "url-identity").unwrap();
        assert!(click.points > url.points);
    }

    #[test]
    fn a_click_on_a_new_topic_starts_a_new_session() {
        let mut router = ThemeRouter::new(RuleSet::default(), resolver(None));
        let t0 = SystemTime::UNIX_EPOCH;
        router.route(&evidence("https://v.test/1", &[], t0), t0);

        // The click names no existing session (nothing identity-matches), so it must
        // not drag the event into the live session nor force a Pending.
        let t1 = t0 + Duration::from_secs(5);
        let mut pointed = evidence("https://elsewhere.test/2", &[], t1);
        pointed.explicit_click = true;
        let decision = router.route(&pointed, t1);
        assert_eq!(decision, RouteDecision::NewSession);
        assert_eq!(router.sessions().len(), 2);
    }

    #[test]
    fn same_origin_requires_scheme_and_authority() {
        assert!(same_origin("https://x.test/a", "https://x.test/b"));
        assert!(!same_origin("http://x.test/a", "https://x.test/b"));
        assert!(!same_origin("https://x.test/a", "https://y.test/a"));
        // No authority (file://): never the same origin, however similar the paths.
        assert!(!same_origin("file:///work/a", "file:///work/b"));
        assert!(!same_origin("file:///work/a", "https://work/a"));
        // Malformed inputs never match.
        assert!(!same_origin("not a url", "not a url"));
    }

    #[test]
    fn a_resolver_choice_outside_the_candidates_stays_pending() {
        struct OutsiderResolver;
        impl AmbiguityResolver for OutsiderResolver {
            fn resolve(
                &self,
                _evidence: &RoutingEvidence,
                _candidates: &[ThemeSessionId],
            ) -> Option<ThemeSessionId> {
                Some(ThemeSessionId("theme-1".into()))
            }
        }
        let mut router = ThemeRouter::new(RuleSet::default(), Arc::new(OutsiderResolver));
        let t0 = SystemTime::UNIX_EPOCH;
        router.route(&evidence("https://a.test/1", &["r1"], t0), t0);
        let t1 = t0 + Duration::from_secs(5);
        router.route(&evidence("https://b.test/2", &["r2"], t1), t1);
        let t2 = t1 + Duration::from_secs(5);
        // Ambiguous between theme-1 and theme-2; the resolver names theme-1, but if it
        // had named a non-candidate (a third live session) the decision must stay pending.
        let decision = router.route(&evidence("https://c.test/3", &["r1", "r2"], t2), t2);
        assert_eq!(
            decision,
            RouteDecision::Existing(ThemeSessionId("theme-1".into()))
        );

        // Now make the resolver name a live session that is not a candidate: pending.
        struct ThirdSessionOutsider;
        impl AmbiguityResolver for ThirdSessionOutsider {
            fn resolve(
                &self,
                _evidence: &RoutingEvidence,
                _candidates: &[ThemeSessionId],
            ) -> Option<ThemeSessionId> {
                Some(ThemeSessionId("theme-3".into()))
            }
        }
        let mut router = ThemeRouter::new(RuleSet::default(), Arc::new(ThirdSessionOutsider));
        let t0 = SystemTime::UNIX_EPOCH;
        router.route(&evidence("https://a.test/1", &["r1"], t0), t0);
        let t1 = t0 + Duration::from_secs(5);
        router.route(&evidence("https://b.test/2", &["r2"], t1), t1);
        let t2 = t1 + Duration::from_secs(5);
        router.route(&evidence("https://d.test/4", &["r4"], t2), t2); // theme-3
        let t3 = t2 + Duration::from_secs(5);
        let decision = router.route(&evidence("https://c.test/3", &["r1", "r2"], t3), t3);
        let RouteDecision::Pending(candidates) = decision else {
            panic!("a non-candidate choice must stay pending, got {decision:?}");
        };
        assert_eq!(candidates.len(), 2);
        assert_eq!(router.sessions().len(), 3);
    }

    #[test]
    fn evidence_from_event_reads_the_url_and_marks_explicit_triggers() {
        let event = ObservationEvent {
            cursor: 1,
            observation_id: "obs".into(),
            session_id: "probe-session".into(),
            trigger: ProbeTrigger::Hotkey,
            occurred_at: SystemTime::UNIX_EPOCH,
            deadline: None,
            bundle: contracts::ContextBundle {
                evidence: vec![contracts::Evidence {
                    handle: contracts::EvidenceHandle("h".into()),
                    tier: contracts::Tier::Text,
                    content: EvidenceContent::Text("see https://v.test/watch?id=9".into()),
                    provenance: contracts::Provenance {
                        tool: "screen".into(),
                        source: Some("Safari".into()),
                        at: SystemTime::UNIX_EPOCH,
                        method: contracts::CaptureMethod::Sensor,
                        confidence: contracts::Confidence::High,
                    },
                    trust: contracts::Trust::Untrusted,
                    redaction: contracts::Redaction {
                        status: contracts::RedactionStatus::None,
                    },
                    cost: contracts::Budget::default(),
                    estimate_tokens: None,
                }],
                return_tail: None,
            },
            media: vec![],
            issues: vec![],
        };
        let evidence = evidence_from_event(&event);
        assert_eq!(evidence.url.as_deref(), Some("https://v.test/watch?id=9"));
        assert!(evidence.explicit_click);
        assert_eq!(evidence.focus_chain, vec!["Safari".to_string()]);
    }

    #[test]
    fn first_url_in_trims_sentence_punctuation() {
        assert_eq!(
            first_url_in("read (https://x.test/a), then https://y.test/b."),
            Some("https://x.test/a".into())
        );
        assert_eq!(first_url_in("no link here"), None);
    }

    #[test]
    fn a_sessions_stored_content_refs_stay_capped() {
        let mut router = ThemeRouter::new(RuleSet::default(), resolver(None));
        let t0 = SystemTime::UNIX_EPOCH;
        router.route(&evidence("https://t.test/1", &["r-0"], t0), t0);
        // Touch the session with more distinct references than the cap.
        for i in 1..=MAX_STORED_CONTENT_REFS as u32 + 20 {
            let t = t0 + Duration::from_secs(i as u64);
            let decision = router.route(&evidence("https://t.test/1", &[&format!("r-{i}")], t), t);
            assert!(matches!(decision, RouteDecision::Existing(_)));
        }

        // The oldest reference was evicted: an event whose only shared evidence is it
        // starts a new session...
        let t = t0 + Duration::from_secs(200);
        let decision = router.route(&evidence("https://other.test/x", &["r-0"], t), t);
        assert_eq!(decision, RouteDecision::NewSession);
        // ...while a recent reference still routes to the original session.
        let t = t0 + Duration::from_secs(210);
        let recent = format!("r-{}", MAX_STORED_CONTENT_REFS + 20);
        let decision = router.route(&evidence("https://other2.test/x", &[&recent], t), t);
        assert_eq!(
            decision,
            RouteDecision::Existing(ThemeSessionId("theme-1".into()))
        );
    }

    #[test]
    fn a_core_reference_seen_on_every_event_survives_the_cap() {
        let mut router = ThemeRouter::new(RuleSet::default(), resolver(None));
        let t0 = SystemTime::UNIX_EPOCH;
        router.route(&evidence("https://t.test/1", &["core"], t0), t0);
        // More distinct one-off references than the cap, every event also carrying the
        // core one: recency is refreshed on a hit, so the core must never be evicted.
        for i in 1..=MAX_STORED_CONTENT_REFS as u32 + 20 {
            let t = t0 + Duration::from_secs(i as u64);
            let decision = router.route(
                &evidence("https://t.test/1", &["core", &format!("r-{i}")], t),
                t,
            );
            assert!(matches!(decision, RouteDecision::Existing(_)));
        }
        // An event whose only shared evidence is the core still finds the session.
        let t = t0 + Duration::from_secs(200);
        let decision = router.route(&evidence("https://other.test/x", &["core"], t), t);
        assert_eq!(
            decision,
            RouteDecision::Existing(ThemeSessionId("theme-1".into()))
        );
    }
}
