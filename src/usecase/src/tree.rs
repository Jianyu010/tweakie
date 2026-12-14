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
    /// A policy fixture copied into the run's own guard directory, so grants, budgets and the
    /// e-stop are reproducible without reading or writing the user's policy.
    #[serde(default)]
    pub policy: Option<String>,
    /// The stable app id every live action must be bound to. The run takes the process, window
    /// and creation stamp from the driver; another app in front is a binding failure.
    #[serde(default)]
    pub binding: Option<String>,
    /// The controls a snapshot step must resolve in the live tree, with the actions and state
    /// each one must advertise (#520).
    #[serde(default)]
    pub snapshot: Option<String>,
}

/// One control of a committed fixture app. `role` is the platform role name the tree reports
/// (`CheckBox`, `Tree`, …). A named control resolves by role and name; a control whose provider
/// exposes no name (`index`) resolves by its position among the nodes of that role.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureControl {
    pub alias: String,
    pub role: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub index: Option<usize>,
    /// Semantic action codes the node must advertise (`toggle`, `select`, …).
    #[serde(default)]
    pub actions: Vec<String>,
    /// State facets the node must report, as their short codes (`on`, `expanded`, …).
    #[serde(default)]
    pub toggled: Option<String>,
    #[serde(default)]
    pub selected: Option<String>,
    #[serde(default)]
    pub expanded: Option<String>,
    /// The control lives in a menu window that only exists after an `open-menu`, so a snapshot
    /// of the bound window skips it instead of failing.
    #[serde(default)]
    pub optional: bool,
}

/// The snapshot fixture a live case names: the stable identities of its fixture app's controls.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotFixture {
    #[serde(default)]
    pub control: Vec<FixtureControl>,
}

/// The state a fixture control declares, in the short codes the driver reports.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FixtureState {
    Toggled(driver::ToggleState),
    Selected(bool),
    Expanded(driver::ExpandedState),
}

impl SnapshotFixture {
    /// Reads and validates a snapshot fixture. Every alias is unique and every action and state
    /// code is one the driver understands, so a typo fails the tree load, not a live run.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let fixture: Self =
            toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut seen = std::collections::BTreeSet::new();
        for control in &fixture.control {
            if control.alias.trim().is_empty() {
                return Err(format!("{}: a control has a blank `alias`", path.display()));
            }
            if control.role.trim().is_empty() {
                return Err(format!(
                    "{}: control `{}` has a blank `role`",
                    path.display(),
                    control.alias
                ));
            }
            if control
                .name
                .as_deref()
                .is_some_and(|name| name.trim().is_empty())
                || (control.name.is_none() && control.index.is_none())
            {
                return Err(format!(
                    "{}: control `{}` needs a non-blank `name` or an `index`",
                    path.display(),
                    control.alias
                ));
            }
            if !seen.insert(control.alias.clone()) {
                return Err(format!(
                    "{}: control alias `{}` is repeated",
                    path.display(),
                    control.alias
                ));
            }
            for action in &control.actions {
                if ![
                    "invoke", "value", "toggle", "select", "expand", "collapse", "scroll", "text",
                ]
                .contains(&action.as_str())
                {
                    return Err(format!(
                        "{}: control `{}` names unknown action `{action}`",
                        path.display(),
                        control.alias
                    ));
                }
            }
            control
                .expected_state()
                .map_err(|e| format!("{}: control `{}`: {e}", path.display(), control.alias))?;
        }
        Ok(fixture)
    }
}

impl FixtureControl {
    /// The state facets the fixture declares, in the driver's own enum types.
    pub fn expected_state(&self) -> Result<Vec<FixtureState>, String> {
        let mut expected = Vec::new();
        if let Some(code) = &self.toggled {
            expected.push(FixtureState::Toggled(match code.as_str() {
                "on" => driver::ToggleState::On,
                "off" => driver::ToggleState::Off,
                "indeterminate" => driver::ToggleState::Indeterminate,
                other => {
                    return Err(format!(
                        "`toggled` {other:?} is not on, off or indeterminate"
                    ));
                }
            }));
        }
        if let Some(code) = &self.selected {
            expected.push(FixtureState::Selected(match code.as_str() {
                "selected" => true,
                "unselected" => false,
                other => {
                    return Err(format!(
                        "`selected` {other:?} is not selected or unselected"
                    ));
                }
            }));
        }
        if let Some(code) = &self.expanded {
            expected.push(FixtureState::Expanded(match code.as_str() {
                "expanded" => driver::ExpandedState::Expanded,
                "collapsed" => driver::ExpandedState::Collapsed,
                "partially-expanded" => driver::ExpandedState::PartiallyExpanded,
                "leaf" => driver::ExpandedState::Leaf,
                other => return Err(format!("`expanded` {other:?} is not a known state")),
            }));
        }
        Ok(expected)
    }
}

/// One step of a live `batch`: the node to act on and the verb, with the same optional
/// arguments a single act carries. The whole list is previewed on one card.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchStep {
    pub node: String,
    pub verb: String,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
}

