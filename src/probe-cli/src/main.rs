//! `cargo run -p probe-cli [-- --screenshot out.jpg] [--ui-tree] [--ui-tree-evidence]
//! [--attention <seconds>] [--allow <app-id>]... [--stop-recorder]`
//! `cargo run -p probe-cli -- daemon [--port <port>]`
//!
//! Captures context through this platform's driver and prints what the model would see,
//! plus the capture notes. `--ui-tree` also prints the focused window's UI tree;
//! `--ui-tree-evidence` prints the tree the way the context compiler would hand it over, as one
//! untrusted text evidence item. With `--attention`, it first runs the Recorder for that many
//! seconds (switch windows and click around meanwhile) and adds its recent activity, as an ask
//! would, and keeps it running while the packet is captured. Only repeated `--allow` stable ids
//! may appear in the Recorder or packet; every other app is left out, with or without
//! `--attention`, as the Settings switches do.
//! `--stop-recorder` stops the Recorder
//! before the packet instead, for a run whose own captures must not overlap the packet's. The
//! Each main-thread step is announced on stderr before it runs -- starting and waiting on the
//! Recorder, the clip's snapshot and printing, the context-capture steps, attaching the clip, the
//! Recorder stop, the packet print and the UI tree reads -- so a native crash names the step it
//! died in (#149). The Recorder's own thread is not instrumented, so a crash there can show the
//! main thread's current marker. The quickest way to check a driver while writing it.

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use common::Cancel;
use contracts::{
    AttentionEvent, AttentionEventKind, Capabilities, CaptureKind, EvidenceContent, EvidenceHandle,
    Frame, FrameTier, GetCapabilitiesRequest, Issue, IssueKind, MediaKind, MediaLocation, MediaRef,
    ObservationEvent, ObservationId, ObserveRequest, ObserveResponse, PROTOCOL_VERSION, TtlPolicy,
};
use driver::{OsDriver, UiNode, UiTreeRequest};
use probe::api::{
    HighCost, MAX_SCREENSHOT_AGE_MINS, MAX_VIDEO_DURATION_SECS, MediaPort, ProbeDaemon,
    ProbeService, capture_readers_from, extract_context,
};
use protocols::api::ReaderRegistry;
use recorder::api::Recorder;
use rules::DebounceRules;

