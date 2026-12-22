//! `cargo run -p probe-cli [-- --screenshot out.jpg] [--ui-tree] [--ui-tree-evidence]
//! [--attention <seconds>] [--allow <app-id>]... [--stop-recorder]`
//! `cargo run -p probe-cli -- daemon [--port <port>] [--allow <stable-id>]... [--remember-text]`
//! `cargo run -p probe-cli -- word-gate [--replacement <text>] [--runs <1-15>] [--accept]`
//! `cargo run -p probe-cli -- excel-gate [--replacement <text>] [--runs <1-15>] [--accept]`
//! `cargo run -p probe-cli -- workspace-gate [--app word|excel] [--runs <1-50>]`
//! `cargo run -p probe-cli -- content-gate [--app word|excel|wps] [--runs <1-50>]`
//! `cargo run -p probe-cli -- web-gate [--app chrome|edge|auto] [--runs <1-50>] [--wait <0-120>]`
//! `cargo run -p probe-cli -- desktop-ref`
//! `cargo run -p probe-cli -- node-actions`
//! `cargo run -p probe-cli -- look-replay <timeline.jsonl>`
//! `cargo run -p probe-cli -- tool-summary <events.jsonl>`
//! `cargo run -p probe-cli -- intrusion [--seconds <1-600>] [--pid <pid>]`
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

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use ambient_rt::api::{
    ContentApply, ContentApplyRequest, ContentRead, ContentReadPort, ContentReadRequest,
    ContentReadResult, ContentTools, ContentWritePort, DesktopBinding, DesktopTools, LookReplay,
    ToolDispatchPort, WorkspaceRead, WorkspaceReadPort, decode_timeline, decode_tool_calls,
    render_replay, render_tool_calls, summarize_tool_calls,
};
use common::Cancel;
use contracts::{
    ActMode, ActionPolicy, ActionRequest, AttentionEvent, AttentionEventKind, Capabilities,
    CaptureKind, CapturePolicySnapshot, ContentEditRequest, ContentTarget, ContextPayload,
    EditMode, EditOp, EvidenceContent, EvidenceHandle, Frame, FrameTier, FreezeRequest,
    FreezeResponse, GetCapabilitiesRequest, ImageConsent, ImageReason, InsertPosition, Issue,
    IssueKind, LeaseId, MediaId, NodeId, NodeRef, ObservationEvent, ObservationId, ObserveRequest,
    ObserveResponse, PROTOCOL_VERSION, ScreenMeta, SnapshotId, SnapshotScope, ToolCall, ToolCallId,
    ToolResult, TraceEvent, TweakieTool,
};
#[cfg(windows)]
use driver::FocusedApp;
use driver::{
    NodeActionKind, OsDriver, PauseReason, RunningApp, SnapshotStore, UiNode, UiTreeRequest,
};
use guard::api::{
    ActionPolicyPort, AuditPort, AuthorizationScope, DEFAULT_AUTHORIZATION_BUDGET, Guard,
    GuardVerdict, Subject,
};
use media_manager::api::MediaManager;
use probe::api::{
    HighCost, MAX_MEDIA_CHUNK_BYTES, MAX_SCREENSHOT_AGE_MINS, MAX_VIDEO_DURATION_SECS, MediaPort,
    MediaRead, ProbeDaemon, ProbeService, SCREENSHOT_TTL, SensePort, TextSampler,
    TextSamplerHandle, assemble_payload, capture_readers_from, extract_context, image_part,
};
#[cfg(windows)]
use protocols::api::render_snapshot_tree;
use protocols::api::{
    AudioReader, DocumentReader, ExcelContentApply, ExcelContentEdit, ExcelContentRead,
    ExcelContentReader, ExcelContentRoundTrip, ExcelEditor, ExcelFillOutcome, ExcelRegionFill,
    ExcelTarget, ExcelUndoOutcome, LivePositionProviders, LiveTextReader, MAX_EXCEL_CELL_NODES,
    MAX_EXCEL_FILL_CELLS, NotepadPositionProvider, OfficePositionProvider, OfficeWorkspaceRead,
    OfficeWorkspaceReader, PdfReader, ReaderApp, ReaderContext, ReaderRegistry, VideoReader,
    WebPageReader, WordContentRead, WordContentReader, WordEdit, WordEditOutcome, WordEditor,
    WordLiveRead, WordRoundTrip, WordSelectionReader, WordTarget, WordUndoOutcome,
    WpsPositionProvider, is_wps_writer, word_cursor, word_ref, wps_ref,
};
use recorder::api::Recorder;
use rules::DebounceRules;

