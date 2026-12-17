//! The forced final round of a bounded agent run (#579).
//!
//! A malformed tool call must come back with the argument to correct, and the closing round must
//! carry its notice instead of letting the model answer with the tool markup it used before.
//! Everything here runs through the real `AgentRun` and the real OpenAI-compatible backend; the
//! model is a one-shot SSE server that replays the rounds and records each request body.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use ambient_rt::api::{
    AgentRun, FinalizeReason, ModelMode, REPEATED_TOOL_NOTICE, RunLimits, RunState, RunStep,
    tool_specs,
};
use contracts::{ContextBundle, Issue, IssueKind, TargetModel, ToolCall, ToolResult, TweakieTool};
use model_call::api::{AgentProvider, AskRequest, OpenAiProvider, ToolSupport};

/// Byte-for-byte the shape that was saved as an answer in the reported conversation.
const CLOSING_MARKUP: &str = "<｜｜DSML｜｜ calls>\n\
<｜｜DSML｜｜ invoke name=\"content.edit\">\n\
<｜｜DSML｜｜ parameter name=\"expected_version\" string=\"false\">{\"document_id\": \"文档1\", \"target_anchor\": \"paragraph:0\", \"target_hash\": \"sha1:6b7f72dc0a80cfc503da1421154dce6629ec69bb\", \"workspace_id\": \"word\"}</｜｜DSML｜｜ parameter>\n\
<｜｜DSML｜｜ parameter name=\"mode\" string=\"true\">apply</｜｜DSML｜｜ parameter>\n\
<｜｜DSML｜｜ parameter name=\"proposal_id\" string=\"true\">proposal-1</｜｜DSML｜｜ parameter>\n\
<｜｜DSML｜｜ parameter name=\"ref\" string=\"true\">word:5400c4408582448465377e7ac09b371902cb9590:paragraph:0</｜｜DSML｜｜ parameter>\n\
</｜｜DSML｜｜ invoke>\n\
</｜｜DSML｜｜ calls>";

