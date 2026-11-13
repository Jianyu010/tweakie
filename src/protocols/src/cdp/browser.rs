//! Launch a controlled Chromium browser with a private profile.
//!
//! The only browser this code starts is its own: a fresh `--user-data-dir`, an ephemeral debug
//! port bound to loopback, and a headless window. It never reads or reuses the user's profile,
//! history or cookies, and it never attaches to a browser Tweakie did not start unless a caller
//! explicitly names that browser's debug port on [`CdpEndpoint`].

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::Cancel;

use super::endpoint::{CdpEndpoint, CdpPage};
use super::error::CdpError;

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(50);

/// The Chromium-family browser found or named for a controlled session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromiumFamily {
    Chrome,
    Edge,
    Brave,
    Vivaldi,
    Other,
}

/// How to start the controlled browser.
#[derive(Debug, Clone)]
pub struct BrowserOptions {
    /// An explicit Chromium executable. `None` discovers Chrome, then Edge, Brave and Vivaldi in
    /// their standard install locations. A path is never guessed from a URL or the user's tabs.
    pub executable: Option<PathBuf>,
    /// Headless by default: a controlled read must not add a visible window to the user's screen.
    pub headless: bool,
}

impl Default for BrowserOptions {
    fn default() -> Self {
        Self {
            executable: None,
            headless: true,
        }
    }
}

impl BrowserOptions {
    pub fn with_executable(mut self, executable: impl Into<PathBuf>) -> Self {
        self.executable = Some(executable.into());
        self
    }

    pub fn with_headless(mut self, headless: bool) -> Self {
        self.headless = headless;
        self
    }
}

/// A browser process Tweakie owns. Dropping it closes that process and its private profile.
pub struct ControlledBrowser {
    child: Child,
    profile: PathBuf,
    endpoint: CdpEndpoint,
    family: ChromiumFamily,
}

impl ControlledBrowser {
    /// Start a browser this process owns. On a platform without the channel this returns
    /// [`CdpError::Unsupported`]; a missing or unlaunchable browser is a `Failed` note.
    pub fn launch(options: BrowserOptions, cancel: &Cancel) -> Result<Self, CdpError> {
        if !cfg!(any(windows, target_os = "macos")) {
            return Err(CdpError::Unsupported);
        }
        let (family, executable) = match options.executable {
            Some(path) => (family_of(&path), path),
            None => discover_chromium().ok_or_else(|| {
                CdpError::failed("no Chrome, Edge, Brave or Vivaldi installation was found")
            })?,
        };
        if !executable.is_file() {
            return Err(CdpError::failed(
                "the selected Chromium executable does not exist",
            ));
        }
        let profile = profile_dir();
        fs::create_dir(&profile).map_err(|error| {
            CdpError::failed(format!(
                "cannot create the private browser profile: {error}"
            ))
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&profile, fs::Permissions::from_mode(0o700));
        }

        let mut command = Command::new(&executable);
        command
            .args(launch_args(&profile, options.headless))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                remove_profile(&profile);
                return Err(CdpError::failed(format!(
                    "cannot start the controlled browser: {error}"
                )));
            }
        };
        let port = match wait_for_debug_port(&mut child, &profile, cancel) {
            Ok(port) => port,
            Err(error) => {
                terminate(&mut child);
                remove_profile(&profile);
                return Err(error);
            }
        };
        let endpoint = match CdpEndpoint::loopback(port) {
            Ok(endpoint) => endpoint,
            Err(error) => {
                terminate(&mut child);
                remove_profile(&profile);
                return Err(error);
            }
        };
        Ok(Self {
            child,
            profile,
            endpoint,
            family,
        })
    }

    pub fn endpoint(&self) -> CdpEndpoint {
        self.endpoint
    }

    pub fn family(&self) -> ChromiumFamily {
        self.family
    }

    /// The private profile this session owns. It is removed on drop, never merged with the user's.
    pub fn profile_dir(&self) -> &Path {
        &self.profile
    }

    /// Open a new controlled tab and navigate it to `url`.
    pub fn open(&self, url: &str, cancel: &Cancel) -> Result<CdpPage, CdpError> {
        let target = self.endpoint.new_target(cancel)?;
        let mut connection = match self.endpoint.connect(&target, cancel) {
            Ok(connection) => connection,
            Err(error) => {
                let _ = self.endpoint.close_target(&target.id, cancel);
                return Err(error);
            }
        };
        if let Err(error) = connection.navigate(url, cancel) {
            let _ = self.endpoint.close_target(&target.id, cancel);
            return Err(error);
        }
        Ok(CdpPage::new(connection, self.endpoint, target))
    }
}