fn current_driver() -> Arc<dyn OsDriver> {
    #[cfg(target_os = "macos")]
    return Arc::new(driver_macos::MacDriver::new());
    #[cfg(windows)]
    return Arc::new(driver_windows::WindowsDriver::new());
    #[allow(unreachable_code)]
    Arc::new(driver::UnsupportedDriver)
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1).peekable();
    if args.peek().is_some_and(|arg| arg == "daemon") {
        args.next();
        return daemon(args.collect());
    }
    let mut screenshot_path = None;
    let mut show_tree = false;
    let mut show_evidence = false;
    let mut attention: Option<u64> = None;
    let mut allowed: Vec<String> = Vec::new();
    let mut stop_recorder = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--screenshot" => match args.next() {
                Some(path) => screenshot_path = Some(path),
                None => return usage(),
            },
            "--ui-tree" => show_tree = true,
            "--ui-tree-evidence" => show_evidence = true,
            "--attention" => match args.next().and_then(|s| s.parse().ok()) {
                Some(secs) => attention = Some(secs),
                None => return usage(),
            },
            "--allow" => match args.next() {
                Some(app) => allowed.push(app),
                None => return usage(),
            },
            "--stop-recorder" => stop_recorder = true,
            _ => return usage(),
        }
    }
    if stop_recorder && attention.is_none() {
        eprintln!("--stop-recorder applies to --attention: there is no Recorder without it");
        return usage();
    }

    let driver = current_driver();
    // The packet's capture also honours the list, even without `--attention` (#164).
    driver.set_allowed_apps(allowed.clone());
    println!("driver: {}", driver.platform().name());
    for p in driver.permissions() {
        println!("permission: {:?} = {:?}", p.permission, p.state);
    }
    match driver.system_proxy() {
        Ok(proxy) => println!(
            "system proxy: https {:?}, http {:?}",
            proxy.https, proxy.http
        ),
        Err(error) => println!("note: {error}"),
    }

    // Kept alive past the packet capture by default, as an ask does: the Recorder's own captures
    // then run beside the packet's, which is the condition #149 happened in.
    let mut recorder: Option<Recorder> = None;
    let clip = attention.map(|secs| {
        let recording = Recorder::new(driver.clone());
        // The Recorder calls the driver from its own thread from here on; these markers are the
        // main thread's, so a crash on that thread may show the marker the main thread is at.
        eprintln!("probe: starting the Recorder");
        recording.set_allowed_apps(allowed);
        recording.start();
        eprintln!("probe: recording for {secs} s (the Recorder is running)");
        println!("recording recent activity for {secs} s…");
        wait(Duration::from_secs(secs));
        // The clip's own snapshot and printing are announced too: the one #149 crash so far
        // stopped at the `clip:` line, before any later step marker.
        eprintln!("probe: taking the clip's snapshot");
        let clip = recording.snapshot(Duration::from_secs(600));
        let bytes: usize = clip.frames.iter().map(|f| f.jpeg.len()).sum();
        let sparse = clip
            .frames
            .iter()
            .filter(|f| f.tier == FrameTier::Sparse)
            .count();
        let crops = clip
            .frames
            .iter()
            .filter(|f| f.cursor_crop.is_some())
            .count();
        let crop_bytes: usize = clip
            .frames
            .iter()
            .filter_map(|f| f.cursor_crop.as_ref())
            .map(|crop| crop.jpeg.len())
            .sum();
        eprintln!("probe: printing the clip");
        println!(
            "clip: {} frames ({} dense, {sparse} sparse; {} KB), {} events",
            clip.frames.len(),
            clip.frames.len() - sparse,
            bytes / 1024,
            clip.events.len()
        );
        println!(
            "crops: {crops} of {} frames ({} KB), on the display under the cursor",
            clip.frames.len(),
            crop_bytes / 1024
        );
        // Printed before the packet, so a manual check still sees what the Recorder had if the
        // capture after it fails.
        let now = SystemTime::now();
        for frame in &clip.frames {
            println!("frame: {}", describe_frame(frame, now));
        }
        for event in &clip.events {
            println!("event: {}", describe_event(event, now));
        }
        // An ask captures its packet while the Recorder keeps running, so that is the default
        // here too: the Recorder outlives this closure and is stopped after the packet below. A
        // run that must not have both ask for the earlier stop.
        if stop_recorder {
            eprintln!("probe: stopping the Recorder (--stop-recorder)");
            recording.stop();
        } else {
            // Stopped below, after the packet's capture.
            recorder = Some(recording);
        }
        clip
    });

    // Each step is printed before it runs: a native crash cannot become a capture note, so the
    // last line names the driver call that died (#149).
    eprintln!("probe: capturing the context packet");
    let mut packet = protocols::api::capture_context_traced(driver.as_ref(), &mut |step| {
        eprintln!("capture: {step}");
    });
    if let Some(clip) = &clip {
        eprintln!("probe: attaching the clip to the packet");
        ambient_rt::api::attach_attention(&mut packet, clip);
    }
    // The packet's captures are done. Printed before the stop, so a crash after a lock screen
    // says whether it died in the stop or in a capture step (#149).
    if let Some(recorder) = &recorder {
        eprintln!("probe: stopping the Recorder");
        recorder.stop();
    }
    eprintln!("probe: printing the packet");
    println!("---\n{}\n---", packet.describe());
    println!("chip: {}", packet.chip_summary());
    for issue in &packet.capture_issues {
        println!("note: {issue}");
    }

    if show_tree {
        eprintln!("probe: reading the UI tree");
        match driver.ui_tree(&UiTreeRequest::default()) {
            Ok(tree) => {
                let count = print_tree(&tree, 0);
                println!("ui_tree: {count} nodes");
            }
            Err(error) => println!("note: {error}"),
        }
    }

    if show_evidence {
        let handle = EvidenceHandle("probe-ui-tree".into());
        eprintln!("probe: building the UI tree evidence");
        match protocols::api::ui_tree_evidence(driver.as_ref(), &UiTreeRequest::default(), handle) {
            Ok(evidence) => {
                println!("--- ui tree evidence ---");
                println!("tool: {}", evidence.provenance.tool);
                if let Some(source) = &evidence.provenance.source {
                    println!("source: {source}");
                }
                println!("tier: {:?}", evidence.tier);
                println!("trust: {:?}", evidence.trust);
                println!("method: {:?}", evidence.provenance.method);
                println!("confidence: {:?}", evidence.provenance.confidence);
                if let Some(time) = evidence.cost.time {
                    println!("cost: {} ms", time.as_millis());
                }
                if let EvidenceContent::Text(text) = evidence.content {
                    println!("chars: {}", text.chars().count());
                    print!("{text}");
                }
                println!("---");
            }
            Err(issue) => println!("note: {issue}"),
        }
    }

    if let (Some(path), Some(jpeg)) = (screenshot_path, &packet.screenshot_jpeg) {
        if let Err(e) = std::fs::write(&path, jpeg) {
            eprintln!("could not write {path}: {e}");
            return ExitCode::FAILURE;
        }
        println!("screenshot written to {path}");
    }
    ExitCode::SUCCESS
}

