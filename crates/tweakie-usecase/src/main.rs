//! `cargo run -p tweakie-usecase -- run --tier nightly|weekly|biweekly [options]`
//! `cargo run -p tweakie-usecase -- list`
//!
//! Runs the use cases under `usecases/` end to end through Tweakie's own capture, Recorder and
//! agent code, and writes `run.json` (docs/specs/2026-10-23-use-cases.md). macOS only for now; on
//! other platforms every case is `BLOCKED (platform)`.
//!
//! Exit code: 0 when no case failed, 1 when any selected case failed (probation ones too, so a
//! nightly notices them), 2 on a usage or tree error.

mod eval;
mod expect;
mod judge;
mod report;
mod run;
mod tree;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::time::SystemTime;

use tweakie_agent_bridge::api::{AgentChoice, AgentProvider, ModelConfig, ProxySettings};
use tweakie_driver::{DriverError, OsDriver};
use tweakie_runtime::api::system_proxy;

use crate::report::{CaseResult, JudgeInfo, NotRun, Run};
use crate::run::Agents;

const USAGE: &str =
    "usage: tweakie-usecase run --tier nightly|weekly|biweekly [--case SCENARIO/CASE ...]
                       [--agent claude-code|anthropic-api|openai-compatible] [--no-agent]
                       [--judge claude-code|anthropic-api|openai-compatible] [--judge-model M]
                       [--repeats N] [--out DIR] [--tree DIR]
       tweakie-usecase eval [--tree DIR] [--agent BACKEND --model M ...] [--judge BACKEND]
                       [--judge-model M] [--base-url URL] [--repeats N] [--scenario ID ...]
                       [--arms raw,compiled] [--out DIR]
       tweakie-usecase list [--tree DIR]";

struct Options {
    tier: String,
    cases: Vec<String>,
    agent: Option<AgentChoice>,
    judge: Option<AgentChoice>,
    judge_model: Option<String>,
    repeats: Option<u32>,
    out: Option<PathBuf>,
    tree: PathBuf,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if command == "eval" {
        return eval::eval(&args[1..]);
    }
    let options = match parse(&args[1..]) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let cases = match tree::load(&options.tree) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("tweakie-usecase: {e}");
            return ExitCode::from(2);
        }
    };
    match command.as_str() {
        "list" => {
            for c in &cases {
                println!(
                    "{:<40} {:<7} {:<9} {:<11} {}",
                    c.id(),
                    c.file.uc.as_deref().unwrap_or(""),
                    c.file.tier,
                    c.file.status,
                    c.file.title
                );
            }
            ExitCode::SUCCESS
        }
        "run" => run_all(&options, &cases),
        other => {
            eprintln!("unknown command `{other}`\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut o = Options {
        tier: "nightly".into(),
        cases: Vec::new(),
        agent: Some(AgentChoice::ClaudeCode),
        judge: None,
        judge_model: None,
        repeats: None,
        out: None,
        tree: repo_root().join("usecases"),
    };
    let mut judge_set = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--tier" => o.tier = value()?,
            "--case" => o.cases.push(value()?),
            "--agent" => o.agent = Some(choice(&value()?)?),
            "--no-agent" => o.agent = None,
            "--judge" => {
                o.judge = Some(choice(&value()?)?);
                judge_set = true;
            }
            "--judge-model" => o.judge_model = Some(value()?),
            "--repeats" => {
                let n: u32 = value()?.parse().map_err(|_| "--repeats takes a number")?;
                if n == 0 {
                    return Err("--repeats must be at least 1".into());
                }
                o.repeats = Some(n);
            }
            "--out" => o.out = Some(PathBuf::from(value()?)),
            "--tree" => o.tree = PathBuf::from(value()?),
            other => return Err(format!("unknown option `{other}`")),
        }
    }
    if !["nightly", "weekly", "biweekly"].contains(&o.tier.as_str()) {
        return Err(format!("unknown tier `{}`", o.tier));
    }
    if !judge_set {
        o.judge = o.agent;
    }
    Ok(o)
}

fn choice(name: &str) -> Result<AgentChoice, String> {
    serde_json::from_value(serde_json::Value::String(name.into()))
        .map_err(|_| format!("unknown agent `{name}`"))
}

fn label(choice: AgentChoice) -> String {
    serde_json::to_value(choice)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(windows) {
        "windows"
    } else {
        "linux"
    }
}

fn current_driver() -> Arc<dyn OsDriver> {
    #[cfg(target_os = "macos")]
    return Arc::new(tweakie_driver_macos::MacDriver::new());
    #[allow(unreachable_code)]
    Arc::new(tweakie_driver::UnsupportedDriver)
}

