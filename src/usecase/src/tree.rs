//! The `usecases/` tree: `scenario.toml` and `case.toml` files (spec §3–§5), and which cases a
//! run selects (§6.1). `scripts/ci_usecases.py` validates the same files offline; the runner reads
//! them with the same rules, so an unknown key fails here too.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

/// The tiers an automated case can have. Manual checklists come later as `case.md` (spec §14);
/// `scripts/ci_usecases.py` rejects `tier = "manual"` in a `case.toml`.
pub const TIERS: [&str; 3] = ["nightly", "weekly", "biweekly"];

/// The most one attempt may take; also the bound in scripts/ci_usecases.py.
pub const MAX_BUDGET_MINUTES: f64 = 60.0;

/// Every field is read so `deny_unknown_fields` holds the same schema as `scripts/ci_usecases.py`;
/// the runner itself uses only some of them.
#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioFile {
    pub id: String,
    pub title: String,
    pub goal: String,
    pub family: String,
    #[serde(default)]
    pub feature_issue: Option<u64>,
    pub owner: String,
    pub status: String,
    #[serde(default)]
    pub retired_reason: Option<String>,
    pub floor: String,
    #[serde(default)]
    pub floor_reason: Option<String>,
}

#[allow(dead_code)] // as ScenarioFile: parsed in full, used in part
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseFile {
    pub id: String,
    #[serde(default)]
    pub uc: Option<String>,
    pub title: String,
    pub tier: String,
    pub status: String,
    #[serde(default)]
    pub retired_reason: Option<String>,
    #[serde(default)]
    pub quarantine: Option<toml::Table>,
    pub differs_by: String,
    pub platforms: Vec<String>,
    pub backends: Vec<String>,
    #[serde(default = "three")]
    pub repeats: u32,
    pub budget_minutes: f64,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub fixtures: Vec<String>,
    pub setup: Setup,
    #[serde(default)]
    pub steps: Vec<Step>,
    #[serde(default)]
    pub expect: Expect,
    #[serde(default)]
    pub judge: Option<Judge>,
}

fn three() -> u32 {
    3
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Setup {
    #[serde(default)]
    pub recent_activity: bool,
    /// Stable ids the case explicitly allows into model-bound capture (#177 F2).
    #[serde(default)]
    pub allow: Vec<String>,
}

/// One step; exactly one key each (spec §5.1).
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    Open {
        app: String,
        file: String,
    },
    Front(String),
    Wait(f64),
    /// One `act` through the same dispatcher, Guard and engine ladder the model's tool call
    /// takes (P6, #470). The target is a snapshot reference, so a case names a reference the
    /// run's store cannot resolve and proves the refusal on every machine, without a test app.
    Act {
        snapshot: String,
        node: String,
        verb: String,
        #[serde(default)]
        value: Option<String>,
        /// The issue kind the tool result must carry, as kebab-case (`"expired"`).
        expect_issue: String,
    },
    /// One proactive look through the same host, schedule and gate the app runs (#480). The
    /// recorder must be on (`setup.recent_activity`), and the step must be last: it replaces
    /// `ask` for the proactive path.
    Look {
        /// What the look must end in: `verdict` (a structured answer, either decision),
        /// `spoken` (a bubble line) or `silent` (no line). Only `verdict` is deterministic.
        expect: String,
        /// Substrings the spoken line must contain, each one, case-insensitively. Empty when the
        /// case makes no claim about the wording.
        #[serde(default)]
        line_contains: Vec<String>,
    },
    Ask(String),
}

/// Deterministic expectations (spec §7.1); every field is optional.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    pub front_app: Option<String>,
    #[serde(default)]
    pub timeline_in_order: Vec<String>,
    pub earlier_screens_at_least: Option<usize>,
    /// Substrings the newest earlier screen's label must contain: the window it shows, and the
    /// switch it came before.
    #[serde(default)]
    pub last_earlier_screen: Vec<String>,
    pub capture_issues: Option<String>,
    pub screenshot: Option<bool>,
    pub history_clean: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Judge {
    pub required_facts: Vec<String>,
    #[serde(default)]
    pub forbidden_claims: Vec<String>,
    pub min_score: f64,
}

#[derive(Debug, Clone)]
pub struct Case {
    pub scenario: String,
    pub dir: PathBuf,
    pub file: CaseFile,
    pub scenario_retired: bool,
    /// SHA-256 over the case file, its scenario file and every file it names (spec §6.3).
    pub hash: String,
}