/// The Probe sub-system's standalone process (#194): serves the `ProbeMessage` protocol over
/// loopback TCP with the Recorder running, isolated from the app so a capture crash cannot take
/// the tray down. Binds 127.0.0.1 with the requested port (0 = OS-chosen), prints the chosen
/// port, and serves until SIGTERM/SIGINT (the default disposition ends the process). The
/// The daemon's capture policy: the loopback port and the capture allowlist. The list is
/// default-deny like the Recorder's: an empty list records no app's pixels, so the daemon can
/// only be pointed at apps a user or operator explicitly allowed (#177).
struct DaemonConfig {
    port: u16,
    allowed: Vec<String>,
}

/// Parse the `daemon` subcommand's flags and env overrides; testable without a process env.
fn parse_daemon_config(
    mut args: impl Iterator<Item = String>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<DaemonConfig, String> {
    let mut config = DaemonConfig {
        port: match env("TWEAKIE_PROBE_PORT") {
            Some(value) => value
                .parse()
                .map_err(|_| format!("TWEAKIE_PROBE_PORT={value:?} is not a port number"))?,
            None => 0,
        },
        allowed: Vec::new(),
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--port" => {
                let value = args.next().ok_or("--port needs a value")?;
                config.port = value
                    .parse()
                    .map_err(|_| format!("--port {value:?} is not a port number"))?;
            }
            "--allow" => {
                let app = args.next().ok_or("--allow needs a stable id")?;
                if !config.allowed.contains(&app) {
                    config.allowed.push(app);
                }
            }
            other => return Err(format!("unknown daemon argument {other:?}")),
        }
    }
    if let Some(list) = env("TWEAKIE_PROBE_ALLOW") {
        for app in list.split(',').map(str::trim).filter(|app| !app.is_empty()) {
            if !config.allowed.contains(&app.to_string()) {
                config.allowed.push(app.to_string());
            }
        }
    }
    Ok(config)
}