#[cfg(windows)]
mod web_probe;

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
    if args.peek().is_some_and(|arg| arg == "word-gate") {
        args.next();
        return word_gate(args.collect());
    }
    if args.peek().is_some_and(|arg| arg == "excel-gate") {
        args.next();
        return excel_gate(args.collect());
    }
    if args.peek().is_some_and(|arg| arg == "workspace-gate") {
        args.next();
        return workspace_gate(args.collect());
    }
    if args.peek().is_some_and(|arg| arg == "content-gate") {
        args.next();
        return content_gate(args.collect());
    }
    if args.peek().is_some_and(|arg| arg == "web-gate") {
        args.next();
        return web_gate(args.collect());
    }
    if args.peek().is_some_and(|arg| arg == "desktop-ref") {
        args.next();
        return desktop_ref(args.collect());
    }
    if args.peek().is_some_and(|arg| arg == "node-actions") {
        args.next();
        return node_actions(args.collect());
    }
    if args.peek().is_some_and(|arg| arg == "node-state") {
        args.next();
        return node_state(args.collect());
    }
    if args.peek().is_some_and(|arg| arg == "look-replay") {
        args.next();
        return look_replay(args.collect());
    }
    if args.peek().is_some_and(|arg| arg == "tool-summary") {
        args.next();
        return tool_summary(args.collect());
    }
    if args.peek().is_some_and(|arg| arg == "intrusion") {
        args.next();
        return intrusion(args.collect());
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
    let (packet, _) = probe::api::capture_scene_traced(driver.as_ref(), || clip, &mut |step| {
        eprintln!("capture: {step}");
    });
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

/// The verb the Word gate authorizes and spends. It is the apply half of the content edit tool.
const WORD_GATE_VERB: &str = "content.edit";

/// The live Word gate (#490): read the selected span, build a replacement proposal, authorize it
/// through Guard, apply it over COM and immediately undo it once. Prints sizes, hashes and timings only —
/// never the selected text, the replacement or the document path.
///
/// `--accept` is the user's authorization. Without it the gate reads, prints the proposal and
/// stops before anything is written. The probe's Guard has an in-memory deny-all policy and a
/// discarding audit, so no grant is read or persisted; every run is authorized afresh, which
/// keeps the hourly budget as the bound on how many edits one run can make.
fn word_gate(args: Vec<String>) -> ExitCode {
    let mut replacement = "Tweakie gate".to_string();
    let mut runs = 5usize;
    let mut accept = false;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--replacement" => match args.next() {
                Some(value) => replacement = value,
                None => return usage(),
            },
            "--runs" => match args.next().and_then(|value| value.parse().ok()) {
                Some(value) => runs = value,
                None => return usage(),
            },
            "--accept" => accept = true,
            _ => return usage(),
        }
    }
    if runs == 0 || runs > 15 {
        eprintln!("word gate: --runs must be between 1 and 15 (the hourly authorization budget)");
        return usage();
    }
    if replacement.is_empty() {
        eprintln!("word gate: --replacement must not be empty");
        return usage();
    }

    let apps = match current_driver().running_apps() {
        Ok(apps) => apps,
        Err(error) => {
            println!("word gate: the driver could not list running apps: {error}");
            return ExitCode::FAILURE;
        }
    };
    let Some(word) = apps.iter().find(|app| is_word_app(app)) else {
        println!("word gate: Word is not running");
        return ExitCode::FAILURE;
    };
    let context = ReaderContext {
        app: Some(ReaderApp {
            id: Some(word.id.clone()),
            name: Some(word.label.clone()),
            ..ReaderApp::default()
        }),
        ..ReaderContext::default()
    };

    let guard = Guard::new(Arc::new(GatePolicy), Arc::new(GateAudit));
    let reader = WordSelectionReader::new();
    let editor = WordEditor::new();
    let cancel = Cancel::default();
    let mut reads = Vec::new();
    let mut edits = Vec::new();
    let mut undos = Vec::new();
    let mut applied = 0usize;
    let mut restored = 0usize;
    let mut verified = 0usize;
    let mut focus_changes = 0usize;
    let mut selection_moves = 0usize;
    let mut undo_selection_moves = 0usize;
    let mut refused = false;

    for run in 1..=runs {
        let started = Instant::now();
        let read = match reader.read(&context, None, &cancel) {
            Ok(read) => read,
            Err(issue) => {
                println!("word gate: the selection read failed: {}", issue.message);
                return ExitCode::FAILURE;
            }
        };
        let read_time = started.elapsed();
        reads.push(read_time);
        let selection = match read {
            WordLiveRead::Selected(selection) => selection,
            WordLiveRead::EmptySelection(document) => {
                println!(
                    "word gate: Word has no non-empty selection (document digest {}); select a \
                     short span and rerun",
                    digest(&document.id)
                );
                return ExitCode::FAILURE;
            }
            WordLiveRead::NoDocument => {
                println!("word gate: Word has no open document");
                return ExitCode::FAILURE;
            }
            WordLiveRead::NotWord => {
                println!("word gate: the focused document is not Word");
                return ExitCode::FAILURE;
            }
        };
        if run == 1 {
            println!(
                "word gate: selection {} chars at {}..{}, truncated={}; hash {}",
                selection.range_chars(),
                selection.start,
                selection.end,
                selection.truncated,
                selection.hash
            );
            println!(
                "word gate: document digest {}{}",
                digest(&selection.document.id),
                match selection.document.saved {
                    Some(true) => " (saved)",
                    Some(false) => " (unsaved)",
                    None => "",
                }
            );
            println!(
                "word gate: proposal replaces {} chars with {} chars",
                selection.range_chars(),
                replacement.chars().count()
            );
        }

        let edit = WordEdit::from_selection(&selection, replacement.clone());
        match gate_authorize("word gate", &guard, &word.id, WORD_GATE_VERB, accept) {
            Ok(true) => {}
            Ok(false) => return ExitCode::SUCCESS,
            Err(code) => return code,
        }

        // One call applies and immediately undoes the edit: Word cannot target a specific undo
        // record, so a delayed programmatic undo could take back a user's later action.
        let trip = match editor.apply_and_undo(&context, &edit, None, &cancel) {
            Ok(trip) => trip,
            Err(issue) => {
                println!("word gate: run {run} failed: {}", issue.message);
                return ExitCode::FAILURE;
            }
        };
        let WordRoundTrip {
            edit: edit_outcome,
            undo,
            undo_issue,
            edit_time,
            undo_time,
        } = trip;
        edits.push(edit_time);
        let receipt = match edit_outcome {
            WordEditOutcome::Applied(receipt) => receipt,
            WordEditOutcome::Refused(refusal) => {
                println!("word gate: run {run} was refused: {}", refusal.message());
                refused = true;
                break;
            }
        };
        applied += 1;
        if receipt.effects.focus_changed {
            focus_changes += 1;
        }
        let moved = receipt.effects.selection_known
            && (
                receipt.effects.selection_start,
                receipt.effects.selection_end,
            ) != (selection.start, selection.end);
        if moved {
            selection_moves += 1;
        }

        let undo_receipt = match (undo, undo_issue) {
            (Some(WordUndoOutcome::Undone(receipt)), _) => receipt,
            (Some(WordUndoOutcome::Refused(refusal)), _) => {
                println!(
                    "word gate: run {run} undo was refused: {}",
                    refusal.message()
                );
                refused = true;
                break;
            }
            (None, Some(issue)) => {
                println!("word gate: run {run} undo failed: {}", issue.message);
                return ExitCode::FAILURE;
            }
            (None, None) => {
                println!(
                    "word gate: run {run}: the edit applied but the span was not read back as \
                     the replacement; no undo was attempted because its target could not be \
                     verified"
                );
                refused = true;
                break;
            }
        };
        undos.push(undo_time);
        if undo_receipt.effects.focus_changed {
            focus_changes += 1;
        }
        let undo_moved = undo_receipt.effects.selection_known
            && receipt.effects.selection_known
            && (
                undo_receipt.effects.selection_start,
                undo_receipt.effects.selection_end,
            ) != (
                receipt.effects.selection_start,
                receipt.effects.selection_end,
            );
        if undo_moved {
            undo_selection_moves += 1;
        }
        if undo_receipt.restored {
            restored += 1;
        }
        if receipt.replacement_verified
            && receipt.hash.is_some()
            && undo_receipt.pre_state_verified
            && undo_receipt.hash.is_some()
            && undo_receipt.restored
        {
            verified += 1;
        }
        println!(
            "word gate: run {run}: read {:.1} ms, edit {:.1} ms, undo {:.1} ms; edit {} chars -> \
             {} chars, replacement verified={}, focus changed={}, selection {}=({}..{}) known={}; \
             undo restored={} pre-state verified={} selection {}=({}..{}) known={}",
            millis(read_time),
            millis(edit_time),
            millis(undo_time),
            edit.end.saturating_sub(edit.start),
            receipt.end.saturating_sub(receipt.start),
            receipt.replacement_verified,
            receipt.effects.focus_changed,
            if moved { "moved" } else { "kept" },
            receipt.effects.selection_start,
            receipt.effects.selection_end,
            receipt.effects.selection_known,
            undo_receipt.restored,
            undo_receipt.pre_state_verified,
            if undo_moved { "moved" } else { "kept" },
            undo_receipt.effects.selection_start,
            undo_receipt.effects.selection_end,
            undo_receipt.effects.selection_known
        );
        if !undo_receipt.restored {
            println!(
                "word gate: the undo did not restore the span (hash {})",
                undo_receipt.hash.as_deref().unwrap_or("unreadable")
            );
            break;
        }
        wait(Duration::from_millis(50));
    }

    let (read50, read95) = percentiles(reads);
    let (edit50, edit95) = percentiles(edits);
    let (undo50, undo95) = percentiles(undos);
    println!(
        "word gate: applied={applied} restored={restored} verified={verified} refused={refused} \
         focus changes={focus_changes} selection moved={selection_moves} undo selection \
         moved={undo_selection_moves}"
    );
    println!(
        "word gate: read p50={:.1} ms p95={:.1} ms; edit p50={:.1} ms p95={:.1} ms; undo p50={:.1} ms p95={:.1} ms",
        millis(read50),
        millis(read95),
        millis(edit50),
        millis(edit95),
        millis(undo50),
        millis(undo95)
    );
    // Every run must be proven end to end: the tangent read back after the write and the
    // original read back after the undo. A run whose hashes could not be read is not evidence.
    if applied > 0 && restored == applied && verified == runs && !refused {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Authorizes one gate run. Without `--accept` it makes the single check a product would make
/// and reports whether a grant would be needed, writing nothing. With `--accept` it authorizes
/// the verb for the conversation whenever the check answers `NeedsAuthorization`, so `--runs`
/// can exceed the per-conversation budget. `Ok(false)` means the answer was printed and the run
/// must stop without writing.
fn gate_authorize(
    gate: &str,
    guard: &Guard,
    app: &str,
    verb: &str,
    accept: bool,
) -> Result<bool, ExitCode> {
    let request = ActionRequest {
        verb: verb.into(),
        target: None,
        args: Default::default(),
    };
    let check = |guard: &Guard| {
        guard.check(Subject::Action {
            request: &request,
            app,
            mode: ActMode::Inline,
        })
    };
    if !accept {
        return match check(guard) {
            Ok(GuardVerdict::NeedsAuthorization) => {
                println!(
                    "{gate}: no grant covers `{verb}`; nothing was written. Rerun with --accept \
                     to authorize this conversation and run the gate"
                );
                Ok(false)
            }
            Ok(verdict) => {
                println!(
                    "{gate}: the gate answered {verdict:?} without an authorization; nothing \
                     was written"
                );
                Ok(false)
            }
            Err(issue) => {
                println!("{gate}: the gate refused the proposal: {}", issue.message);
                Err(ExitCode::FAILURE)
            }
        };
    }
    match check(guard) {
        Ok(GuardVerdict::Allow) => return Ok(true),
        Ok(GuardVerdict::NeedsAuthorization) => {}
        Ok(verdict) => {
            println!("{gate}: the gate did not allow the run: {verdict:?}");
            return Err(ExitCode::FAILURE);
        }
        Err(issue) => {
            println!("{gate}: the gate refused the run: {}", issue.message);
            return Err(ExitCode::FAILURE);
        }
    }
    match guard.authorize(app, verb, ActMode::Inline, AuthorizationScope::Session) {
        Ok(_) => println!(
            "{gate}: authorized `{verb}` for this conversation ({} per conversation, {} per hour)",
            DEFAULT_AUTHORIZATION_BUDGET.per_session, DEFAULT_AUTHORIZATION_BUDGET.per_hour
        ),
        Err(issue) => {
            println!("{gate}: authorization failed: {}", issue.message);
            return Err(ExitCode::FAILURE);
        }
    }
    match check(guard) {
        Ok(GuardVerdict::Allow) => Ok(true),
        Ok(verdict) => {
            println!("{gate}: the gate did not allow the run after authorization: {verdict:?}");
            Err(ExitCode::FAILURE)
        }
        Err(issue) => {
            println!(
                "{gate}: the gate refused the run after authorization: {}",
                issue.message
            );
            Err(ExitCode::FAILURE)
        }
    }
}

/// The verb the Excel gate authorizes and spends. It is the apply half of the content edit tool.
const EXCEL_GATE_VERB: &str = "content.edit";

/// The live Excel gate (#554): read the selection's first non-empty cell, propose one
/// replacement, authorize it through Guard, then for every run apply the edit and immediately
/// undo it once. Afterwards it fills the whole selected rectangle with one typed value and undoes
/// that once, proving a single undo restores the region. Prints counts, bounds, flags, hashes and
/// timings only — never the cell text, the workbook path or the sheet name.
///
/// `--accept` is the user's authorization; without it the gate reads, prints the proposal and
/// stops before anything is written. Excel has no undo record of its own, so the undo here is
/// the programmatic equivalent of one Ctrl+Z and runs inside the same round trip. The write is
/// typed into the sheet, so Excel must be the foreground app with a cell focused when the gate
/// runs; a refused foreground is reported as such and writes nothing.
fn excel_gate(args: Vec<String>) -> ExitCode {
    let mut replacement = "Tweakie gate".to_string();
    let mut runs = 3usize;
    let mut accept = false;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--replacement" => match args.next() {
                Some(value) => replacement = value,
                None => return usage(),
            },
            "--runs" => match args.next().and_then(|value| value.parse().ok()) {
                Some(value) => runs = value,
                None => return usage(),
            },
            "--accept" => accept = true,
            _ => return usage(),
        }
    }
    if runs == 0 || runs > 15 {
        eprintln!("excel gate: --runs must be between 1 and 15 (the hourly authorization budget)");
        return usage();
    }
    if replacement.is_empty() {
        eprintln!("excel gate: --replacement must not be empty");
        return usage();
    }

    let apps = match current_driver().running_apps() {
        Ok(apps) => apps,
        Err(error) => {
            println!("excel gate: the driver could not list running apps: {error}");
            return ExitCode::FAILURE;
        }
    };
    let Some(excel) = apps.iter().find(|app| is_excel_app(app)) else {
        println!("excel gate: Excel is not running");
        return ExitCode::FAILURE;
    };
    let context = ReaderContext {
        app: Some(ReaderApp {
            id: Some(excel.id.clone()),
            name: Some(excel.label.clone()),
            ..ReaderApp::default()
        }),
        ..ReaderContext::default()
    };

    let guard = Guard::new(Arc::new(GatePolicy), Arc::new(GateAudit));
    let reader = ExcelContentReader::new();
    let editor = ExcelEditor::new();
    let cancel = Cancel::default();
    let mut reads = Vec::new();
    let mut edits = Vec::new();
    let mut undos = Vec::new();
    let mut applied = 0usize;
    let mut restored = 0usize;
    let mut verified = 0usize;
    let mut focus_changes = 0usize;
    let mut refused = false;
    let mut selection = None;

    for run in 1..=runs {
        let started = Instant::now();
        let read = match reader.read(
            &context,
            Some(ExcelTarget::Selection),
            None,
            None,
            None,
            None,
            &cancel,
        ) {
            Ok(read) => read,
            Err(issue) => {
                println!("excel gate: the selection read failed: {}", issue.message);
                return ExitCode::FAILURE;
            }
        };
        reads.push(started.elapsed());
        let result = match read {
            ExcelContentRead::Cells(result) => result,
            ExcelContentRead::Empty => {
                println!(
                    "excel gate: the selection has no non-empty cell (run {run}); select a cell \
                     with text and rerun"
                );
                return ExitCode::FAILURE;
            }
            ExcelContentRead::NoDocument => {
                println!("excel gate: Excel has no open workbook");
                return ExitCode::FAILURE;
            }
            ExcelContentRead::NotExcel => {
                println!("excel gate: the focused window is not Excel");
                return ExitCode::FAILURE;
            }
        };
        let Some(cell) = result
            .nodes
            .iter()
            .find(|node| node.kind == contracts::ContentKind::Cell)
            .cloned()
        else {
            println!(
                "excel gate: the selection has no non-empty cell (run {run}); select a cell with \
                 text and rerun"
            );
            return ExitCode::FAILURE;
        };
        if run == 1 {
            let cells = result
                .nodes
                .iter()
                .filter(|node| node.kind == contracts::ContentKind::Cell)
                .count();
            println!(
                "excel gate: selection of {cells} non-empty cells, bounds rows {}..{} columns \
                 {}..{}, redacted={}, dirty={}",
                result.bounds.0,
                result.bounds.2,
                result.bounds.1,
                result.bounds.3,
                result.redacted,
                match result.dirty {
                    Some(true) => "yes",
                    Some(false) => "no",
                    None => "unknown",
                }
            );
            println!(
                "excel gate: workbook digest {}, first cell hash {}",
                digest(&result.document_id),
                cell.version.target_hash.0
            );
            println!(
                "excel gate: proposal replaces the first cell with {} chars",
                replacement.chars().count()
            );
            selection = Some((
                result.document_id.clone(),
                result.sheet.clone(),
                result.bounds,
            ));
        }

        let edit = ExcelContentEdit {
            reference: cell.reference.0.clone(),
            op: EditOp::Replace,
            value: replacement.clone(),
            user_initiated: accept,
        };
        match gate_authorize("excel gate", &guard, &excel.id, EXCEL_GATE_VERB, accept) {
            Ok(true) => {}
            Ok(false) => return ExitCode::SUCCESS,
            Err(code) => return code,
        }

        // One call applies and immediately undoes the edit: Excel offers no per-record undo, so
        // a delayed programmatic undo could take back a user's later action.
        let trip = match reader.apply_and_undo(&context, &editor, &edit, None, &cancel) {
            Ok(trip) => trip,
            Err(issue) => {
                println!("excel gate: run {run} failed: {}", issue.message);
                return ExitCode::FAILURE;
            }
        };
        let ExcelContentRoundTrip {
            edit: outcome,
            undo,
            undo_issue,
            edit_time,
            undo_time,
        } = trip;
        edits.push(edit_time);
        let receipt = match outcome {
            ExcelContentApply::Applied(receipt) => receipt,
            ExcelContentApply::NotDone(reason) => {
                println!("excel gate: run {run} was refused: {}", reason.message());
                refused = true;
                break;
            }
            ExcelContentApply::NotExcel => {
                println!("excel gate: the focused window is not Excel");
                return ExitCode::FAILURE;
            }
            ExcelContentApply::NoDocument => {
                println!("excel gate: Excel has no open workbook");
                return ExitCode::FAILURE;
            }
        };
        applied += 1;
        if receipt.effects.focus_changed {
            focus_changes += 1;
        }

        let undo_receipt = match (undo, undo_issue) {
            (Some(ExcelUndoOutcome::Undone(receipt)), _) => receipt,
            (Some(ExcelUndoOutcome::Refused(refusal)), _) => {
                println!(
                    "excel gate: run {run} undo was refused: {}",
                    refusal.message()
                );
                refused = true;
                break;
            }
            (None, Some(issue)) => {
                println!("excel gate: run {run} undo failed: {}", issue.message);
                return ExitCode::FAILURE;
            }
            (None, None) => {
                println!(
                    "excel gate: run {run}: the edit was not read back as the replacement or \
                     changed nothing; no undo was attempted because its target could not be \
                     verified"
                );
                refused = true;
                break;
            }
        };
        undos.push(undo_time);
        if undo_receipt.effects.focus_changed {
            focus_changes += 1;
        }
        if undo_receipt.restored {
            restored += 1;
        }
        if receipt.verified
            && receipt.hash.is_some()
            && receipt.undo_record_closed
            && undo_receipt.pre_state_verified
            && undo_receipt.hash.is_some()
            && undo_receipt.restored
        {
            verified += 1;
        }
        println!(
            "excel gate: run {run}: read {:.1} ms, edit {:.1} ms, undo {:.1} ms; cell {}:{} in \
             bounds {:?}, replacement verified={}, one undo step={}, focus changed={}; undo \
             restored={} pre-state verified={}",
            millis(reads.last().copied().unwrap_or_default()),
            millis(edit_time),
            millis(undo_time),
            receipt.row,
            receipt.col,
            receipt.bounds,
            receipt.verified,
            receipt.undo_record_closed,
            receipt.effects.focus_changed,
            undo_receipt.restored,
            undo_receipt.pre_state_verified
        );
        if !undo_receipt.restored {
            println!(
                "excel gate: the undo did not restore the cell (hash {})",
                undo_receipt.hash.as_deref().unwrap_or("unreadable")
            );
            break;
        }
        wait(Duration::from_millis(50));
    }

    // The region fill proves one Ctrl+Z takes back a whole rectangle: one typed entry committed
    // with Ctrl+Enter, one `Application.Undo`, every cell read back to its pre-write text.
    let mut fill_state: Option<bool> = None;
    if let Some((document_id, sheet, bounds)) = selection {
        let (top, left, bottom, right) = bounds;
        let cells =
            u64::from(bottom.saturating_sub(top) + 1) * u64::from(right.saturating_sub(left) + 1);
        if bottom < top || right < left || cells <= 1 {
            println!(
                "excel gate: the selection is {cells} cell(s); the region fill case needs a \
                 larger rectangle and was skipped"
            );
        } else if cells > MAX_EXCEL_FILL_CELLS as u64 {
            println!(
                "excel gate: the selection of {cells} cells is above the fill cap of \
                 {MAX_EXCEL_FILL_CELLS}; the region fill case was skipped"
            );
        } else {
            match gate_authorize("excel gate", &guard, &excel.id, EXCEL_GATE_VERB, accept) {
                Ok(true) => {}
                Ok(false) => return ExitCode::SUCCESS,
                Err(code) => return code,
            }
            let fill = ExcelRegionFill {
                document_id,
                sheet,
                bounds,
                value: replacement.clone(),
                user_initiated: accept,
            };
            let trip = match editor.fill_and_undo(&context, &fill, None, &cancel) {
                Ok(trip) => trip,
                Err(issue) => {
                    println!("excel gate: the region fill failed: {}", issue.message);
                    return ExitCode::FAILURE;
                }
            };
            if let Some(issue) = &trip.undo_issue {
                println!(
                    "excel gate: the region fill undo reported: {}",
                    issue.message
                );
            }
            match trip.fill {
                ExcelFillOutcome::Filled(receipt) => {
                    if receipt.effects.focus_changed {
                        focus_changes += 1;
                    }
                    println!(
                        "excel gate: region fill of {} cells in bounds {:?}: fill {:.1} ms, undo \
                         {:.1} ms; fill verified={}, changed={}, one undo={}, restored={}, \
                         pre-state verified={}",
                        receipt.cells,
                        receipt.bounds,
                        millis(trip.fill_time),
                        millis(trip.undo_time),
                        receipt.verified,
                        receipt.changed,
                        receipt.undone,
                        receipt.restored,
                        receipt.pre_state_verified
                    );
                    fill_state = Some(
                        receipt.verified
                            && receipt.changed
                            && receipt.undone
                            && receipt.restored
                            && receipt.pre_state_verified,
                    );
                }
                ExcelFillOutcome::Refused(refusal) => {
                    println!(
                        "excel gate: the region fill was refused: {}",
                        refusal.message()
                    );
                    fill_state = Some(false);
                }
            }
        }
    } else {
        println!("excel gate: no selection was read; the region fill case was skipped");
        fill_state = Some(false);
    }

    let (read50, read95) = percentiles(reads);
    let (edit50, edit95) = percentiles(edits);
    let (undo50, undo95) = percentiles(undos);
    println!(
        "excel gate: applied={applied} restored={restored} verified={verified} refused={refused} \
         focus changes={focus_changes} region fill {}",
        match fill_state {
            Some(true) => "ok",
            Some(false) => "failed",
            None => "skipped",
        }
    );
    println!(
        "excel gate: read p50={:.1} ms p95={:.1} ms; edit p50={:.1} ms p95={:.1} ms; undo p50={:.1} ms p95={:.1} ms",
        millis(read50),
        millis(read95),
        millis(edit50),
        millis(edit95),
        millis(undo50),
        millis(undo95)
    );
    // Every run must be proven end to end: the replacement read back after the write and the
    // original read back after the undo. A green exit also requires the region-fill proof, so a
    // run whose selection was a single cell is not mistaken for a full pass.
    if fill_state.is_none() {
        println!(
            "excel gate: the region fill case did not run; this run does not prove the \
             one-undo region fill and is not a full pass"
        );
    }
    if applied > 0
        && restored == applied
        && verified == runs
        && !refused
        && fill_state == Some(true)
    {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Which workspace channel the gate reads.
#[derive(Clone, Copy)]
enum WorkspaceTarget {
    Word,
    Excel,
}

impl WorkspaceTarget {
    const fn label(self) -> &'static str {
        match self {
            Self::Word => "Word",
            Self::Excel => "Excel",
        }
    }

    fn matches(self, app: &RunningApp) -> bool {
        match self {
            Self::Word => is_word_app(app),
            Self::Excel => is_excel_app(app),
        }
    }
}

/// The live workspace gate: reads the active document's metadata `--runs` times for the chosen
/// app and checks the not-a-workspace answer once. Prints digests, states and timings only —
/// never the document path, name, sheet, range, selection text or body.
fn workspace_gate(args: Vec<String>) -> ExitCode {
    let mut runs = 10usize;
    let mut target = WorkspaceTarget::Word;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--runs" => match args.next().and_then(|value| value.parse().ok()) {
                Some(value) => runs = value,
                None => return usage(),
            },
            "--app" => match args.next().as_deref() {
                Some("word") => target = WorkspaceTarget::Word,
                Some("excel") => target = WorkspaceTarget::Excel,
                _ => return usage(),
            },
            _ => return usage(),
        }
    }
    if runs == 0 || runs > 50 {
        eprintln!("workspace gate: --runs must be between 1 and 50");
        return usage();
    }
    let apps = match current_driver().running_apps() {
        Ok(apps) => apps,
        Err(error) => {
            println!("workspace gate: the driver could not list running apps: {error}");
            return ExitCode::FAILURE;
        }
    };
    let reader = OfficeWorkspaceReader::new();
    let cancel = Cancel::default();
    let mut samples = Vec::new();
    let mut no_document = false;
    // A missing target still runs the not-a-workspace check below, so one run can demonstrate
    // both answers; the target failure is reported after that check.
    let found = apps.iter().find(|app| target.matches(app));
    let mut missing = false;
    if found.is_none() {
        println!("workspace gate: {} is not running", target.label());
        missing = true;
    }
    if let Some(found) = found {
        let context = ReaderContext {
            app: Some(ReaderApp {
                id: Some(found.id.clone()),
                name: Some(found.label.clone()),
                ..ReaderApp::default()
            }),
            ..ReaderContext::default()
        };
        for run in 1..=runs {
            let started = Instant::now();
            let read = match reader.read(&context, None, &cancel) {
                Ok(read) => read,
                Err(issue) => {
                    println!(
                        "workspace gate: the metadata read failed: {}",
                        issue.message
                    );
                    return ExitCode::FAILURE;
                }
            };
            match read {
                OfficeWorkspaceRead::Document { workspace, issues } => {
                    // Only a document read is metadata evidence; a "no document" answer times a
                    // failed lookup, not the read the gate measures.
                    samples.push(started.elapsed());
                    if run == 1 {
                        print_workspace(&workspace);
                        for issue in &issues {
                            println!("workspace gate: note [{:?}]: {}", issue.kind, issue.message);
                        }
                    }
                }
                OfficeWorkspaceRead::NoDocument => {
                    println!(
                        "workspace gate: {} is running with no open document (run {run})",
                        target.label()
                    );
                    no_document = true;
                    break;
                }
                OfficeWorkspaceRead::NotWorkspace => {
                    println!(
                        "workspace gate: a {} app was selected but the read answered \
                         not-a-workspace",
                        target.label()
                    );
                    return ExitCode::FAILURE;
                }
            }
        }
    }
    // A capture neither channel claims must cost no COM read and answer distinctly from "no
    // document".
    if let Some(app) = apps
        .iter()
        .find(|app| !is_word_app(app) && !is_excel_app(app))
    {
        let context = ReaderContext {
            app: Some(ReaderApp {
                id: Some(app.id.clone()),
                name: Some(app.label.clone()),
                ..ReaderApp::default()
            }),
            ..ReaderContext::default()
        };
        match reader.read(&context, None, &cancel) {
            Ok(OfficeWorkspaceRead::NotWorkspace) => println!(
                "workspace gate: an app without a document channel answers not-a-workspace \
                 (run against the first such app running)"
            ),
            Ok(_) => {
                println!(
                    "workspace gate: an app without a document channel answered a workspace; \
                     the app detection disagrees with itself"
                );
                return ExitCode::FAILURE;
            }
            Err(issue) => {
                println!(
                    "workspace gate: the not-a-workspace read failed: {}",
                    issue.message
                );
                return ExitCode::FAILURE;
            }
        }
    } else {
        println!(
            "workspace gate: no app without a document channel is running; the \
             not-a-workspace case was not checked"
        );
    }
    if missing {
        return ExitCode::FAILURE;
    }
    if no_document {
        println!(
            "workspace gate: no document was read; open one in {} and rerun",
            target.label()
        );
        return ExitCode::FAILURE;
    }
    if samples.is_empty() {
        println!(
            "workspace gate: no metadata read was made; start {} with a document",
            target.label()
        );
        return ExitCode::FAILURE;
    }
    let (p50, p95) = percentiles(samples);
    println!(
        "workspace gate: metadata p50={:.1} ms p95={:.1} ms",
        millis(p50),
        millis(p95)
    );
    ExitCode::SUCCESS
}