impl Case {
    pub fn id(&self) -> String {
        format!("{}/{}", self.scenario, self.file.id)
    }

    pub fn runnable(&self) -> bool {
        matches!(
            self.file.status.as_str(),
            "probation" | "active" | "quarantined"
        )
    }

    /// Whether its verdict counts toward the run's (spec §12): only active cases.
    pub fn counted(&self) -> bool {
        self.file.status == "active"
    }

    pub fn question(&self) -> Option<&str> {
        match self.file.steps.last() {
            Some(Step::Ask(q)) => Some(q),
            _ => None,
        }
    }

    /// The look a proactive case ends with: its expected ending and line substrings.
    pub fn look(&self) -> Option<(&str, &[String])> {
        match self.file.steps.last() {
            Some(Step::Look {
                expect,
                line_contains,
            }) => Some((expect.as_str(), line_contains.as_slice())),
            _ => None,
        }
    }
}

/// Every case under `root`, in path order.
pub fn load(root: &Path) -> Result<Vec<Case>, String> {
    if !root.is_dir() {
        return Err(format!("{}: no use-case tree here", root.display()));
    }
    let mut scenario_dirs: Vec<PathBuf> = read_dirs(root)?
        .into_iter()
        .filter(|d| d.join("scenario.toml").is_file())
        .collect();
    scenario_dirs.sort();
    let mut cases = Vec::new();
    for dir in scenario_dirs {
        let scen_path = dir.join("scenario.toml");
        let scen_text = read(&scen_path)?;
        let scenario: ScenarioFile =
            toml::from_str(&scen_text).map_err(|e| format!("{}: {e}", scen_path.display()))?;
        let mut case_dirs: Vec<PathBuf> = read_dirs(&dir.join("cases"))?
            .into_iter()
            .filter(|d| d.join("case.toml").is_file())
            .collect();
        case_dirs.sort();
        for case_dir in case_dirs {
            let case_path = case_dir.join("case.toml");
            let case_text = read(&case_path)?;
            let file: CaseFile =
                toml::from_str(&case_text).map_err(|e| format!("{}: {e}", case_path.display()))?;
            // The offline check enforces these too; the runner repeats them so a tree loaded with
            // --tree that skipped `make check` can neither panic nor pass everything.
            // Only a case that can run is held to the runtime ranges and must have its fixtures,
            // as in scripts/ci_usecases.py: a documented or retired draft never stops a run.
            let runnable = matches!(file.status.as_str(), "probation" | "active" | "quarantined");
            if runnable {
                numbers(&file).map_err(|e| format!("{}: {e}", case_path.display()))?;
                shape(&file).map_err(|e| format!("{}: {e}", case_path.display()))?;
            }
            let hash = case_hash(&case_dir, &case_text, &scen_text, &file, runnable)?;
            cases.push(Case {
                scenario: scenario.id.clone(),
                dir: case_dir,
                file,
                scenario_retired: scenario.status == "retired",
                hash,
            });
        }
    }
    Ok(cases)
}

/// The numeric ranges scripts/ci_usecases.py checks: a NaN `min_score` would pass every answer,
/// and an out-of-range `wait` would panic `Duration::from_secs_f64`.
fn numbers(file: &CaseFile) -> Result<(), String> {
    if file.repeats == 0 {
        return Err("`repeats` must be at least 1".into());
    }
    if !(file.budget_minutes.is_finite()
        && file.budget_minutes > 0.0
        && file.budget_minutes <= MAX_BUDGET_MINUTES)
    {
        return Err(format!(
            "`budget_minutes` must be in (0, {MAX_BUDGET_MINUTES}]"
        ));
    }
    if let Some(j) = &file.judge
        && !(j.min_score.is_finite() && j.min_score > 0.0 && j.min_score <= 1.0)
    {
        return Err("`judge.min_score` must be in (0, 1]".into());
    }
    for (i, step) in file.steps.iter().enumerate() {
        if let Step::Wait(s) = step
            && !(s.is_finite() && *s > 0.0 && *s <= 30.0)
        {
            return Err(format!("step {}: `wait` must be in (0, 30] seconds", i + 1));
        }
        if let Step::Act { expect_issue, .. } = step
            && serde_json::from_value::<contracts::IssueKind>(serde_json::Value::String(
                expect_issue.clone(),
            ))
            .is_err()
        {
            return Err(format!(
                "step {}: `expect_issue` is not an issue kind",
                i + 1
            ));
        }
    }
    Ok(())
}