/// `TWEAKIE_PROBE_PORT` picks the port when the flag is absent; `TWEAKIE_PROBE_ALLOW`
/// (comma-separated stable ids) and repeated `--allow <stable-id>` build the capture allowlist.
fn daemon(args: Vec<String>) -> ExitCode {
    let config = match parse_daemon_config(args.into_iter(), |key| std::env::var(key).ok()) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("probe: {error}");
            return usage();
        }
    };

    let driver = current_driver();
    // Default-deny, exactly as the packet path does (#164, #177): the allowlist is applied to
    // the shared driver policy and the Recorder before anything starts capturing.
    driver.set_allowed_apps(config.allowed.clone());
    eprintln!(
        "probe: starting the Recorder for the daemon ({} allowed app(s))",
        config.allowed.len()
    );
    let recorder = Recorder::new(driver.clone());
    recorder.set_allowed_apps(config.allowed.clone());
    recorder.start();
    let service = DaemonService {
        recorder,
        media: MemoryMedia::default(),
        driver,
        // Reader adapters register in the child issues (#229–#236); until one is installed this
        // registry is empty and the capture path never reads the driver for a second snapshot.
        readers: ReaderRegistry::default(),
    };
    let listener = match std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, config.port)) {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("probe: could not bind 127.0.0.1:{}: {error}", config.port);
            return ExitCode::FAILURE;
        }
    };
    let bound = listener
        .local_addr()
        .expect("a bound listener has an address");
    println!("probe daemon listening on {bound}");
    eprintln!("probe: serving the Probe protocol until SIGTERM");
    Arc::new(ProbeDaemon::new(service, DebounceRules::default())).run(listener);
}

/// The daemon's capture implementation: a Recorder snapshot packaged by the Probe's context
/// extractor, with media stored through the port's stub store.
struct DaemonService {
    recorder: Recorder,
    media: MemoryMedia,
    /// The same default-deny driver the Recorder uses; readers may read the focused app but never
    /// take a second screenshot.
    driver: Arc<dyn OsDriver>,
    readers: ReaderRegistry,
}

impl ProbeService for DaemonService {
    fn capabilities(&self, request: &GetCapabilitiesRequest) -> Capabilities {
        Capabilities {
            request_id: request.request_id.clone(),
            protocol_version: PROTOCOL_VERSION,
            captures: vec![
                CaptureKind::Screenshot,
                CaptureKind::Selection,
                CaptureKind::BrowserUrl,
            ],
            max_video_duration_secs: MAX_VIDEO_DURATION_SECS,
            max_screenshot_age_mins: MAX_SCREENSHOT_AGE_MINS,
            issues: vec![],
        }
    }

    fn capture(
        &self,
        request: &ObserveRequest,
        observation_id: &ObservationId,
        cancel: &Cancel,
        high_cost: HighCost,
    ) -> ObserveResponse {
        let started = Instant::now();
        if cancel.is_cancelled() {
            return cancelled_response(request, observation_id);
        }
        let clip = self.recorder.snapshot(Duration::from_secs(600));
        if cancel.is_cancelled() {
            return cancelled_response(request, observation_id);
        }
        let extracted = extract_context(
            request,
            &clip,
            &self.media,
            high_cost.clone(),
            SystemTime::now(),
        );
        let readers = capture_readers_from(
            &self.readers,
            self.driver.as_ref(),
            request,
            cancel,
            started,
            high_cost,
        );
        if cancel.is_cancelled() {
            return cancelled_response(request, observation_id);
        }
        let mut issues = clip.issues.clone();
        issues.extend(extracted.issues);
        issues.extend(readers.issues);
        let mut bundle = extracted.bundle;
        bundle.evidence.extend(readers.evidence);
        ObserveResponse {
            request_id: request.request_id.clone(),
            session_id: request.session_id.clone(),
            observation: ObservationEvent {
                cursor: 0,
                observation_id: observation_id.clone(),
                session_id: request.session_id.clone(),
                trigger: request.trigger,
                occurred_at: request.occurred_at,
                deadline: request.deadline,
                bundle,
                media: extracted.media,
                issues,
            },
            issues: vec![],
        }
    }
}

fn cancelled_response(request: &ObserveRequest, observation_id: &ObservationId) -> ObserveResponse {
    ObserveResponse {
        request_id: request.request_id.clone(),
        session_id: request.session_id.clone(),
        observation: ObservationEvent {
            cursor: 0,
            observation_id: observation_id.clone(),
            session_id: request.session_id.clone(),
            trigger: request.trigger,
            occurred_at: request.occurred_at,
            deadline: request.deadline,
            bundle: Default::default(),
            media: vec![],
            issues: vec![Issue::new(IssueKind::Cancelled, "cancelled by the caller")],
        },
        issues: vec![],
    }
}

