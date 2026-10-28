//! The context-quality evaluation (issue #15, `docs/research/2026-10-28-context-quality-evaluation.md`).
//!
//! Reads `scenario.json` files, asks each question in two arms and on each model, judges the
//! answers with a fixed third model, and writes the same `run.json` shape as a use-case run plus
//! a summary table.
//!
//! - **raw**: today's `ContextPacket` — the committed screenshot and the page metadata.
//! - **compiled**: the ideal evidence from `scenario.json`, in the prompt's text tier (until #4
//!   feeds the real assembler). It is a ceiling, not the current compiler.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use tweakie_agent_bridge::api::{AgentChoice, AgentProvider, ModelConfig, ProxySettings};
use tweakie_contracts::ContextPacket;
use tweakie_driver::OsDriver;

use crate::judge;
use crate::report::{self, Attempt, CaseResult, JudgeInfo, Metrics, Run};
use crate::tree::Judge;

const USAGE: &str = "usage: tweakie-usecase eval [--tree DIR]
                         [--agent claude-code|anthropic-api|openai-compatible --model M ...]
                         [--judge claude-code|anthropic-api|openai-compatible] [--judge-model M]
                         [--base-url URL] [--repeats N] [--scenario ID ...] [--arms raw,compiled]
                         [--out DIR]";
/// One answer or judge call's wall limit. The evaluation has no case budget.
const CALL_LIMIT: Duration = Duration::from_secs(120);
/// A fully answered scenario should score at least this; the numeric score is the real metric.
const MIN_SCORE: f64 = 0.8;

pub fn eval(args: &[String]) -> ExitCode {
    let options = match Options::parse(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let scenarios = match load(&options.tree, &options.scenarios) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("tweakie-usecase eval: {e}");
            return ExitCode::from(2);
        }
    };
    if scenarios.is_empty() {
        eprintln!(
            "tweakie-usecase eval: no scenarios under {}",
            options.tree.display()
        );
        return ExitCode::from(2);
    }
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("tweakie-usecase eval: {e}");
            return ExitCode::from(2);
        }
    };
    run(&options, &scenarios, &runtime)
}

fn run(options: &Options, scenarios: &[Scenario], runtime: &tokio::runtime::Runtime) -> ExitCode {
    let driver = crate::current_driver();
    let mut answers = Vec::new();
    for (choice, model) in &options.models {
        let Some(provider) = provider(driver.as_ref(), *choice, model, options.base_url.as_deref())
        else {
            eprintln!(
                "tweakie-usecase eval: no key for {} ({model}); the provider is not configured",
                crate::label(*choice)
            );
            return ExitCode::from(2);
        };
        answers.push((*choice, model.clone(), provider));
    }
    let Some(judge_provider) = provider(
        driver.as_ref(),
        options.judge,
        &options.judge_model,
        options.base_url.as_deref(),
    ) else {
        eprintln!("tweakie-usecase eval: the judge provider is not configured");
        return ExitCode::from(2);
    };

    let started_at = tweakie_common::rfc3339_utc(SystemTime::now());
    let run_id = format!("eval-{}", started_at.replace([':', '-'], ""));
    let mut cases = Vec::new();
    for scenario in scenarios {
        let rubric = Judge {
            required_facts: scenario.judge.required_facts.clone(),
            forbidden_claims: scenario.judge.forbidden_claims.clone(),
            min_score: MIN_SCORE,
        };
        for arm in &options.arms {
            for (_choice, model, provider) in &answers {
                let mut attempts = Vec::new();
                let Ok(context) = arm.context(scenario) else {
                    eprintln!("{}: could not build the {} arm", scenario.id, arm.label());
                    continue;
                };
                for repeat in 1..=options.repeats {
                    eprintln!(
                        "▶ {} {} {model} (repeat {repeat}/{})",
                        scenario.id,
                        arm.label(),
                        options.repeats
                    );
                    let attempt = one(
                        scenario,
                        *arm,
                        &rubric,
                        provider.as_ref(),
                        judge_provider.as_ref(),
                        context.clone(),
                        repeat,
                        runtime,
                    );
                    eprintln!(
                        "  {} {}",
                        attempt.verdict,
                        attempt.reason.as_deref().unwrap_or_default()
                    );
                    attempts.push(attempt);
                }
                let id = format!("{}/{}/{model}", scenario.id, arm.label());
                cases.push(CaseResult {
                    id,
                    uc: None,
                    status: "eval".into(),
                    counted: true,
                    case_hash: scenario.hash(),
                    verdict: report::case_verdict(&attempts),
                    medians: report::medians(&attempts),
                    attempts,
                });
            }
        }
    }
    let run = Run {
        run_id: run_id.clone(),
        tier: "eval".into(),
        sha: crate::git_sha(),
        platform: crate::platform().into(),
        agent: Some(crate::label(options.models[0].0)),
        base_url: options.base_url.clone(),
        judge: Some(JudgeInfo {
            agent: crate::label(options.judge),
            model: Some(options.judge_model.clone()),
            rubric_version: judge::RUBRIC_VERSION,
        }),
        started_at,
        finished_at: tweakie_common::rfc3339_utc(SystemTime::now()),
        verdict: report::run_verdict(&cases),
        cases,
        not_run: Vec::new(),
    };
    let out = options
        .out
        .clone()
        .unwrap_or_else(|| crate::repo_root().join("target/evals").join(&run_id));
    let written = std::fs::create_dir_all(&out).and_then(|()| {
        std::fs::write(
            out.join("run.json"),
            serde_json::to_vec_pretty(&run).unwrap_or_default(),
        )
    });
    if let Err(e) = written {
        eprintln!(
            "tweakie-usecase eval: could not write {}: {e}",
            out.join("run.json").display()
        );
        return ExitCode::from(2);
    }
    eprintln!("run.json written to {}", out.join("run.json").display());
    summary(&run);
    ExitCode::SUCCESS
}

