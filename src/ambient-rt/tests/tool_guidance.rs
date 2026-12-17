//! A two-call Word edit through the real `AgentRun`, the real OpenAI-compatible backend and the
//! real content tools (#595).
//!
//! The model is a one-shot SSE server that plays the documented route: read the page, then
//! apply the edit with the ref and version copied from that read. The test checks that the
//! round carries the tool-use guidance in its system prompt, reports the remaining tool calls
//! beside the tool result, and closes with the one-write notice after the apply.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Instant;

use ambient_rt::api::{
    ACTION_NOTICE, AgentRun, ContentApplied, ContentApply, ContentApplyEffects,
    ContentApplyRequest, ContentRead, ContentReadPort, ContentReadRequest, ContentReadResult,
    ContentTools, ContentWritePort, FinalizeReason, ModelMode, RunLimits, RunState, RunStep,
    ToolDispatchPort, WorkspaceRead, WorkspaceReadPort, tool_specs,
};
use common::Cancel;
use contracts::{
    ContentAction, ContentKind, ContentNode, ContentRef, ContentSource, ContentTarget,
    ContextBundle, DocumentId, Issue, TargetAnchor, TargetHash, TargetModel, TargetVersion,
    ToolResult, WorkspaceId, WorkspaceInfo, WorkspaceSelection,
};
use model_call::api::{AgentProvider, AskRequest, OpenAiProvider, ToolSupport};