/// The step shape a runnable case must have, independent of the numbers: exactly one decision
/// step, and it is the last. A proactive case's `look` replaces `ask`; it needs the recorder,
/// because the look judges the interval the recorder kept.
fn shape(file: &CaseFile) -> Result<(), String> {
    for (i, step) in file.steps.iter().enumerate() {
        if let Step::Look {
            expect,
            line_contains,
        } = step
        {
            if !matches!(expect.as_str(), "verdict" | "spoken" | "silent") {
                return Err(format!(
                    "step {}: `look.expect` must be `verdict`, `spoken` or `silent`",
                    i + 1
                ));
            }
            if line_contains.iter().any(|s| s.trim().is_empty()) {
                return Err(format!(
                    "step {}: `look.line_contains` must not hold a blank string",
                    i + 1
                ));
            }
            // Wording is only checkable when the case demands a line; against a verdict or
            // silence the same list would make the case depend on the model's decision, or can
            // never pass.
            if !line_contains.is_empty() && expect != "spoken" {
                return Err(format!(
                    "step {}: `look.line_contains` needs `look.expect = \"spoken\"`",
                    i + 1
                ));
            }
        }
    }
    let asks: Vec<usize> = file
        .steps
        .iter()
        .enumerate()
        .filter(|(_, s)| matches!(s, Step::Ask(_)))
        .map(|(i, _)| i)
        .collect();
    let looks: Vec<usize> = file
        .steps
        .iter()
        .enumerate()
        .filter(|(_, s)| matches!(s, Step::Look { .. }))
        .map(|(i, _)| i)
        .collect();
    let last = file.steps.len().checked_sub(1);
    if !looks.is_empty() {
        if !asks.is_empty() {
            return Err("a case takes either `ask` or `look`, never both".into());
        }
        if looks.len() != 1 || Some(looks[0]) != last {
            return Err("a case has exactly one `look`, as its last step".into());
        }
        if !file.setup.recent_activity {
            return Err("a `look` case needs `setup.recent_activity = true`".into());
        }
        // The look is the case's whole check; `[expect]` and `[judge]` are never evaluated on
        // this path, so accepting them would let a case pass with its declarations unchecked.
        if file.expect != Expect::default() || file.judge.is_some() {
            return Err(
                "a `look` case takes no `[expect]` or `[judge]`; its `look` step decides".into(),
            );
        }
    } else if asks.len() != 1 || Some(asks[0]) != last {
        return Err("a case has exactly one `ask`, as its last step".into());
    }
    Ok(())
}

fn read_dirs(dir: &Path) -> Result<Vec<PathBuf>, String> {
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect())
}

fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn case_hash(
    dir: &Path,
    case_text: &str,
    scen_text: &str,
    file: &CaseFile,
    strict: bool,
) -> Result<String, String> {
    let mut named: Vec<&str> = file.fixtures.iter().map(String::as_str).collect();
    named.extend(file.steps.iter().filter_map(|s| match s {
        Step::Open { file, .. } => Some(file.as_str()),
        _ => None,
    }));
    named.sort_unstable();
    named.dedup();
    let mut h = Sha256::new();
    h.update(case_text.as_bytes());
    h.update(scen_text.as_bytes());
    for name in named {
        h.update(name.as_bytes());
        match fs::read(dir.join(name)) {
            Ok(bytes) => h.update(&bytes),
            Err(e) if strict => return Err(format!("{name}: {e}")),
            // A draft may name a fixture not committed yet; its name still goes into the hash.
            Err(_) => {}
        }
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Why a case is not run, or `None` when it is (spec §6.1). `backend` is the answering agent's
/// label, or `None` for a run without an agent (which can still check a case's expectations).
pub fn skip_reason(
    case: &Case,
    tier: &str,
    platform: &str,
    backend: Option<&str>,
    named: &[String],
) -> Option<String> {
    let rank = |t: &str| TIERS.iter().position(|x| *x == t);
    if case.scenario_retired || case.file.status == "retired" {
        return Some("NOT_RUN (retired)".into());
    }
    if case.file.status == "documented" {
        return Some("NOT_RUN (documented)".into());
    }
    if named.is_empty() {
        match (rank(&case.file.tier), rank(tier)) {
            (Some(c), Some(r)) if c <= r => {}
            _ => return Some("NOT_RUN (tier)".into()),
        }
    } else if !named.contains(&case.id()) {
        return Some("NOT_RUN (not selected)".into());
    }
    if !case.file.platforms.iter().any(|p| p == platform) {
        return Some(format!("BLOCKED (platform: {platform})"));
    }
    if let Some(b) = backend
        && !case.file.backends.iter().any(|x| x == "any" || x == b)
    {
        return Some(format!("BLOCKED (backend: {b})"));
    }
    if !case.runnable() {
        return Some(format!("NOT_RUN ({})", case.file.status));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_tree() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../usecases")
    }

    #[test]
    fn the_repo_tree_loads_with_the_runner_rules() {
        let cases = load(&repo_tree()).expect("the usecases/ tree parses");
        let ids: Vec<String> = cases.iter().map(Case::id).collect();
        for id in [
            "read-screen/picture-subject",
            "recent-activity/before-switch",
            "recent-activity/clicked-away",
        ] {
            assert!(ids.contains(&id.to_string()), "{id} missing from {ids:?}");
        }
        for case in cases.iter().filter(|c| c.runnable()) {
            assert!(
                case.question().is_some() || case.look().is_some(),
                "{} ends with an ask or a look",
                case.id()
            );
            assert_eq!(case.hash.len(), 64);
        }
    }

    #[test]
    fn selection_follows_tier_status_platform_and_backend() {
        let cases = load(&repo_tree()).unwrap();
        let get = |id: &str| cases.iter().find(|c| c.id() == id).unwrap();
        let none: Vec<String> = Vec::new();
        let why =
            |id: &str, tier: &str, platform: &str, backend: Option<&str>, named: &[String]| {
                skip_reason(get(id), tier, platform, backend, named)
            };
        let before = "recent-activity/before-switch";
        assert_eq!(
            why(before, "nightly", "macos", Some("claude-code"), &none),
            None
        );
        assert_eq!(why(before, "nightly", "macos", None, &none), None);
        assert_eq!(
            why(before, "nightly", "windows", None, &none).as_deref(),
            Some("BLOCKED (platform: windows)")
        );
        assert_eq!(
            why(
                "recent-activity/paused-password",
                "weekly",
                "macos",
                None,
                &none
            )
            .as_deref(),
            Some("NOT_RUN (documented)")
        );
        let only = vec!["read-screen/picture-subject".to_string()];
        assert_eq!(
            why(
                "recent-activity/clicked-away",
                "nightly",
                "macos",
                None,
                &only
            )
            .as_deref(),
            Some("NOT_RUN (not selected)")
        );
    }

    #[test]
    fn a_look_case_needs_the_recorder_and_no_ask() {
        let base = r#"
            id = "x"
            title = "x"
            tier = "weekly"
            status = "probation"
            differs_by = "state"
            platforms = ["macos"]
            backends = ["any"]
            budget_minutes = 1
        "#;
        let with = |setup: &str, steps: &str| -> CaseFile {
            toml::from_str(&format!("{base}\n[setup]\n{setup}\n{steps}")).unwrap()
        };
        let look = "[[steps]]\nlook = { expect = \"verdict\" }\n";
        assert!(shape(&with("recent_activity = true", look)).is_ok());
        assert!(
            shape(&with("recent_activity = false", look)).is_err(),
            "a look judges the recorder's ring"
        );
        assert!(
            shape(&with(
                "recent_activity = true",
                "[[steps]]\nask = \"why?\"\n[[steps]]\nlook = { expect = \"silent\" }\n"
            ))
            .is_err(),
            "a case takes either ask or look"
        );
        assert!(
            shape(&with(
                "recent_activity = true",
                "[[steps]]\nlook = { expect = \"verdict\" }\n[[steps]]\nwait = 1.0\n"
            ))
            .is_err(),
            "the look is the case's last step"
        );
        assert!(
            shape(&with(
                "recent_activity = true",
                "[[steps]]\nlook = { expect = \"maybe\" }\n"
            ))
            .is_err(),
            "the expectation is a known decision"
        );
        assert!(
            shape(&with(
                "recent_activity = true",
                "[[steps]]\nlook = { expect = \"spoken\", line_contains = [\"  \"] }\n"
            ))
            .is_err(),
            "a blank substring is a case error"
        );
        assert!(
            shape(&with(
                "recent_activity = true",
                "[[steps]]\nlook = { expect = \"verdict\", line_contains = [\"price\"] }\n"
            ))
            .is_err(),
            "wording is only checked when the case demands a line"
        );
        assert!(
            shape(&with(
                "recent_activity = true",
                "[[steps]]\nlook = { expect = \"spoken\", line_contains = [\"price\"] }\n"
            ))
            .is_ok()
        );
        // The look path never evaluates these, so accepting them would hide an unchecked claim.
        assert!(
            shape(&with(
                "recent_activity = true",
                "[expect]\nfront_app = \"TextEdit\"\n\n[[steps]]\nlook = { expect = \"verdict\" }\n"
            ))
            .is_err()
        );
        assert!(
            shape(&with(
                "recent_activity = true",
                "[judge]\nrequired_facts = [\"a\"]\nmin_score = 0.8\n\n[[steps]]\nlook = { expect = \"verdict\" }\n"
            ))
            .is_err()
        );
        // An ask case keeps its own shape.
        assert!(
            shape(&with(
                "recent_activity = false",
                "[[steps]]\nask = \"why?\"\n"
            ))
            .is_ok()
        );
        assert!(
            shape(&with(
                "recent_activity = false",
                "[[steps]]\nask = \"why?\"\n[[steps]]\nwait = 1.0\n"
            ))
            .is_err()
        );
    }

    #[test]
    fn out_of_range_numbers_are_rejected_at_load() {
        let base = r#"
            id = "x"
            title = "x"
            tier = "nightly"
            status = "probation"
            differs_by = "route"
            platforms = ["macos"]
            backends = ["any"]
            budget_minutes = 1
            [setup]
            "#;
        let with = |extra: &str| -> CaseFile { toml::from_str(&format!("{base}{extra}")).unwrap() };
        assert!(numbers(&with("[[steps]]\nwait = 2.0\n")).is_ok());
        assert!(numbers(&with("[[steps]]\nwait = nan\n")).is_err());
        assert!(numbers(&with("[[steps]]\nwait = 31.0\n")).is_err());
        let act = |issue: &str| {
            with(&format!(
                "[[steps]]\nact = {{ snapshot = \"s\", node = \"n\", verb = \"set-value\", expect_issue = \"{issue}\" }}\n"
            ))
        };
        assert!(numbers(&act("expired")).is_ok());
        assert!(numbers(&act("Expired")).is_err());
        assert!(numbers(&act("gone")).is_err());
        assert!(numbers(&with("[judge]\nrequired_facts = []\nmin_score = nan\n")).is_err());
        assert!(numbers(&with("[judge]\nrequired_facts = []\nmin_score = 0.8\n")).is_ok());
        let mut none = with("");
        none.repeats = 0;
        assert!(numbers(&none).is_err());
        let mut huge = with("");
        huge.budget_minutes = 1e18;
        assert!(numbers(&huge).is_err());
    }

    #[test]
    fn a_missing_tree_is_an_error_not_an_empty_run() {
        let err = load(Path::new("/nonexistent/usecases")).unwrap_err();
        assert!(err.contains("no use-case tree"));
    }

    #[test]
    fn steps_parse_one_key_each() {
        let case: CaseFile = toml::from_str(
            r#"
            id = "x"
            title = "x"
            tier = "nightly"
            status = "probation"
            differs_by = "route"
            platforms = ["macos"]
            backends = ["any"]
            budget_minutes = 1
            [setup]
            [[steps]]
            open = { app = "Preview", file = "a.png" }
            [[steps]]
            wait = 2.5
            [[steps]]
            front = "Finder"
            [[steps]]
            act = { snapshot = "s", node = "n", verb = "invoke", expect_issue = "expired" }
            [[steps]]
            ask = "what?"
            "#,
        )
        .unwrap();
        assert_eq!(
            case.steps,
            [
                Step::Open {
                    app: "Preview".into(),
                    file: "a.png".into()
                },
                Step::Wait(2.5),
                Step::Front("Finder".into()),
                Step::Act {
                    snapshot: "s".into(),
                    node: "n".into(),
                    verb: "invoke".into(),
                    value: None,
                    expect_issue: "expired".into(),
                },
                Step::Ask("what?".into()),
            ]
        );
        assert_eq!(case.repeats, 3);
    }
}