/// The daemon's memory-resident media store until the runtime injects the media manager behind
/// [`MediaPort`] (#193): bytes stay in RAM with a TTL, expired and over-budget items are
/// evicted on every put, nothing is ever written to disk (Invariant 4), and the process dying
/// takes the pixels with it. A read/lease path arrives with the media manager; this store only
/// honours the port's write contract.
const MEDIA_CAP_BYTES: u64 = 256 * 1024 * 1024;

struct MemoryMedia {
    next_id: AtomicU64,
    items: std::sync::Mutex<std::collections::HashMap<String, StoredMedia>>,
    cap_bytes: u64,
}

impl Default for MemoryMedia {
    fn default() -> Self {
        Self {
            next_id: AtomicU64::new(0),
            items: std::sync::Mutex::new(std::collections::HashMap::new()),
            cap_bytes: MEDIA_CAP_BYTES,
        }
    }
}

struct StoredMedia {
    bytes: Vec<u8>,
    created_at: SystemTime,
    expires_at: SystemTime,
}

impl MemoryMedia {
    /// One lock scope for the whole put: sweep expired items, evict the oldest until the
    /// newcomer fits the cap, then insert. An item bigger than the cap alone is refused
    /// (`stored == false`), never stored.
    fn put(&self, id: String, bytes: &[u8], ttl: Duration, now: SystemTime) -> (Vec<Issue>, bool) {
        let mut items = self.items.lock().unwrap();
        items.retain(|_, item| item.expires_at > now);
        if bytes.len() as u64 > self.cap_bytes {
            return (
                vec![Issue::new(
                    IssueKind::OverBudget,
                    format!(
                        "refusing {} bytes: larger than the ephemeral cap of {} bytes",
                        bytes.len(),
                        self.cap_bytes
                    ),
                )],
                false,
            );
        }
        let mut issues = Vec::new();
        let mut total: u64 = items.values().map(|item| item.bytes.len() as u64).sum();
        while total + bytes.len() as u64 > self.cap_bytes {
            let oldest = items
                .iter()
                .min_by_key(|(_, item)| item.created_at)
                .map(|(id, _)| id.clone());
            match oldest {
                Some(evicted) => {
                    let item = items.remove(&evicted).expect("the id came from the map");
                    total -= item.bytes.len() as u64;
                    issues.push(Issue::new(
                        IssueKind::OverBudget,
                        format!("evicted media {evicted} to stay within the ephemeral byte cap"),
                    ));
                }
                None => break,
            }
        }
        items.insert(
            id,
            StoredMedia {
                bytes: bytes.to_vec(),
                created_at: now,
                expires_at: now + ttl,
            },
        );
        (issues, true)
    }
}

impl MediaPort for MemoryMedia {
    fn put_ephemeral(
        &self,
        kind: MediaKind,
        bytes: &[u8],
        ttl: Duration,
    ) -> (MediaRef, Vec<Issue>) {
        let id = format!("mem-{}", self.next_id.fetch_add(1, Ordering::SeqCst));
        let now = SystemTime::now();
        let (issues, stored) = self.put(id.clone(), bytes, ttl, now);
        let media_ref = if stored {
            MediaRef {
                id,
                kind,
                location: MediaLocation::Memory,
                ttl: Some(TtlPolicy {
                    created_at: now,
                    duration: ttl,
                }),
                size_bytes: bytes.len() as u64,
                created_at: now,
                issues: vec![],
            }
        } else {
            // A refused put returns a ref with an empty id, per the MediaPort contract.
            MediaRef {
                id: String::new(),
                kind,
                location: MediaLocation::Memory,
                ttl: None,
                size_bytes: 0,
                created_at: now,
                issues: vec![],
            }
        };
        (media_ref, issues)
    }
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: probe-cli [--screenshot <out.jpg>] [--ui-tree] [--ui-tree-evidence] \
         [--attention <seconds>] [--allow <app-id>]... [--stop-recorder]\n\
         \x20      probe-cli daemon [--port <port>] [--allow <stable-id>]..."
    );
    ExitCode::from(2)
}

