//! `run.json` (spec §6.3) and how attempts add up to case and run verdicts (spec §6, §12).

use serde::Serialize;

use crate::expect::Check;
use crate::judge::Score;

#[derive(Debug, Clone, Serialize)]
pub struct Run {
    pub run_id: String,
    pub tier: String,
    pub sha: String,
    pub platform: String,
    pub agent: Option<String>,
    /// The endpoint the answer models used, when it is not the provider's default. Never a key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    pub judge: Option<JudgeInfo>,
    pub started_at: String,
    pub finished_at: String,
    /// Over counted (active) cases only; `BLOCKED` when none counted.
    pub verdict: String,
    pub cases: Vec<CaseResult>,
    pub not_run: Vec<NotRun>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JudgeInfo {
    pub agent: String,
    pub model: Option<String>,
    pub rubric_version: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaseResult {
    pub id: String,
    pub uc: Option<String>,
    /// The eval scenario's source label (`web`, `pdf`, `desktop`, …), so `run.json` can be
    /// grouped without mapping ids back to `scenario.json`. Only eval cases carry one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The eval scenario's application label; see `source`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    pub status: String,
    pub counted: bool,
    pub case_hash: String,
    pub verdict: String,
    pub attempts: Vec<Attempt>,
    pub medians: Metrics,
}

#[derive(Debug, Clone, Serialize)]
pub struct Attempt {
    pub repeat: u32,
    pub verdict: String,
    pub reason: Option<String>,
    pub expect: Vec<Check>,
    pub judge: Option<Score>,
    pub answer: Option<String>,
    pub metrics: Metrics,
    /// What went wrong around the case without failing it, e.g. a document left open.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Metrics {
    /// Hotkey moment to context ready: snapshot, capture and attention.
    pub capture_seconds: Option<f64>,
    pub first_token_seconds: Option<f64>,
    pub answer_seconds: Option<f64>,
    pub earlier_screens: Option<usize>,
    pub clip_frames: Option<usize>,
    /// Intrusiveness while the ask's capture runs: foreground changes and pointer moves the
    /// task caused or observed. `None` when the platform cannot watch them.
    pub focus_changes: Option<usize>,
    pub cursor_moves: Option<usize>,
    /// Keys the task blocked. The input hook never sees keyboard events, so the runner leaves
    /// this unknown rather than reporting a fabricated zero.
    pub blocked_keys: Option<usize>,
    /// Visible modal dialogs once the capture finished. `None` when the platform cannot count
    /// them.
    pub modal_dialogs: Option<usize>,
    /// What the answer cost; `null` when the backend does not report usage.
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    /// Whether a proactive look's judge chose to speak. `null` for an ask case. The spoken line
    /// is `answer` and the judge call's wall time is `answer_seconds`, so one attempt records
    /// the decision, its line and its latency (#480).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub look_spoke: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NotRun {
    pub id: String,
    pub why: String,
}

/// A case passes when most of its decided attempts pass. A blocked attempt (locked screen, no
/// judge) abstains: it is the machine's state, not the case's, so it never turns a pass into a
/// fail. With no decided attempt the case is blocked.
pub fn case_verdict(attempts: &[Attempt]) -> String {
    let passed = attempts.iter().filter(|a| a.verdict == "PASS").count();
    let failed = attempts.iter().filter(|a| a.verdict == "FAIL").count();
    let decided = passed + failed;
    if decided == 0 {
        "BLOCKED".into()
    } else if passed * 2 > decided {
        "PASS".into()
    } else {
        "FAIL".into()
    }
}

/// Only active cases count (probation and quarantined ones run but don't count); with none, the
/// run is `BLOCKED`, never `PASS`.
pub fn run_verdict(cases: &[CaseResult]) -> String {
    let counted: Vec<&CaseResult> = cases.iter().filter(|c| c.counted).collect();
    if counted.is_empty() || counted.iter().all(|c| c.verdict == "BLOCKED") {
        "BLOCKED".into()
    } else if counted.iter().any(|c| c.verdict == "FAIL") {
        "FAIL".into()
    } else {
        "PASS".into()
    }
}

/// The median of each metric over the attempts that have it.
pub fn medians(attempts: &[Attempt]) -> Metrics {
    fn median(mut v: Vec<f64>) -> Option<f64> {
        if v.is_empty() {
            return None;
        }
        v.sort_by(|a, b| a.total_cmp(b));
        let n = v.len();
        Some(if n % 2 == 1 {
            v[n / 2]
        } else {
            (v[n / 2 - 1] + v[n / 2]) / 2.0
        })
    }
    let f = |get: fn(&Metrics) -> Option<f64>| {
        median(attempts.iter().filter_map(|a| get(&a.metrics)).collect())
    };
    let u = |get: fn(&Metrics) -> Option<usize>| {
        median(
            attempts
                .iter()
                .filter_map(|a| get(&a.metrics).map(|n| n as f64))
                .collect(),
        )
        .map(|m| m.round() as usize)
    };
    let tokens = |get: fn(&Metrics) -> Option<u64>| {
        median(
            attempts
                .iter()
                .filter_map(|a| get(&a.metrics).map(|n| n as f64))
                .collect(),
        )
        .map(|m| m.round() as u64)
    };
    Metrics {
        capture_seconds: f(|m| m.capture_seconds),
        first_token_seconds: f(|m| m.first_token_seconds),
        answer_seconds: f(|m| m.answer_seconds),
        earlier_screens: u(|m| m.earlier_screens),
        clip_frames: u(|m| m.clip_frames),
        focus_changes: u(|m| m.focus_changes),
        cursor_moves: u(|m| m.cursor_moves),
        blocked_keys: u(|m| m.blocked_keys),
        modal_dialogs: u(|m| m.modal_dialogs),
        input_tokens: tokens(|m| m.input_tokens),
        output_tokens: tokens(|m| m.output_tokens),
        // A decision, not a measurement: the attempts carry it, the case medians do not.
        look_spoke: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attempt(verdict: &str, seconds: f64) -> Attempt {
        Attempt {
            repeat: 1,
            verdict: verdict.into(),
            reason: None,
            expect: Vec::new(),
            judge: None,
            answer: None,
            metrics: Metrics {
                answer_seconds: Some(seconds),
                ..Default::default()
            },
            notes: Vec::new(),
        }
    }

    fn case(verdict: &str, counted: bool) -> CaseResult {
        CaseResult {
            id: "s/c".into(),
            uc: None,
            source: None,
            app: None,
            status: if counted { "active" } else { "probation" }.into(),
            counted,
            case_hash: String::new(),
            verdict: verdict.into(),
            attempts: Vec::new(),
            medians: Metrics::default(),
        }
    }

    #[test]
    fn eval_labels_reach_run_json_and_use_case_cases_stay_lean() {
        let mut labelled = case("PASS", true);
        labelled.source = Some("web".into());
        labelled.app = Some("browser".into());
        let json = serde_json::to_value(&labelled).expect("json");
        assert_eq!(json["source"], "web");
        assert_eq!(json["app"], "browser");

        let plain = serde_json::to_value(case("PASS", true)).expect("json");
        assert!(plain.get("source").is_none(), "{plain}");
        assert!(plain.get("app").is_none(), "{plain}");
    }

    #[test]
    fn repeats_are_one_vote_by_majority() {
        let a = [
            attempt("PASS", 1.0),
            attempt("FAIL", 2.0),
            attempt("PASS", 9.0),
        ];
        assert_eq!(case_verdict(&a), "PASS");
        assert_eq!(case_verdict(&a[1..2]), "FAIL");
        assert_eq!(case_verdict(&[attempt("BLOCKED (judge)", 0.0)]), "BLOCKED");
        let locked = attempt("BLOCKED (screen locked)", 0.0);
        assert_eq!(
            case_verdict(&[attempt("PASS", 1.0), locked.clone(), locked]),
            "PASS",
            "blocked attempts abstain"
        );
        assert_eq!(medians(&a).answer_seconds, Some(2.0));
    }

    #[test]
    fn token_medians_reach_the_case_level() {
        let mut a = attempt("PASS", 1.0);
        a.metrics.input_tokens = Some(100);
        a.metrics.output_tokens = Some(7);
        let mut b = attempt("PASS", 2.0);
        b.metrics.input_tokens = Some(301);
        b.metrics.output_tokens = Some(10);
        let m = medians(&[a, b]);
        assert_eq!(m.input_tokens, Some(201));
        assert_eq!(m.output_tokens, Some(9), "the middle rounds to the nearest");
    }

    #[test]
    fn intrusiveness_counts_are_medians_and_unknowns_stay_out() {
        let mut a = attempt("PASS", 1.0);
        a.metrics.focus_changes = Some(0);
        a.metrics.cursor_moves = Some(2);
        a.metrics.modal_dialogs = Some(1);
        let mut b = attempt("PASS", 2.0);
        b.metrics.focus_changes = Some(2);
        b.metrics.cursor_moves = Some(4);
        let m = medians(&[a, b]);
        assert_eq!(m.focus_changes, Some(1));
        assert_eq!(m.cursor_moves, Some(3));
        assert_eq!(m.modal_dialogs, Some(1));
        assert_eq!(m.blocked_keys, None);
    }

    #[test]
    fn only_active_cases_count() {
        assert_eq!(
            run_verdict(&[case("FAIL", false)]),
            "BLOCKED",
            "probation never decides"
        );
        assert_eq!(
            run_verdict(&[case("PASS", true), case("FAIL", false)]),
            "PASS"
        );
        assert_eq!(
            run_verdict(&[case("PASS", true), case("FAIL", true)]),
            "FAIL"
        );
    }
}