enum Script {
    /// A native `content.edit` with its required `ref`, `op` and `value` missing.
    MalformedEdit,
    /// Plain closing text.
    Text(&'static str),
    /// The model repeats its tool markup as text in the closing round.
    Markup,
}

fn serve(scripts: Vec<Script>) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&bodies);
    thread::spawn(move || {
        for script in scripts {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            recorded.lock().unwrap().push(read_request(&mut stream));
            let mut resp = String::from(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            );
            match script {
                Script::MalformedEdit => {
                    let payload = serde_json::json!({"choices": [{"delta": {"tool_calls": [{
                        "index": 0,
                        "id": "call_edit",
                        "function": {
                            "name": "content.edit",
                            "arguments": "{\"mode\":\"apply\",\"proposal_id\":\"proposal-1\"}"
                        }
                    }]}}]});
                    resp.push_str(&format!("data: {payload}\n\n"));
                }
                Script::Text(text) => {
                    for chunk in char_chunks(text, 17) {
                        let payload =
                            serde_json::json!({"choices": [{"delta": {"content": chunk}}]});
                        resp.push_str(&format!("data: {payload}\n\n"));
                    }
                }
                Script::Markup => {
                    for chunk in char_chunks(CLOSING_MARKUP, 23) {
                        let payload =
                            serde_json::json!({"choices": [{"delta": {"content": chunk}}]});
                        resp.push_str(&format!("data: {payload}\n\n"));
                    }
                }
            }
            resp.push_str("data: [DONE]\n\n");
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    (port, bodies)
}

fn read_request(stream: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        let n = stream.read(&mut tmp).unwrap_or(0);
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
            let len = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= pos + 4 + len {
                break;
            }
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn char_chunks(text: &str, size: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars.chunks(size).map(|c| c.iter().collect()).collect()
}

#[derive(Default)]
struct Driven {
    answer: String,
    calls: Vec<ToolCall>,
    finalize: Option<FinalizeReason>,
    failed: Option<Issue>,
    rounds: Vec<(u32, usize, Option<String>)>,
    bodies: Vec<String>,
}

fn apply_steps(
    steps: Vec<RunStep>,
    answer: &mut String,
    call: &mut Option<ToolCall>,
    finalize: &mut Option<FinalizeReason>,
    failed: &mut Option<Issue>,
) {
    for step in steps {
        match step {
            RunStep::Text(text) => answer.push_str(&text),
            RunStep::ToolCall(seen) => *call = Some(seen),
            RunStep::Finalize { reason, .. } => *finalize = Some(reason),
            RunStep::Failed(issue) => *failed = Some(issue),
            _ => {}
        }
    }
}

async fn drive(scripts: Vec<Script>) -> Driven {
    let (port, bodies) = serve(scripts);
    let provider = OpenAiProvider {
        api_key: Some("sk-test".into()),
        base_url: format!("http://127.0.0.1:{port}/v1"),
        model: "deepseek-chat".into(),
        supports_images: false,
    };
    let request = AskRequest {
        question: "add something after hello".into(),
        bundle: ContextBundle::default(),
        history: Vec::new(),
    };
    let (mut run, initial) = AgentRun::start(
        request,
        ModelMode::AgentLoop,
        ToolSupport::TweakieTools,
        TargetModel {
            supports_images: false,
            ..TargetModel::default()
        },
        RunLimits::default(),
        tool_specs(),
    );
    assert!(initial.is_empty(), "no degradation note: {initial:?}");

    let mut driven = Driven::default();
    let started = Instant::now();
    while let Some(round) = run.take_round() {
        driven
            .rounds
            .push((round.round, round.tools.len(), round.notice.clone()));
        let mut stream = provider.ask_round(round);
        let mut call = None;
        while let Some(item) = stream.next().await {
            let output = item.expect("the mock stream has no errors");
            apply_steps(
                run.observe(output, started.elapsed()),
                &mut driven.answer,
                &mut call,
                &mut driven.finalize,
                &mut driven.failed,
            );
        }
        if let Some(call) = call {
            driven.calls.push(call.clone());
            // Exactly what `ToolHost` answers: the parsed call carries the argument problem.
            let message = match &call.tool {
                TweakieTool::Unknown { problem, .. } => problem.clone(),
                other => panic!("the malformed edit parsed to {other:?}"),
            };
            let result = ToolResult::failed(
                call.id.clone(),
                Issue::new(
                    IssueKind::Failed,
                    format!("the call to `content.edit` was not run: {message}"),
                ),
            );
            let mut no_call = None;
            apply_steps(
                run.complete_tool(result, started.elapsed()),
                &mut driven.answer,
                &mut no_call,
                &mut driven.finalize,
                &mut driven.failed,
            );
        } else {
            apply_steps(
                run.end_stream(started.elapsed()),
                &mut driven.answer,
                &mut call,
                &mut driven.finalize,
                &mut driven.failed,
            );
        }
        if matches!(
            run.state(),
            RunState::Done | RunState::Failed | RunState::Cancelled
        ) {
            break;
        }
    }
    driven.bodies = bodies.lock().unwrap().clone();
    driven
}

#[tokio::test]
async fn a_malformed_edit_says_which_arguments_are_missing_and_the_closing_round_is_told() {
    let driven = drive(vec![
        Script::MalformedEdit,
        Script::MalformedEdit,
        Script::MalformedEdit,
        Script::Text("What text should I add after hello?"),
    ])
    .await;

    assert_eq!(driven.finalize, Some(FinalizeReason::RepeatedTool));
    assert_eq!(driven.failed, None);
    assert_eq!(driven.answer, "What text should I add after hello?");
    assert_eq!(
        driven.rounds.len(),
        4,
        "three tool rounds and the closing one"
    );
    assert!(driven.rounds[..3].iter().all(|r| r.1 > 0 && r.2.is_none()));
    assert_eq!(driven.rounds[3].1, 0, "the closing round offers no tools");
    assert_eq!(
        driven.rounds[3].2.as_deref(),
        Some(REPEATED_TOOL_NOTICE),
        "the run builds the closing notice"
    );

    let TweakieTool::Unknown { problem, .. } = &driven.calls[0].tool else {
        panic!("the call parsed to {:?}", driven.calls[0].tool);
    };
    for argument in ["`ref`", "`op`", "`value`"] {
        assert!(problem.contains(argument), "{problem}");
    }

    // The second round is the first chance the model has to read the reason.
    assert!(
        driven.bodies[1].contains("missing required argument"),
        "the model sees why the call failed"
    );
    assert!(
        driven.bodies[1].contains("proposal's own"),
        "an apply by proposal is told to send its fields"
    );
    // The closing request declares no tools and does carry the notice.
    assert!(driven.bodies[0].contains("\"tools\""));
    assert!(!driven.bodies[3].contains("\"tools\""));
    assert!(driven.bodies[3].contains(REPEATED_TOOL_NOTICE));
}

#[tokio::test]
async fn a_native_call_in_the_closing_round_is_refused_not_dropped() {
    let driven = drive(vec![
        Script::MalformedEdit,
        Script::MalformedEdit,
        Script::MalformedEdit,
        // The closing request declares no tools; the endpoint emits a native call anyway.
        Script::MalformedEdit,
    ])
    .await;

    assert_eq!(driven.finalize, Some(FinalizeReason::RepeatedTool));
    let failed = driven
        .failed
        .expect("the closing native call reaches the run and is refused");
    assert!(
        failed.message.contains("tools are closed"),
        "{}",
        failed.message
    );
    assert!(driven.answer.is_empty(), "{:?}", driven.answer);
}

#[tokio::test]
async fn closing_round_markup_is_never_saved_as_the_answer() {
    let driven = drive(vec![
        Script::MalformedEdit,
        Script::MalformedEdit,
        Script::MalformedEdit,
        Script::Markup,
    ])
    .await;

    assert_eq!(driven.finalize, Some(FinalizeReason::RepeatedTool));
    assert!(
        !driven.answer.contains("DSML"),
        "raw protocol text reached the answer: {:?}",
        driven.answer
    );
    let failed = driven
        .failed
        .expect("the refused closing call is a failure");
    assert!(
        failed.message.contains("tools are closed"),
        "{}",
        failed.message
    );
    assert!(
        driven.bodies[3].contains(REPEATED_TOOL_NOTICE),
        "the closing round was told that no tools remain"
    );
}