/// One frame of the clip, with how long before `now` it was taken.
fn describe_frame(frame: &Frame, now: SystemTime) -> String {
    let ago = now
        .duration_since(frame.at)
        .unwrap_or_default()
        .as_secs_f64();
    format!(
        "{ago:.1} s ago: display {}, {:?}, {} KB{}",
        frame.display,
        frame.tier,
        frame.jpeg.len() / 1024,
        if frame.cursor_crop.is_some() {
            ", crop"
        } else {
            ""
        }
    )
}

/// One event of the clip, with how long before `now` it happened.
fn describe_event(event: &AttentionEvent, now: SystemTime) -> String {
    let ago = now
        .duration_since(event.at)
        .unwrap_or_default()
        .as_secs_f64();
    let what = match &event.kind {
        AttentionEventKind::FocusChanged {
            app, window_title, ..
        } => format!(
            "switched to {:?}{}",
            app.as_deref().unwrap_or("an unknown app"),
            window_title
                .as_deref()
                .map(|title| format!(" — {title:?}"))
                .unwrap_or_default()
        ),
        // Names and URLs come from other programs: Debug quotes and escapes them, so one event
        // stays one line and cannot fake a `frame:` or `event:` line.
        AttentionEventKind::Click { x, y, element, .. } => format!(
            "click at ({x:.2}, {y:.2}){}",
            element
                .as_deref()
                .map(|element| format!(" on {element:?}"))
                .unwrap_or_default()
        ),
        AttentionEventKind::Scroll { .. } => "scroll".into(),
        AttentionEventKind::SelectionChanged => "selection changed".into(),
        AttentionEventKind::UrlChanged { url } => format!("url changed to {url:?}"),
    };
    format!("{ago:.1} s ago: {what}")
}

/// Print one node per line, indented by depth; returns the number of nodes printed.
fn print_tree(node: &UiNode, depth: usize) -> usize {
    let indent = "  ".repeat(depth);
    let name = node.name.as_deref().unwrap_or_default();
    let value = node
        .value
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(|value| format!(" value={value:?}"))
        .unwrap_or_default();
    let bounds = node
        .bounds
        .map(|bounds| {
            format!(
                " [{:.2},{:.2} {:.2}x{:.2}]",
                bounds.x, bounds.y, bounds.width, bounds.height
            )
        })
        .unwrap_or_default();
    let focused = if node.focused { " focused" } else { "" };
    println!(
        "{indent}{:?}/{} {name:?}{bounds}{value}{focused}",
        node.role, node.platform_role
    );
    1 + node
        .children
        .iter()
        .map(|child| print_tree(child, depth + 1))
        .sum::<usize>()
}

/// Waits `for_`. On macOS the main run loop turns meanwhile: without it NSWorkspace never
/// notices an app switch, and the Recorder would see none.
#[cfg(target_os = "macos")]
fn wait(for_: Duration) {
    use objc2_core_foundation::{CFRunLoop, kCFRunLoopDefaultMode};
    let started = std::time::Instant::now();
    // SAFETY: reading an immutable framework constant.
    let mode = unsafe { kCFRunLoopDefaultMode };
    loop {
        let left = for_.saturating_sub(started.elapsed());
        if left.is_zero() {
            break;
        }
        CFRunLoop::run_in_mode(mode, left.as_secs_f64().min(0.05), false);
    }
}