/// One provider for a backend, its key from the OS store (or the backend's environment fallback),
/// and the run's system proxy. `base_url` overrides the backend's default endpoint.
pub(crate) fn provider(
    driver: &dyn OsDriver,
    choice: AgentChoice,
    model: Option<String>,
    base_url: Option<String>,
) -> Option<Arc<dyn AgentProvider>> {
    let key = choice
        .secret_account()
        .and_then(|account| driver.secret_get(account).ok().flatten());
    let config = ModelConfig {
        base_url,
        model,
        ..Default::default()
    };
    let proxy = system_proxy(driver).unwrap_or_else(|e| {
        if !matches!(e, DriverError::Unsupported { .. }) {
            eprintln!("tweakie-usecase: no system proxy: {e}");
        }
        ProxySettings::default()
    });
    choice.make_provider(key, &config, proxy)
}

fn run_all(o: &Options, cases: &[tree::Case]) -> ExitCode {
    let started_at = tweakie_common_time(SystemTime::now());
    let run_id = format!("{}-{}", o.tier, started_at.replace([':', '-'], ""));
    let driver = current_driver();
    let agents = Agents {
        answer: o
            .agent
            .and_then(|c| provider(driver.as_ref(), c, None, None)),
        judge: o
            .agent
            .and(o.judge)
            .and_then(|c| provider(driver.as_ref(), c, o.judge_model.clone(), None)),
    };
    if o.agent.is_some() && agents.answer.is_none() {
        eprintln!("tweakie-usecase: the agent is not configured; run with --no-agent or set it up");
        return ExitCode::from(2);
    }
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("tweakie-usecase: {e}");
            return ExitCode::from(2);
        }
    };
    let host = host();

    let unknown: Vec<&String> = o
        .cases
        .iter()
        .filter(|id| !cases.iter().any(|c| &c.id() == *id))
        .collect();
    if !unknown.is_empty() {
        eprintln!(
            "tweakie-usecase: no such case: {} (see `tweakie-usecase list`)",
            unknown
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        return ExitCode::from(2);
    }
    let mut results: Vec<CaseResult> = Vec::new();
    let mut not_run: Vec<NotRun> = Vec::new();
    for case in cases {
        let backend = o.agent.map(label);
        if let Some(why) =
            tree::skip_reason(case, &o.tier, platform(), backend.as_deref(), &o.cases)
        {
            not_run.push(NotRun { id: case.id(), why });
            continue;
        }
        let repeats = if o.tier == "nightly" {
            1
        } else {
            o.repeats.unwrap_or(case.file.repeats)
        };
        let mut attempts = Vec::new();
        for repeat in 1..=repeats {
            eprintln!("▶ {} (repeat {repeat}/{repeats})", case.id());
            let a = run::attempt(case, repeat, &driver, host.as_ref(), &agents, &runtime);
            eprintln!(
                "  {} {}",
                a.verdict,
                a.reason.as_deref().unwrap_or_default()
            );
            attempts.push(a);
        }
        results.push(CaseResult {
            id: case.id(),
            uc: case.file.uc.clone(),
            status: case.file.status.clone(),
            counted: case.counted(),
            case_hash: case.hash.clone(),
            verdict: report::case_verdict(&attempts),
            medians: report::medians(&attempts),
            attempts,
        });
    }
    let any_failed = results.iter().any(|c| c.verdict == "FAIL");
    let run = Run {
        run_id: run_id.clone(),
        tier: o.tier.clone(),
        sha: git_sha(),
        platform: platform().into(),
        agent: o.agent.map(label),
        base_url: None,
        judge: o.agent.and(o.judge).map(|j| JudgeInfo {
            agent: label(j),
            model: o.judge_model.clone(),
            rubric_version: judge::RUBRIC_VERSION,
        }),
        started_at,
        finished_at: tweakie_common_time(SystemTime::now()),
        verdict: report::run_verdict(&results),
        cases: results,
        not_run,
    };
    let out = o
        .out
        .clone()
        .unwrap_or_else(|| repo_root().join("target/usecases").join(&run_id));
    let written = std::fs::create_dir_all(&out).and_then(|()| {
        std::fs::write(
            out.join("run.json"),
            serde_json::to_vec_pretty(&run).unwrap_or_default(),
        )
    });
    match written {
        Ok(()) => eprintln!("run.json written to {}", out.join("run.json").display()),
        Err(e) => {
            // No results is a setup error, whatever the cases did.
            eprintln!("tweakie-usecase: could not write run.json: {e}");
            return ExitCode::from(2);
        }
    }
    for c in &run.cases {
        eprintln!(
            "{:<8} {:<40} {}",
            c.verdict,
            c.id,
            if c.counted { "" } else { "(not counted)" }
        );
    }
    eprintln!("run verdict: {}", run.verdict);
    if any_failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn tweakie_common_time(t: SystemTime) -> String {
    tweakie_common::rfc3339_utc(t)
}

fn git_sha() -> String {
    Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo_root())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn host() -> Box<dyn run::Host> {
    Box::new(mac::MacHost)
}

#[cfg(not(target_os = "macos"))]
fn host() -> Box<dyn run::Host> {
    Box::new(NoHost)
}

/// Every case is blocked by platform before this would run.
#[cfg(not(target_os = "macos"))]
struct NoHost;

#[cfg(not(target_os = "macos"))]
impl run::Host for NoHost {
    fn open(&self, _: &str, _: &Path) -> Result<(), String> {
        Err("no host on this platform".into())
    }
    fn front(&self, _: &str) -> Result<(), String> {
        Err("no host on this platform".into())
    }
    fn close(&self, _: &str, _: &Path) -> Result<(), String> {
        Ok(())
    }
    fn pump(&self, for_: std::time::Duration) {
        std::thread::sleep(for_);
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::io::Read;
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use objc2_core_foundation::{CFRunLoop, kCFRunLoopDefaultMode};

    /// How long closing a document may take before the runner gives up on it.
    const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

    /// `open -a` and AppleScript; the main run loop turns while waiting.
    pub struct MacHost;

    impl crate::run::Host for MacHost {
        fn open(&self, app: &str, file: &Path) -> Result<(), String> {
            let status = Command::new("open")
                .arg("-a")
                .arg(app)
                .arg(file)
                .status()
                .map_err(|e| format!("open: {e}"))?;
            status
                .success()
                .then_some(())
                .ok_or(format!("open -a {app} failed"))
        }

        fn front(&self, app: &str) -> Result<(), String> {
            let status = Command::new("open")
                .arg("-a")
                .arg(app)
                .status()
                .map_err(|e| format!("open: {e}"))?;
            status
                .success()
                .then_some(())
                .ok_or(format!("open -a {app} failed"))
        }

        fn close(&self, app: &str, file: &Path) -> Result<(), String> {
            let path = file
                .to_string_lossy()
                .replace('\\', "\\\\")
                .replace('"', "\\\"");
            let script = format!(
                "tell application \"{app}\" to close (every document whose path is \"{path}\") saving no"
            );
            let mut child = Command::new("osascript")
                .arg("-e")
                .arg(script)
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("osascript: {e}"))?;
            let started = Instant::now();
            loop {
                match child.try_wait() {
                    Ok(Some(status)) if status.success() => return Ok(()),
                    Ok(Some(_)) => {
                        let mut err = String::new();
                        if let Some(mut stderr) = child.stderr.take() {
                            let _ = stderr.read_to_string(&mut err);
                        }
                        return Err(err.trim().to_owned());
                    }
                    Ok(None) if started.elapsed() < CLOSE_TIMEOUT => {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!(
                            "no answer within {} s: is macOS asking whether this process may \
                             control {app} (Automation)?",
                            CLOSE_TIMEOUT.as_secs()
                        ));
                    }
                }
            }
        }

        fn pump(&self, for_: Duration) {
            let started = Instant::now();
            // SAFETY: reading an immutable framework constant.
            let mode = unsafe { kCFRunLoopDefaultMode };
            while started.elapsed() < for_ {
                let left = for_
                    .saturating_sub(started.elapsed())
                    .as_secs_f64()
                    .min(0.05);
                CFRunLoop::run_in_mode(mode, left, false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn options_parse_and_the_judge_defaults_to_the_agent() {
        let o = parse(&args("--tier weekly --case a/b --case c/d --judge-model m")).unwrap();
        assert_eq!(o.tier, "weekly");
        assert_eq!(o.cases, ["a/b", "c/d"]);
        assert_eq!(o.agent, Some(AgentChoice::ClaudeCode));
        assert_eq!(o.judge, Some(AgentChoice::ClaudeCode));
        assert_eq!(o.judge_model.as_deref(), Some("m"));
        let o = parse(&args("--no-agent --judge anthropic-api")).unwrap();
        assert_eq!(o.agent, None);
        assert_eq!(o.judge, Some(AgentChoice::AnthropicApi));
        assert!(parse(&args("--tier hourly")).is_err());
        assert!(parse(&args("--agent gpt")).is_err());
        assert!(parse(&args("--repeats 0")).is_err());
    }
}