/// The one metadata answer the gate prints. Every document-derived value is reduced to a digest
/// or a presence flag, so the output proves the fields were read without reproducing them.
fn print_workspace(info: &contracts::WorkspaceInfo) {
    let actions = info
        .actions
        .iter()
        .map(|action| action.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let selection = info
        .selection
        .map(|selection| {
            format!(
                "{}..{} caret {}",
                selection.start, selection.end, selection.caret
            )
        })
        .unwrap_or_else(|| "none".into());
    println!(
        "workspace gate: document present (document digest {}, dirty={}, secure={}, \
         actions [{}], selection {}, location {}, selection address {}, used region {}, \
         source {})",
        digest(&info.document_id.0),
        match info.dirty {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        },
        info.secure,
        actions,
        selection,
        describe_metadata(&info.location),
        describe_metadata(&info.selection_address),
        describe_metadata(&info.used_region),
        info.source.as_str()
    );
}

/// Whether an app-reported metadata field was read, as a presence flag and digest rather than
/// the value.
fn describe_metadata(value: &Option<String>) -> String {
    match value {
        Some(value) => format!("present (digest {})", digest(value)),
        None => "none".into(),
    }
}

/// The live bounded-read gate. `--app` picks the channel; each one reads its target `--runs`
/// times, follows a returned cursor and re-reads through a ref, and checks the other channel's
/// refusal. Prints bounds, counts, flags and timings only — never paths, names, sheet names or
/// text.
fn content_gate(args: Vec<String>) -> ExitCode {
    let mut runs = 10usize;
    let mut app = "word".to_owned();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--runs" => match args.next().and_then(|value| value.parse().ok()) {
                Some(value) => runs = value,
                None => return usage(),
            },
            "--app" => match args.next().as_deref() {
                Some(value @ ("word" | "excel" | "wps")) => app = value.to_owned(),
                _ => return usage(),
            },
            _ => return usage(),
        }
    }
    if runs == 0 || runs > 50 {
        eprintln!("content gate: --runs must be between 1 and 50");
        return usage();
    }
    let apps = match current_driver().running_apps() {
        Ok(apps) => apps,
        Err(error) => {
            println!("content gate: the driver could not list running apps: {error}");
            return ExitCode::FAILURE;
        }
    };
    if app == "excel" {
        return excel_content_gate(&apps, runs);
    }
    if app == "wps" {
        return wps_content_gate(&apps, runs);
    }
    word_content_gate(&apps, runs)
}

/// The WPS Writer bounded-read gate: reads the page through the read-only Word-compatible
/// channel, then re-reads it by ref. Counts and lengths only.
fn wps_content_gate(apps: &[RunningApp], runs: usize) -> ExitCode {
    let reader = WordContentReader::wps_writer();
    let cancel = Cancel::default();
    let context_for = |app: &RunningApp| ReaderContext {
        app: Some(ReaderApp {
            id: Some(app.id.clone()),
            name: Some(app.label.clone()),
            ..ReaderApp::default()
        }),
        ..ReaderContext::default()
    };
    let Some(writer) = apps
        .iter()
        .map(|app| (app, context_for(app)))
        .find(|(_, context)| is_wps_writer(context))
        .map(|(_, context)| context)
    else {
        println!("content gate: WPS Writer is not running; start it with a document");
        return ExitCode::FAILURE;
    };
    let mut first = None;
    for run in 1..=runs {
        let started = Instant::now();
        let read = match reader.read(&writer, Some(WordTarget::Page), None, None, None, &cancel) {
            Ok(read) => read,
            Err(issue) => {
                println!("content gate: the WPS read failed: {}", issue.message);
                return ExitCode::FAILURE;
            }
        };
        match read {
            WordContentRead::Slice(slice) => {
                if run == 1 {
                    println!(
                        "content gate: WPS page {}..{} of {}..{}, {} chars, redacted={}, \
                         editable={}, continues={}, {:.1} ms",
                        slice.chunk_start,
                        slice.chunk_end,
                        slice.start,
                        slice.end,
                        slice.text.chars().count(),
                        slice.redacted,
                        slice.editable,
                        slice.next.is_some(),
                        started.elapsed().as_secs_f64() * 1_000.0
                    );
                    first = Some(slice);
                }
            }
            WordContentRead::Empty => {
                println!("content gate: the WPS page is empty");
                return ExitCode::FAILURE;
            }
            WordContentRead::NoDocument => {
                println!("content gate: WPS Writer is running with no open document");
                return ExitCode::FAILURE;
            }
            WordContentRead::NotWord => {
                println!("content gate: the WPS app answered not-WPS");
                return ExitCode::FAILURE;
            }
        }
    }
    let first = first.expect("the loop read at least once");
    if first.editable {
        println!("content gate: the WPS channel marked the page editable");
        return ExitCode::FAILURE;
    }
    let page_ref = wps_ref(&first.document.id, WordTarget::Page, first.chunk_start);
    match reader.read(&writer, None, Some(&page_ref), None, None, &cancel) {
        Ok(WordContentRead::Slice(slice))
            if slice.chunk_start == first.chunk_start && !slice.text.is_empty() =>
        {
            println!(
                "content gate: the WPS page ref re-read {} chars; read-only",
                slice.text.chars().count()
            );
        }
        Ok(_) => {
            println!("content gate: the WPS page ref did not re-read the page");
            return ExitCode::FAILURE;
        }
        Err(issue) => {
            println!(
                "content gate: the WPS page ref read failed: {}",
                issue.message
            );
            return ExitCode::FAILURE;
        }
    }
    println!("content gate: WPS passed");
    ExitCode::SUCCESS
}

/// The Word bounded-read gate: reads the active selection, follows a returned cursor once, and
/// reads the current page through a ref.
fn word_content_gate(apps: &[RunningApp], runs: usize) -> ExitCode {
    let reader = WordContentReader::new();
    let cancel = Cancel::default();
    let mut samples = Vec::new();
    let Some(word) = apps.iter().find(|app| is_word_app(app)) else {
        println!("content gate: Word is not running; start it with a document");
        return ExitCode::FAILURE;
    };
    let context = ReaderContext {
        app: Some(ReaderApp {
            id: Some(word.id.clone()),
            name: Some(word.label.clone()),
            ..ReaderApp::default()
        }),
        ..ReaderContext::default()
    };
    let mut first = None;
    for run in 1..=runs {
        let started = Instant::now();
        let read = match reader.read(&context, None, None, None, None, &cancel) {
            Ok(read) => read,
            Err(issue) => {
                println!("content gate: the read failed: {}", issue.message);
                return ExitCode::FAILURE;
            }
        };
        match read {
            WordContentRead::Slice(slice) => {
                samples.push(started.elapsed());
                if run == 1 {
                    println!(
                        "content gate: {} target {}..{} of {}..{}, {} chars, redacted={}, \
                         editable={}, continues={}, dirty={}",
                        slice.target.as_str(),
                        slice.chunk_start,
                        slice.chunk_end,
                        slice.start,
                        slice.end,
                        slice.text.chars().count(),
                        slice.redacted,
                        slice.editable,
                        slice.next.is_some(),
                        match slice.document.saved {
                            Some(true) => "no",
                            Some(false) => "yes",
                            None => "unknown",
                        }
                    );
                    first = Some(slice);
                }
            }
            WordContentRead::Empty => {
                println!("content gate: the selection is empty (run {run}); select text and rerun");
                return ExitCode::FAILURE;
            }
            WordContentRead::NoDocument => {
                println!("content gate: Word is running with no open document");
                return ExitCode::FAILURE;
            }
            WordContentRead::NotWord => {
                println!("content gate: a Word app was selected but the read answered not-Word");
                return ExitCode::FAILURE;
            }
        }
    }
    let first = first.expect("the loop read at least once");
    if let Some(next) = first.next {
        let cursor = word_cursor(first.target, next);
        match reader.read(&context, None, None, Some(&cursor), None, &cancel) {
            Ok(WordContentRead::Slice(slice))
                if slice.chunk_start == next && !slice.text.is_empty() =>
            {
                println!(
                    "content gate: the cursor continued at {}, {} chars; no whole target was \
                     returned",
                    slice.chunk_start,
                    slice.text.chars().count()
                );
            }
            Ok(_) => {
                println!("content gate: the cursor did not continue the target");
                return ExitCode::FAILURE;
            }
            Err(issue) => {
                println!("content gate: the cursor read failed: {}", issue.message);
                return ExitCode::FAILURE;
            }
        }
    } else {
        println!("content gate: the selection fits one node; no cursor was offered");
    }
    let page = match reader.read(&context, Some(WordTarget::Page), None, None, None, &cancel) {
        Ok(WordContentRead::Slice(slice)) if !slice.text.is_empty() => slice,
        Ok(WordContentRead::Slice(_)) => {
            println!("content gate: the page target read an empty chunk");
            return ExitCode::FAILURE;
        }
        Ok(other) => {
            println!("content gate: the page target answered {other:?}");
            return ExitCode::FAILURE;
        }
        Err(issue) => {
            println!("content gate: the page read failed: {}", issue.message);
            return ExitCode::FAILURE;
        }
    };
    let page_ref = word_ref(&page.document.id, WordTarget::Page, page.chunk_start);
    match reader.read(&context, None, Some(&page_ref), None, None, &cancel) {
        Ok(WordContentRead::Slice(slice))
            if slice.chunk_start == page.chunk_start && !slice.text.is_empty() =>
        {
            println!(
                "content gate: page target {}..{}, {} chars, continues={}",
                slice.chunk_start,
                slice.chunk_end,
                slice.text.chars().count(),
                slice.next.is_some()
            );
        }
        Ok(_) => {
            println!("content gate: the page ref did not re-read the page");
            return ExitCode::FAILURE;
        }
        Err(issue) => {
            println!("content gate: the page ref read failed: {}", issue.message);
            return ExitCode::FAILURE;
        }
    }
    // The non-Word case must cost no COM read and answer distinctly from "no document".
    if let Some(app) = apps.iter().find(|app| !is_word_app(app)) {
        let context = ReaderContext {
            app: Some(ReaderApp {
                id: Some(app.id.clone()),
                name: Some(app.label.clone()),
                ..ReaderApp::default()
            }),
            ..ReaderContext::default()
        };
        match reader.read(&context, None, None, None, None, &cancel) {
            Ok(WordContentRead::NotWord) => {
                println!("content gate: a non-Word app answers not-a-workspace")
            }
            Ok(_) => {
                println!("content gate: a non-Word app answered content; the detection disagrees");
                return ExitCode::FAILURE;
            }
            Err(issue) => {
                println!("content gate: the non-Word read failed: {}", issue.message);
                return ExitCode::FAILURE;
            }
        }
    } else {
        println!("content gate: no non-Word app is running; the non-Word case was not checked");
    }
    let (p50, p95) = percentiles(samples);
    println!(
        "content gate: read p50={:.1} ms p95={:.1} ms",
        millis(p50),
        millis(p95)
    );
    ExitCode::SUCCESS
}

/// The proposal gate needs a workspace answer; this one is not a workspace, so only the content
/// read and the proposal path run.
struct ProposalWorkspace;

impl WorkspaceReadPort for ProposalWorkspace {
    fn current(&self, _: &Cancel) -> WorkspaceRead {
        WorkspaceRead::NotWorkspace
    }
}

/// The live Excel read behind a proposal. The harness passes the cell's ref unchanged, so the
/// target is resolved by the reader itself.
struct ProposalContent {
    reader: Arc<ExcelContentReader>,
    context: ReaderContext,
}

impl ContentReadPort for ProposalContent {
    fn read(&self, request: &ContentReadRequest, cancel: &Cancel) -> ContentRead {
        let target = match request.target {
            Some(ContentTarget::Selection) => Some(ExcelTarget::Selection),
            Some(ContentTarget::Region) => Some(ExcelTarget::Region),
            Some(ContentTarget::Range) => Some(ExcelTarget::Range),
            Some(ContentTarget::Paragraph | ContentTarget::Page) | None => None,
        };
        match self.reader.read(
            &self.context,
            target,
            request.range.as_deref(),
            request
                .reference
                .as_ref()
                .map(|reference| reference.0.as_str()),
            request.cursor.as_deref(),
            None,
            cancel,
        ) {
            Ok(ExcelContentRead::Cells(result)) => ContentRead::Nodes(ContentReadResult {
                nodes: result.nodes,
                cursor: result.cursor,
                redacted: result.redacted,
                dirty: result.dirty,
            }),
            Ok(ExcelContentRead::Empty) => ContentRead::Empty,
            Ok(ExcelContentRead::NoDocument) => ContentRead::NoDocument,
            Ok(ExcelContentRead::NotExcel) => ContentRead::NotWorkspace,
            Err(issue) => ContentRead::Failed(issue),
        }
    }
}

/// The write port behind the proposal gate: a proposal never reaches it, and if it did it would
/// refuse rather than write the probe's workbook.
struct ProposalWrite;

impl ContentWritePort for ProposalWrite {
    fn apply(&self, _: &ContentApplyRequest, _: &Cancel) -> ContentApply {
        ContentApply::NotDone(Issue::new(
            IssueKind::Unsupported,
            "the proposal gate never writes",
        ))
    }
}

/// The issue that refuses a proposal, if any. A truncated diff is still a successful proposal:
/// the id names the full value, so its `Downgraded` note belongs beside a receipt, not in place
/// of one.
fn proposal_refusal(issues: &[Issue]) -> Option<&Issue> {
    issues
        .iter()
        .find(|issue| issue.kind != IssueKind::Downgraded)
}

/// The receipt's diff section, after the field block. Only the bounded diff is measured.
fn receipt_diff_chars(receipt: &str) -> usize {
    receipt
        .split_once("diff:\n")
        .map(|(_, diff)| diff.chars().count())
        .unwrap_or(0)
}