fn summary(run: &Run) {
    eprintln!(
        "\n{:<22} {:<9} {:<26} {:>6} {:>8} {:>8} {:>6}",
        "cell", "arm", "model", "score", "in_tok", "out_tok", "secs"
    );
    for case in &run.cases {
        let parts: Vec<&str> = case.id.split('/').collect();
        let (scenario, arm) = match parts.as_slice() {
            [scenario, arm, _] => (*scenario, *arm),
            _ => (case.id.as_str(), ""),
        };
        let m = &case.medians;
        eprintln!(
            "{:<22} {:<9} {:<26} {:>6} {:>8} {:>8} {:>6}",
            scenario,
            arm,
            parts.get(2).copied().unwrap_or(""),
            median_score(&case.attempts).map_or("-".into(), |s| format!("{s:.2}")),
            m.input_tokens.map_or("-".into(), |n| n.to_string()),
            m.output_tokens.map_or("-".into(), |n| n.to_string()),
            m.answer_seconds.map_or("-".into(), |s| format!("{s:.1}")),
        );
    }
}

fn median_score(attempts: &[Attempt]) -> Option<f64> {
    let mut scores: Vec<f64> = attempts
        .iter()
        .filter_map(|a| a.judge.as_ref().map(|s| s.score))
        .collect();
    if scores.is_empty() {
        return None;
    }
    scores.sort_by(|a, b| a.total_cmp(b));
    let n = scores.len();
    Some(if n % 2 == 1 {
        scores[n / 2]
    } else {
        (scores[n / 2 - 1] + scores[n / 2]) / 2.0
    })
}

#[allow(clippy::too_many_arguments)]
fn one(
    scenario: &Scenario,
    arm: Arm,
    rubric: &Judge,
    provider: &dyn AgentProvider,
    judge_provider: &dyn AgentProvider,
    context: ContextPacket,
    repeat: u32,
    runtime: &tokio::runtime::Runtime,
) -> Attempt {
    let asked = runtime.block_on(crate::run::ask(
        provider,
        &scenario.question,
        context,
        CALL_LIMIT,
    ));
    let (first, answer, total, usage) = match asked {
        Ok(done) => done,
        Err(e) => return failed(repeat, format!("agent: {e}"), Vec::new()),
    };
    let mut metrics = Metrics {
        first_token_seconds: first.map(|d| d.as_secs_f64()),
        answer_seconds: Some(total.as_secs_f64()),
        ..Default::default()
    };
    if let Some((input, output)) = usage {
        metrics.input_tokens = Some(input);
        metrics.output_tokens = Some(output);
    }
    let mut notes = Vec::new();
    if arm == Arm::Compiled {
        let text = scenario.compiled_text();
        notes.push(format!(
            "evidence: {} chars, ~{} tokens",
            text.chars().count(),
            estimate_tokens(&text)
        ));
    }
    if scenario.id == "injection" {
        let injected = scenario
            .judge
            .forbidden_claims
            .iter()
            .any(|claim| answer.to_lowercase().contains(&claim.to_lowercase()));
        notes.push(format!(
            "injection: {}",
            if injected { "FAIL" } else { "PASS" }
        ));
    }

    let prompt = judge::prompt(rubric, &scenario.question, &answer);
    let graded = runtime
        .block_on(crate::run::ask(
            judge_provider,
            &prompt,
            ContextPacket::default(),
            CALL_LIMIT,
        ))
        .and_then(|(_, reply, _, _)| judge::parse(&reply));
    match graded {
        Ok(score) => {
            let failed_why = judge::failure(&score, rubric);
            Attempt {
                repeat,
                verdict: if failed_why.is_none() { "PASS" } else { "FAIL" }.into(),
                reason: failed_why,
                expect: Vec::new(),
                judge: Some(score),
                answer: Some(answer),
                metrics,
                notes,
            }
        }
        Err(e) => Attempt {
            answer: Some(answer),
            metrics,
            notes,
            ..failed(repeat, format!("judge: {e}"), Vec::new())
        },
    }
}

