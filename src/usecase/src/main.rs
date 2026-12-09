//! `cargo run -p usecase -- run --tier nightly|weekly|biweekly [options]`
//! `cargo run -p usecase -- list`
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
mod live;
mod report;
mod run;
mod tree;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::time::SystemTime;

use ambient_rt::api::system_proxy;
use driver::{DriverError, OsDriver};
use model_call::api::{AgentChoice, AgentProvider, ModelConfig, ProxySettings};

use crate::report::{CaseResult, JudgeInfo, NotRun, Run};
use crate::run::Agents;

const USAGE: &str = "usage: usecase run --tier nightly|weekly|biweekly [--case SCENARIO/CASE ...]
                       [--agent claude-code|anthropic-api|openai-compatible] [--model M]
                       [--base-url URL] [--no-agent]
                       [--judge claude-code|anthropic-api|openai-compatible] [--judge-model M]
                       [--repeats N] [--out DIR] [--tree DIR]
       usecase eval [--tree DIR] [--agent BACKEND --model M ...] [--judge BACKEND]
                       [--judge-model M] [--base-url URL] [--repeats N] [--scenario ID ...]
                       [--arms raw,compiled,empty]
                       [--compiled-mode fixture|assembler|real]
                       [--disable-tier text|ui-tree|ocr|crop|screenshot] [--two-turn] [--out DIR]
       usecase list [--tree DIR]";

struct Options {
    tier: String,
    cases: Vec<String>,
    agent: Option<AgentChoice>,
    model: Option<String>,
    /// The answering agent's endpoint, when it is not the backend's default (a local gateway).
    base_url: Option<String>,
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
            eprintln!("usecase: {e}");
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
        "run" => {
            // The same warning `eval` prints: a remote plain-HTTP gateway sends the key in
            // cleartext, and a loopback one cannot leave the host.
            if let Some(warning) = options
                .base_url
                .as_deref()
                .and_then(|url| eval::plain_http_warning("usecase run", url))
            {
                eprintln!("{warning}");
            }
            run_all(&options, &cases)
        }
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
        model: None,
        base_url: None,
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
            "--model" => o.model = Some(value()?),
            "--base-url" => {
                let url = value()?;
                if eval::carries_credentials(&url) {
                    return Err(
                        "--base-url must not carry credentials; put the key in the store or the \
                         backend's environment variable"
                            .into(),
                    );
                }
                o.base_url = Some(url);
            }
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
    return Arc::new(driver_macos::MacDriver::new());
    #[cfg(windows)]
    return Arc::new(driver_windows::WindowsDriver::new());
    #[allow(unreachable_code)]
    Arc::new(driver::UnsupportedDriver)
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
            eprintln!("usecase: no system proxy: {e}");
        }
        ProxySettings::default()
    });
    match choice.make_provider(key, &config, proxy) {
        Ok(provider) => Some(provider),
        Err(issue) => {
            eprintln!("usecase: {issue}");
            None
        }
    }
}