/// The Excel bounded-read gate: reads the selection and the used region, follows a cursor,
/// re-reads a cell through its ref, proposes an edit, and checks the non-Excel case. A region page
/// must stay within the node cap; a large region must page instead of returning the whole sheet.
fn excel_content_gate(apps: &[RunningApp], runs: usize) -> ExitCode {
    let Some(excel) = apps.iter().find(|app| is_excel_app(app)) else {
        println!("content gate: Excel is not running; start it with a workbook");
        return ExitCode::FAILURE;
    };
    let context = ReaderContext {
        app: Some(ReaderApp {
            id: Some(excel.id.clone()),
            name: Some(excel.label.clone()),
            ..ReaderApp::default()
        }),
        ..ReaderContext::default()
    };
    let reader = Arc::new(ExcelContentReader::new());
    let cancel = Cancel::default();
    let mut samples = Vec::new();
    let mut first = None;
    for run in 1..=runs {
        let started = Instant::now();
        let read = match reader.read(
            &context,
            Some(ExcelTarget::Selection),
            None,
            None,
            None,
            None,
            &cancel,
        ) {
            Ok(read) => read,
            Err(issue) => {
                println!("content gate: the selection read failed: {}", issue.message);
                return ExitCode::FAILURE;
            }
        };
        match read {
            ExcelContentRead::Cells(result) => {
                samples.push(started.elapsed());
                if run == 1 {
                    let cells: Vec<_> = result
                        .nodes
                        .iter()
                        .filter(|node| node.kind == contracts::ContentKind::Cell)
                        .collect();
                    let chars: usize = cells
                        .iter()
                        .filter_map(|node| node.text.as_deref())
                        .map(|text| text.chars().count())
                        .sum();
                    println!(
                        "content gate: selection page of {} cells, {} chars, redacted={}, \
                         continues={}, dirty={}",
                        cells.len(),
                        chars,
                        result.redacted,
                        result.cursor.is_some(),
                        match result.dirty {
                            Some(true) => "yes",
                            Some(false) => "no",
                            None => "unknown",
                        }
                    );
                    first = Some(result);
                }
            }
            ExcelContentRead::Empty => {
                println!(
                    "content gate: the selection has no non-empty cell (run {run}); select a \
                     range and rerun"
                );
                return ExitCode::FAILURE;
            }
            ExcelContentRead::NoDocument => {
                println!("content gate: Excel is running with no open workbook");
                return ExitCode::FAILURE;
            }
            ExcelContentRead::NotExcel => {
                println!("content gate: an Excel app was selected but the read answered not-Excel");
                return ExitCode::FAILURE;
            }
        }
    }
    let first = first.expect("the loop read at least once");
    if cell_node_count(&first.nodes) > MAX_EXCEL_CELL_NODES {
        println!("content gate: the selection page exceeded the node cap");
        return ExitCode::FAILURE;
    }
    if let Some(cursor) = first.cursor.clone() {
        match reader.read(
            &context,
            Some(ExcelTarget::Selection),
            None,
            None,
            Some(&cursor),
            None,
            &cancel,
        ) {
            Ok(ExcelContentRead::Cells(result))
                if cell_node_count(&result.nodes) <= MAX_EXCEL_CELL_NODES =>
            {
                println!(
                    "content gate: the cursor continued with {} cells; no whole target was \
                     returned",
                    cell_node_count(&result.nodes)
                );
            }
            Ok(other) => {
                println!(
                    "content gate: the cursor did not continue the selection ({})",
                    describe_excel_read(&other)
                );
                return ExitCode::FAILURE;
            }
            Err(issue) => {
                println!("content gate: the cursor read failed: {}", issue.message);
                return ExitCode::FAILURE;
            }
        }
    } else {
        println!("content gate: the selection fits one page; no cursor was offered");
    }
    if cell_node_count(&first.nodes) == 0 {
        println!("content gate: the first page scanned only empty cells; the ref case was skipped");
    } else {
        let reference = first
            .nodes
            .iter()
            .find(|node| node.kind == contracts::ContentKind::Cell)
            .expect("a cell node was counted")
            .reference
            .0
            .clone();
        match reader.read(&context, None, None, Some(&reference), None, None, &cancel) {
            Ok(ExcelContentRead::Cells(result))
                if result
                    .nodes
                    .first()
                    .is_some_and(|node| node.reference.0 == reference) =>
            {
                println!("content gate: the cell ref re-read the cell it named");
            }
            Ok(other) => {
                println!(
                    "content gate: the cell ref did not re-read the cell ({})",
                    describe_excel_read(&other)
                );
                return ExitCode::FAILURE;
            }
            Err(issue) => {
                println!("content gate: the cell ref read failed: {}", issue.message);
                return ExitCode::FAILURE;
            }
        }
    }
    // A proposal runs through the real content tools against a write port that refuses every
    // write, so the gate proves the read-only path: a proposal id and a bounded diff, no action,
    // and the cell's version unchanged afterwards. The receipt's text carries the cell's own
    // text and is never printed; only counts and flags leave this block.
    if let Some(cell) = first
        .nodes
        .iter()
        .find(|node| node.kind == contracts::ContentKind::Cell)
    {
        let tools = ContentTools::new(
            Arc::new(ProposalWorkspace),
            Arc::new(ProposalContent {
                reader: Arc::clone(&reader),
                context: context.clone(),
            }),
            Arc::new(ProposalWrite),
        );
        let request = ContentEditRequest {
            reference: cell.reference.clone(),
            op: EditOp::Replace,
            value: "proposed replacement".into(),
            position: InsertPosition::Before,
            mode: EditMode::Propose,
            expected_version: None,
            proposal_id: None,
        };
        let started = Instant::now();
        let result = tools.call(
            &ToolCall {
                id: ToolCallId("proposal-gate".into()),
                tool: TweakieTool::ContentEdit { request },
            },
            &cancel,
        );
        let proposal_elapsed = started.elapsed();
        // A truncated diff is still a successful proposal: the id names the full value, and
        // apply would write it whole. Only a refusal or an unmet receipt fails the gate.
        if let Some(issue) = proposal_refusal(&result.issues) {
            println!(
                "content gate: the proposal was refused: {:?}: {}",
                issue.kind, issue.message
            );
            return ExitCode::FAILURE;
        }
        let truncated = !result.issues.is_empty();
        let receipt = result
            .bundle
            .evidence
            .first()
            .and_then(|evidence| match &evidence.content {
                EvidenceContent::Text(text) => Some(text),
                _ => None,
            });
        let Some(receipt) = receipt else {
            println!("content gate: the proposal returned no receipt");
            return ExitCode::FAILURE;
        };
        let has_id = receipt.contains("proposal.id: ");
        let effects_none = receipt.contains("effects: none");
        if !has_id || !effects_none || result.action.is_some() {
            println!(
                "content gate: the proposal receipt is incomplete (id={has_id}, \
                 effects_none={effects_none}, action={})",
                result.action.is_some()
            );
            return ExitCode::FAILURE;
        }
        let reference = cell.reference.0.clone();
        match reader.read(&context, None, None, Some(&reference), None, None, &cancel) {
            Ok(ExcelContentRead::Cells(after))
                if after.nodes.first().is_some_and(|node| {
                    node.reference.0 == reference
                        && node.version.target_hash == cell.version.target_hash
                }) =>
            {
                let diff_chars = receipt_diff_chars(receipt);
                println!(
                    "content gate: the proposal returned a bounded diff of {diff_chars} chars{}, \
                     no action, and the cell did not change",
                    if truncated {
                        " (cut at the size cap)"
                    } else {
                        ""
                    }
                );
                println!(
                    "content gate: the proposal took {} ms",
                    proposal_elapsed.as_millis()
                );
            }
            Ok(other) => {
                println!(
                    "content gate: the cell changed or vanished after a proposal ({})",
                    describe_excel_read(&other)
                );
                return ExitCode::FAILURE;
            }
            Err(issue) => {
                println!(
                    "content gate: the post-proposal read failed: {}",
                    issue.message
                );
                return ExitCode::FAILURE;
            }
        }
    } else {
        println!("content gate: the first page is empty; the proposal case was skipped");
    }
    let region_started = Instant::now();
    match reader.read(
        &context,
        Some(ExcelTarget::Region),
        None,
        None,
        None,
        None,
        &cancel,
    ) {
        Ok(ExcelContentRead::Cells(result)) => {
            samples.push(region_started.elapsed());
            let cells = cell_node_count(&result.nodes);
            if cells > MAX_EXCEL_CELL_NODES {
                println!("content gate: the used region page exceeded the node cap");
                return ExitCode::FAILURE;
            }
            println!(
                "content gate: used region page of {cells} cells, continues={}",
                result.cursor.is_some()
            );
        }
        Ok(ExcelContentRead::Empty) => println!("content gate: the used region is empty"),
        Ok(other) => {
            println!(
                "content gate: the used region answered {}",
                describe_excel_read(&other)
            );
            return ExitCode::FAILURE;
        }
        Err(issue) => {
            println!(
                "content gate: the used region read failed: {}",
                issue.message
            );
            return ExitCode::FAILURE;
        }
    }
    // The non-Excel case must cost no COM read and answer distinctly from "no workbook".
    if let Some(app) = apps.iter().find(|app| !is_excel_app(app)) {
        let context = ReaderContext {
            app: Some(ReaderApp {
                id: Some(app.id.clone()),
                name: Some(app.label.clone()),
                ..ReaderApp::default()
            }),
            ..ReaderContext::default()
        };
        match reader.read(&context, None, None, None, None, None, &cancel) {
            Ok(ExcelContentRead::NotExcel) => {
                println!("content gate: a non-Excel app answers not-a-workspace")
            }
            Ok(_) => {
                println!("content gate: a non-Excel app answered content; the detection disagrees");
                return ExitCode::FAILURE;
            }
            Err(issue) => {
                println!("content gate: the non-Excel read failed: {}", issue.message);
                return ExitCode::FAILURE;
            }
        }
    } else {
        println!("content gate: no non-Excel app is running; the non-Excel case was not checked");
    }
    let (p50, p95) = percentiles(samples);
    println!(
        "content gate: read p50={:.1} ms p95={:.1} ms",
        millis(p50),
        millis(p95)
    );
    ExitCode::SUCCESS
}

/// Only cell nodes count against the cell cap; a range descriptor node rides beside them.
fn cell_node_count(nodes: &[contracts::ContentNode]) -> usize {
    nodes
        .iter()
        .filter(|node| node.kind == contracts::ContentKind::Cell)
        .count()
}

/// A digest of the document id, not the id itself: the probe prints no document path or name.
fn digest(id: &str) -> String {
    protocols::api::selection_hash(id, "", 0, 0, false)
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

fn percentiles(mut samples: Vec<Duration>) -> (Duration, Duration) {
    if samples.is_empty() {
        return (Duration::ZERO, Duration::ZERO);
    }
    samples.sort();
    let pick = |q: f64| {
        let index = ((q * samples.len() as f64).ceil() as usize)
            .saturating_sub(1)
            .min(samples.len() - 1);
        samples[index]
    };
    (pick(0.50), pick(0.95))
}

fn is_word_app(app: &RunningApp) -> bool {
    let id = app.id.to_ascii_lowercase();
    let leaf = id.rsplit(['\\', '/']).next().unwrap_or(&id);
    leaf == "winword.exe"
        || id.contains("microsoft.office.winword")
        || id == "com.microsoft.word"
        || app.label.eq_ignore_ascii_case("microsoft word")
        || app.label.eq_ignore_ascii_case("word")
}

/// A short description of an Excel read that never formats a node, so cell text can never reach
/// the gate's output through a diagnostic.
fn describe_excel_read(read: &ExcelContentRead) -> String {
    match read {
        ExcelContentRead::Cells(result) => format!("a cell page of {} cells", result.nodes.len()),
        ExcelContentRead::Empty => "an empty target".into(),
        ExcelContentRead::NoDocument => "no open workbook".into(),
        ExcelContentRead::NotExcel => "not Excel".into(),
    }
}

fn is_excel_app(app: &RunningApp) -> bool {
    let id = app.id.to_ascii_lowercase();
    let leaf = id.rsplit(['\\', '/']).next().unwrap_or(&id);
    leaf == "excel.exe"
        || id.contains("microsoft.office.excel")
        || id == "com.microsoft.excel"
        || app.label.eq_ignore_ascii_case("microsoft excel")
        || app.label.eq_ignore_ascii_case("excel")
}

/// Which browser the web gate targets.
#[cfg(windows)]
#[derive(Clone, Copy)]
enum LiveTextTarget {
    Auto,
    Chrome,
    Edge,
}

#[cfg(windows)]
impl LiveTextTarget {
    const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Chrome or Edge",
            Self::Chrome => "Chrome",
            Self::Edge => "Edge",
        }
    }

    fn matches(self, name: &str) -> bool {
        match self {
            Self::Auto => true,
            Self::Chrome => name == "Chrome",
            Self::Edge => name == "Edge",
        }
    }
}

/// The browser a foreground app names, if it is one of the two the gate knows.
#[cfg(windows)]
fn browser_name(app: &FocusedApp) -> Option<&'static str> {
    let id = app.id.as_deref().unwrap_or_default().to_ascii_lowercase();
    let leaf = id.rsplit(['\\', '/']).next().unwrap_or(&id);
    let name = app.name.as_deref().unwrap_or_default();
    if leaf == "chrome.exe"
        || id.contains("google.chrome")
        || name.eq_ignore_ascii_case("google chrome")
    {
        return Some("Chrome");
    }
    if leaf == "msedge.exe"
        || id.contains("microsoftedge")
        || id.contains("microsoft.edgemac")
        || name.eq_ignore_ascii_case("microsoft edge")
    {
        return Some("Edge");
    }
    None
}

/// Wait up to `seconds` for a browser to be the foreground app. The accessibility read refuses a
/// different app, and the command usually starts from a terminal, so the user has to bring the
/// browser forward anyway; polling here turns that into one clear message instead of a run of
/// refusals.
#[cfg(windows)]
fn wait_for_browser(
    driver: &dyn OsDriver,
    target: LiveTextTarget,
    seconds: u64,
) -> Option<(FocusedApp, &'static str)> {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Ok(app) = driver.focused_app()
            && let Some(name) = browser_name(&app)
            && target.matches(name)
        {
            return Some((app, name));
        }
        if Instant::now() >= deadline {
            return None;
        }
        wait(Duration::from_millis(100));
    }
}

#[cfg(windows)]
fn count_tree_nodes(node: &UiNode) -> usize {
    1 + node.children.iter().map(count_tree_nodes).sum::<usize>()
}

/// The live browser-read probe (#550): waits for Chrome or Edge in the foreground, then reads the
/// shared selection channel, its own text-pattern view and the bounded UI tree `--runs` times.
/// Prints counts, modes and timings only — never page text, the URL or the window title.
fn web_gate(args: Vec<String>) -> ExitCode {
    #[cfg(not(windows))]
    {
        let _ = args;
        println!("web gate: unsupported on this platform");
        ExitCode::FAILURE
    }
    #[cfg(windows)]
    {
        let mut runs = 10usize;
        let mut target = LiveTextTarget::Auto;
        let mut wait_seconds = 10u64;
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--runs" => match args.next().and_then(|value| value.parse().ok()) {
                    Some(value) => runs = value,
                    None => return usage(),
                },
                "--wait" => match args.next().and_then(|value| value.parse().ok()) {
                    Some(value) => wait_seconds = value,
                    None => return usage(),
                },
                "--app" => match args.next().as_deref() {
                    Some("chrome") => target = LiveTextTarget::Chrome,
                    Some("edge") => target = LiveTextTarget::Edge,
                    Some("auto") => target = LiveTextTarget::Auto,
                    _ => return usage(),
                },
                _ => return usage(),
            }
        }
        if runs == 0 || runs > 50 {
            eprintln!("web gate: --runs must be between 1 and 50");
            return usage();
        }
        if wait_seconds > 120 {
            eprintln!("web gate: --wait must be between 0 and 120 seconds");
            return usage();
        }
        web_gate_windows(target, runs, wait_seconds)
    }
}