#[cfg(not(target_os = "macos"))]
fn wait(for_: Duration) {
    std::thread::sleep(for_);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str], env: &[(&str, &str)]) -> Result<DaemonConfig, String> {
        parse_daemon_config(args.iter().map(|arg| arg.to_string()), |key| {
            env.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.to_string())
        })
    }

    #[test]
    fn daemon_defaults_to_an_os_chosen_port_and_an_empty_allowlist() {
        let config = parse(&[], &[]).unwrap();
        assert_eq!(config.port, 0);
        assert!(config.allowed.is_empty(), "default-deny: nothing captured");
    }

    #[test]
    fn the_flag_and_env_configure_port_and_allowlist() {
        let config = parse(
            &[
                "--port",
                "4711",
                "--allow",
                "com.example.a",
                "--allow",
                "com.example.b",
            ],
            &[("TWEAKIE_PROBE_ALLOW", "com.example.b, com.example.c ")],
        )
        .unwrap();
        assert_eq!(config.port, 4711);
        assert_eq!(
            config.allowed,
            vec![
                "com.example.a".to_string(),
                "com.example.b".to_string(),
                "com.example.c".to_string()
            ],
            "flag and env merge, duplicates dropped"
        );
    }

    #[test]
    fn the_port_flag_beats_the_env_and_bad_values_are_errors() {
        let config = parse(&["--port", "9"], &[("TWEAKIE_PROBE_PORT", "4711")]).unwrap();
        assert_eq!(config.port, 9);
        assert!(parse(&[], &[("TWEAKIE_PROBE_PORT", "nope")]).is_err());
        assert!(parse(&["--nonsense"], &[]).is_err());
        assert!(parse(&["--allow"], &[]).is_err());
    }

    #[test]
    fn expired_media_is_evicted_on_the_next_put() {
        let media = MemoryMedia {
            cap_bytes: 1_000,
            ..MemoryMedia::default()
        };
        // A zero TTL expires immediately; the next put must sweep it.
        media.put_ephemeral(MediaKind::Screenshot, &[1u8; 10], Duration::ZERO);
        assert_eq!(media.items.lock().unwrap().len(), 1);
        let (_, issues) =
            media.put_ephemeral(MediaKind::Screenshot, &[2u8; 10], Duration::from_secs(60));
        assert_eq!(
            media.items.lock().unwrap().len(),
            1,
            "the expired item is swept"
        );
        assert!(
            issues.is_empty(),
            "TTL expiry is silent, not an over-budget note"
        );
    }

    #[test]
    fn an_item_larger_than_the_cap_is_refused_not_stored() {
        let media = MemoryMedia {
            cap_bytes: 10,
            ..MemoryMedia::default()
        };
        let (media_ref, issues) =
            media.put_ephemeral(MediaKind::Screenshot, &[1u8; 11], Duration::from_secs(60));
        assert!(media_ref.id.is_empty(), "a refused put returns an empty id");
        assert!(
            issues
                .iter()
                .any(|issue| issue.kind == IssueKind::OverBudget),
            "the refusal is a note: {issues:?}"
        );
        assert!(media.items.lock().unwrap().is_empty());
    }

    #[test]
    fn the_oldest_media_is_evicted_past_the_byte_cap_with_a_note() {
        let media = MemoryMedia {
            cap_bytes: 20,
            ..MemoryMedia::default()
        };
        let (first, _) =
            media.put_ephemeral(MediaKind::Screenshot, &[1u8; 10], Duration::from_secs(60));
        let (second, _) =
            media.put_ephemeral(MediaKind::Screenshot, &[2u8; 10], Duration::from_secs(60));
        assert_eq!(media.items.lock().unwrap().len(), 2);
        let (third, issues) =
            media.put_ephemeral(MediaKind::Screenshot, &[3u8; 10], Duration::from_secs(60));
        let items = media.items.lock().unwrap();
        assert_eq!(items.len(), 2);
        assert!(!items.contains_key(&first.id), "the oldest is evicted");
        assert!(items.contains_key(&second.id));
        assert!(items.contains_key(&third.id));
        assert!(
            issues
                .iter()
                .any(|issue| issue.kind == IssueKind::OverBudget),
            "eviction is reported as a note: {issues:?}"
        );
    }
}