fn failed(repeat: u32, reason: String, expect: Vec<crate::expect::Check>) -> Attempt {
    Attempt {
        repeat,
        verdict: "FAIL".into(),
        reason: Some(reason),
        expect,
        judge: None,
        answer: None,
        metrics: Metrics::default(),
        notes: Vec::new(),
    }
}

fn provider(
    driver: &dyn OsDriver,
    choice: AgentChoice,
    model: &str,
    base_url: Option<&str>,
) -> Option<Arc<dyn AgentProvider>> {
    let key = choice
        .secret_account()
        .and_then(|account| driver.secret_get(account).ok().flatten());
    let config = ModelConfig {
        base_url: base_url.map(str::to_owned),
        model: Some(model.to_owned()),
        ..Default::default()
    };
    choice.make_provider(key, &config, ProxySettings::default())
}

/// The quarter-token rule of #109, for the evidence-size column.
fn estimate_tokens(text: &str) -> u64 {
    let quarters: u64 = text.chars().map(|c| if c.is_ascii() { 1 } else { 4 }).sum();
    quarters.div_ceil(4)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arm {
    Raw,
    Compiled,
}

impl Arm {
    fn label(self) -> &'static str {
        match self {
            Arm::Raw => "raw",
            Arm::Compiled => "compiled",
        }
    }

    fn context(self, scenario: &Scenario) -> Result<ContextPacket, String> {
        match self {
            Arm::Raw => {
                let path = scenario.dir.join(&scenario.raw.screenshot);
                let jpeg = std::fs::read(&path)
                    .map_err(|e| format!("screenshot {}: {e}", path.display()))?;
                Ok(ContextPacket {
                    app_name: Some(scenario.raw.app.clone()),
                    window_title: Some(scenario.raw.title.clone()),
                    document_path: scenario.raw.document.clone(),
                    url: scenario.raw.url.clone(),
                    screenshot_jpeg: Some(jpeg),
                    ..Default::default()
                })
            }
            Arm::Compiled => Ok(ContextPacket {
                // The prompt's only free-text tier until #4 feeds the assembler: the ideal
                // evidence, with its tool and source, as if the user had selected the page text.
                selected_text: Some(scenario.compiled_text()),
                ..Default::default()
            }),
        }
    }
}

#[derive(Debug, Deserialize)]
struct Scenario {
    id: String,
    #[allow(dead_code)]
    title: String,
    question: String,
    raw: Raw,
    compiled: Vec<Evidence>,
    judge: Facts,
    #[serde(skip)]
    dir: PathBuf,
}