#[cfg(windows)]
fn web_gate_windows(target: LiveTextTarget, runs: usize, wait_seconds: u64) -> ExitCode {
    let driver = current_driver();
    let Some((focused, name)) = wait_for_browser(driver.as_ref(), target, wait_seconds) else {
        println!(
            "web gate: {} was not in the foreground within {wait_seconds} s; bring its window \
             forward and rerun",
            target.label()
        );
        return ExitCode::FAILURE;
    };
    let Some(pid) = focused.pid else {
        println!("web gate: the foreground browser has no bound process");
        return ExitCode::FAILURE;
    };
    let Some(id) = focused.id.clone() else {
        println!("web gate: the foreground browser has no stable id to allow");
        return ExitCode::FAILURE;
    };
    // The driver reads only apps on Tweakie's allowlist. This diagnostic asks for one app for
    // its own process, the same way the user would allow the browser it is measuring.
    driver.set_allowed_apps(vec![id.clone()]);
    // Bind the tree reads to this process instance, as the product's foreground tree read does:
    // a reused pid and window handle after the browser exits must not read another process.
    let expected_started_at = match driver.process_identity(pid) {
        Ok(identity) => identity.and_then(|identity| identity.started_at),
        Err(error) => {
            println!("web gate: the driver could not read the browser's process identity: {error}");
            return ExitCode::FAILURE;
        }
    };
    println!("web gate: {name} is in the foreground (pid bound); runs={runs}");

    let probe = match web_probe::PatternProbe::new() {
        Ok(probe) => probe,
        Err(error) => {
            println!("web gate: the accessibility probe could not start: {error}");
            return ExitCode::FAILURE;
        }
    };
    let mut modes: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut pattern_present = false;
    let mut selection_samples = Vec::new();
    let mut pattern_samples = Vec::new();
    let mut tree_samples = Vec::new();
    let mut selection_with_text = 0usize;
    let mut selection_empty = 0usize;
    let mut selection_errors = 0usize;
    let mut shared_selected_chars = 0usize;
    let mut pattern_selected_chars = 0usize;
    let mut max_document_chars = 0usize;
    let mut tree_reads = 0usize;
    let mut tree_nodes = 0usize;
    let mut tree_chars = 0usize;
    let mut tree_truncated = false;
    let mut tree_errors = 0usize;
    for run in 1..=runs {
        let started = Instant::now();
        match driver.selected_text(Some(&focused)) {
            Ok(Some(text)) => {
                selection_with_text += 1;
                shared_selected_chars = shared_selected_chars.max(text.chars().count());
            }
            Ok(None) => selection_empty += 1,
            Err(error) => {
                selection_errors += 1;
                if run == 1 {
                    println!("web gate: the shared selection read failed: {error}");
                }
            }
        }
        selection_samples.push(started.elapsed());

        let started = Instant::now();
        let report = probe.probe(pid);
        pattern_samples.push(started.elapsed());
        *modes.entry(report.mode.label()).or_default() += 1;
        pattern_present |= report.mode.present();
        pattern_selected_chars = pattern_selected_chars.max(report.selected_chars);
        max_document_chars = max_document_chars.max(report.document_chars);
        if run == 1 && !report.detail.is_empty() {
            println!(
                "web gate: the text pattern probe reported an error: {}",
                report.detail
            );
        }

        let started = Instant::now();
        match driver.ui_tree(&UiTreeRequest {
            expected_pid: Some(pid),
            expected_window: focused.window,
            expected_started_at,
            ..UiTreeRequest::default()
        }) {
            Ok(root) => {
                tree_samples.push(started.elapsed());
                tree_reads += 1;
                let (text, truncated) = render_snapshot_tree(&root);
                tree_nodes = tree_nodes.max(count_tree_nodes(&root));
                tree_chars = tree_chars.max(text.chars().count());
                tree_truncated |= truncated;
            }
            Err(error) => {
                tree_errors += 1;
                if run == 1 {
                    println!("web gate: the bounded tree read failed: {error}");
                }
            }
        }
    }

    let modes = modes
        .iter()
        .map(|(mode, count)| format!("{mode} x{count}"))
        .collect::<Vec<_>>()
        .join(", ");
    println!(
        "web gate: focused element: {modes}; pattern selection up to {} chars, document up to {} \
         chars (probe cap {})",
        pattern_selected_chars,
        max_document_chars,
        web_probe::DOCUMENT_PROBE_CHARS
    );
    println!(
        "web gate: shared selection: text on {selection_with_text}/{runs} (up to {} chars), \
         empty or unreadable on {selection_empty}, errors {selection_errors}",
        shared_selected_chars
    );
    let (selection50, selection95) = percentiles(selection_samples);
    let (pattern50, pattern95) = percentiles(pattern_samples);
    println!(
        "web gate: selection p50={:.1} ms p95={:.1} ms; text pattern p50={:.1} ms p95={:.1} ms",
        millis(selection50),
        millis(selection95),
        millis(pattern50),
        millis(pattern95)
    );
    if tree_reads > 0 {
        let (tree50, tree95) = percentiles(tree_samples);
        println!(
            "web gate: tree: up to {tree_nodes} nodes, {tree_chars} rendered chars, \
             truncated={tree_truncated}, p50={:.1} ms p95={:.1} ms over {tree_reads}/{runs} \
             reads; errors {tree_errors}",
            millis(tree50),
            millis(tree95)
        );
    } else {
        println!("web gate: no bounded tree read succeeded ({tree_errors} errors)");
    }

    // The shipped adapter (#562), on the same captured browser: the gate proves the product path
    // and not only the probe. The read is bound to this process instance and window, as a capture
    // would be. Only modes, counts and timings are printed; never text or the URL.
    let context = ReaderContext {
        app: Some(ReaderApp {
            id: Some(id.clone()),
            name: Some(name.to_owned()),
            pid: Some(pid),
            window_title: focused.window_title.clone(),
        }),
        url: None,
        document_path: None,
        selection: None,
        platform: driver::Platform::Windows,
        live: Some(protocols::api::LiveHandle {
            app_id: Some(id),
            pid,
            window: focused.window,
            process_started_at: expected_started_at,
        }),
    };
    let product = protocols::api::LiveTextContentReader::new(Arc::clone(&driver));
    let started = Instant::now();
    let selection_read = product.read(
        &context,
        Some(protocols::api::LiveTextTarget::Selection),
        None,
        None,
        None,
        &Cancel::default(),
    );
    let selection_ms = started.elapsed();
    let started = Instant::now();
    let page_read = product.read(
        &context,
        Some(protocols::api::LiveTextTarget::Page),
        None,
        None,
        None,
        &Cancel::default(),
    );
    let page_ms = started.elapsed();
    println!(
        "web gate: product read: selection {} ({:.1} ms); page {} ({:.1} ms)",
        browser_read_summary(&selection_read),
        millis(selection_ms),
        browser_read_summary(&page_read),
        millis(page_ms)
    );
    // Continue the page once through the cursor it handed out, so the gate proves paging as well
    // as the first slice. The second slice is not counted as a fresh page read.
    if let Ok(protocols::api::LiveTextRead::Slice(slice)) = &page_read
        && let Some(next) = slice.next
    {
        let cursor = protocols::api::live_text_cursor(&slice.fingerprint, slice.target, next);
        let started = Instant::now();
        let continued = product.read(
            &context,
            None,
            None,
            Some(&cursor),
            None,
            &Cancel::default(),
        );
        println!(
            "web gate: product page cursor: {} ({:.1} ms)",
            browser_read_summary(&continued),
            millis(started.elapsed())
        );
    }
    let workspace_claimed = matches!(
        protocols::api::BrowserWorkspaceReader::new().read(&context),
        protocols::api::BrowserWorkspaceRead::Workspace(_)
    );
    println!("web gate: product workspace: claimed={workspace_claimed}");

    let (conclusion, readable) = web_conclusion(
        pattern_present,
        pattern_selected_chars,
        max_document_chars,
        tree_chars,
        shared_selected_chars,
    );
    println!("web gate: conclusion: {conclusion}");
    // When the probe can read document text, the shipped adapter must read it too: otherwise the
    // gate would pass on a channel the product path cannot use.
    let product_page_ok = matches!(page_read, Ok(protocols::api::LiveTextRead::Slice(_)));
    if readable && max_document_chars > 0 && !product_page_ok {
        println!(
            "web gate: the probe read document text but the product adapter did not; this run \
             does not prove the product read"
        );
        return ExitCode::FAILURE;
    }
    if readable {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// A count-only description of one product read: no text, URL, title or path.
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
fn browser_read_summary(read: &Result<protocols::api::LiveTextRead, Issue>) -> String {
    use protocols::api::LiveTextRead;
    match read {
        Ok(LiveTextRead::Slice(slice)) => format!(
            "slice {} of {} chars ({}-{}), redacted={}, truncated={}, continues={}",
            slice.text.chars().count(),
            slice.total_chars,
            slice.chunk_start,
            slice.chunk_end,
            slice.redacted,
            slice.truncated,
            slice.next.is_some()
        ),
        Ok(LiveTextRead::Empty) => "empty".into(),
        Ok(LiveTextRead::NotLive) => "not browser".into(),
        Err(issue) => format!("{:?}: {}", issue.kind, issue.message),
    }
}

/// The web gate's recommendation and whether any channel returned readable text. Success follows
/// text, not the mere presence of a channel: a text pattern that returns nothing does not hide a
/// working tree or shared selection, and it is not success by itself when every channel is empty.
/// Only the Windows gate calls it, but the tests pin the rule on every platform.
#[cfg(any(windows, test))]
fn web_conclusion(
    pattern_present: bool,
    pattern_selection_chars: usize,
    document_chars: usize,
    tree_chars: usize,
    shared_selection_chars: usize,
) -> (&'static str, bool) {
    let readable = pattern_selection_chars > 0
        || document_chars > 0
        || tree_chars > 0
        || shared_selection_chars > 0;
    let conclusion = if pattern_present && document_chars > 0 {
        "continue: the focused element exposes a text pattern and readable document text"
    } else if pattern_present && pattern_selection_chars > 0 {
        "degrade: a text pattern exposes selection text but no document text; only a selection \
         adapter is possible"
    } else if tree_chars > 0 {
        "degrade: the bounded tree returns text; page-level text is unverified"
    } else if shared_selection_chars > 0 {
        "degrade: only the shared selection read returns text"
    } else if pattern_present {
        "pause: a text pattern exists but returned no text from either its selection or its \
         document range, and no other channel returned text"
    } else {
        "pause: the browser exposes neither a text pattern nor readable tree text"
    };
    (conclusion, readable)
}

/// The probe's Gate policy: deny everything, so the first check is `NeedsAuthorization` and the
/// only way through is the explicit card the gate simulates.
struct GatePolicy;

impl ActionPolicyPort for GatePolicy {
    fn policy(&self) -> ActionPolicy {
        ActionPolicy::default()
    }

    fn set_stopped(&self, _stopped: bool) -> Result<(), Issue> {
        Ok(())
    }
}

/// The probe's audit sink: the gate exercises the authorization path, but a diagnostic run
/// leaves no audit file naming the app or the document behind.
struct GateAudit;

impl AuditPort for GateAudit {
    fn append(&self, _event: TraceEvent) -> Result<(), Issue> {
        Ok(())
    }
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
    /// Whether the daemon may read page bodies into its text ring (`remember_text`, #384).
    /// Off by default: the daemon never reads `settings.json`, so the app's switch cannot reach
    /// it; only an operator at launch may allow page text, like the capture allowlist.
    remember_text: bool,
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
        remember_text: env("TWEAKIE_PROBE_REMEMBER_TEXT").is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        }),
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--remember-text" => config.remember_text = true,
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
    let service = daemon_service(driver, config.allowed, config.remember_text);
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
    let mut daemon = ProbeDaemon::new(service, DebounceRules::default());
    // The launcher (the companion process) generates the token and passes it out of band; absent
    // or empty means fetch and freeze stay off and are never advertised. The value is never
    // logged. One launch bearer guards both post-capture paths.
    if let Some(token) = media_fetch_token(|key| std::env::var(key).ok()) {
        daemon = daemon.with_freeze(token.clone());
        daemon = daemon.with_media_fetch(token, MAX_MEDIA_CHUNK_BYTES);
    }
    Arc::new(daemon).run(listener);
}

/// `TWEAKIE_PROBE_MEDIA_TOKEN` enables media fetch; an empty value is treated as absent.
fn media_fetch_token(env: impl Fn(&str) -> Option<String>) -> Option<String> {
    env("TWEAKIE_PROBE_MEDIA_TOKEN").filter(|token| !token.is_empty())
}

/// The daemon's service around one driver: the Recorder and default-deny policy start first,
/// then the media store and readers. Kept separate from the listen loop so a live test can call
/// [`DaemonService::freeze`] and time it.
fn daemon_service(
    driver: Arc<dyn OsDriver>,
    allowed: Vec<String>,
    remember_text: bool,
) -> DaemonService {
    // Default-deny, exactly as the packet path does (#164, #177): the allowlist is applied to
    // the shared driver policy and the Recorder before anything starts capturing.
    driver.set_allowed_apps(allowed.clone());
    eprintln!(
        "probe: starting the Recorder for the daemon ({} allowed app(s))",
        allowed.len()
    );
    let recorder = Arc::new(Recorder::new(driver.clone()));
    // The daemon cannot see the app's `remember_text` switch, so page text is off unless the
    // operator allowed it at launch (`--remember-text`); screens and events are unaffected.
    recorder.set_text_ring_enabled(remember_text);
    recorder.set_allowed_apps(allowed);
    recorder.start();
    let manager = MediaManager::new(media_base()).with_ephemeral_budget(MEDIA_CAP_BYTES);
    // The WPS adapter serves both consumers: the document reader's position seam for an
    // already-open Writer/Spreadsheet/Presentation, and the PDF reader's page seam for a WPS PDF
    // view (command-line path plus the window's current/total label).
    let wps = Arc::new(WpsPositionProvider::new(driver.clone()));
    // Dedicated readers register here as their child issues land (#229–#236) and gain a live
    // provider. The web page reader (#230) is registered without a live provider: an anonymous
    // fetch or a local HTML file still produces usable content, and a login wall degrades to a
    // locator plus an issue. The PDF reader (#229) is registered with the WPS page provider
    // (#235); a PDF the context already names still yields its locator and page text, and a
    // contentless live report leaves the generic accessible-text fallback in place. The video
    // reader (#231) is registered without a CDP media-state or keyframe provider: a local
    // sidecar and the Windows SMTC position still work, a browser position joins when a
    // provider is attached, and no frame is extracted unless a caller enables it. The generic
    // reader stays last: it runs only when no specific reader produced evidence (#240).
    let readers = Arc::new(ReaderRegistry::new(vec![
        Arc::new(WebPageReader::new()),
        Arc::new(VideoReader::new()),
        Arc::new(AudioReader::new()),
        Arc::new(PdfReader::with_page_provider(wps.clone())),
        // The document reader (#233) parses the saved file and asks the Office COM (#234),
        // WPS (#235) and Notepad UIA (#236) adapters for the running editor's position and saved
        // state. All adapters are read-only and return no state when their app is not focused.
        // The generic reader stays last: it runs only when no specific reader produced evidence
        // (#240).
        Arc::new(DocumentReader::with_position_provider(Arc::new(
            LivePositionProviders::new(vec![
                Arc::new(OfficePositionProvider::new()),
                wps as Arc<dyn protocols::api::DocumentPositionProvider>,
                Arc::new(NotepadPositionProvider::new(driver.clone())),
            ]),
        ))),
        Arc::new(LiveTextReader::new(driver.clone())),
    ]));
    // The daemon's own Recorder feeds the text ring too (#384), but only when the launch
    // allowed page text. The sampler reads the settle value and switches live either way.
    let sampler = remember_text.then(|| {
        TextSampler::new(driver.clone(), readers.clone(), recorder.clone()).spawn(Cancel::default())
    });
    DaemonService {
        recorder,
        media: ambient_rt::api::media_port(Arc::new(std::sync::Mutex::new(manager))),
        driver,
        readers,
        _sampler: sampler,
        freeze_revision: Mutex::new(0),
    }
}

/// The daemon's capture implementation: a Recorder snapshot packaged by the Probe's context
/// extractor, with media stored through the injected port.
struct DaemonService {
    recorder: Arc<Recorder>,
    media: Arc<dyn MediaPort>,
    /// The same default-deny driver the Recorder uses; readers may read the focused app but never
    /// take a second screenshot.
    driver: Arc<dyn OsDriver>,
    readers: Arc<ReaderRegistry>,
    /// The stable-page sampler (#384) when `--remember-text` allowed one. Dropping the service
    /// stops it.
    _sampler: Option<TextSamplerHandle>,
    /// The newest freeze policy revision applied. A freeze built on an older policy is stale and
    /// is refused before it reads anything (spec §6). The lock also keeps two freezes from
    /// interleaving their policy with each other's capture.
    freeze_revision: Mutex<u64>,
}