/// One step; exactly one key each (spec §5.1).
#[allow(clippy::large_enum_variant)] // a descriptor built once per step; boxing would churn every loader arm
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    Open {
        app: String,
        file: String,
    },
    Front(String),
    Wait(f64),
    /// One accessibility-tree read of the bound window, labelled for later steps (#520). Every
    /// control the case's snapshot fixture names must resolve to exactly one node that
    /// advertises the actions and state the fixture declares.
    Snapshot(String),
    /// The same read, taken while another window is in front, proving the bound window is read
    /// through its binding rather than because it happens to be the foreground window.
    SnapshotBackground(String),
    /// One bounded `desktop.read` through a reference from an earlier snapshot label. `expect`
    /// is `recovered` (the read took one fresh snapshot and returned only the node's detail), or
    /// the issue kind a refusal must carry. `background` skips the foreground rule.
    Read {
        snapshot: String,
        node: String,
        expect: String,
        #[serde(default)]
        background: bool,
    },
    /// One `act` through the same dispatcher, Guard and engine ladder the model's tool call
    /// takes (P6, #470). A literal `snapshot`/`node` pair names a reference the run's store cannot
    /// resolve, which proves the refusal on any machine without a test app. A live case names a
    /// snapshot label and a fixture control alias instead; `expect` then names the outcome the
    /// receipt must show.
    Act {
        #[serde(default)]
        snapshot: Option<String>,
        node: String,
        verb: String,
        #[serde(default)]
        value: Option<String>,
        /// The string a `type` or `paste` act sends into the node.
        #[serde(default)]
        text: Option<String>,
        /// The allowlisted key a `key` act sends: `enter`, `escape`, `tab`, `backspace`, `up`,
        /// `down`, `left` or `right`.
        #[serde(default)]
        key: Option<String>,
        /// A scroll or scroll-to direction: `up`, `down`, `left` or `right`.
        #[serde(default)]
        direction: Option<String>,
        /// A scroll-to target's accessible name, matched in the container's subtree.
        #[serde(default)]
        name: Option<String>,
        /// An optional role that narrows a scroll-to name match.
        #[serde(default)]
        role: Option<String>,
        /// The issue kind the tool result must carry, as kebab-case (`"expired"`).
        #[serde(default)]
        expect_issue: Option<String>,
        /// A substring the refusal's issue message must contain (e.g. the e-stop's own name).
        #[serde(default)]
        expect_contains: Option<String>,
        /// The successful outcome the receipt must show: `verified`, `dispatched`,
        /// `unverified` or `needs-authorization`.
        #[serde(default)]
        expect: Option<String>,
        /// `inline` (the default) acts while the bound app stays in front; `background` acts on
        /// the bound window while another window may be in front. Only the focus-independent
        /// pattern verbs accept `background`, and a background grant is separate from an inline
        /// one.
        #[serde(default)]
        mode: Option<String>,
    },
    /// The bound app's top-level windows as `desktop.windows` returns them. `expect` is `listed`
    /// (the bound window is present and not in front) or the issue kind a refusal must carry;
    /// `expect_contains` is a substring the evidence or refusal must carry.
    Windows {
        expect: String,
        #[serde(default)]
        expect_contains: Option<String>,
    },
    /// One `desktop.act` batch: every step names a node and a verb, the tool asks for the user's
    /// one confirmation card, and `expect` names what the summary shows before any click.
    Batch {
        #[serde(default)]
        snapshot: Option<String>,
        steps: Vec<BatchStep>,
        #[serde(default)]
        expect_issue: Option<String>,
        #[serde(default)]
        expect_contains: Option<String>,
        #[serde(default)]
        expect: Option<String>,
    },
    /// Answer the action waiting for the user's confirmation, standing in for the panel click a
    /// live run cannot make. The confirmed action is held to `expect` like an act's receipt.
    /// A batch's confirmation is `verified`, `dispatched` or `stopped:<n>`, where `n` is the
    /// number of steps a stop left unrun.
    Confirm(String),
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

    /// Whether the case decides itself through deterministic checks instead of an answer.
    pub fn checks(&self) -> bool {
        self.file.steps.iter().any(|step| {
            matches!(
                step,
                Step::Snapshot(_)
                    | Step::SnapshotBackground(_)
                    | Step::Read { .. }
                    | Step::Act { .. }
                    | Step::Batch { .. }
                    | Step::Windows { .. }
            )
        })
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
                live_inputs(&case_dir, &file)
                    .map_err(|e| format!("{}: {e}", case_path.display()))?;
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
        match step {
            Step::Act {
                verb,
                value,
                text,
                key,
                direction,
                name,
                role,
                expect_issue,
                expect,
                expect_contains,
                mode,
                ..
            } => {
                let scrolls = matches!(verb.as_str(), "scroll" | "scroll-to");
                if let Some(direction) = direction
                    && !["up", "down", "left", "right"].contains(&direction.as_str())
                {
                    return Err(format!(
                        "step {}: `act.direction` must be up, down, left or right",
                        i + 1
                    ));
                }
                if scrolls && direction.is_none() {
                    return Err(format!(
                        "step {}: `act` with verb `{verb}` needs a `direction`",
                        i + 1
                    ));
                }
                if !scrolls && direction.is_some() {
                    return Err(format!(
                        "step {}: `act.direction` belongs to the `scroll` and `scroll-to` verbs",
                        i + 1
                    ));
                }
                if verb == "scroll-to" && name.as_deref().is_none_or(|s| s.trim().is_empty()) {
                    return Err(format!(
                        "step {}: `act` with verb `scroll-to` needs a non-blank `name`",
                        i + 1
                    ));
                }
                if verb != "scroll-to" && (name.is_some() || role.is_some()) {
                    return Err(format!(
                        "step {}: `act.name` and `act.role` belong to the `scroll-to` verb",
                        i + 1
                    ));
                }
                if role.as_deref().is_some_and(|s| s.trim().is_empty()) {
                    return Err(format!("step {}: `act.role` must not be blank", i + 1));
                }
                if value.is_some() && (direction.is_some() || name.is_some()) {
                    return Err(format!(
                        "step {}: `act` takes `value` or the scroll arguments, never both",
                        i + 1
                    ));
                }
                if matches!(verb.as_str(), "type" | "paste") {
                    if text.as_deref().is_none_or(|text| text.is_empty()) {
                        return Err(format!(
                            "step {}: `act` with verb `{verb}` needs a non-empty `text`",
                            i + 1
                        ));
                    }
                    if value.is_some() || direction.is_some() || name.is_some() || role.is_some() {
                        return Err(format!(
                            "step {}: `act` with verb `{verb}` takes only `text`",
                            i + 1
                        ));
                    }
                } else if text.is_some() {
                    return Err(format!(
                        "step {}: `act.text` belongs to the `type` and `paste` verbs",
                        i + 1
                    ));
                }
                if verb == "key" {
                    if key.as_deref().and_then(driver::NodeKey::parse).is_none() {
                        return Err(format!(
                            "step {}: `act` with verb `key` needs one of enter, escape, tab, \
                             backspace, up, down, left or right",
                            i + 1
                        ));
                    }
                    if value.is_some()
                        || text.is_some()
                        || direction.is_some()
                        || name.is_some()
                        || role.is_some()
                    {
                        return Err(format!(
                            "step {}: `act` with verb `key` takes only `key`",
                            i + 1
                        ));
                    }
                } else if key.is_some() {
                    return Err(format!(
                        "step {}: `act.key` belongs to the `key` verb",
                        i + 1
                    ));
                }
                if expect_contains.is_some() && expect_issue.is_none() {
                    return Err(format!(
                        "step {}: `act.expect_contains` needs an `expect_issue` refusal",
                        i + 1
                    ));
                }
                if expect_issue.is_none() && expect.is_none() {
                    return Err(format!(
                        "step {}: `act` needs `expect` or `expect_issue`",
                        i + 1
                    ));
                }
                if expect_issue.is_some() && expect.is_some() {
                    return Err(format!(
                        "step {}: `act` takes `expect` or `expect_issue`, never both",
                        i + 1
                    ));
                }
                if let Some(mode) = mode {
                    if !["inline", "background"].contains(&mode.as_str()) {
                        return Err(format!(
                            "step {}: `act.mode` must be `inline` or `background`",
                            i + 1
                        ));
                    }
                    if mode == "background"
                        && !matches!(
                            verb.as_str(),
                            "invoke"
                                | "set-value"
                                | "toggle"
                                | "select"
                                | "expand"
                                | "collapse"
                                | "scroll"
                                | "scroll-to"
                        )
                    {
                        return Err(format!(
                            "step {}: `act` with verb `{verb}` runs only inline",
                            i + 1
                        ));
                    }
                }
                if let Some(kind) = expect_issue
                    && serde_json::from_value::<contracts::IssueKind>(serde_json::Value::String(
                        kind.clone(),
                    ))
                    .is_err()
                {
                    return Err(format!(
                        "step {}: `expect_issue` is not an issue kind",
                        i + 1
                    ));
                }
                if let Some(outcome) = expect
                    && !ACT_OUTCOMES.contains(&outcome.as_str())
                {
                    return Err(format!(
                        "step {}: `act.expect` must be one of {ACT_OUTCOMES:?}",
                        i + 1
                    ));
                }
            }
            Step::Read { expect, .. } => {
                if expect != "recovered"
                    && serde_json::from_value::<contracts::IssueKind>(serde_json::Value::String(
                        expect.clone(),
                    ))
                    .is_err()
                {
                    return Err(format!(
                        "step {}: `read.expect` must be `recovered` or an issue kind",
                        i + 1
                    ));
                }
            }
            Step::Snapshot(label) | Step::SnapshotBackground(label) if label.trim().is_empty() => {
                return Err(format!(
                    "step {}: `snapshot` label must not be blank",
                    i + 1
                ));
            }
            Step::Windows {
                expect,
                expect_contains,
            } => {
                if expect != "listed"
                    && serde_json::from_value::<contracts::IssueKind>(serde_json::Value::String(
                        expect.clone(),
                    ))
                    .is_err()
                {
                    return Err(format!(
                        "step {}: `windows.expect` must be `listed` or an issue kind",
                        i + 1
                    ));
                }
                if expect_contains.is_some() && expect == "listed" {
                    return Err(format!(
                        "step {}: `windows.expect_contains` needs an issue-kind expectation",
                        i + 1
                    ));
                }
            }
            Step::Confirm(expect) if !confirm_outcome(expect) => {
                return Err(format!(
                    "step {}: `confirm` must be one of {ACT_CONFIRM_OUTCOMES:?} or `stopped:<n>`",
                    i + 1
                ));
            }
            // Mirror scripts/ci_usecases.py for the batch shape it already checks, so a case run
            // straight from the tree fails at load rather than after a fixture app is opened.
            Step::Batch {
                steps,
                expect_issue,
                expect,
                expect_contains,
                ..
            } => {
                if expect_contains.is_some() && expect_issue.is_none() {
                    return Err(format!(
                        "step {}: `batch.expect_contains` needs an `expect_issue` refusal",
                        i + 1
                    ));
                }
                if expect_issue.is_none() && expect.is_none() {
                    return Err(format!(
                        "step {}: `batch` needs `expect` or `expect_issue`",
                        i + 1
                    ));
                }
                if expect_issue.is_some() && expect.is_some() {
                    return Err(format!(
                        "step {}: `batch` takes `expect` or `expect_issue`, never both",
                        i + 1
                    ));
                }
                if let Some(kind) = expect_issue
                    && serde_json::from_value::<contracts::IssueKind>(serde_json::Value::String(
                        kind.clone(),
                    ))
                    .is_err()
                {
                    return Err(format!(
                        "step {}: `batch.expect_issue` is not an issue kind",
                        i + 1
                    ));
                }
                if let Some(outcome) = expect
                    && !BATCH_OUTCOMES.contains(&outcome.as_str())
                {
                    return Err(format!(
                        "step {}: `batch.expect` must be one of {BATCH_OUTCOMES:?}",
                        i + 1
                    ));
                }
                for (j, step) in steps.iter().enumerate() {
                    let at = format!("step {} batch entry {}", i + 1, j + 1);
                    let Some(verb) = contracts::NodeVerb::parse(&step.verb) else {
                        return Err(format!("{at}: `verb` `{}` is not a known verb", step.verb));
                    };
                    if !verb.batchable() {
                        return Err(format!(
                            "{at}: `verb` `{}` runs one action per call and cannot batch",
                            step.verb
                        ));
                    }
                    let scrolls = matches!(
                        verb,
                        contracts::NodeVerb::Scroll | contracts::NodeVerb::ScrollTo
                    );
                    if let Some(direction) = &step.direction
                        && !["up", "down", "left", "right"].contains(&direction.as_str())
                    {
                        return Err(format!("{at}: `direction` must be up, down, left or right"));
                    }
                    if scrolls && step.direction.is_none() {
                        return Err(format!("{at}: `verb` `{}` needs a `direction`", step.verb));
                    }
                    if !scrolls && step.direction.is_some() {
                        return Err(format!(
                            "{at}: `direction` belongs to the `scroll` and `scroll-to` verbs"
                        ));
                    }
                    if verb == contracts::NodeVerb::ScrollTo
                        && step
                            .name
                            .as_deref()
                            .is_none_or(|name| name.trim().is_empty())
                    {
                        return Err(format!("{at}: `verb` `scroll-to` needs a non-blank `name`"));
                    }
                    if verb != contracts::NodeVerb::ScrollTo
                        && (step.name.is_some() || step.role.is_some())
                    {
                        return Err(format!(
                            "{at}: `name` and `role` belong to the `scroll-to` verb"
                        ));
                    }
                    if step
                        .role
                        .as_deref()
                        .is_some_and(|role| role.trim().is_empty())
                    {
                        return Err(format!("{at}: `role` must not be blank"));
                    }
                    if verb == contracts::NodeVerb::SetValue && step.value.is_none() {
                        return Err(format!("{at}: `verb` `set-value` needs a `value`"));
                    }
                    if verb != contracts::NodeVerb::SetValue && step.value.is_some() {
                        return Err(format!("{at}: `value` belongs to the `set-value` verb"));
                    }
                    if matches!(
                        verb,
                        contracts::NodeVerb::Scroll
                            | contracts::NodeVerb::ScrollTo
                            | contracts::NodeVerb::OpenMenu
                    ) && j + 1 != steps.len()
                    {
                        return Err(format!(
                            "{at} must be last: a scroll, scroll-to or open-menu changes the \
                             tree later references name"
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The outcomes an `act` step's receipt may be held to.
pub const ACT_OUTCOMES: [&str; 8] = [
    "verified",
    "dispatched",
    "unverified",
    "needs-authorization",
    "needs-confirmation",
    "renewed",
    "in-view",
    "opened",
];

/// The outcomes a `confirm` step's receipt may be held to.
pub const ACT_CONFIRM_OUTCOMES: [&str; 3] = ["verified", "dispatched", "unverified"];

/// The outcomes a `batch` step's summary may be held to before any click.
pub const BATCH_OUTCOMES: [&str; 2] = ["needs-confirmation", "needs-authorization"];

/// A batch's confirmation may also be held to `stopped:<n>`, the steps a stop left unrun.
fn confirm_outcome(expect: &str) -> bool {
    ACT_CONFIRM_OUTCOMES.contains(&expect)
        || expect
            .strip_prefix("stopped:")
            .and_then(|rest| rest.parse::<u32>().ok())
            .is_some_and(|remaining| remaining > 0)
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
    let mut labels = std::collections::BTreeSet::new();
    for (i, step) in file.steps.iter().enumerate() {
        if let Step::Snapshot(label) | Step::SnapshotBackground(label) = step
            && !labels.insert(label)
        {
            return Err(format!(
                "step {}: snapshot label `{label}` is repeated",
                i + 1
            ));
        }
        if let Step::Batch { steps, .. } = step {
            // Guard refuses a batch outside this range and parses each step's target, so a case
            // that cannot be built fails at load instead of mid-run.
            if !(2..=contracts::MAX_ACTIONS_PER_RUN as usize).contains(&steps.len()) {
                return Err(format!(
                    "step {}: `batch.steps` needs 2 to {} entries",
                    i + 1,
                    contracts::MAX_ACTIONS_PER_RUN
                ));
            }
            if steps
                .iter()
                .any(|step| step.node.trim().is_empty() || step.verb.trim().is_empty())
            {
                return Err(format!(
                    "step {}: every `batch.steps` entry needs a `node` and a `verb`",
                    i + 1
                ));
            }
        }
    }
    // The run routes every act of a binding case through the live ladder, so the loader treats
    // the binding itself as the live marker and requires the same fixtures the run needs.
    let live = file.setup.binding.is_some()
        || file.steps.iter().any(|step| {
            matches!(
                step,
                Step::Snapshot(_)
                    | Step::SnapshotBackground(_)
                    | Step::Read { .. }
                    | Step::Confirm(_)
                    | Step::Batch { .. }
                    | Step::Windows { .. }
            ) || matches!(step, Step::Act { snapshot: None, .. })
        });
    if live {
        if file
            .setup
            .binding
            .as_deref()
            .is_none_or(|app| app.trim().is_empty())
        {
            return Err("a live step needs `setup.binding`, the stable app it acts in".into());
        }
        if file.setup.snapshot.is_none() {
            return Err("a live step needs `setup.snapshot`, its control fixture".into());
        }
    }
    if file.setup.binding.is_some() {
        // In a live case `act.snapshot` names a label, never a literal id; it must be one an
        // earlier `snapshot` step recorded.
        let mut earlier = std::collections::BTreeSet::new();
        for (i, step) in file.steps.iter().enumerate() {
            match step {
                Step::Snapshot(label) | Step::SnapshotBackground(label) => {
                    earlier.insert(label.as_str());
                }
                Step::Act {
                    snapshot: Some(label),
                    ..
                } if !earlier.contains(label.as_str()) => {
                    return Err(format!(
                        "step {}: `act.snapshot` `{label}` is not an earlier `snapshot` label",
                        i + 1
                    ));
                }
                Step::Read { snapshot, .. } if !earlier.contains(snapshot.as_str()) => {
                    return Err(format!(
                        "step {}: `read.snapshot` `{snapshot}` is not an earlier `snapshot` label",
                        i + 1
                    ));
                }
                Step::Act { snapshot: None, .. } if earlier.is_empty() => {
                    return Err(format!(
                        "step {}: an act without `snapshot` needs an earlier `snapshot` step",
                        i + 1
                    ));
                }
                Step::Batch {
                    snapshot: Some(label),
                    ..
                } if !earlier.contains(label.as_str()) => {
                    return Err(format!(
                        "step {}: `batch.snapshot` `{label}` is not an earlier `snapshot` label",
                        i + 1
                    ));
                }
                Step::Batch { snapshot: None, .. } if earlier.is_empty() => {
                    return Err(format!(
                        "step {}: a batch without `snapshot` needs an earlier `snapshot` step",
                        i + 1
                    ));
                }
                // A confirmation answers the action the nearest earlier act or batch left
                // waiting, and only one held to `needs-confirmation` can leave one.
                Step::Confirm(_)
                    if file.steps[..i].iter().rev().find_map(|prior| match prior {
                        Step::Act { expect, .. } | Step::Batch { expect, .. } => {
                            Some(expect.as_deref())
                        }
                        _ => None,
                    }) != Some(Some("needs-confirmation")) =>
                {
                    return Err(format!(
                        "step {}: `confirm` needs an earlier `act` or `batch` with `expect = \
                         \"needs-confirmation\"`",
                        i + 1
                    ));
                }
                _ => {}
            }
        }
    } else {
        // Without a binding every act is the literal refusal path; an expected outcome belongs
        // to a live case. An act with no literal snapshot was already rejected as a live step.
        for (i, step) in file.steps.iter().enumerate() {
            if let Step::Act {
                expect: Some(_), ..
            } = step
            {
                return Err(format!(
                    "step {}: `act.expect` needs a live case with `setup.binding`",
                    i + 1
                ));
            }
            if let Step::Act {
                mode: Some(mode), ..
            } = step
                && mode == "background"
            {
                return Err(format!(
                    "step {}: a background act needs a live case with `setup.binding`",
                    i + 1
                ));
            }
        }
    }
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
    } else if asks.is_empty() {
        // A case of deterministic checks ends when its last step passes; there is no answer to
        // judge, so a declared `[expect]` or `[judge]` would never be evaluated.
        if !file.steps.iter().any(|step| {
            matches!(
                step,
                Step::Snapshot(_)
                    | Step::SnapshotBackground(_)
                    | Step::Read { .. }
                    | Step::Act { .. }
                    | Step::Confirm(_)
                    | Step::Windows { .. }
            )
        }) {
            return Err("a case has exactly one `ask`, as its last step".into());
        }
        if file.expect != Expect::default() || file.judge.is_some() {
            return Err("a checks case takes no `[expect]` or `[judge]`; its steps decide".into());
        }
    } else if asks.len() != 1 || Some(asks[0]) != last {
        return Err("a case has exactly one `ask`, as its last step".into());
    }
    Ok(())
}

/// The policy and control fixtures a live case names must parse before a run starts, so a bad
/// fixture fails the tree load instead of a half-run attempt.
fn live_inputs(dir: &Path, file: &CaseFile) -> Result<(), String> {
    if let Some(policy) = &file.setup.policy {
        let path = dir.join(policy);
        let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_str::<contracts::ActionPolicy>(&text)
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    if let Some(snapshot) = &file.setup.snapshot {
        SnapshotFixture::load(&dir.join(snapshot))?;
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
    named.extend(file.setup.policy.as_deref());
    named.extend(file.setup.snapshot.as_deref());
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
                case.question().is_some() || case.look().is_some() || case.checks(),
                "{} ends with an ask, a look or its own checks",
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
        let scroll = |body: &str| {
            with(&format!(
                "[[steps]]\nact = {{ snapshot = \"s\", node = \"n\", {body} }}\n"
            ))
        };
        assert!(
            numbers(&scroll(
                "verb = \"scroll\", direction = \"down\", expect = \"renewed\""
            ))
            .is_ok()
        );
        assert!(numbers(&scroll("verb = \"scroll\", expect = \"renewed\"")).is_err());
        assert!(
            numbers(&scroll(
                "verb = \"invoke\", direction = \"down\", expect = \"dispatched\""
            ))
            .is_err()
        );
        assert!(
            numbers(&scroll(
                "verb = \"scroll-to\", name = \"Target\", role = \"ListItem\", direction = \"down\", \
                 expect = \"in-view\""
            ))
            .is_ok()
        );
        assert!(
            numbers(&scroll(
                "verb = \"scroll-to\", name = \"Target\", direction = \"down\", expect = \"in-view\""
            ))
            .is_ok()
        );
        // The target name and direction are what the verb runs on, and no other verb reads them.
        assert!(
            numbers(&scroll(
                "verb = \"scroll-to\", direction = \"down\", expect = \"in-view\""
            ))
            .is_err()
        );
        assert!(
            numbers(&scroll(
                "verb = \"scroll-to\", name = \"  \", direction = \"down\", expect = \"in-view\""
            ))
            .is_err()
        );
        assert!(
            numbers(&scroll(
                "verb = \"scroll-to\", name = \"Target\", expect = \"in-view\""
            ))
            .is_err()
        );
        assert!(
            numbers(&scroll(
                "verb = \"invoke\", name = \"Target\", expect = \"dispatched\""
            ))
            .is_err()
        );
        assert!(
            numbers(&scroll(
                "verb = \"scroll-to\", name = \"Target\", role = \"\", direction = \"down\", \
                 expect = \"in-view\""
            ))
            .is_err()
        );
        // A key is a closed set, and only a `key` act reads it.
        assert!(
            numbers(&scroll(
                "verb = \"key\", key = \"tab\", expect = \"dispatched\""
            ))
            .is_ok()
        );
        assert!(
            numbers(&scroll(
                "verb = \"key\", key = \"ctrl+a\", expect = \"dispatched\""
            ))
            .is_err()
        );
        assert!(numbers(&scroll("verb = \"key\", expect = \"dispatched\"")).is_err());
        assert!(
            numbers(&scroll(
                "verb = \"key\", key = \"tab\", text = \"x\", expect = \"dispatched\""
            ))
            .is_err()
        );
        assert!(
            numbers(&scroll(
                "verb = \"invoke\", key = \"tab\", expect = \"dispatched\""
            ))
            .is_err()
        );
        assert!(numbers(&with("[judge]\nrequired_facts = []\nmin_score = nan\n")).is_err());
        assert!(numbers(&with("[judge]\nrequired_facts = []\nmin_score = 0.8\n")).is_ok());
        let mut none = with("");
        none.repeats = 0;
        assert!(numbers(&none).is_err());
        let mut huge = with("");
        huge.budget_minutes = 1e18;
        assert!(numbers(&huge).is_err());
    }

    fn batch_case(entries: &str, extra: &str) -> CaseFile {
        toml::from_str(&format!(
            r#"
            id = "x"
            title = "x"
            tier = "weekly"
            status = "probation"
            differs_by = "state"
            platforms = ["windows"]
            backends = ["any"]
            budget_minutes = 1
            [setup]
            [[steps]]
            batch = {{ steps = [{entries}], {extra} }}
            "#
        ))
        .unwrap()
    }

    #[test]
    fn a_batch_rejects_an_input_verb_and_a_non_last_renewal() {
        let error = numbers(&batch_case(
            r#"{ node = "a", verb = "type" }, { node = "b", verb = "toggle" }"#,
            r#"expect = "needs-confirmation""#,
        ))
        .unwrap_err();
        assert!(error.contains("cannot batch"), "{error}");
        let error = numbers(&batch_case(
            r#"{ node = "a", verb = "scroll", direction = "down" }, { node = "b", verb = "toggle" }"#,
            r#"expect = "needs-confirmation""#,
        ))
        .unwrap_err();
        assert!(error.contains("must be last"), "{error}");
        assert!(
            numbers(&batch_case(
                r#"{ node = "a", verb = "toggle" }, { node = "b", verb = "scroll", direction = "up" }"#,
                r#"expect = "needs-confirmation""#,
            ))
            .is_ok()
        );
    }

    #[test]
    fn a_batch_rejects_a_bad_direction_and_an_unknown_expect() {
        let error = numbers(&batch_case(
            r#"{ node = "a", verb = "scroll", direction = "diagonal" }, { node = "b", verb = "toggle" }"#,
            r#"expect = "needs-confirmation""#,
        ))
        .unwrap_err();
        assert!(error.contains("up, down, left or right"), "{error}");
        let error = numbers(&batch_case(
            r#"{ node = "a", verb = "toggle" }, { node = "b", verb = "select" }"#,
            r#"expect = "done""#,
        ))
        .unwrap_err();
        assert!(error.contains("batch.expect"), "{error}");
    }

    #[test]
    fn a_batch_rejects_a_value_on_the_wrong_verb_and_a_set_value_without_one() {
        let error = numbers(&batch_case(
            r#"{ node = "a", verb = "toggle", value = "x" }, { node = "b", verb = "select" }"#,
            r#"expect = "needs-confirmation""#,
        ))
        .unwrap_err();
        assert!(error.contains("belongs to the `set-value` verb"), "{error}");
        let error = numbers(&batch_case(
            r#"{ node = "a", verb = "toggle" }, { node = "b", verb = "set-value" }"#,
            r#"expect = "needs-confirmation""#,
        ))
        .unwrap_err();
        assert!(error.contains("needs a `value`"), "{error}");
        assert!(
            numbers(&batch_case(
                r#"{ node = "a", verb = "set-value", value = "x" }, { node = "b", verb = "toggle" }"#,
                r#"expect = "needs-confirmation""#,
            ))
            .is_ok()
        );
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
                    snapshot: Some("s".into()),
                    node: "n".into(),
                    verb: "invoke".into(),
                    value: None,
                    direction: None,
                    name: None,
                    role: None,
                    expect_issue: Some("expired".into()),
                    expect_contains: None,
                    expect: None,
                    mode: None,
                    text: None,
                    key: None,
                },
                Step::Ask("what?".into()),
            ]
        );
        assert_eq!(case.repeats, 3);
    }

    #[test]
    fn a_checks_case_needs_live_inputs_and_deterministic_steps() {
        let base = r#"
            id = "x"
            title = "x"
            tier = "weekly"
            status = "probation"
            differs_by = "state"
            platforms = ["windows"]
            backends = ["any"]
            budget_minutes = 1
            [setup]
            recent_activity = false
            allow = ["powershell.exe"]
        "#;
        let with = |extra: &str| -> CaseFile { toml::from_str(&format!("{base}{extra}")).unwrap() };
        let step = "[[steps]]\nsnapshot = \"first\"\n";
        let error = shape(&with(step)).unwrap_err();
        assert!(error.contains("setup.binding"), "{error}");
        let error = shape(&with(&format!("binding = \"powershell.exe\"\n{step}"))).unwrap_err();
        assert!(error.contains("setup.snapshot"), "{error}");
        let setup = "binding = \"powershell.exe\"\nsnapshot = \"controls.toml\"\n";
        assert!(shape(&with(&format!("{setup}{step}"))).is_ok());
        assert!(
            shape(&with(&format!("{setup}{step}[[steps]]\nask = \"why?\"\n"))).is_ok(),
            "checks may precede an ask"
        );
        assert!(
            shape(&with(&format!(
                "{setup}{step}[expect]\nfront_app = \"PowerShell\"\n"
            )))
            .is_err(),
            "a checks case evaluates no [expect]"
        );
        let error = shape(&with(&format!("{setup}{step}{step}"))).unwrap_err();
        assert!(error.contains("is repeated"), "{error}");
        let error = shape(&with(&format!(
            "{setup}[[steps]]\nact = {{ snapshot = \"missing\", node = \"toggle\", verb = \"toggle\", expect_issue = \"expired\" }}\n"
        )))
        .unwrap_err();
        assert!(error.contains("not an earlier `snapshot` label"), "{error}");
        let error = shape(&with(&format!(
            "{setup}[[steps]]\nact = {{ node = \"toggle\", verb = \"toggle\", expect = \"verified\" }}\n"
        )))
        .unwrap_err();
        assert!(
            error.contains("needs an earlier `snapshot` step"),
            "{error}"
        );
    }

    #[test]
    fn an_act_needs_one_expected_outcome() {
        let base = r#"
            id = "x"
            title = "x"
            tier = "weekly"
            status = "probation"
            differs_by = "state"
            platforms = ["windows"]
            backends = ["any"]
            budget_minutes = 1
            [setup]
            "#;
        let with = |step: &str| -> CaseFile {
            toml::from_str(&format!("{base}[[steps]]\n{step}")).unwrap()
        };
        let bare = with(r#"act = { snapshot = "s", node = "n", verb = "toggle" }"#);
        let error = numbers(&bare).unwrap_err();
        assert!(
            error.contains("needs `expect` or `expect_issue`"),
            "{error}"
        );
        let outcome =
            with(r#"act = { snapshot = "s", node = "n", verb = "toggle", expect = "verified" }"#);
        assert!(numbers(&outcome).is_ok());
        let error = shape(&outcome).unwrap_err();
        assert!(error.contains("needs a live case"), "{error}");
        let unknown = with(r#"act = { node = "n", verb = "toggle", expect = "maybe" }"#);
        let error = numbers(&unknown).unwrap_err();
        assert!(error.contains("act.expect"), "{error}");
        let contains = with(
            r#"act = { node = "n", verb = "toggle", expect_issue = "permission-denied", expect_contains = "e-stop" }"#,
        );
        assert!(numbers(&contains).is_ok());
        let orphan = with(r#"act = { node = "n", verb = "toggle", expect_contains = "e-stop" }"#);
        let error = numbers(&orphan).unwrap_err();
        assert!(error.contains("needs an `expect_issue`"), "{error}");
        let both = with(
            r#"act = { snapshot = "s", node = "n", verb = "toggle", expect = "verified", expect_issue = "expired" }"#,
        );
        let error = numbers(&both).unwrap_err();
        assert!(error.contains("never both"), "{error}");
    }

    #[test]
    fn a_snapshot_fixture_rejects_bad_codes_and_repeated_aliases() {
        let dir = std::env::temp_dir().join(format!("tweakie-fixture-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, text: &str| -> PathBuf {
            let path = dir.join(name);
            std::fs::write(&path, text).unwrap();
            path
        };
        let good = write(
            "good.toml",
            r#"
            [[control]]
            alias = "toggle"
            role = "CheckBox"
            name = "Fixture toggle"
            actions = ["toggle"]
            toggled = "off"
            "#,
        );
        assert!(SnapshotFixture::load(&good).is_ok());
        let repeated = write(
            "repeated.toml",
            r#"
            [[control]]
            alias = "a"
            role = "CheckBox"
            name = "One"
            [[control]]
            alias = "a"
            role = "CheckBox"
            name = "Two"
            "#,
        );
        let error = SnapshotFixture::load(&repeated).unwrap_err();
        assert!(error.contains("is repeated"), "{error}");
        let action = write(
            "action.toml",
            r#"
            [[control]]
            alias = "a"
            role = "CheckBox"
            name = "One"
            actions = ["press"]
            "#,
        );
        let error = SnapshotFixture::load(&action).unwrap_err();
        assert!(error.contains("unknown action"), "{error}");
        let state = write(
            "state.toml",
            r#"
            [[control]]
            alias = "a"
            role = "CheckBox"
            name = "One"
            toggled = "yes"
            "#,
        );
        let error = SnapshotFixture::load(&state).unwrap_err();
        assert!(error.contains("`toggled`"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