fn run_all(o: &Options, cases: &[tree::Case]) -> ExitCode {
    let started_at = common_time(SystemTime::now());
    let run_id = format!("{}-{}", o.tier, started_at.replace([':', '-'], ""));
    let driver = current_driver();
    // The judge speaks the same language as the answer unless a judge model is pinned, and only
    // when both are the same backend: a model id and an endpoint belong to their backend, so
    // handing the answer's to a different judge backend would fail where that backend's own
    // defaults work.
    let same_backend = o.judge == o.agent;
    let judge_model = o
        .judge_model
        .clone()
        .or_else(|| same_backend.then(|| o.model.clone()).flatten());
    let judge_base_url = same_backend.then(|| o.base_url.clone()).flatten();
    if o.base_url.is_some() && !same_backend {
        eprintln!(
            "usecase: --base-url applies to the answering agent; the {} judge keeps its own \
             endpoint",
            o.judge.map(label).unwrap_or_default()
        );
    }
    let agents = Agents {
        answer: o
            .agent
            .and_then(|c| provider(driver.as_ref(), c, o.model.clone(), o.base_url.clone())),
        judge: o
            .agent
            .and(o.judge)
            .and_then(|c| provider(driver.as_ref(), c, judge_model.clone(), judge_base_url)),
    };
    if o.agent.is_some() && agents.answer.is_none() {
        eprintln!("usecase: the agent is not configured; run with --no-agent or set it up");
        return ExitCode::from(2);
    }
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("usecase: {e}");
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
            "usecase: no such case: {} (see `usecase list`)",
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
            source: None,
            app: None,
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
        base_url: o.base_url.as_deref().map(eval::redact_base_url),
        judge: o.agent.and(o.judge).map(|j| JudgeInfo {
            agent: label(j),
            // The effective model, not just the flag: run.json names what the judge really used.
            model: judge_model,
            rubric_version: judge::RUBRIC_VERSION,
        }),
        started_at,
        finished_at: common_time(SystemTime::now()),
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
            eprintln!("usecase: could not write run.json: {e}");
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

fn common_time(t: SystemTime) -> String {
    common::rfc3339_utc(t)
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

#[cfg(windows)]
fn host() -> Box<dyn run::Host> {
    Box::new(windows_host::WindowsHost::new())
}

#[cfg(not(any(target_os = "macos", windows)))]
fn host() -> Box<dyn run::Host> {
    Box::new(NoHost)
}

/// Every case is blocked by platform before this would run.
#[cfg(not(any(target_os = "macos", windows)))]
struct NoHost;

#[cfg(not(any(target_os = "macos", windows)))]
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

/// Windows: launch the case's app on a fixture copy, bring that window forward and close only
/// that document. Chromium browsers run on a throwaway profile, so a run never touches the
/// user's windows or history. There is no event loop to turn: focus changes are read the moment
/// they happen.
#[cfg(windows)]
mod windows_host {
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HWND, LPARAM, WPARAM};
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW,
    };
    use windows::Win32::System::Threading::{
        AttachThreadInput, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        BringWindowToTop, EnumWindows, GetForegroundWindow, GetWindowTextLengthW, GetWindowTextW,
        GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, PostMessageW, SW_RESTORE,
        SW_SHOW, SetForegroundWindow, ShowWindow, WM_CLOSE,
    };
    use windows::core::{BOOL, PCWSTR, PWSTR};

    /// How long a document may take to close before its isolated process is ended.
    const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
    /// How long an ended process gets to disappear before the runner gives up on it.
    const KILL_TIMEOUT: Duration = Duration::from_secs(2);
    /// How long a launched app gets to show its window before the step's own wait takes over.
    const LAUNCH_TIMEOUT: Duration = Duration::from_secs(5);
    /// How long `open` keeps looking for the document's titled window after taking the pid's
    /// own, which can still be the app's pre-load frame ("Untitled - Notepad").
    const PID_WINDOW_GRACE: Duration = Duration::from_secs(1);
    /// How long a foreground switch gets to take effect before the step is told it failed.
    const FOREGROUND_TIMEOUT: Duration = Duration::from_secs(1);

    pub struct WindowsHost {
        launched: Mutex<Vec<Launched>>,
    }

    struct Launched {
        app: String,
        file: PathBuf,
        child: Child,
        /// The throwaway Chromium profile, removed on close.
        profile: Option<PathBuf>,
        /// Window-owning processes of the same app that existed before the launch. A window
        /// owned by one of them is the user's, even when its title names our document.
        existing: Vec<u32>,
        /// The window found for this document; the pid's own or one it was handed to.
        window: Option<HWND>,
    }

    impl WindowsHost {
        pub fn new() -> Self {
            Self {
                launched: Mutex::new(Vec::new()),
            }
        }
    }

    impl crate::run::Host for WindowsHost {
        fn open(&self, app: &str, file: &Path) -> Result<(), String> {
            let exe = resolve_exe(app)?;
            let stem = exe_stem(exe.to_string_lossy().as_ref());
            let existing = window_pids(&stem);
            let name = file.file_name().map(|n| n.to_string_lossy().to_lowercase());
            let mut command = Command::new(&exe);
            let mut profile = None;
            if is_chromium(exe.to_string_lossy().as_ref()) {
                let dir = std::env::temp_dir().join(format!(
                    "usecase-{}-{}",
                    std::process::id(),
                    PROFILE.fetch_add(1, Ordering::Relaxed)
                ));
                std::fs::create_dir_all(&dir).map_err(|e| format!("profile: {e}"))?;
                command
                    .arg("--new-window")
                    .arg("--no-first-run")
                    .arg("--no-default-browser-check")
                    .arg(format!("--user-data-dir={}", dir.display()));
                profile = Some(dir);
            }
            // A committed `.ps1` fixture is a small WinForms app; run it with the policy the
            // runner needs regardless of the machine's default, in an STA thread WinForms
            // requires. Any other document is handed to the app as before.
            let script = file
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("ps1"))
                && stem == "powershell";
            if script {
                command
                    .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Sta", "-File"])
                    .arg(file);
            } else {
                command.arg(file);
            }
            let mut child = match command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(child) => child,
                Err(e) => {
                    if let Some(dir) = &profile {
                        let _ = std::fs::remove_dir_all(dir);
                    }
                    return Err(format!("{}: {e}", exe.display()));
                }
            };
            // Windows starts the process behind the current window; macOS's `open -a` brings it
            // forward, so do the same before the step waits for the frontmost app. A process
            // that hands the document to an existing instance has no window of its own, so the
            // copy's unique title is the better find; a pid window is only the interim fallback.
            let pid = child.id();
            let started = Instant::now();
            let mut window = None;
            let mut pid_window_at: Option<Instant> = None;
            while started.elapsed() < LAUNCH_TIMEOUT {
                if let Some(found) = name.as_deref().and_then(|n| find_titled_window(&stem, n)) {
                    window = Some(found);
                    break;
                }
                if window.is_none()
                    && let Some(found) = find_window_of_pid(pid)
                {
                    // Take the pid's window as the interim handle and keep polling: the first
                    // window can be the app's pre-load frame, so give the document's titled
                    // window a grace from now before returning (`front` keeps upgrading
                    // later), while a browser open still does not wait out the whole timeout.
                    window = Some(found);
                    pid_window_at = Some(Instant::now());
                }
                if pid_window_at.is_some_and(|at| at.elapsed() >= PID_WINDOW_GRACE) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let Some(window) = window else {
                // Nothing to ask about. End the process we started and fail the step, instead
                // of letting `wait_front` match the user's own window of the same app.
                let mut problem = None;
                if child.try_wait().ok().flatten().is_none() {
                    if let Err(e) = end_process_tree(pid) {
                        problem = Some(e);
                    }
                    if !wait_for_exit(&mut child, KILL_TIMEOUT) {
                        // Best effort: the direct child is ours even when the tree walk
                        // failed, and it must not outlive the failed step untracked.
                        let _ = child.kill();
                        if !wait_for_exit(&mut child, KILL_TIMEOUT)
                            && child.try_wait().ok().flatten().is_none()
                        {
                            problem.get_or_insert_with(|| {
                                format!("{app} (pid {pid}) is still running")
                            });
                        }
                    }
                }
                if let Some(dir) = &profile
                    && let Err(e) = std::fs::remove_dir_all(dir)
                {
                    problem.get_or_insert_with(|| format!("profile cleanup: {e}"));
                }
                let shown = format!(
                    "{app} showed no window within {} s",
                    LAUNCH_TIMEOUT.as_secs()
                );
                return Err(match problem {
                    Some(e) => format!("{shown}; {e}"),
                    None => shown,
                });
            };
            bring_to_front(window);
            self.launched.lock().unwrap().push(Launched {
                app: app.to_owned(),
                file: file.to_owned(),
                child,
                profile,
                existing,
                window: Some(window),
            });
            Ok(())
        }

        fn front(&self, app: &str) -> Result<(), String> {
            let mut all = self.launched.lock().unwrap();
            if let Some(launched) = all.iter_mut().rev().find(|l| same_app(&l.app, app)) {
                let pid = launched.child.id();
                let stem = exe_stem(&exe_for(app));
                let name = launched
                    .file
                    .file_name()
                    .map(|n| n.to_string_lossy().to_lowercase());
                // A stored handle is only trusted while it is still ours: its process is the
                // launched one, or its title still names the copy. A recycled HWND is neither.
                let stored = launched.window.filter(|w| match name.as_deref() {
                    Some(name) => is_our_window(*w, pid, name),
                    None => {
                        // SAFETY: the handle is only tested for validity.
                        unsafe { IsWindow(Some(*w)).as_bool() }
                    }
                });
                let window = name
                    .as_deref()
                    .and_then(|n| find_titled_window(&stem, n))
                    .or(stored)
                    .or_else(|| find_window_of_pid(pid))
                    .ok_or_else(|| format!("the {app} window did not appear"))?;
                launched.window = Some(window);
                return front_window(window, app);
            }
            drop(all);
            // Nothing we launched: any window of the app is the best we can do.
            let window =
                find_window_of_app(&exe_for(app)).ok_or_else(|| format!("no window for {app}"))?;
            front_window(window, app)
        }

        /// The window recorded for this run's launch, while it is still ours. A recycled handle
        /// or another process's window is not the one the case opened, so it is not offered.
        fn launched_window(&self, app: &str) -> Option<driver::WindowId> {
            let all = self.launched.lock().unwrap();
            let launched = all.iter().rev().find(|l| same_app(&l.app, app))?;
            let window = launched.window?;
            let pid = launched.child.id();
            let name = launched
                .file
                .file_name()
                .map(|n| n.to_string_lossy().to_lowercase());
            let ours = match name.as_deref() {
                Some(name) => is_our_window(window, pid, name),
                // SAFETY: the handle is only tested for validity.
                None => unsafe { IsWindow(Some(window)).as_bool() },
            };
            ours.then_some(driver::WindowId(window.0 as usize as u64))
        }

        fn close(&self, app: &str, file: &Path) -> Result<(), String> {
            let launched = {
                let mut all = self.launched.lock().unwrap();
                all.iter()
                    .position(|l| same_app(&l.app, app) && l.file == file)
                    .map(|index| all.remove(index))
            };
            let Some(mut launched) = launched else {
                // Not one we launched: close only a window whose title names the document.
                return close_titled_window(&exe_for(app), file);
            };

            let pid = launched.child.id();
            post_close_to_pid(pid);
            let mut problem = None;
            if !wait_for_exit(&mut launched.child, CLOSE_TIMEOUT) {
                // The isolated instance (with its own profile) did not close itself. `taskkill`
                // aims at the bare pid, so confirm the child still holds it first: one that
                // exits right at the timeout must not get its recycled pid force-killed.
                if launched.child.try_wait().ok().flatten().is_none() {
                    if let Err(e) = end_process_tree(pid) {
                        problem = Some(e);
                    }
                    if !wait_for_exit(&mut launched.child, KILL_TIMEOUT) {
                        // Never wait without a bound: a protected process can outlive taskkill.
                        let _ = launched.child.kill();
                        if !wait_for_exit(&mut launched.child, KILL_TIMEOUT)
                            && launched.child.try_wait().ok().flatten().is_none()
                        {
                            problem.get_or_insert_with(|| {
                                format!("{app} (pid {pid}) is still running after taskkill")
                            });
                        }
                    }
                }
            }
            // A single-instance app, or a browser handing the document to an already-running
            // instance, can exit while the window lives on in another process.
            let stem = exe_stem(&exe_for(app));
            if let Some(name) = file.file_name().map(|n| n.to_string_lossy().to_lowercase())
                && let Some(window) = find_titled_window(&stem, &name)
            {
                if launched.existing.contains(&window_pid(window)) {
                    // The document went into a window that was the user's before the case: a
                    // whole-window close would take their other tabs with it, so leave it and
                    // report it instead.
                    problem.get_or_insert_with(|| {
                        format!("{app} opened the document in an existing window; left it open")
                    });
                } else {
                    post_close(window);
                    if !wait_for_window_gone(&stem, &name, CLOSE_TIMEOUT) {
                        problem.get_or_insert_with(|| {
                            format!("the {app} window showing {name} did not close")
                        });
                    }
                }
            }
            if let Some(dir) = &launched.profile
                && let Err(e) = std::fs::remove_dir_all(dir)
            {
                problem.get_or_insert_with(|| format!("profile cleanup: {e}"));
            }
            problem.map_or(Ok(()), Err)
        }

        fn pump(&self, for_: Duration) {
            std::thread::sleep(for_);
        }
    }

    static PROFILE: AtomicU32 = AtomicU32::new(0);

    /// The executable for a case's app name. Display names that Windows knows by a different
    /// file name are mapped; an executable name or a full path is used as it is.
    pub(crate) fn exe_for(app: &str) -> String {
        let app = app.trim();
        match app.to_lowercase().as_str() {
            "microsoft edge" | "edge" | "msedge" | "msedge.exe" => "msedge.exe".into(),
            "google chrome" | "chrome" | "chrome.exe" => "chrome.exe".into(),
            "notepad" | "notepad.exe" => "notepad.exe".into(),
            "wordpad" | "wordpad.exe" | "write" | "write.exe" => "write.exe".into(),
            "microsoft word" | "winword" | "winword.exe" => "winword.exe".into(),
            "microsoft excel" | "excel" | "excel.exe" => "excel.exe".into(),
            _ => app.to_owned(),
        }
    }

    /// The path `CreateProcess` can start. `Command::new` does not consult the `App Paths`
    /// registry, where browsers and Office register, so a bare `msedge.exe` would fail on a
    /// default install; the registered path is tried first, then PATH. A full path is used as it
    /// is, and a missing program is a clear error instead of a spawn error.
    pub(crate) fn resolve_exe(app: &str) -> Result<PathBuf, String> {
        let exe = exe_for(app);
        let path = PathBuf::from(&exe);
        if path.components().count() > 1 || path.is_absolute() {
            return path
                .is_file()
                .then_some(path)
                .ok_or_else(|| format!("{exe} does not exist"));
        }
        app_path(&exe).or_else(|| on_path(&exe)).ok_or_else(|| {
            format!("cannot find {exe}: give the full path in the case's `open` step")
        })
    }

    /// The registered `App Paths` entry, which is how a shell finds an installed program that is
    /// not on PATH. The current user's entry wins over the machine-wide one; a 32-bit program
    /// registers under `WOW6432Node`.
    fn app_path(exe: &str) -> Option<PathBuf> {
        let exe = exe.strip_suffix(".exe").unwrap_or(exe);
        for key in [
            format!("Software\\Microsoft\\Windows\\CurrentVersion\\App Paths\\{exe}.exe"),
            format!(
                "Software\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\App Paths\\{exe}.exe"
            ),
        ] {
            let key = wide(&key);
            for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
                if let Some(value) = registry_string(root, &key) {
                    let path = PathBuf::from(value.trim().trim_matches('"'));
                    if path.is_file() {
                        return Some(path);
                    }
                }
            }
        }
        None
    }

    fn on_path(exe: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        let names = candidate_names(exe);
        std::env::split_paths(&path)
            .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
            .find(|candidate| candidate.is_file())
    }

    /// A bare program name is tried with `.exe` too, as the shell would; a name with an
    /// extension or a path is used as it is.
    fn candidate_names(exe: &str) -> Vec<String> {
        let mut names = vec![exe.to_owned()];
        if Path::new(exe).extension().is_none() {
            names.push(format!("{exe}.exe"));
        }
        names
    }

    fn registry_string(root: HKEY, key: &[u16]) -> Option<String> {
        let mut bytes = 0u32;
        // SAFETY: `key` is NUL-terminated and stays alive for both calls; a missing key is an
        // error code, not undefined behaviour.
        let status = unsafe {
            RegGetValueW(
                root,
                PCWSTR(key.as_ptr()),
                PCWSTR::null(),
                RRF_RT_REG_SZ,
                None,
                None,
                Some(&mut bytes),
            )
        };
        if status != ERROR_SUCCESS || bytes < 4 {
            return None;
        }
        let mut buffer = vec![0u16; (bytes as usize).div_ceil(2)];
        let mut size = bytes;
        // SAFETY: the first call reported `bytes` of room, and `buffer` has that many bytes.
        let status = unsafe {
            RegGetValueW(
                root,
                PCWSTR(key.as_ptr()),
                PCWSTR::null(),
                RRF_RT_REG_SZ,
                None,
                Some(buffer.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        // The value is NUL-terminated UTF-16.
        let len = (size as usize / 2).saturating_sub(1);
        let value = String::from_utf16_lossy(&buffer[..len]);
        (!value.trim().is_empty()).then_some(value)
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Whether two app names mean the same program: the display-name mapping first, then the
    /// executable's stem, so `Microsoft Edge`, `msedge.exe` and a full path to it all match.
    pub(crate) fn same_app(a: &str, b: &str) -> bool {
        exe_stem(&exe_for(a)) == exe_stem(&exe_for(b))
    }

    /// By file stem, so a full path (the way `resolve_exe` returns it) still gets the throwaway
    /// profile; a bare-name comparison would start the user's own browser instead.
    fn is_chromium(exe: &str) -> bool {
        matches!(exe_stem(exe).as_str(), "msedge" | "chrome")
    }

    fn exe_stem(exe: &str) -> String {
        Path::new(exe)
            .file_stem()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_else(|| exe.to_lowercase())
    }

    fn bring_to_front(window: HWND) {
        // SAFETY: `window` is a top-level window found by enumeration; the calls only change
        // which window is active, and the thread input is detached again.
        unsafe {
            // Restore only a minimized window: SW_RESTORE would also un-maximize a full-size
            // one, including a window the document was handed to — the user's own.
            if IsIconic(window).as_bool() {
                let _ = ShowWindow(window, SW_RESTORE);
            } else {
                let _ = ShowWindow(window, SW_SHOW);
            }
            let foreground = GetForegroundWindow();
            let foreground_thread = GetWindowThreadProcessId(foreground, None);
            let our_thread = GetCurrentThreadId();
            let attached = AttachThreadInput(our_thread, foreground_thread, true).as_bool();
            let _ = SetForegroundWindow(window);
            let _ = BringWindowToTop(window);
            if attached {
                let _ = AttachThreadInput(our_thread, foreground_thread, false);
            }
        }
    }

    /// Bring a window forward and confirm Windows accepted the switch: a denied
    /// `SetForegroundWindow` leaves whatever was front — possibly the user's own window of
    /// the same app — in place, and an app-name match alone would then capture the wrong
    /// screen.
    fn front_window(window: HWND, app: &str) -> Result<(), String> {
        bring_to_front(window);
        let started = Instant::now();
        while started.elapsed() < FOREGROUND_TIMEOUT {
            // SAFETY: only reads which window is active.
            if unsafe { GetForegroundWindow() } == window {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(format!("the {app} window did not take the front"))
    }

    fn find_window_of_pid(pid: u32) -> Option<HWND> {
        let mut find = Find {
            pid: Some(pid),
            stem: String::new(),
            found: HWND::default(),
        };
        // SAFETY: the callback only touches `find` during this synchronous call.
        unsafe {
            let _ = EnumWindows(Some(find_window), LPARAM(&mut find as *mut Find as isize));
        }
        (!find.found.0.is_null()).then_some(find.found)
    }

    /// The processes of `stem` that own a window right now.
    fn window_pids(stem: &str) -> Vec<u32> {
        let mut find = FindPids {
            stem: stem.to_owned(),
            pids: Vec::new(),
        };
        // SAFETY: the callback only touches `find` during this synchronous call.
        unsafe {
            let _ = EnumWindows(
                Some(collect_pids),
                LPARAM(&mut find as *mut FindPids as isize),
            );
        }
        find.pids
    }

    struct FindPids {
        stem: String,
        pids: Vec<u32>,
    }

    unsafe extern "system" fn collect_pids(window: HWND, param: LPARAM) -> BOOL {
        // SAFETY: `param` points at a `FindPids` that outlives this call.
        let find = unsafe { &mut *(param.0 as *mut FindPids) };
        // SAFETY: `window` comes from EnumWindows.
        let pid = window_pid(window);
        if exe_stem_of_pid(pid).is_some_and(|stem| stem == find.stem) && !find.pids.contains(&pid) {
            find.pids.push(pid);
        }
        BOOL(1)
    }

    fn find_window_of_app(app: &str) -> Option<HWND> {
        let mut find = Find {
            pid: None,
            stem: exe_stem(&exe_for(app)),
            found: HWND::default(),
        };
        // SAFETY: as above.
        unsafe {
            let _ = EnumWindows(Some(find_window), LPARAM(&mut find as *mut Find as isize));
        }
        (!find.found.0.is_null()).then_some(find.found)
    }

    struct Find {
        pid: Option<u32>,
        stem: String,
        found: HWND,
    }

    unsafe extern "system" fn find_window(window: HWND, param: LPARAM) -> BOOL {
        // SAFETY: `param` points at a `Find` that outlives this call.
        let find = unsafe { &mut *(param.0 as *mut Find) };
        // SAFETY: `window` comes from EnumWindows.
        if !unsafe { IsWindowVisible(window) }.as_bool() || window_title(window).is_none() {
            return BOOL(1);
        }
        // SAFETY: as above.
        let pid = window_pid(window);
        let matches = match find.pid {
            Some(wanted) => pid == wanted,
            None => exe_stem_of_pid(pid).is_some_and(|stem| stem == find.stem),
        };
        if matches {
            find.found = window;
            return BOOL(0);
        }
        BOOL(1)
    }

    fn window_pid(window: HWND) -> u32 {
        let mut pid = 0u32;
        // SAFETY: `pid` is a valid out-pointer.
        unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        pid
    }

    /// Whether `window` is still our document window: the launched process owns it, or its title
    /// still names the copy. A recycled handle is neither.
    fn is_our_window(window: HWND, pid: u32, name: &str) -> bool {
        // SAFETY: the handle is only queried.
        if !unsafe { IsWindow(Some(window)).as_bool() } {
            return false;
        }
        window_pid(window) == pid
            || window_title(window).is_some_and(|title| title_names(&title, name))
    }

    fn window_title(window: HWND) -> Option<String> {
        // SAFETY: reads the length from the window's owning process.
        let length = unsafe { GetWindowTextLengthW(window) };
        if length <= 0 {
            return None;
        }
        let mut buffer = vec![0u16; length as usize + 1];
        // SAFETY: `buffer` has room for `length + 1` units.
        let copied = unsafe { GetWindowTextW(window, &mut buffer) };
        if copied <= 0 {
            return None;
        }
        let title = String::from_utf16_lossy(&buffer[..copied as usize]);
        (!title.trim().is_empty()).then_some(title)
    }

    fn exe_stem_of_pid(pid: u32) -> Option<String> {
        // SAFETY: the handle is opened for query only and closed before returning.
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let mut buffer = [0u16; 1024];
            let mut length = buffer.len() as u32;
            let query = QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                &mut length,
            );
            let _ = CloseHandle(handle);
            query.ok()?;
            let path = String::from_utf16_lossy(&buffer[..length as usize]);
            Path::new(&path)
                .file_stem()
                .map(|s| s.to_string_lossy().to_lowercase())
        }
    }

    fn post_close_to_pid(pid: u32) {
        let mut close = CloseWindow { pid };
        // SAFETY: the callback only touches `close` during this synchronous call.
        unsafe {
            let _ = EnumWindows(
                Some(close_window),
                LPARAM(&mut close as *mut CloseWindow as isize),
            );
        }
    }

    struct CloseWindow {
        pid: u32,
    }

    unsafe extern "system" fn close_window(window: HWND, param: LPARAM) -> BOOL {
        // SAFETY: `param` points at a `CloseWindow` that outlives this call.
        let close = unsafe { &*(param.0 as *const CloseWindow) };
        // SAFETY: `window` comes from EnumWindows.
        let pid = window_pid(window);
        if pid == close.pid {
            post_close(window);
        }
        BOOL(1)
    }

    fn post_close(window: HWND) {
        // SAFETY: posting a close message changes only that window.
        let _ = unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }

    /// Close a window of `exe` whose title contains `file`'s name, and nothing else. Used when a
    /// document was opened by the system rather than by this host, or handed to another process.
    fn close_titled_window(exe: &str, file: &Path) -> Result<(), String> {
        let name = file
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .ok_or("the fixture has no file name")?;
        let window = find_titled_window(&exe_stem(exe), &name)
            .ok_or_else(|| format!("no {exe} window is showing it"))?;
        post_close(window);
        Ok(())
    }

    /// Whether a window title names `name` as its document: the whole title, or the document
    /// followed by " - " and the app (`relation.txt - Notepad`). A substring match would also
    /// accept `correlation.txt`.
    fn title_names(title: &str, name: &str) -> bool {
        let title = title.trim().trim_start_matches('*').trim().to_lowercase();
        title == name || title.starts_with(&format!("{name} - "))
    }

    fn find_titled_window(stem: &str, name: &str) -> Option<HWND> {
        let mut find = FindTitled {
            stem: stem.to_owned(),
            name: name.to_owned(),
            found: HWND::default(),
        };
        // SAFETY: the callback only touches `find` during this synchronous call.
        unsafe {
            let _ = EnumWindows(
                Some(find_titled),
                LPARAM(&mut find as *mut FindTitled as isize),
            );
        }
        (!find.found.0.is_null()).then_some(find.found)
    }

    struct FindTitled {
        stem: String,
        name: String,
        found: HWND,
    }

    unsafe extern "system" fn find_titled(window: HWND, param: LPARAM) -> BOOL {
        // SAFETY: `param` points at a `FindTitled` that outlives this call.
        let find = unsafe { &mut *(param.0 as *mut FindTitled) };
        // SAFETY: `window` comes from EnumWindows.
        let pid = window_pid(window);
        let matches = exe_stem_of_pid(pid).is_some_and(|stem| stem == find.stem)
            && window_title(window).is_some_and(|title| title_names(&title, &find.name));
        if matches {
            find.found = window;
            return BOOL(0);
        }
        BOOL(1)
    }

    /// Waits at most `timeout` for the named window to disappear.
    fn wait_for_window_gone(stem: &str, name: &str, timeout: Duration) -> bool {
        let started = Instant::now();
        loop {
            if find_titled_window(stem, name).is_none() {
                return true;
            }
            if started.elapsed() >= timeout {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Waits at most `timeout` for the child to exit; reports whether it did.
    fn wait_for_exit(child: &mut Child, timeout: Duration) -> bool {
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) if started.elapsed() < timeout => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                _ => return false,
            }
        }
    }

    /// Ends a process tree that refused to close; only ever used on a throwaway instance.
    fn end_process_tree(pid: u32) -> Result<(), String> {
        let status = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| format!("taskkill for pid {pid}: {e}"))?;
        status
            .success()
            .then_some(())
            .ok_or_else(|| format!("taskkill for pid {pid} failed"))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn display_names_map_to_executables() {
            assert_eq!(exe_for("Microsoft Edge"), "msedge.exe");
            assert_eq!(exe_for("Google Chrome"), "chrome.exe");
            assert_eq!(exe_for("Notepad"), "notepad.exe");
            assert_eq!(exe_for("notepad.exe"), "notepad.exe");
            assert_eq!(exe_for(r"C:\Tools\thing.exe"), r"C:\Tools\thing.exe");
        }

        #[test]
        fn app_names_match_across_display_name_executable_and_path() {
            assert!(same_app("notepad.exe", "Notepad"));
            assert!(same_app("Microsoft Edge", "microsoft edge"));
            assert!(same_app("Microsoft Edge", "msedge.exe"));
            assert!(same_app(
                r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
                "Microsoft Edge"
            ));
            assert!(!same_app("msedge.exe", "chrome.exe"));
        }

        #[test]
        fn a_title_must_name_the_document_not_merely_contain_it() {
            assert!(title_names(
                "relation-3-1.txt - Notepad",
                "relation-3-1.txt"
            ));
            assert!(title_names("relation-3-1.txt", "relation-3-1.txt"));
            assert!(!title_names(
                "correlation-3-1.txt - Notepad",
                "relation-3-1.txt"
            ));
            assert!(!title_names("Notepad", "relation-3-1.txt"));
        }

        #[test]
        fn only_browsers_get_a_throwaway_profile() {
            assert!(is_chromium("msedge.exe"));
            assert!(is_chromium("chrome.exe"));
            assert!(!is_chromium("notepad.exe"));
        }

        #[test]
        fn a_full_path_is_still_a_browser() {
            assert!(is_chromium(
                r"C:\Program Files\Microsoft\Edge\Application\msedge.exe"
            ));
            assert!(is_chromium(
                r"C:\Program Files\Google\Chrome\Application\chrome.exe"
            ));
            assert!(!is_chromium(r"C:\Tools\notepad.exe"));
        }

        #[test]
        fn a_bare_program_also_tries_the_exe_suffix() {
            assert_eq!(
                candidate_names("mspaint"),
                vec!["mspaint".to_owned(), "mspaint.exe".to_owned()]
            );
            assert_eq!(
                candidate_names("notepad.exe"),
                vec!["notepad.exe".to_owned()]
            );
        }

        #[test]
        fn a_full_path_is_used_as_given_and_a_missing_program_is_an_error() {
            let notepad = r"C:\Windows\System32\notepad.exe";
            assert_eq!(resolve_exe(notepad).unwrap(), PathBuf::from(notepad));
            assert!(resolve_exe(r"C:\nowhere\tweakie-missing.exe").is_err());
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
