//! Deterministic expectations (spec §7.1), read from the context an ask built. They run before
//! any model call: a failed one fails the attempt without spending one.

use contracts::ContextPacket;
use serde::Serialize;

use crate::tree::Expect;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Check {
    pub check: &'static str,
    pub verdict: &'static str,
    pub got: String,
}

impl Check {
    fn new(check: &'static str, pass: bool, got: impl Into<String>) -> Self {
        Self {
            check,
            verdict: if pass { "PASS" } else { "FAIL" },
            got: got.into(),
        }
    }

    pub fn passed(&self) -> bool {
        self.verdict == "PASS"
    }
}

pub fn evaluate(expect: &Expect, packet: &ContextPacket) -> Vec<Check> {
    let mut out = Vec::new();
    if let Some(app) = &expect.front_app {
        let got = packet.app_name.clone().unwrap_or_default();
        out.push(Check::new("front_app", &got == app, got));
    }
    if !expect.timeline_in_order.is_empty() {
        let timeline = packet.recent_activity.clone().unwrap_or_default();
        let pass = in_order(&timeline, &expect.timeline_in_order);
        out.push(Check::new("timeline_in_order", pass, timeline));
    }
    if let Some(n) = expect.earlier_screens_at_least {
        let got = packet.earlier_frames.len();
        out.push(Check::new(
            "earlier_screens_at_least",
            got >= n,
            got.to_string(),
        ));
    }
    if !expect.last_earlier_screen.is_empty() {
        let label = packet
            .earlier_frames
            .last()
            .map(|f| f.label.clone())
            .unwrap_or_default();
        let pass = !label.is_empty()
            && expect
                .last_earlier_screen
                .iter()
                .all(|part| label.contains(part.as_str()));
        out.push(Check::new("last_earlier_screen", pass, label));
    }
    if let Some(want) = &expect.capture_issues {
        let got = packet.capture_issues.join("; ");
        // "none" is the only value (scripts/ci_usecases.py rejects others); anything else fails.
        let pass = want == "none" && packet.capture_issues.is_empty();
        out.push(Check::new("capture_issues", pass, got));
    }
    if let Some(want) = expect.screenshot {
        let got = packet.screenshot_jpeg.is_some();
        out.push(Check::new("screenshot", got == want, got.to_string()));
    }
    if expect.history_clean == Some(true) {
        let kept = packet.describe_for_history();
        let leaked = leaks(&kept, packet);
        let got = if leaked.is_empty() {
            kept
        } else {
            format!("kept in history: {}", leaked.join(" | "))
        };
        out.push(Check::new("history_clean", leaked.is_empty(), got));
    }
    out
}

/// The recent-activity lines and earlier-screen labels that appear in `kept`: what ADR-0003
/// forbids history to hold. It compares the data itself, so it catches a leak however the
/// description renders it.
fn leaks(kept: &str, packet: &ContextPacket) -> Vec<String> {
    let activity = packet.recent_activity.as_deref().unwrap_or_default();
    let labels = packet.earlier_frames.iter().map(|f| f.label.as_str());
    activity
        .lines()
        .chain(labels)
        .map(str::trim)
        .filter(|item| !item.is_empty() && kept.contains(item))
        .map(str::to_owned)
        .collect()
}

/// Each needle appears in `haystack`, each after the previous one.
fn in_order(haystack: &str, needles: &[String]) -> bool {
    let mut rest = haystack;
    for needle in needles {
        match rest.find(needle.as_str()) {
            Some(at) => rest = &rest[at + needle.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use contracts::EarlierFrame;

    fn packet() -> ContextPacket {
        ContextPacket {
            app_name: Some("TextEdit".into()),
            screenshot_jpeg: Some(vec![1]),
            recent_activity: Some(
                "5.0 s ago: switched to Preview — \"picture.png\"\n\
                 1.0 s ago: switched to TextEdit — \"grocery-list.txt\""
                    .into(),
            ),
            earlier_frames: vec![EarlierFrame {
                at: std::time::SystemTime::UNIX_EPOCH,
                display: 1,
                label: "Preview — \"picture.png\", before switching to TextEdit 1.0 s ago".into(),
                jpeg: vec![2],
                width: 1512,
                height: 982,
            }],
            ..Default::default()
        }
    }

    fn expect() -> Expect {
        Expect {
            front_app: Some("TextEdit".into()),
            timeline_in_order: vec!["switched to Preview".into(), "switched to TextEdit".into()],
            earlier_screens_at_least: Some(1),
            last_earlier_screen: vec!["Preview".into(), "before switching to TextEdit".into()],
            capture_issues: Some("none".into()),
            screenshot: Some(true),
            history_clean: Some(true),
        }
    }

    #[test]
    fn a_matching_capture_passes_every_check() {
        let checks = evaluate(&expect(), &packet());
        assert_eq!(checks.len(), 7);
        assert!(checks.iter().all(Check::passed), "{checks:?}");
    }

    #[test]
    fn order_wrong_app_and_issues_fail() {
        let mut e = expect();
        e.timeline_in_order.reverse();
        e.front_app = Some("Finder".into());
        let mut p = packet();
        p.capture_issues.push("Screen Recording off".into());
        let failed: Vec<&str> = evaluate(&e, &p)
            .into_iter()
            .filter(|c| !c.passed())
            .map(|c| c.check)
            .collect();
        assert_eq!(failed, ["front_app", "timeline_in_order", "capture_issues"]);
    }

    #[test]
    fn history_leaks_are_found_by_their_content() {
        let p = packet();
        assert!(leaks(&p.describe_for_history(), &p).is_empty());
        // A history text that kept the timeline and a label, rendered as prose.
        let leaky = format!(
            "app: TextEdit\n{}\nnote: {}",
            p.recent_activity.as_deref().unwrap(),
            p.earlier_frames[0].label
        );
        assert_eq!(
            leaks(&leaky, &p).len(),
            3,
            "two timeline lines and one label"
        );
    }

    #[test]
    fn a_capture_issue_value_other_than_none_fails() {
        let mut e = expect();
        e.capture_issues = Some("None".into());
        let check = evaluate(&e, &packet())
            .into_iter()
            .find(|c| c.check == "capture_issues")
            .unwrap();
        assert!(!check.passed());
    }

    #[test]
    fn no_earlier_screen_fails_the_label_check() {
        let mut p = packet();
        p.earlier_frames.clear();
        let failed: Vec<&str> = evaluate(&expect(), &p)
            .into_iter()
            .filter(|c| !c.passed())
            .map(|c| c.check)
            .collect();
        assert_eq!(failed, ["earlier_screens_at_least", "last_earlier_screen"]);
    }
}