enum Script {
    ToolCall {
        name: &'static str,
        arguments: &'static str,
    },
    Text(&'static str),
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
                Script::ToolCall { name, arguments } => {
                    let payload = serde_json::json!({"choices": [{"delta": {"tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "function": { "name": name, "arguments": arguments }
                    }]}}]});
                    resp.push_str(&format!("data: {payload}\n\n"));
                }
                Script::Text(text) => {
                    let payload = serde_json::json!({"choices": [{"delta": {"content": text}}]});
                    resp.push_str(&format!("data: {payload}\n\n"));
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

struct FakeWorkspace;

impl WorkspaceReadPort for FakeWorkspace {
    fn current(&self, _: &Cancel) -> WorkspaceRead {
        WorkspaceRead::Found {
            info: WorkspaceInfo {
                workspace_id: WorkspaceId("word".into()),
                document_id: DocumentId("C:/docs/report.docx".into()),
                kind: ContentKind::Document,
                label: None,
                dirty: Some(true),
                secure: false,
                selection: Some(WorkspaceSelection {
                    start: 5,
                    end: 5,
                    caret: 5,
                }),
                location: None,
                selection_address: None,
                used_region: None,
                actions: vec![ContentAction::Read, ContentAction::Replace],
                source: ContentSource::Com,
            },
            issues: Vec::new(),
        }
    }
}

fn page_node() -> ContentNode {
    ContentNode {
        reference: ContentRef("word:ref:page:0".into()),
        kind: ContentKind::Page,
        text: Some("hello world".into()),
        value: None,
        actions: vec![ContentAction::Read, ContentAction::Replace],
        version: TargetVersion {
            workspace_id: WorkspaceId("word".into()),
            document_id: DocumentId("C:/docs/report.docx".into()),
            target_anchor: TargetAnchor("page:0".into()),
            target_hash: TargetHash("sha1:abc".into()),
        },
        source: ContentSource::Com,
        revision: None,
        children: Vec::new(),
    }
}

struct FakeContent {
    seen: Mutex<Vec<ContentReadRequest>>,
}

impl ContentReadPort for FakeContent {
    fn read(&self, request: &ContentReadRequest, _: &Cancel) -> ContentRead {
        self.seen.lock().unwrap().push(request.clone());
        match request.target {
            Some(ContentTarget::Page) => ContentRead::Nodes(ContentReadResult {
                nodes: vec![page_node()],
                cursor: None,
                redacted: false,
                dirty: Some(true),
            }),
            _ => ContentRead::Empty,
        }
    }
}

struct FakeWrite {
    seen: Mutex<Vec<ContentApplyRequest>>,
}

impl ContentWritePort for FakeWrite {
    fn apply(&self, request: &ContentApplyRequest, _: &Cancel) -> ContentApply {
        self.seen.lock().unwrap().push(request.clone());
        ContentApply::Applied(ContentApplied {
            reference: request.reference.clone(),
            version: Some(page_node().version),
            source: ContentSource::Com,
            rung: "word-range".into(),
            verified: true,
            undo_record_closed: true,
            effects: ContentApplyEffects {
                focus_changed: false,
                selection_known: true,
                selection_start: 5,
                selection_end: 16,
            },
        })
    }
}

#[tokio::test]
async fn a_word_edit_takes_two_tool_calls_with_guidance_and_remaining_counts() {
    let (port, bodies) = serve(vec![
        Script::ToolCall {
            name: "content.read",
            arguments: r#"{"target":"page"}"#,
        },
        Script::ToolCall {
            name: "content.edit",
            arguments: r#"{"ref":"word:ref:page:0","op":"replace","value":"hello there","mode":"apply","expected_version":{"workspace_id":"word","document_id":"C:/docs/report.docx","target_anchor":"page:0","target_hash":"sha1:abc"}}"#,
        },
        Script::Text("Updated the page."),
    ]);
    let provider = OpenAiProvider {
        api_key: Some("sk-test".into()),
        base_url: format!("http://127.0.0.1:{port}/v1"),
        model: "deepseek-chat".into(),
        supports_images: false,
    };
    let content_port = Arc::new(FakeContent {
        seen: Mutex::new(Vec::new()),
    });
    let write_port = Arc::new(FakeWrite {
        seen: Mutex::new(Vec::new()),
    });
    let content = ContentTools::new(
        Arc::new(FakeWorkspace),
        content_port.clone(),
        write_port.clone(),
    );
    let request = AskRequest {
        question: "Change hello world to hello there".into(),
        bundle: ContextBundle::default(),
        history: Vec::new(),
    };
    let (mut run, initial) = AgentRun::start(
        request,
        ModelMode::AgentLoop,
        ToolSupport::TweakieTools,
        TargetModel::default(),
        RunLimits::default(),
        tool_specs(),
    );
    assert!(initial.is_empty(), "no degradation note: {initial:?}");

    let mut answer = String::new();
    let mut finalize = None;
    let mut failed: Option<Issue> = None;
    let mut rounds: Vec<(u32, usize, Option<String>)> = Vec::new();
    let started = Instant::now();
    while let Some(round) = run.take_round() {
        rounds.push((round.round, round.tools.len(), round.notice.clone()));
        let mut stream = provider.ask_round(round);
        let mut call = None;
        while let Some(item) = stream.next().await {
            let output = item.expect("the mock stream has no errors");
            for step in run.observe(output, started.elapsed()) {
                match step {
                    RunStep::Text(text) => answer.push_str(&text),
                    RunStep::ToolCall(seen) => call = Some(seen),
                    RunStep::Finalize { reason, .. } => finalize = Some(reason),
                    RunStep::Failed(issue) => failed = Some(issue),
                    _ => {}
                }
            }
        }
        if let Some(call) = call {
            let result: ToolResult = content.call(&call, &Cancel::default());
            let mut no_call = None;
            for step in run.complete_tool(result, started.elapsed()) {
                match step {
                    RunStep::Text(text) => answer.push_str(&text),
                    RunStep::ToolCall(seen) => no_call = Some(seen),
                    RunStep::Finalize { reason, .. } => finalize = Some(reason),
                    RunStep::Failed(issue) => failed = Some(issue),
                    _ => {}
                }
            }
            assert!(no_call.is_none());
        } else {
            for step in run.end_stream(started.elapsed()) {
                match step {
                    RunStep::Text(text) => answer.push_str(&text),
                    RunStep::Finalize { reason, .. } => finalize = Some(reason),
                    RunStep::Failed(issue) => failed = Some(issue),
                    _ => {}
                }
            }
        }
        if matches!(
            run.state(),
            RunState::Done | RunState::Failed | RunState::Cancelled
        ) {
            break;
        }
    }

    assert_eq!(failed, None);
    assert_eq!(answer, "Updated the page.");
    assert_eq!(finalize, Some(FinalizeReason::ActionUsed));
    assert_eq!(
        rounds.len(),
        3,
        "read round, apply round and the closing round"
    );
    assert!(rounds[0].1 > 0 && rounds[0].2.is_none());
    assert!(rounds[1].1 > 0 && rounds[1].2.is_none());
    assert_eq!(rounds[2].1, 0, "the closing round offers no tools");
    assert_eq!(rounds[2].2.as_deref(), Some(ACTION_NOTICE));

    let reads = content_port.seen.lock().unwrap().clone();
    assert_eq!(reads.len(), 1, "one read answered the whole edit");
    assert_eq!(reads[0].target, Some(ContentTarget::Page));
    let writes = write_port.seen.lock().unwrap().clone();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].reference, ContentRef("word:ref:page:0".into()));
    assert_eq!(writes[0].value, "hello there");
    assert_eq!(writes[0].expected_version.target_hash.0, "sha1:abc");

    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 3);
    // Round 0: the guidance rides the system prompt and no runtime notice exists yet.
    assert!(bodies[0].contains("Tools are available"));
    assert!(bodies[0].contains("at most 5 tool calls in total"));
    assert!(!bodies[0].contains("Runtime notice"));
    // Round 1: the tool result carries the read's ref and version, and the remaining count; the
    // guidance rides the system prompt again.
    assert!(bodies[1].contains("ref: word:ref:page:0"));
    assert!(bodies[1].contains("version.hash: sha1:abc"));
    assert!(bodies[1].contains("anchor: page:0"));
    assert!(bodies[1].contains("Runtime notice: Tool calls remaining in this run: 4."));
    assert!(bodies[1].contains("Tools are available"));
    // Round 2: the apply receipt and the one-write notice reach the closing request.
    assert!(bodies[2].contains("The run's one write is spent or waiting for the user"));
    assert!(!bodies[2].contains("\"tools\""));
}