impl Drop for ControlledBrowser {
    fn drop(&mut self) {
        terminate(&mut self.child);
        remove_profile(&self.profile);
    }
}

fn wait_for_debug_port(
    child: &mut Child,
    profile: &Path,
    cancel: &Cancel,
) -> Result<u16, CdpError> {
    let deadline = Instant::now() + LAUNCH_TIMEOUT;
    loop {
        if cancel.is_cancelled() {
            return Err(CdpError::Cancelled);
        }
        if Instant::now() >= deadline {
            return Err(CdpError::Timeout);
        }
        if let Some(status) = child.try_wait().map_err(|error| {
            CdpError::failed(format!("cannot check the browser process: {error}"))
        })? {
            return Err(CdpError::failed(format!(
                "the controlled browser exited during launch ({status})"
            )));
        }
        if let Ok(text) = fs::read_to_string(profile.join("DevToolsActivePort"))
            && let Some(port) = text
                .lines()
                .next()
                .and_then(|line| line.trim().parse::<u16>().ok())
                .filter(|port| *port > 0)
        {
            return Ok(port);
        }
        sleep(POLL);
    }
}

fn terminate(child: &mut Child) {
    if !matches!(child.try_wait(), Ok(Some(_))) {
        let _ = child.kill();
    }
    let _ = child.wait();
}

fn remove_profile(profile: &Path) {
    for _ in 0..5 {
        if fs::remove_dir_all(profile).is_ok() || !profile.exists() {
            return;
        }
        sleep(Duration::from_millis(100));
    }
}

fn profile_dir() -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "tweakie-cdp-{}-{nanos}-{counter}",
        std::process::id()
    ))
}

fn launch_args(profile: &Path, headless: bool) -> Vec<OsString> {
    let mut profile_arg = OsString::from("--user-data-dir=");
    profile_arg.push(profile.as_os_str());
    let mut args: Vec<OsString> = vec![
        profile_arg,
        "--remote-debugging-port=0".into(),
        "--remote-debugging-address=127.0.0.1".into(),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-background-networking".into(),
        "--disable-component-update".into(),
        "--disable-default-apps".into(),
        "--disable-sync".into(),
        "--disable-features=Translate,MediaRouter,OptimizationHints".into(),
        "--metrics-recording-only".into(),
        "--mute-audio".into(),
        "--window-size=1280,800".into(),
    ];
    if headless {
        args.push("--headless=new".into());
        args.push("--disable-gpu".into());
    }
    // A fresh profile must not consult or write the login keychain for cookie encryption.
    #[cfg(target_os = "macos")]
    args.push("--use-mock-keychain".into());
    args.push("about:blank".into());
    args
}

fn discover_chromium() -> Option<(ChromiumFamily, PathBuf)> {
    candidates().into_iter().find(|(_, path)| path.is_file())
}