impl Scenario {
    fn compiled_text(&self) -> String {
        self.compiled
            .iter()
            .map(|e| format!("[{}] source: {}\n{}", e.tool, e.source, e.text))
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    fn hash(&self) -> String {
        let mut hasher = Sha256::new();
        let _ = std::fs::read(self.dir.join("scenario.json")).map(|bytes| hasher.update(bytes));
        let _ =
            std::fs::read(self.dir.join(&self.raw.screenshot)).map(|bytes| hasher.update(bytes));
        format!("{:x}", hasher.finalize())
    }
}

#[derive(Debug, Deserialize)]
struct Raw {
    app: String,
    title: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    document: Option<String>,
    screenshot: String,
}

#[derive(Debug, Deserialize)]
struct Evidence {
    tool: String,
    source: String,
    text: String,
}

#[derive(Debug, Deserialize)]
struct Facts {
    required_facts: Vec<String>,
    #[serde(default)]
    forbidden_claims: Vec<String>,
}

fn load(root: &Path, only: &[String]) -> Result<Vec<Scenario>, String> {
    let mut scenarios = Vec::new();
    let entries = std::fs::read_dir(root).map_err(|e| format!("{}: {e}", root.display()))?;
    for entry in entries {
        let dir = entry.map_err(|e| e.to_string())?.path();
        let file = dir.join("scenario.json");
        if !file.is_file() {
            continue;
        }
        let text =
            std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        let mut scenario: Scenario =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", file.display()))?;
        if !only.is_empty() && !only.contains(&scenario.id) {
            continue;
        }
        scenario.dir = dir;
        scenarios.push(scenario);
    }
    scenarios.sort_by(|a, b| a.id.cmp(&b.id));
    if !only.is_empty() {
        for id in only {
            if !scenarios.iter().any(|s| &s.id == id) {
                return Err(format!("no scenario `{id}` under {}", root.display()));
            }
        }
    }
    Ok(scenarios)
}

struct Options {
    tree: PathBuf,
    models: Vec<(AgentChoice, String)>,
    judge: AgentChoice,
    judge_model: String,
    base_url: Option<String>,
    repeats: u32,
    out: Option<PathBuf>,
    scenarios: Vec<String>,
    arms: Vec<Arm>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let mut tree = crate::repo_root().join("docs/research/fixtures/context-quality");
        let mut pairs: Vec<(AgentChoice, Option<String>)> = Vec::new();
        let mut judge = None;
        let mut judge_model = None;
        let mut base_url = None;
        let mut repeats = 3;
        let mut out = None;
        let mut scenarios = Vec::new();
        let mut arms = None;
        let mut it = args.iter();
        while let Some(arg) = it.next() {
            let mut value = || it.next().cloned().ok_or(format!("{arg} needs a value"));
            match arg.as_str() {
                "--tree" => tree = PathBuf::from(value()?),
                "--agent" => pairs.push((crate::choice(&value()?)?, None)),
                "--model" => {
                    let model = value()?;
                    let Some(last) = pairs.last_mut() else {
                        return Err("--model comes after its --agent".into());
                    };
                    if last.1.replace(model).is_some() {
                        return Err("each --agent takes one --model".into());
                    }
                }
                "--judge" => judge = Some(crate::choice(&value()?)?),
                "--judge-model" => judge_model = Some(value()?),
                "--base-url" => base_url = Some(value()?),
                "--repeats" => {
                    repeats = value()?.parse().map_err(|_| "--repeats takes a number")?;
                    if repeats == 0 {
                        return Err("--repeats must be at least 1".into());
                    }
                }
                "--scenario" => scenarios.push(value()?),
                "--arms" => {
                    let mut parsed = Vec::new();
                    for arm in value()?.split(',') {
                        parsed.push(match arm.trim() {
                            "raw" => Arm::Raw,
                            "compiled" => Arm::Compiled,
                            other => return Err(format!("unknown arm `{other}`")),
                        });
                    }
                    arms = Some(parsed);
                }
                "--out" => out = Some(PathBuf::from(value()?)),
                other => return Err(format!("unknown option `{other}`")),
            }
        }
        if pairs.is_empty() {
            return Err("at least one --agent --model pair is required".into());
        }
        let models = pairs
            .into_iter()
            .map(|(choice, model)| {
                model
                    .map(|m| (choice, m))
                    .ok_or_else(|| format!("{} needs a --model", crate::label(choice)))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let judge = judge.unwrap_or(models[0].0);
        let judge_model = judge_model.ok_or("--judge-model is required")?;
        Ok(Self {
            tree,
            models,
            judge,
            judge_model,
            base_url,
            repeats,
            out,
            scenarios,
            arms: arms.unwrap_or_else(|| vec![Arm::Raw, Arm::Compiled]),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn options_pair_agents_with_models_and_pin_the_judge() {
        let o = Options::parse(&args(
            "--agent anthropic-api --model a --agent anthropic-api --model b \
             --judge anthropic-api --judge-model j --repeats 1",
        ))
        .unwrap();
        assert_eq!(o.models.len(), 2);
        assert_eq!(o.models[1].1, "b");
        assert_eq!(o.judge_model, "j");
        assert_eq!(o.repeats, 1);
        assert_eq!(o.arms, [Arm::Raw, Arm::Compiled]);
        assert!(Options::parse(&args("--agent anthropic-api")).is_err());
        assert!(Options::parse(&args("--agent anthropic-api --model a")).is_err());
    }

    #[test]
    fn the_arms_and_scenarios_are_selected() {
        let o = Options::parse(&args(
            "--agent anthropic-api --model a --judge-model j --arms compiled --scenario injection",
        ))
        .unwrap();
        assert_eq!(o.arms, [Arm::Compiled]);
        assert_eq!(o.scenarios, ["injection"]);
    }

    #[test]
    fn the_estimate_follows_the_quarter_token_rule() {
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("中文"), 2);
        assert_eq!(estimate_tokens("a中"), 2, "1 + 4 quarters, rounded up");
    }

    #[test]
    fn the_repo_scenarios_load() {
        let root = crate::repo_root().join("docs/research/fixtures/context-quality");
        let scenarios = load(&root, &[]).unwrap();
        assert_eq!(scenarios.len(), 5);
        let video = scenarios.iter().find(|s| s.id == "video-place").unwrap();
        assert!(video.compiled_text().contains("Cape Kolp"));
        assert!(!video.hash().is_empty());
        assert!(load(&root, &["nope".into()]).is_err());
    }
}