/// Why a freeze may not read, decided before any sensor is touched (spec §6): a policy revision
/// older than the one already applied is stale, a pause the request asked to honour holds the
/// look, and an unknown pause state fails closed exactly as the Recorder's own check does.
fn freeze_refusal(
    policy: &CapturePolicySnapshot,
    applied: u64,
    pause: driver::Result<Option<PauseReason>>,
) -> Option<Issue> {
    if policy.revision < applied {
        return Some(Issue::new(
            IssueKind::Expired,
            format!(
                "freeze refused: policy revision {} is older than the applied revision {applied}",
                policy.revision
            ),
        ));
    }
    if !policy.respect_pause {
        return None;
    }
    match pause {
        Ok(None) => None,
        Ok(Some(reason)) => Some(Issue::new(
            IssueKind::PermissionDenied,
            format!("capture is paused for privacy ({reason:?}); the freeze was not taken"),
        )),
        // An unreadable pause state is the same kind of refusal as a pause: the client must
        // not fall back to a local look, which would capture exactly what this check could not
        // clear (F8).
        Err(error) => Some(Issue::new(
            IssueKind::PermissionDenied,
            format!("the freeze fails closed: the capture pause state is unavailable ({error})"),
        )),
    }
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
            // The daemon's transport advertises fetch once a launch token is configured.
            media_fetch: false,
            max_media_chunk_bytes: 0,
            freeze: false,
            issues: vec![],
        }
    }

    fn supports_freeze(&self) -> bool {
        true
    }

    fn freeze(&self, request: &FreezeRequest, _now: SystemTime) -> FreezeResponse {
        let empty = |issue: Issue| FreezeResponse {
            request_id: request.request_id.clone(),
            payload: ContextPayload::default(),
            screen: None,
            issues: vec![issue],
            live: None,
            screenshot_display: None,
        };
        // One freeze at a time: the policy must not change between applying it and the capture
        // that has to honour it.
        let mut applied = self
            .freeze_revision
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(issue) = freeze_refusal(&request.policy, *applied, self.driver.capture_pause())
        {
            return empty(issue);
        }
        // The caller sends its allowlist (Settings owns it), so
        // this is the whole policy the look must obey. The Recorder clears what it held under a
        // revision it had not seen, so pixels and text from the old policy cannot enter the clip.
        self.recorder.set_allowed_apps(request.policy.allow.clone());
        *applied = request.policy.revision;
        // Body text is not read here (spec §3.0): the caller reads it beside this freeze. The
        // image is stored as today's ask stores it; the caller re-decides its reason and consent
        // once the body and its rule table are known.
        // The capture also samples the process/window binding, so the client's readers can keep
        // reading this window after its own panel takes focus (#418).
        let mut sense = probe::api::LocalSense::new(self.driver.as_ref());
        if !request.screenshot {
            // A deferred capture (#605) reads the sensors and the display under the cursor only.
            sense = sense.without_screenshot();
        }
        let scene = sense.capture_scene(
            &mut || Some(self.recorder.snapshot(Duration::from_secs(600))),
            &mut |_| {},
        );
        let live = scene.live.as_ref().map(|live| live.to_target());
        let (packet, clip) = scene.into_parts();
        // The caller sent its effective allowlist in `request.policy.allow`; an app outside it
        // (or one that could not be identified) is excluded, so the store fails closed. The key
        // normalization is the UI's own (`common::app_key`): otherwise a stored path form or
        // surrounding whitespace could pass recording and fail this freeze, or the reverse.
        let app_allowed = packet.app_id.as_deref().is_some_and(|id| {
            let key = common::app_key(id);
            !key.is_empty()
                && request
                    .policy
                    .allow
                    .iter()
                    .any(|allowed| common::app_key(allowed) == key)
        });
        let capture = probe::api::CapturePolicy {
            paused: false,
            app_excluded: !app_allowed,
            frontmost_app: packet.app_id.as_deref(),
        };
        let (image, image_issues) = image_part(
            &packet,
            self.media.as_ref(),
            &capture,
            ImageReason::TextTooShort,
            ImageConsent::Fallback,
            SCREENSHOT_TTL,
        );
        let clip = clip.unwrap_or_default();
        let mut payload = assemble_payload(&packet, &clip, None, image);
        for issue in &image_issues {
            if !payload.sensors.capture_issues.contains(&issue.message) {
                payload.sensors.capture_issues.push(issue.message.clone());
            }
        }
        let screen = payload.image.as_ref().map(|image| ScreenMeta {
            display: image.display,
            width: image.width,
            height: image.height,
        });
        FreezeResponse {
            request_id: request.request_id.clone(),
            payload,
            screen,
            issues: image_issues,
            live,
            screenshot_display: packet.screenshot_display,
        }
    }

    fn read_media(
        &self,
        id: &MediaId,
        offset: u64,
        max_bytes: usize,
        now: SystemTime,
    ) -> (Option<MediaRead>, Vec<Issue>) {
        self.media.read_ephemeral(id, offset, max_bytes, now)
    }

    fn lease_media(
        &self,
        id: &MediaId,
        now: SystemTime,
        ttl: Duration,
    ) -> (Option<LeaseId>, Vec<Issue>) {
        self.media.lease_ephemeral(id, now, ttl)
    }

    fn release_media(&self, lease: &LeaseId) -> Vec<Issue> {
        self.media.release_ephemeral(lease)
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
            self.media.as_ref(),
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

/// The daemon's ephemeral media budget: 256 MiB, passed to the media manager because its own
/// default is 32 MiB. The store is memory-only; nothing is written to disk.
const MEDIA_CAP_BYTES: u64 = 256 * 1024 * 1024;

/// Where the daemon's media manager lives: a dedicated subtree of the OS data directory, so it
/// can never share another component's database or artifact root. The manager creates nothing
/// until a persistent API is used, and the daemon only uses the memory side.
fn media_base() -> PathBuf {
    media_base_from(|key| std::env::var_os(key))
}

fn media_base_from(env: impl Fn(&str) -> Option<OsString>) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(root) = env("APPDATA").filter(|value| !value.is_empty()) {
            return PathBuf::from(root).join("app.tweakie").join("probe");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = env("HOME").filter(|value| !value.is_empty()) {
            return PathBuf::from(home).join("Library/Application Support/app.tweakie/probe");
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(root) = env("XDG_DATA_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
        {
            return root.join("tweakie").join("probe");
        }
        if let Some(home) = env("HOME").filter(|value| !value.is_empty()) {
            return PathBuf::from(home).join(".local/share/tweakie/probe");
        }
    }
    std::env::temp_dir().join("tweakie-probe")
}

/// The live stale-reference gate: snapshots the window in front, snapshots it again so the first
/// reference expires, and reads through that old reference; then reads the same reference against
/// a store with no snapshot. Prints snapshot ids, line counts and the recovery answer only, never
/// a window title, node name or text.
fn desktop_ref(args: Vec<String>) -> ExitCode {
    if let Some(arg) = args.first() {
        eprintln!("desktop gate: unknown argument {arg:?}");
        return usage();
    }
    let driver = current_driver();
    let app = match driver.focused_app() {
        Ok(app) => app,
        Err(error) => {
            println!("desktop gate: the driver could not name the app in front: {error}");
            return ExitCode::FAILURE;
        }
    };
    let (Some(app_id), Some(pid)) = (app.id.clone(), app.pid) else {
        println!("desktop gate: the app in front exposes no stable id and process id");
        return ExitCode::FAILURE;
    };
    // The tools see the same default-deny policy as the app, with only the window in front.
    driver.set_allowed_apps(vec![app_id.clone()]);
    let started_at = match driver.process_identity(pid) {
        Ok(identity) => identity.and_then(|identity| identity.started_at),
        Err(error) => {
            println!("desktop gate: the driver could not read the process identity: {error}");
            return ExitCode::FAILURE;
        }
    };
    let binding = DesktopBinding {
        app_id: Some(app_id),
        pid,
        window: app.window,
        started_at,
    };
    let cancel = Cancel::default();
    let tools = DesktopTools::new(
        driver.clone(),
        driver.capture_policy(),
        Some(binding.clone()),
        Arc::new(SnapshotStore::new()),
    );
    let Some((first, node)) = take_desktop_snapshot(&tools, &cancel, 1) else {
        return ExitCode::FAILURE;
    };
    let Some((second, _)) = take_desktop_snapshot(&tools, &cancel, 2) else {
        return ExitCode::FAILURE;
    };
    if second == first {
        println!("desktop gate: the second snapshot reused the first id {first}");
        return ExitCode::FAILURE;
    }
    let reference = NodeRef {
        snapshot: SnapshotId(first.clone()),
        node: NodeId(node),
    };
    let expired = read_desktop_ref(&tools, &cancel, &reference);
    let Some(recovered) = recovered_snapshot(&expired) else {
        println!(
            "desktop gate: reading through the expired reference did not recover{}",
            issue_list(&expired)
        );
        return ExitCode::FAILURE;
    };
    println!(
        "desktop gate: snapshot {first} expired by {second}; the read re-read the node in \
         {recovered} ({}; issues {})",
        if recovered == second {
            "the current snapshot"
        } else {
            "a fresh snapshot"
        },
        issue_kinds(&expired)
    );
    // The same reference against a store that holds no snapshot takes the other expiry branch.
    let fresh = DesktopTools::new(
        driver.clone(),
        driver.capture_policy(),
        Some(binding),
        Arc::new(SnapshotStore::new()),
    );
    let absent = read_desktop_ref(&fresh, &cancel, &reference);
    let Some(recovered) = recovered_snapshot(&absent) else {
        println!(
            "desktop gate: reading with no current snapshot did not recover{}",
            issue_list(&absent)
        );
        return ExitCode::FAILURE;
    };
    println!(
        "desktop gate: no current snapshot; the read re-read the node in {recovered} \
         (issues {})",
        issue_kinds(&absent)
    );
    ExitCode::SUCCESS
}

/// The live node-actions gate: snapshots the window in front and prints, per interactive role,
/// how many nodes report each action. Counts only — never a name, value or window title.
fn node_actions(args: Vec<String>) -> ExitCode {
    if let Some(arg) = args.first() {
        eprintln!("node actions gate: unknown argument {arg:?}");
        return usage();
    }
    let Some(root) = foreground_tree("node actions gate") else {
        return ExitCode::FAILURE;
    };
    let mut stats: BTreeMap<String, [usize; 9]> = BTreeMap::new();
    let mut totals = ActionTotals::default();
    count_actions(&root, &mut stats, &mut totals);
    println!(
        "node actions gate: {} nodes, truncated {}, {} interactive, {} report actions, {} unaddressable",
        totals.nodes,
        if totals.truncated { "yes" } else { "no" },
        totals.interactive,
        totals.with_actions,
        totals.unaddressable
    );
    for (role, counts) in &stats {
        let mut line = format!("node actions gate: {role} {} nodes", counts[0]);
        for (index, (code, _)) in ACTION_CODES.iter().enumerate() {
            let count = counts[index + 1];
            if count > 0 {
                line.push_str(&format!(", {code} {count}"));
            }
        }
        println!("{line}");
    }
    if totals.misreported > 0 {
        println!(
            "node actions gate: {} non-interactive nodes report actions; they must report none",
            totals.misreported
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[derive(Default)]
struct ActionTotals {
    nodes: usize,
    interactive: usize,
    with_actions: usize,
    unaddressable: usize,
    misreported: usize,
    truncated: bool,
}

fn count_actions(
    node: &UiNode,
    stats: &mut BTreeMap<String, [usize; 9]>,
    totals: &mut ActionTotals,
) {
    totals.nodes += 1;
    totals.truncated |= node.truncated;
    // Count exactly what the snapshot would mark, so the gate cannot disagree with the line it
    // validates: no usable identity, a fallback, or an id the renderer refuses to print.
    if protocols::api::render_snapshot_line(node)
        .is_some_and(|line| line.starts_with("(unaddressable)"))
    {
        totals.unaddressable += 1;
    }
    if node.role.is_interactive() {
        totals.interactive += 1;
        if !node.actions.is_empty() {
            totals.with_actions += 1;
        }
        let counts = stats.entry(format!("{:?}", node.role)).or_insert([0; 9]);
        counts[0] += 1;
        for action in &node.actions {
            counts[action_index(*action) + 1] += 1;
        }
    } else if !node.actions.is_empty() {
        totals.misreported += 1;
    }
    for child in &node.children {
        count_actions(child, stats, totals);
    }
}

/// One ordered table for the action counters: the label a bucket prints and the bucket a kind
/// counts into cannot drift apart. `counts[0]` is the node count, so a kind's bucket is its
/// index plus one.
const ACTION_CODES: [(&str, NodeActionKind); 8] = [
    ("invoke", NodeActionKind::Invoke),
    ("value", NodeActionKind::Value),
    ("toggle", NodeActionKind::Toggle),
    ("select", NodeActionKind::Select),
    ("expand", NodeActionKind::Expand),
    ("collapse", NodeActionKind::Collapse),
    ("scroll", NodeActionKind::Scroll),
    ("text", NodeActionKind::Text),
];

fn action_index(action: NodeActionKind) -> usize {
    ACTION_CODES
        .iter()
        .position(|(_, kind)| *kind == action)
        .expect("every action kind has a bucket")
}

/// The live node-state gate: snapshots the window in front and prints, per interactive role,
/// how many nodes report each state facet. Counts only — never a name, value or window title.
fn node_state(args: Vec<String>) -> ExitCode {
    if let Some(arg) = args.first() {
        eprintln!("node state gate: unknown argument {arg:?}");
        return usage();
    }
    let Some(root) = foreground_tree("node state gate") else {
        return ExitCode::FAILURE;
    };
    let mut stats: BTreeMap<String, [usize; 5]> = BTreeMap::new();
    let mut totals = StateTotals::default();
    count_states(&root, &mut stats, &mut totals);
    println!(
        "node state gate: {} nodes, truncated {}, {} interactive, {} report state",
        totals.nodes,
        if totals.truncated { "yes" } else { "no" },
        totals.interactive,
        totals.with_state
    );
    for (role, counts) in &stats {
        let mut line = format!("node state gate: {role} {} nodes", counts[0]);
        for (index, code) in ["selected", "expanded", "toggled", "value"]
            .iter()
            .enumerate()
        {
            let count = counts[index + 1];
            if count > 0 {
                line.push_str(&format!(", {code} {count}"));
            }
        }
        println!("{line}");
    }
    if totals.misreported > 0 {
        println!(
            "node state gate: {} non-interactive nodes report state; they must report none",
            totals.misreported
        );
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[derive(Default)]
struct StateTotals {
    nodes: usize,
    interactive: usize,
    with_state: usize,
    misreported: usize,
    truncated: bool,
}

fn count_states(node: &UiNode, stats: &mut BTreeMap<String, [usize; 5]>, totals: &mut StateTotals) {
    totals.nodes += 1;
    totals.truncated |= node.truncated;
    let facets = [
        node.state.selected.is_some(),
        node.state.expanded.is_some(),
        node.state.toggled.is_some(),
        node.state.value.is_some(),
    ];
    if node.role.is_interactive() {
        totals.interactive += 1;
        if facets.iter().any(|known| *known) {
            totals.with_state += 1;
        }
        let counts = stats.entry(format!("{:?}", node.role)).or_insert([0; 5]);
        counts[0] += 1;
        for (index, known) in facets.iter().enumerate() {
            if *known {
                counts[index + 1] += 1;
            }
        }
    } else if facets.iter().any(|known| *known) {
        totals.misreported += 1;
    }
    for child in &node.children {
        count_states(child, stats, totals);
    }
}

/// The foreground app's accessibility tree, with that app allowed for this read. Prints the
/// reason and returns `None` when the binding or the read fails.
fn foreground_tree(gate: &str) -> Option<UiNode> {
    let driver = current_driver();
    let app = match driver.focused_app() {
        Ok(app) => app,
        Err(error) => {
            println!("{gate}: the driver could not name the app in front: {error}");
            return None;
        }
    };
    let (Some(app_id), Some(pid)) = (app.id.clone(), app.pid) else {
        println!("{gate}: the app in front exposes no stable id and process id");
        return None;
    };
    driver.set_allowed_apps(vec![app_id]);
    let started_at = match driver.process_identity(pid) {
        Ok(identity) => identity.and_then(|identity| identity.started_at),
        Err(error) => {
            println!("{gate}: the driver could not read the process identity: {error}");
            return None;
        }
    };
    let request = UiTreeRequest {
        expected_pid: Some(pid),
        expected_window: app.window,
        expected_started_at: started_at,
        ..UiTreeRequest::default()
    };
    match driver.ui_tree(&request) {
        Ok(root) => Some(root),
        Err(error) => {
            println!("{gate}: the tree read failed: {error}");
            None
        }
    }
}

fn desktop_call(id: &str, tool: TweakieTool) -> ToolCall {
    ToolCall {
        id: ToolCallId(id.into()),
        tool,
    }
}

/// One snapshot and the first node it addresses; `None` after printing why it failed.
fn take_desktop_snapshot(
    tools: &DesktopTools,
    cancel: &Cancel,
    ordinal: usize,
) -> Option<(String, String)> {
    let result = tools.call(
        &desktop_call(
            &format!("desktop-snapshot-{ordinal}"),
            TweakieTool::DesktopSnapshot {
                scope: SnapshotScope::Foreground,
                background: false,
            },
        ),
        cancel,
    );
    let Some(text) = tool_text(&result) else {
        println!(
            "desktop gate: snapshot {ordinal} returned no text evidence{}",
            issue_list(&result)
        );
        return None;
    };
    let Some(id) = snapshot_id_of(text) else {
        println!("desktop gate: snapshot {ordinal} has no id line");
        return None;
    };
    let Some(node) = first_addressable_node(text) else {
        println!(
            "desktop gate: snapshot {ordinal} addresses no node; use a window with identities"
        );
        return None;
    };
    println!(
        "desktop gate: snapshot {ordinal} {id}, {} lines, {} issues",
        text.lines().count(),
        result.issues.len()
    );
    Some((id, node))
}

fn read_desktop_ref(tools: &DesktopTools, cancel: &Cancel, reference: &NodeRef) -> ToolResult {
    tools.call(
        &desktop_call(
            "desktop-read",
            TweakieTool::DesktopRead {
                reference: reference.clone(),
                background: false,
            },
        ),
        cancel,
    )
}

fn tool_text(result: &ToolResult) -> Option<&str> {
    match &result.bundle.evidence.first()?.content {
        EvidenceContent::Text(text) => Some(text),
        _ => None,
    }
}

fn snapshot_id_of(text: &str) -> Option<String> {
    text.lines()
        .next()?
        .strip_prefix("snapshot ")?
        .split_whitespace()
        .next()
        .map(str::to_owned)
}

/// The id of the first line that offers a reference (`(unaddressable)` lines offer none).
fn first_addressable_node(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (id, _) = line.trim_start().strip_prefix('[')?.split_once(']')?;
        (id != "-").then(|| id.to_owned())
    })
}

/// The snapshot id a recovered read names, or `None` when the result is not that recovery.
fn recovered_snapshot(result: &ToolResult) -> Option<String> {
    if recovery_blocked(result.action.is_some(), &result.issues) {
        return None;
    }
    let first = tool_text(result)?.lines().next()?;
    let rest = first.strip_prefix("snapshot ")?;
    if !rest.contains("the earlier reference expired; this node was re-read there") {
        return None;
    }
    rest.split_whitespace().next().map(str::to_owned)
}

/// A downgrade is a successful recovery with a partial tree or capped text, not a refusal; any
/// other issue, or an action, means the read did not recover.
fn recovery_blocked(action: bool, issues: &[Issue]) -> bool {
    action
        || issues
            .iter()
            .any(|issue| issue.kind != IssueKind::Downgraded)
}

fn issue_list(result: &ToolResult) -> String {
    if result.issues.is_empty() {
        return String::new();
    }
    format!(": {}", issue_kinds(result))
}

fn issue_kinds(result: &ToolResult) -> String {
    if result.issues.is_empty() {
        return "none".into();
    }
    result
        .issues
        .iter()
        .map(|issue| format!("{:?}", issue.kind))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Replays a saved look timeline: every silence names its layer, every bubble says why it spoke
/// then. The file is metadata only, so the replay needs no capture, model or network.
fn look_replay(args: Vec<String>) -> ExitCode {
    let Some(path) = args.first() else {
        return usage();
    };
    if args.len() > 1 {
        return usage();
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("probe-cli: could not read {path}: {error}");
            return ExitCode::FAILURE;
        }
    };
    let observations = match decode_timeline(&text) {
        Ok(observations) => observations,
        Err(error) => {
            eprintln!("probe-cli: {error}");
            return ExitCode::FAILURE;
        }
    };
    print!("{}", render_replay(&LookReplay::new(&observations)));
    ExitCode::SUCCESS
}

/// Summarizes a saved tool-call timeline: outcomes and latencies per tool, write conflicts,
/// undo coverage and the authorization cards. Metadata only, like the file it reads.
fn tool_summary(args: Vec<String>) -> ExitCode {
    let Some(path) = args.first() else {
        return usage();
    };
    if args.len() > 1 {
        return usage();
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            eprintln!("probe-cli: could not read {path}: {error}");
            return ExitCode::FAILURE;
        }
    };
    let events = match decode_tool_calls(&text) {
        Ok(events) => events,
        Err(error) => {
            eprintln!("probe-cli: {error}");
            return ExitCode::FAILURE;
        }
    };
    println!("tool calls: {} retained lines", events.len());
    print!("{}", render_tool_calls(&summarize_tool_calls(&events)));
    ExitCode::SUCCESS
}

/// Samples intrusiveness outside the runner (#553): for `--seconds`, count foreground changes,
/// pointer moves and visible modal dialogs while the user works normally. Listen-only: the
/// watches never change focus or the pointer, no key is blocked, and only counts are printed.
/// `--pid` narrows the modal count to one app; otherwise the app in front at the start is used.
fn intrusion(args: Vec<String>) -> ExitCode {
    let mut seconds = 10u64;
    let mut pid: Option<u32> = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--seconds" => match args.next().and_then(|value| value.parse().ok()) {
                Some(value) => seconds = value,
                None => return usage(),
            },
            "--pid" => match args.next().and_then(|value| value.parse().ok()) {
                Some(value) => pid = Some(value),
                None => return usage(),
            },
            _ => return usage(),
        }
    }
    if seconds == 0 || seconds > 600 {
        eprintln!("intrusion: --seconds must be between 1 and 600");
        return usage();
    }
    let driver = current_driver();
    let focus = Arc::new(AtomicUsize::new(0));
    let moves = Arc::new(AtomicUsize::new(0));
    let counter = focus.clone();
    let focus_watch = driver.watch_focus(Arc::new(move |_pid| {
        counter.fetch_add(1, Ordering::Relaxed);
    }));
    let counter = moves.clone();
    let motion_watch = driver.watch_motion(Arc::new(move || {
        counter.fetch_add(1, Ordering::Relaxed);
    }));
    if focus_watch.is_err() && motion_watch.is_err() {
        println!("intrusion: the driver cannot watch focus or the pointer");
        return ExitCode::FAILURE;
    }
    let target = pid.or_else(|| driver.focused_app().ok().and_then(|app| app.pid));
    println!("intrusion: sampling {seconds} s; work as usual");
    std::thread::sleep(Duration::from_secs(seconds));
    // No app means no count: a session-wide fallback would attribute other apps' dialogs.
    let modal = target.and_then(|pid| driver.modal_dialogs(Some(pid)).ok());
    let show = |count: Option<usize>| count.map_or_else(|| "unknown".into(), |n| n.to_string());
    println!(
        "intrusion: focus_changes={} cursor_moves={} modal_dialogs={}",
        show(
            focus_watch
                .as_ref()
                .ok()
                .map(|_| focus.load(Ordering::Relaxed))
        ),
        show(
            motion_watch
                .as_ref()
                .ok()
                .map(|_| moves.load(Ordering::Relaxed))
        ),
        show(modal),
    );
    if let Ok(watch) = focus_watch {
        let _ = driver.unwatch_focus(watch);
    }
    if let Ok(watch) = motion_watch {
        let _ = driver.unwatch_motion(watch);
    }
    ExitCode::SUCCESS
}

fn usage() -> ExitCode {
    eprintln!(
        "usage: probe-cli [--screenshot <out.jpg>] [--ui-tree] [--ui-tree-evidence] \
         [--attention <seconds>] [--allow <app-id>]... [--stop-recorder]\n\
         \x20      probe-cli daemon [--port <port>] [--allow <stable-id>]... [--remember-text]\n\
         \x20      probe-cli word-gate [--replacement <text>] [--runs <1-15>] [--accept]\n\
         \x20      probe-cli workspace-gate [--app word|excel] [--runs <1-50>]\n\
         \x20      probe-cli content-gate [--app word|excel|wps] [--runs <1-50>]\n\
         \x20      probe-cli web-gate [--app chrome|edge|auto] [--runs <1-50>] \
         [--wait <0-120>]\n\
         \x20      probe-cli desktop-ref\n\
         \x20      probe-cli node-actions\n\
         \x20      probe-cli node-state\n\
         \x20      probe-cli look-replay <timeline.jsonl>\n\
         \x20      probe-cli tool-summary <events.jsonl>\n\
         \x20      probe-cli intrusion [--seconds <1-600>] [--pid <pid>]"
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

    #[test]
    fn the_web_gate_concludes_from_readable_text() {
        assert!(web_conclusion(true, 0, 409, 0, 0).0.starts_with("continue"));
        // A pattern that returns nothing does not hide a working tree or shared selection.
        let (tree, ok) = web_conclusion(true, 0, 0, 100, 0);
        assert!(tree.contains("tree") && ok, "{tree}");
        let (shared, ok) = web_conclusion(true, 0, 0, 0, 120);
        assert!(shared.contains("shared selection") && ok, "{shared}");
        // When every channel is empty, the gate pauses and reports failure.
        let (pause, ok) = web_conclusion(true, 0, 0, 0, 0);
        assert!(pause.starts_with("pause") && !ok, "{pause}");
        let (none, ok) = web_conclusion(false, 0, 0, 0, 0);
        assert!(none.starts_with("pause") && !ok, "{none}");
    }

    #[test]
    fn the_product_read_summary_carries_counts_only() {
        use protocols::api::{
            LiveTextChannel, LiveTextDocument, LiveTextRead, LiveTextSlice, LiveTextTarget,
        };
        let slice = LiveTextSlice {
            channel: LiveTextChannel::Web,
            document: LiveTextDocument {
                id: "web:abc".into(),
                label: Some("Notes".into()),
            },
            target: LiveTextTarget::Page,
            total_chars: 4_096,
            chunk_start: 0,
            chunk_end: 1_500,
            text: "secret page text".into(),
            redacted: true,
            fingerprint: "f".repeat(40),
            hash: "sha1:abc".into(),
            truncated: false,
            next: Some(1_500),
        };
        let summary = browser_read_summary(&Ok(LiveTextRead::Slice(Box::new(slice))));
        assert!(summary.contains("16 of 4096 chars"), "{summary}");
        assert!(summary.contains("redacted=true") && summary.contains("continues=true"));
        assert!(!summary.contains("secret"), "{summary}");
        assert!(!summary.contains("Notes"), "{summary}");
        let refused = browser_read_summary(&Err(Issue::new(
            IssueKind::Unsupported,
            "the focused element is a password field; nothing was read",
        )));
        assert!(refused.contains("Unsupported") && refused.contains("password"));
    }

    #[cfg(windows)]
    #[test]
    fn the_web_gate_names_both_browsers_by_path_or_display_name() {
        let by_path = |path: &str| FocusedApp {
            id: Some(path.into()),
            ..FocusedApp::default()
        };
        let by_name = |name: &str| FocusedApp {
            name: Some(name.into()),
            ..FocusedApp::default()
        };
        assert_eq!(
            browser_name(&by_path(
                r"C:\Program Files\Google\Chrome\Application\chrome.exe"
            )),
            Some("Chrome")
        );
        assert_eq!(
            browser_name(&by_path(
                "C:\\Program Files (x86)\\Microsoft\\Edge\\msedge.exe"
            )),
            Some("Edge")
        );
        assert_eq!(browser_name(&by_name("Google Chrome")), Some("Chrome"));
        assert_eq!(browser_name(&by_name("Microsoft Edge")), Some("Edge"));
        assert_eq!(
            browser_name(&by_path(r"C:\Program Files\Mozilla Firefox\firefox.exe")),
            None
        );
        assert_eq!(browser_name(&by_name("Windows Terminal")), None);
        assert_eq!(browser_name(&FocusedApp::default()), None);
    }

    #[cfg(windows)]
    #[test]
    fn the_web_gate_counts_every_tree_node() {
        let leaf = UiNode {
            children: vec![UiNode::default(), UiNode::default()],
            ..UiNode::default()
        };
        let root = UiNode {
            children: vec![UiNode::default(), leaf],
            ..UiNode::default()
        };
        assert_eq!(count_tree_nodes(&root), 5);
        assert_eq!(count_tree_nodes(&UiNode::default()), 1);
    }

    #[test]
    fn every_action_counts_into_the_bucket_its_label_prints() {
        for (index, (_, kind)) in ACTION_CODES.iter().enumerate() {
            assert_eq!(action_index(*kind), index);
        }
    }

    #[test]
    fn a_truncated_proposal_diff_is_not_a_refusal() {
        let truncated = [Issue::new(
            IssueKind::Downgraded,
            "the diff was cut at its size limit",
        )];
        assert!(
            proposal_refusal(&truncated).is_none(),
            "a bounded diff still names a proposal an apply could use"
        );
        let refused = [
            Issue::new(IssueKind::Downgraded, "the diff was cut"),
            Issue::new(IssueKind::Unsupported, "the cell is read-only"),
        ];
        assert_eq!(
            proposal_refusal(&refused).map(|issue| issue.kind),
            Some(IssueKind::Unsupported),
            "a real refusal beside a truncation is still reported"
        );
        assert!(proposal_refusal(&[]).is_none());
    }

    #[test]
    fn the_reported_diff_size_skips_the_receipt_header() {
        let receipt = "schema: x\nproposal.id: proposal-1\neffects: none\ndiff:\n-a\n+b\n";
        assert_eq!(
            receipt_diff_chars(receipt),
            6,
            "only the lines after the marker are counted"
        );
        assert_eq!(receipt_diff_chars("schema: x\n"), 0);
    }

    #[test]
    fn the_node_actions_gate_counts_only_interactive_roles() {
        let mut root = UiNode {
            role: driver::UiRole::Window,
            ..UiNode::default()
        };
        root.children = vec![
            UiNode {
                role: driver::UiRole::Button,
                actions: vec![NodeActionKind::Invoke],
                ..UiNode::default()
            },
            UiNode {
                role: driver::UiRole::StaticText,
                actions: vec![NodeActionKind::Value],
                ..UiNode::default()
            },
        ];
        let mut stats = BTreeMap::new();
        let mut totals = ActionTotals::default();
        count_actions(&root, &mut stats, &mut totals);
        assert_eq!(totals.nodes, 3);
        assert_eq!(totals.interactive, 1);
        assert_eq!(totals.with_actions, 1);
        assert_eq!(
            totals.misreported, 1,
            "a non-interactive node must not report actions"
        );
        assert_eq!(stats["Button"], [1, 1, 0, 0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn the_node_state_gate_counts_only_interactive_roles() {
        let mut root = UiNode {
            role: driver::UiRole::Window,
            ..UiNode::default()
        };
        root.children = vec![
            UiNode {
                role: driver::UiRole::CheckBox,
                state: driver::NodeState {
                    selected: Some(true),
                    toggled: Some(driver::ToggleState::On),
                    ..driver::NodeState::default()
                },
                ..UiNode::default()
            },
            UiNode {
                role: driver::UiRole::Button,
                state: driver::NodeState {
                    expanded: Some(driver::ExpandedState::Collapsed),
                    ..driver::NodeState::default()
                },
                ..UiNode::default()
            },
            UiNode {
                role: driver::UiRole::StaticText,
                state: driver::NodeState {
                    value: Some("held".into()),
                    ..driver::NodeState::default()
                },
                ..UiNode::default()
            },
        ];
        let mut stats = BTreeMap::new();
        let mut totals = StateTotals::default();
        count_states(&root, &mut stats, &mut totals);
        assert_eq!(totals.nodes, 4);
        assert_eq!(totals.interactive, 2);
        assert_eq!(totals.with_state, 2);
        assert_eq!(
            totals.misreported, 1,
            "a non-interactive node must not report state"
        );
        assert_eq!(stats["CheckBox"], [1, 1, 0, 1, 0]);
        assert_eq!(stats["Button"], [1, 0, 1, 0, 0]);
    }

    #[test]
    fn a_downgraded_desktop_recovery_is_not_a_failure() {
        let downgraded = Issue::new(IssueKind::Downgraded, "the tree was truncated");
        assert!(!recovery_blocked(false, &[downgraded]));
        assert!(recovery_blocked(
            false,
            &[Issue::new(IssueKind::Expired, "the node is gone")]
        ));
        assert!(
            recovery_blocked(true, &[]),
            "a dispatched action is never a read recovery"
        );
    }

    #[test]
    fn the_desktop_gate_reads_the_snapshot_id_and_the_first_addressable_line() {
        let text = "snapshot snap-1\n(unaddressable) Pane\n  [uia-rt:2.1] Button \"Save\"\n";
        assert_eq!(snapshot_id_of(text).as_deref(), Some("snap-1"));
        assert_eq!(
            first_addressable_node(text).as_deref(),
            Some("uia-rt:2.1"),
            "an `(unaddressable)` line offers no reference"
        );
        assert_eq!(
            first_addressable_node("snapshot snap-1\n(unaddressable) Pane\n"),
            None
        );
    }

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
        assert!(
            !config.remember_text,
            "page text stays out of the ring until the operator allows it"
        );
    }

    #[test]
    fn daemon_page_text_is_opt_in_by_flag_or_env() {
        assert!(parse(&["--remember-text"], &[]).unwrap().remember_text);
        assert!(
            parse(&[], &[("TWEAKIE_PROBE_REMEMBER_TEXT", "true")])
                .unwrap()
                .remember_text
        );
        assert!(
            !parse(&[], &[("TWEAKIE_PROBE_REMEMBER_TEXT", "0")])
                .unwrap()
                .remember_text
        );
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

    fn env_from<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn daemon_media_base_falls_back_to_temp() {
        assert_eq!(
            media_base_from(env_from(&[])),
            std::env::temp_dir().join("tweakie-probe")
        );
    }

    #[cfg(windows)]
    #[test]
    fn daemon_media_base_uses_appdata() {
        assert_eq!(
            media_base_from(env_from(&[("APPDATA", r"C:\Users\me\AppData\Roaming")])),
            PathBuf::from(r"C:\Users\me\AppData\Roaming")
                .join("app.tweakie")
                .join("probe")
        );
    }

    #[cfg(windows)]
    #[test]
    fn daemon_media_base_ignores_an_empty_appdata() {
        assert_eq!(
            media_base_from(env_from(&[("APPDATA", "")])),
            std::env::temp_dir().join("tweakie-probe"),
            "an empty APPDATA must not produce a relative base"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn daemon_media_base_uses_application_support() {
        assert_eq!(
            media_base_from(env_from(&[("HOME", "/Users/me")])),
            PathBuf::from("/Users/me/Library/Application Support/app.tweakie/probe")
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn daemon_media_base_ignores_an_empty_home() {
        assert_eq!(
            media_base_from(env_from(&[("HOME", "")])),
            std::env::temp_dir().join("tweakie-probe"),
            "an empty HOME must not produce a relative base"
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn daemon_media_base_prefers_xdg_then_home() {
        assert_eq!(
            media_base_from(env_from(&[
                ("XDG_DATA_HOME", "/data"),
                ("HOME", "/home/me")
            ])),
            PathBuf::from("/data/tweakie/probe")
        );
        assert_eq!(
            media_base_from(env_from(&[
                ("XDG_DATA_HOME", "relative"),
                ("HOME", "/home/me")
            ])),
            PathBuf::from("/home/me/.local/share/tweakie/probe"),
            "a relative XDG_DATA_HOME is ignored"
        );
        assert_eq!(
            media_base_from(env_from(&[("XDG_DATA_HOME", ""), ("HOME", "/home/me")])),
            PathBuf::from("/home/me/.local/share/tweakie/probe"),
            "an empty XDG_DATA_HOME is ignored"
        );
    }

    fn snapshot(revision: u64, respect_pause: bool) -> CapturePolicySnapshot {
        CapturePolicySnapshot {
            allow: vec!["com.example.allowed".into()],
            revision,
            respect_pause,
        }
    }

    #[test]
    fn a_stale_freeze_policy_is_refused_before_it_reads_anything() {
        let issue = freeze_refusal(&snapshot(3, true), 4, Ok(None)).unwrap();
        assert_eq!(issue.kind, IssueKind::Expired);
        assert!(issue.message.contains("revision 3"), "{}", issue.message);
        assert!(issue.message.contains("applied revision 4"));
        assert!(
            freeze_refusal(&snapshot(4, true), 4, Ok(None)).is_none(),
            "the revision already applied may look again"
        );
        assert!(
            freeze_refusal(&snapshot(5, true), 4, Ok(None)).is_none(),
            "a newer policy is admitted"
        );
    }

    #[test]
    fn a_pause_holds_the_freeze_and_an_unknown_state_fails_closed() {
        let paused =
            freeze_refusal(&snapshot(1, true), 0, Ok(Some(PauseReason::SecureInput))).unwrap();
        assert_eq!(paused.kind, IssueKind::PermissionDenied);
        assert!(paused.message.contains("SecureInput"), "{}", paused.message);

        assert!(
            freeze_refusal(&snapshot(1, false), 0, Ok(Some(PauseReason::ScreenLocked))).is_none(),
            "a caller that does not ask to honour pause still looks"
        );

        let unknown = freeze_refusal(
            &snapshot(1, true),
            0,
            Err(driver::DriverError::unsupported(
                "capture_pause",
                driver::Platform::Windows,
            )),
        )
        .unwrap();
        assert_eq!(
            unknown.kind,
            IssueKind::PermissionDenied,
            "the client refuses it like a pause, not as a failed sensor"
        );
        assert!(unknown.message.contains("fails closed"));
    }

    /// One real freeze through the daemon; returns how long the round trip took, whether the
    /// frozen payload carried an image, and how many notes it reported.
    fn freeze_once(
        addr: std::net::SocketAddr,
        token: &str,
        policy: &CapturePolicySnapshot,
        n: u64,
    ) -> (Duration, bool, usize) {
        use contracts::ProbeMessage;
        use probe::api::{read_frame, write_frame};
        use std::net::TcpStream;

        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = stream.try_clone().unwrap();
        let writer = Arc::new(Mutex::new(stream));
        let started = Instant::now();
        write_frame(
            &writer,
            &ProbeMessage::Freeze(FreezeRequest {
                request_id: format!("evidence-{n}"),
                token: token.into(),
                policy: policy.clone(),
                screenshot: true,
            }),
        )
        .unwrap();
        let response = match read_frame(&mut reader).unwrap().unwrap() {
            ProbeMessage::Frozen(response) => *response,
            other => panic!("expected Frozen, got {other:?}"),
        };
        (
            started.elapsed(),
            response.payload.image.is_some(),
            response.issues.len(),
        )
    }

    /// Live evidence for spec §7's freeze budget: real `Freeze` round trips through the daemon,
    /// including the fallback screenshot and excluding any body read (§3.0). Prints percentiles
    /// and counts only — never what was on screen. Run with
    /// `cargo test -p probe-cli -- --ignored --nocapture freeze_p95_evidence`.
    #[test]
    #[ignore = "live: captures the real screen; needs an interactive desktop"]
    fn freeze_p95_evidence() {
        use std::net::{Ipv4Addr, TcpListener};

        let driver = current_driver();
        let allow: Vec<String> = match driver.running_apps() {
            Ok(apps) => apps.into_iter().map(|app| app.id).collect(),
            Err(error) => {
                println!("freeze evidence: no app list on this platform ({error})");
                return;
            }
        };
        let service = daemon_service(driver.clone(), allow.clone(), false);
        let token = "freeze-evidence";
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let daemon =
            Arc::new(ProbeDaemon::new(service, DebounceRules::default()).with_freeze(token));
        std::thread::spawn(move || daemon.run(listener));

        let policy = CapturePolicySnapshot {
            allow,
            revision: driver.capture_policy_revision(),
            respect_pause: true,
        };
        let mut samples = Vec::new();
        let mut images = 0;
        let mut issues = 0;
        for n in 0..24 {
            let (elapsed, has_image, note_count) = freeze_once(addr, token, &policy, n);
            samples.push(elapsed);
            images += usize::from(has_image);
            issues += note_count;
            std::thread::sleep(Duration::from_millis(20));
        }
        samples.sort();
        let pick = |q: f64| {
            let index = ((q * samples.len() as f64).ceil() as usize)
                .saturating_sub(1)
                .min(samples.len() - 1);
            samples[index]
        };
        println!(
            "freeze evidence: n={} p50={:.1} ms p95={:.1} ms max={:.1} ms; {images}/{} with an image, {issues} note(s)",
            samples.len(),
            pick(0.50).as_secs_f64() * 1_000.0,
            pick(0.95).as_secs_f64() * 1_000.0,
            samples.last().unwrap().as_secs_f64() * 1_000.0,
            samples.len(),
        );
    }

    /// Live evidence for plan S5-5 and #412: what the frame track costs under each policy. One
    /// real `Recorder` warms up for 15 s, runs a minute under the default `NoFrames` policy, then
    /// a minute under `Keyframes`, a minute under `Legacy`, and a minute back under `Keyframes`,
    /// on the same host and session. The two `Keyframes` samples bracket the `Legacy` one, so the
    /// report can show the CPU range and the working set's high-water drift. Prints wall time,
    /// this process's CPU seconds and working set for each phase, and what the snapshot retains —
    /// never what was on screen. Run with `cargo test --release -p probe-cli -- --ignored
    /// --nocapture frame_track_cost_evidence`; the debug profile is not representative.
    #[test]
    #[ignore = "live: captures the real screen; needs an interactive desktop"]
    fn frame_track_cost_evidence() {
        use recorder::api::{FramePolicy, RecorderConfig};

        let driver = current_driver();
        let allow: Vec<String> = match driver.running_apps() {
            Ok(apps) => apps.into_iter().map(|app| app.id).collect(),
            Err(error) => {
                println!("frame cost evidence: no app list on this platform ({error})");
                return;
            }
        };
        // The recorder forwards the list to the driver, but the read below goes through the
        // driver directly: apply it here too, as `main()` and `daemon_service()` do.
        driver.set_allowed_apps(allow.clone());
        let recorder = Recorder::with_config(driver.clone(), RecorderConfig::default());
        recorder.set_allowed_apps(allow);
        recorder.start();
        assert_eq!(
            recorder.frame_policy(),
            FramePolicy::NoFrames,
            "the phase labeled no frames must run the default policy"
        );
        // Keep start-up work and the first captures out of the measured window.
        std::thread::sleep(Duration::from_secs(15));

        let no_frames = sample_phase(&recorder, "no frames", 60);
        recorder.set_frame_policy(FramePolicy::Keyframes);
        assert_eq!(
            recorder.frame_policy(),
            FramePolicy::Keyframes,
            "the switch must take effect before the keyframes phase"
        );
        let keyframes = sample_phase(&recorder, "keyframes", 60);
        recorder.set_frame_policy(FramePolicy::Legacy);
        assert_eq!(
            recorder.frame_policy(),
            FramePolicy::Legacy,
            "the switch must take effect before the legacy phase"
        );
        let legacy = sample_phase(&recorder, "legacy", 60);
        recorder.set_frame_policy(FramePolicy::Keyframes);
        assert_eq!(
            recorder.frame_policy(),
            FramePolicy::Keyframes,
            "the switch back must take effect before the second keyframes phase"
        );
        let keyframes_after = sample_phase(&recorder, "keyframes after legacy", 60);
        recorder.stop();

        for phase in [no_frames, keyframes, legacy, keyframes_after] {
            let cpu = match phase.cpu_seconds {
                Some(cpu) => format!(
                    "{cpu:.2} s ({:.1}% of one core)",
                    cpu / phase.wall_seconds * 100.0
                ),
                None => "not readable".into(),
            };
            let rss = phase.rss_bytes.map_or("not readable".into(), |bytes| {
                format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
            });
            println!(
                "frame cost evidence [{}]: {:.1} s, cpu {cpu}, rss {rss}, {} frame(s) / {} bytes \
                 retained, {} with a cursor crop",
                phase.label, phase.wall_seconds, phase.frames, phase.bytes, phase.crops,
            );
        }

        // The text ring costs one focused-window read each time a page settles. `ui_tree` is the
        // accessible reader's first step and runs in this process, so timing it measures the
        // read's own cost; what it found is dropped, never printed. This is a proxy for a body
        // read, not the body reader itself. Only successful reads count: an `Err` (permission,
        // unsupported platform) costs no tree walk and would misstate the ring's price. The
        // reads run as one batch between two stats samples: a per-read delta would charge the
        // stats tool's own spawn to the read and quantise the remainder to one OS clock tick.
        let expected_pid = driver.focused_app().ok().and_then(|app| app.pid);
        const READS: usize = 20;
        let before = process_stats().map(|(cpu, _)| cpu);
        let batch_started = Instant::now();
        let mut walls = Vec::new();
        let mut failed = 0;
        for _ in 0..READS {
            let started = Instant::now();
            let read = driver.ui_tree(&UiTreeRequest {
                expected_pid,
                ..UiTreeRequest::default()
            });
            let wall_ms = started.elapsed().as_secs_f64() * 1000.0;
            if read.is_ok() {
                walls.push(wall_ms);
            } else {
                failed += 1;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let batch_seconds = batch_started.elapsed().as_secs_f64();
        let cpu = match (before, process_stats().map(|(cpu, _)| cpu)) {
            (Some(start), Some(end)) if !walls.is_empty() => {
                Some((end - start).max(0.0) * 1000.0 / walls.len() as f64)
            }
            _ => None,
        };
        if walls.is_empty() {
            println!("frame cost evidence [uia read]: no read succeeded ({failed} failed)");
        } else {
            walls.sort_by(f64::total_cmp);
            let median = walls[walls.len() / 2];
            let cpu = cpu.map_or("not readable".into(), |cpu| format!("{cpu:.1} ms cpu/read"));
            println!(
                "frame cost evidence [uia read]: {}/{} read(s) in a {batch_seconds:.1} s batch, \
                 median {median:.1} ms wall, {cpu} ({failed} failed)",
                walls.len(),
                READS,
            );
        }
    }

    /// One phase's numbers: the process may do the sampling work itself, so the child that reads
    /// the OS's accounting stays out of them.
    struct Phase {
        label: &'static str,
        wall_seconds: f64,
        cpu_seconds: Option<f64>,
        rss_bytes: Option<u64>,
        frames: usize,
        bytes: usize,
        crops: usize,
    }

    fn sample_phase(recorder: &Recorder, label: &'static str, seconds: u64) -> Phase {
        let before = process_stats();
        let started = Instant::now();
        std::thread::sleep(Duration::from_secs(seconds));
        let wall_seconds = started.elapsed().as_secs_f64();
        let after = process_stats();
        let clip = recorder.snapshot(Duration::from_secs(600));
        let bytes = clip
            .frames
            .iter()
            .map(|f| f.jpeg.len() + f.cursor_crop.as_ref().map_or(0, |c| c.jpeg.len()))
            .sum();
        Phase {
            label,
            wall_seconds,
            cpu_seconds: match (before, after) {
                (Some((start, _)), Some((end, _))) => Some((end - start).max(0.0)),
                _ => None,
            },
            rss_bytes: after.map(|(_, bytes)| bytes),
            frames: clip.frames.len(),
            bytes,
            crops: clip
                .frames
                .iter()
                .filter(|f| f.cursor_crop.is_some())
                .count(),
        }
    }

    /// This process's CPU seconds and working set from the OS's own accounting.
    #[cfg(windows)]
    fn process_stats() -> Option<(f64, u64)> {
        let script = format!(
            "$p = Get-Process -Id {}; Write-Output (\"{{0}} {{1}}\" -f \
             [int64]$p.TotalProcessorTime.TotalMilliseconds, [int64]$p.WorkingSet64)",
            std::process::id()
        );
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        let mut parts = text.split_whitespace();
        let millis: i64 = parts.next()?.parse().ok()?;
        let rss: u64 = parts.next()?.parse().ok()?;
        Some((millis as f64 / 1000.0, rss))
    }

    /// `ps -o time=` prints `[[hh:]mm:]ss[.cc]` on macOS.
    #[cfg(target_os = "macos")]
    fn process_stats() -> Option<(f64, u64)> {
        let output = std::process::Command::new("ps")
            .args(["-o", "time=,rss=", "-p", &std::process::id().to_string()])
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&output.stdout);
        let mut parts = text.split_whitespace();
        let cpu = parts.next()?.split(':').try_fold(0.0, |total, field| {
            Some(total * 60.0 + field.parse::<f64>().ok()?)
        })?;
        let rss_kib: u64 = parts.next()?.parse().ok()?;
        Some((cpu, rss_kib * 1024))
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    fn process_stats() -> Option<(f64, u64)> {
        None
    }

    #[test]
    fn a_launch_token_is_read_only_from_its_own_variable() {
        assert_eq!(media_fetch_token(|_| None), None, "absent keeps fetch off");
        assert_eq!(
            media_fetch_token(|_| Some(String::new())),
            None,
            "an empty token keeps fetch off"
        );
        assert_eq!(
            media_fetch_token(|key| {
                (key == "TWEAKIE_PROBE_MEDIA_TOKEN").then(|| "launch-token".to_owned())
            }),
            Some("launch-token".to_owned())
        );
    }
}