#[cfg(windows)]
fn candidates() -> Vec<(ChromiumFamily, PathBuf)> {
    let bases: Vec<PathBuf> = ["LOCALAPPDATA", "ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .collect();
    let installs = [
        (
            "Google/Chrome/Application/chrome.exe",
            ChromiumFamily::Chrome,
        ),
        (
            "Microsoft/Edge/Application/msedge.exe",
            ChromiumFamily::Edge,
        ),
        (
            "BraveSoftware/Brave-Browser/Application/brave.exe",
            ChromiumFamily::Brave,
        ),
        ("Vivaldi/Application/vivaldi.exe", ChromiumFamily::Vivaldi),
    ];
    ordered_candidates(&installs, &bases)
}

/// Order by browser family first, then by install base. Otherwise a per-user `expected` browser
/// would hide a machine-wide `tested` Chrome and contradict the documented discovery order.
#[cfg(any(windows, target_os = "macos"))]
fn ordered_candidates(
    installs: &[(&str, ChromiumFamily)],
    bases: &[PathBuf],
) -> Vec<(ChromiumFamily, PathBuf)> {
    installs
        .iter()
        .flat_map(|&(relative, family)| bases.iter().map(move |base| (family, base.join(relative))))
        .collect()
}

#[cfg(target_os = "macos")]
fn candidates() -> Vec<(ChromiumFamily, PathBuf)> {
    let mut applications = vec![PathBuf::from("/Applications")];
    if let Some(home) = std::env::var_os("HOME") {
        applications.push(PathBuf::from(home).join("Applications"));
    }
    let installs = [
        (
            "Google Chrome.app/Contents/MacOS/Google Chrome",
            ChromiumFamily::Chrome,
        ),
        (
            "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            ChromiumFamily::Edge,
        ),
        (
            "Brave Browser.app/Contents/MacOS/Brave Browser",
            ChromiumFamily::Brave,
        ),
        (
            "Vivaldi.app/Contents/MacOS/Vivaldi",
            ChromiumFamily::Vivaldi,
        ),
    ];
    ordered_candidates(&installs, &applications)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn candidates() -> Vec<(ChromiumFamily, PathBuf)> {
    Vec::new()
}

fn family_of(path: &Path) -> ChromiumFamily {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if name.contains("chrome") {
        ChromiumFamily::Chrome
    } else if name.contains("msedge") || name.contains("microsoft edge") {
        ChromiumFamily::Edge
    } else if name.contains("brave") {
        ChromiumFamily::Brave
    } else if name.contains("vivaldi") {
        ChromiumFamily::Vivaldi
    } else {
        ChromiumFamily::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_arguments_use_a_private_profile_and_a_loopback_port() {
        let args = launch_args(Path::new("C:\\Temp\\tweakie-cdp-1"), true);
        let args: Vec<&str> = args.iter().map(|arg| arg.to_str().unwrap()).collect();
        assert!(args.contains(&"--user-data-dir=C:\\Temp\\tweakie-cdp-1"));
        assert!(args.contains(&"--remote-debugging-port=0"));
        assert!(args.contains(&"--remote-debugging-address=127.0.0.1"));
        assert!(args.contains(&"--headless=new"));
        assert!(!args.iter().any(|arg| arg.contains("--no-sandbox")));
        assert!(!args.iter().any(|arg| arg.contains("--profile-directory")));
        assert!(!args.iter().any(|arg| arg.contains("--disable-extensions")));
    }

    #[test]
    fn profile_directories_are_fresh() {
        let first = profile_dir();
        let second = profile_dir();
        assert_ne!(first, second);
        assert!(!first.exists());
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn browser_family_order_wins_over_install_base_order() {
        let installs = [
            ("Chrome/chrome.exe", ChromiumFamily::Chrome),
            ("Edge/msedge.exe", ChromiumFamily::Edge),
        ];
        let bases = [PathBuf::from("user"), PathBuf::from("machine")];
        let ordered = ordered_candidates(&installs, &bases);
        assert_eq!(ordered[0].0, ChromiumFamily::Chrome);
        assert_eq!(ordered[1].0, ChromiumFamily::Chrome);
        assert_eq!(ordered[2].0, ChromiumFamily::Edge);
    }

    #[test]
    fn family_comes_from_the_executable_name() {
        assert_eq!(
            family_of(Path::new("C:\\Chrome\\chrome.exe")),
            ChromiumFamily::Chrome
        );
        assert_eq!(
            family_of(Path::new(
                "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"
            )),
            ChromiumFamily::Edge
        );
        assert_eq!(family_of(Path::new("/opt/chromium")), ChromiumFamily::Other);
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    #[test]
    fn linux_refuses_the_channel() {
        match ControlledBrowser::launch(BrowserOptions::default(), &Cancel::default()) {
            Ok(_) => panic!("Linux has no controlled browser channel"),
            Err(error) => assert_eq!(error, CdpError::Unsupported),
        }
    }
}
