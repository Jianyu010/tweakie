use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use contracts::{Issue, IssueKind};
use inference::api::{
    AnthropicAuth, Backend, DEFAULT_MAX_TOKENS, Inference, InferenceConfig, StructuredAgent,
};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::api::{AgentError, AgentProvider, AgentRound, AskRequest, ToolSupport};
use crate::backends::anthropic::image_blocks;
use crate::process_tree::ProcessTree;
use crate::prompt::TweakiePrompt;
use crate::stream::{AnswerStream, Sink};

/// Claude via the local Claude Code CLI in headless mode (`claude -p`). It uses the CLI's own
/// Claude subscription login, or the base URL and API key in [`ClaudeCodeEndpoint`] when one is
/// set. Port of `ClaudeCodeProvider.swift`.
///
/// The screenshot goes in as an image block over `--input-format stream-json`, and only
/// read-only web tools are enabled.
#[derive(Debug, Clone)]
pub struct ClaudeCodeProvider {
    pub executable: PathBuf,
    /// The OS's HTTP(S) proxy, passed to the CLI when the environment has none (GUI apps do
    /// not inherit shell proxy variables, and the CLI does not read system proxy settings).
    pub system_proxy: ProxySettings,
    /// When set, the CLI talks to this endpoint with this key instead of its own login.
    pub endpoint: Option<ClaudeCodeEndpoint>,
}

/// A base URL and API key for the Claude Code CLI, passed in its environment the way Claude
/// Code's own settings would (`ANTHROPIC_BASE_URL` and a key variable).
#[derive(Clone, PartialEq, Eq)]
pub struct ClaudeCodeEndpoint {
    /// `None` means Anthropic's own API.
    pub base_url: Option<String>,
    pub api_key: String,
    /// Passed as `--model`; `None` keeps the CLI's default.
    pub model: Option<String>,
}

impl std::fmt::Debug for ClaudeCodeEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClaudeCodeEndpoint")
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .field("model", &self.model)
            .finish()
    }
}

impl ClaudeCodeEndpoint {
    /// Secret-storage account the API key is kept under.
    pub const SECRET_ACCOUNT: &'static str = "claude-code-api-key";

    /// Variables that pick the CLI's endpoint, key or model. An endpoint replaces all of them,
    /// so a stale key or gateway from the environment never mixes with the one in Settings.
    const VARIABLES: [&'static str; 8] = [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "ANTHROPIC_SMALL_FAST_MODEL",
    ];

    /// Whether the base URL is Anthropic's own API root (or unset). Scheme and host are
    /// case-insensitive, so `HTTPS://API.Anthropic.com` counts too.
    pub fn is_official(&self) -> bool {
        self.base_url.as_deref().is_none_or(|url| {
            matches!(
                url.trim()
                    .trim_end_matches('/')
                    .to_ascii_lowercase()
                    .as_str(),
                "https://api.anthropic.com" | "https://api.anthropic.com/v1"
            )
        })
    }

    /// The variable the key goes in. Anthropic's API takes `x-api-key` (`ANTHROPIC_API_KEY`);
    /// gateways follow Claude Code's documented setup and take a bearer token
    /// (`ANTHROPIC_AUTH_TOKEN`).
    pub fn key_variable(&self) -> &'static str {
        if self.is_official() {
            "ANTHROPIC_API_KEY"
        } else {
            "ANTHROPIC_AUTH_TOKEN"
        }
    }

    pub(crate) fn apply(&self, env: &mut HashMap<String, String>) {
        env.retain(|key, _| !Self::VARIABLES.contains(&key.as_str()));
        if let Some(url) = &self.base_url {
            env.insert("ANTHROPIC_BASE_URL".into(), url.trim().into());
        }
        env.insert(self.key_variable().into(), self.api_key.trim().into());
    }
}

/// System proxy configuration, as the platform reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProxySettings {
    pub https: Option<(String, u16)>,
    pub http: Option<(String, u16)>,
}

impl ProxySettings {
    /// `http://host:port` of the HTTPS proxy, else the HTTP one.
    pub fn url(&self) -> Option<String> {
        [&self.https, &self.http]
            .into_iter()
            .flatten()
            .find(|(host, _)| !host.is_empty())
            .map(|(host, port)| format!("http://{host}:{port}"))
    }
}

const WEB_TOOLS: &str = "WebSearch,WebFetch";

impl ClaudeCodeProvider {
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            system_proxy: ProxySettings::default(),
            endpoint: None,
        }
    }

    /// GUI apps don't inherit the shell PATH, so look in the usual install locations, then PATH.
    pub fn locate() -> Option<PathBuf> {
        let home =
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
        let path = std::env::var_os("PATH");
        Self::candidates(home.as_deref(), path.as_deref())
            .into_iter()
            .find(|p| p.is_file())
    }

    fn candidates(home: Option<&Path>, path: Option<&std::ffi::OsStr>) -> Vec<PathBuf> {
        let names: &[&str] = if cfg!(windows) {
            &["claude.exe", "claude.cmd"]
        } else {
            &["claude"]
        };
        let mut dirs: Vec<PathBuf> = Vec::new();
        if let Some(home) = home {
            dirs.push(home.join(".local").join("bin"));
            dirs.push(home.join(".claude").join("local"));
            if cfg!(windows) {
                dirs.push(home.join("AppData").join("Roaming").join("npm"));
            }
        }
        if !cfg!(windows) {
            dirs.push("/opt/homebrew/bin".into());
            dirs.push("/usr/local/bin".into());
        }
        if let Some(path) = path {
            dirs.extend(std::env::split_paths(path));
        }
        dirs.iter()
            .flat_map(|d| names.iter().map(move |n| d.join(n)))
            .collect()
    }

    /// `base` plus the system proxy when `base` has no HTTPS proxy of its own, minus any Claude
    /// Code host-session variables. When the app itself is launched from inside a Claude Code
    /// session those variables leak in; passing them on makes the child route through the host
    /// session and fail to authenticate.
    pub(crate) fn environment(
        base: HashMap<String, String>,
        system_proxy: &ProxySettings,
    ) -> HashMap<String, String> {
        let mut env = base;
        // The host marker decides whether ANTHROPIC_BASE_URL was injected by the host, so read it
        // from the original environment before stripping anything.
        let host_session =
            env.contains_key("CLAUDECODE") || env.contains_key("CLAUDE_CODE_ENTRYPOINT");
        env.retain(|key, _| {
            !(key == "CLAUDECODE"
                || key.starts_with("CLAUDE_CODE_")
                || key.starts_with("CLAUDE_AGENT_SDK_")
                || key.starts_with("CLAUDE_PREVIEW_")
                || key == "CLAUDE_PID"
                || key == "CLAUDE_EFFORT")
        });
        if host_session {
            env.remove("ANTHROPIC_BASE_URL");
        }
        let has_proxy = ["HTTPS_PROXY", "https_proxy"]
            .iter()
            .any(|k| env.get(*k).is_some_and(|v| !v.is_empty()));
        if !has_proxy && let Some(url) = system_proxy.url() {
            env.insert("HTTPS_PROXY".into(), url.clone());
            env.entry("HTTP_PROXY".into()).or_insert(url);
            env.entry("NO_PROXY".into())
                .or_insert_with(|| "localhost,127.0.0.1,::1,.local".into());
        }
        env
    }

    pub(crate) fn arguments() -> Vec<String> {
        [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            // Read-only web access; nothing that touches files or runs commands.
            "--tools",
            WEB_TOOLS,
            "--allowedTools",
            WEB_TOOLS,
            // Don't load the user's settings (hooks, plugins): Tweakie asks are standalone.
            "--setting-sources",
            "",
            "--no-session-persistence",
            "--system-prompt",
        ]
        .into_iter()
        .map(String::from)
        .chain([TweakiePrompt::system(true)])
        .collect()
    }

    /// One stream-json user message carrying the screenshot, earlier turns and the question,
    /// newline-terminated. Headless input takes user messages only, so earlier turns go in as
    /// a text block.
    pub(crate) fn input_line(request: &AskRequest) -> Vec<u8> {
        let rendered = crate::render::render(&request.bundle, true);
        let mut content = image_blocks(&rendered.images);
        if let Some(past) = TweakiePrompt::history_text(&request.history) {
            content.push(json!({ "type": "text", "text": past }));
        }
        content.push(json!({
            "type": "text",
            "text": TweakiePrompt::user_text(&request.question, &rendered.text),
        }));
        let message = json!({ "type": "user", "message": { "role": "user", "content": content } });
        let mut line = serde_json::to_vec(&message).expect("JSON values serialize");
        line.push(b'\n');
        line
    }

    fn command(&self, args: &[String]) -> Command {
        let base: HashMap<String, String> = std::env::vars().collect();
        let mut env = Self::environment(base, &self.system_proxy);
        if let Some(endpoint) = &self.endpoint {
            endpoint.apply(&mut env);
        }
        let mut cmd = Command::new(&self.executable);
        cmd.args(args)
            .env_clear()
            .envs(env)
            // Neutral working directory so no project CLAUDE.md is picked up.
            .current_dir(std::env::temp_dir())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW: no console flash from a GUI app.
        // Its own process group, so the tree guard can kill the CLI and everything it started
        // in one signal (#476).
        #[cfg(unix)]
        cmd.process_group(0);
        cmd
    }

    /// Whether the CLI has a usable login (`claude auth status`). The check is guarded like an
    /// ask: a cancelled check kills the launcher's whole tree, not only the direct child.
    pub async fn is_logged_in(&self) -> bool {
        let mut cmd = self.command(&["auth".into(), "status".into()]);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut tree = match ProcessTree::prepare() {
            Ok(tree) => Some(tree),
            Err(error) => {
                eprintln!("tweakie: no process-tree guard for the claude login check: {error}");
                None
            }
        };
        let Ok(child) = cmd.spawn() else {
            return false;
        };
        if let Some(guard) = tree.as_mut()
            && let Err(error) = guard.attach(&child)
        {
            eprintln!("tweakie: could not attach the claude login check to its tree: {error}");
            tree = None;
        }
        let Ok(output) = child.wait_with_output().await else {
            return false;
        };
        if let Some(tree) = tree.as_mut() {
            tree.disarm();
        }
        serde_json::from_slice::<serde_json::Value>(&output.stdout)
            .ok()
            .and_then(|v| v["loggedIn"].as_bool())
            .unwrap_or(false)
    }
}

impl AgentProvider for ClaudeCodeProvider {
    fn display_name(&self) -> String {
        match &self.endpoint {
            None => "Claude Code (subscription)".into(),
            Some(ClaudeCodeEndpoint {
                model: Some(model), ..
            }) => format!("Claude Code ({model})"),
            Some(_) => "Claude Code (API key)".into(),
        }
    }

    /// The CLI's stream-json input always carries image blocks, and this choice has no
    /// text-only switch in Settings; `input_line` renders with images unconditionally.
    fn supports_images(&self) -> bool {
        true
    }

    /// The CLI has its own WebSearch/WebFetch, but it cannot call Tweakie's `context.expand`;
    /// an agent-loop request degrades to a single turn with a note (#430).
    fn tool_support(&self) -> ToolSupport {
        ToolSupport::BackendOnly
    }

    fn ask(&self, request: AskRequest) -> AnswerStream {
        let mut args = Self::arguments();
        if let Some(model) = self.endpoint.as_ref().and_then(|e| e.model.clone()) {
            args.extend(["--model".into(), model]);
        }
        let mut cmd = self.command(&args);
        let input = Self::input_line(&request);
        AnswerStream::spawn(move |sink| async move {
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            run(cmd, input, sink).await
        })
    }

    /// The CLI runs its own tools inside one turn, so a round is an ask (#430).
    fn ask_round(&self, round: AgentRound) -> AnswerStream {
        self.ask(round.into_ask())
    }

    /// Only an API-key endpoint has a one-shot HTTP endpoint behind it. The subscription login
    /// lives in the CLI, so a look through it has no structured call to make; say so rather than
    /// leave the toggle speaking about a look that will never happen.
    ///
    /// The endpoint is called the way the CLI calls it: `x-api-key` for Anthropic's own API, a
    /// Bearer token for a gateway (see [`ClaudeCodeEndpoint::key_variable`]). With no model in
    /// Settings the CLI uses its own default, which cannot be named here; a gateway therefore
    /// needs a model id before a look can share the ask's connection, while Anthropic's API takes
    /// inference's small judge default (what a blank model meant before #415).
    ///
    /// Proxy: the look is a plain HTTP call from `inference`, which enables reqwest's
    /// `system-proxy` detection — the same route every API choice's `ask` takes. `system_proxy`
    /// is handed to the CLI only because the CLI cannot read OS proxy settings and a GUI app does
    /// not inherit shell variables; it does not change how the look is routed.
    fn structured(&self) -> Result<Arc<dyn StructuredAgent>, Issue> {
        let Some(endpoint) = &self.endpoint else {
            return Err(Issue::new(
                IssueKind::Unsupported,
                "proactive looks need a one-shot API endpoint, and this Claude Code login is a \
                 subscription. Choose “Claude Code with an API key” or an API choice to enable \
                 them.",
            ));
        };
        let official = endpoint.is_official();
        if endpoint.model.is_none() && !official {
            return Err(Issue::new(
                IssueKind::Unsupported,
                "proactive looks need a model id for this Claude Code endpoint: the CLI's own \
                 default model cannot be named from Settings, so the look could call a different \
                 model than the ask. Set a model to enable proactive looks.",
            ));
        }
        let inference = Inference::new(InferenceConfig {
            backend: Backend::Anthropic,
            base_url: endpoint.base_url.clone(),
            model: endpoint.model.clone(),
            api_key: Some(endpoint.api_key.clone()),
            auth: if official {
                AnthropicAuth::ApiKey
            } else {
                AnthropicAuth::Bearer
            },
            max_tokens: DEFAULT_MAX_TOKENS,
        })?;
        Ok(Arc::new(inference))
    }
}

async fn run(mut cmd: Command, input: Vec<u8>, sink: Sink) -> Result<(), AgentError> {
    // The CLI is often a launcher whose real work runs in a grandchild; `kill_on_drop` alone
    // would leave that work running when the ask is cancelled (#476). The container is created
    // before spawn so only the assignment follows it. A platform that refuses it leaves
    // `kill_on_drop` as the fallback.
    let mut tree = match ProcessTree::prepare() {
        Ok(tree) => Some(tree),
        Err(error) => {
            eprintln!("tweakie: no process-tree guard for the claude run: {error}");
            None
        }
    };
    let mut child = cmd
        .spawn()
        .map_err(|e| AgentError::Api(format!("could not start claude: {e}")))?;
    if let Some(guard) = tree.as_mut()
        && let Err(error) = guard.attach(&child)
    {
        eprintln!("tweakie: could not attach the claude process tree: {error}");
        tree = None;
    }
    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin
        .write_all(&input)
        .await
        .map_err(|e| AgentError::Api(e.to_string()))?;
    drop(stdin);

    let mut stderr = child.stderr.take().expect("piped stderr");
    let stderr_task = tokio::spawn(async move {
        let mut err = String::new();
        let _ = stderr.read_to_string(&mut err).await;
        err
    });

    let mut lines = BufReader::new(child.stdout.take().expect("piped stdout")).lines();
    let mut streamed_text = false;
    let mut needs_separator = false;
    while let Some(line) = lines
        .next_line()
        .await
        .map_err(|e| AgentError::Api(e.to_string()))?
    {
        match stream::parse(&line) {
            Some(stream::Event::Text(chunk)) => {
                if needs_separator {
                    sink.text("\n\n");
                }
                needs_separator = false;
                streamed_text = true;
                sink.text(chunk);
            }
            Some(stream::Event::ToolUse(name)) => sink.status(stream::status_for_tool(&name)),
            // A new turn after a tool call: keep its text apart from earlier text.
            Some(stream::Event::MessageStart) => needs_separator = streamed_text,
            Some(stream::Event::Result {
                text,
                is_error,
                usage,
            }) => {
                if is_error {
                    return Err(AgentError::Api(text));
                }
                if !streamed_text {
                    sink.text(text);
                    streamed_text = true;
                }
                // Usage comes once, after the last text: when the answer was only in `result`,
                // that text was just sent.
                if let Some((input, output)) = usage {
                    sink.usage(input, output);
                }
            }
            Some(stream::Event::Other) | None => {}
        }
    }

    let status = child
        .wait()
        .await
        .map_err(|e| AgentError::Api(e.to_string()))?;
    // The child exited on its own: disarming keeps a later PID/PGID reuse from being signalled.
    if let Some(tree) = tree.as_mut() {
        tree.disarm();
    }
    if !status.success() && !streamed_text {
        let err = stderr_task.await.unwrap_or_default();
        let message = match err.trim() {
            "" => format!("claude exited with {status}"),
            e => e.to_owned(),
        };
        return Err(AgentError::Api(message));
    }
    Ok(())
}

/// Parses Claude Code's `--output-format stream-json` lines.
pub(crate) mod stream {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    pub enum Event {
        Text(String),
        ToolUse(String),
        MessageStart,
        Result {
            text: String,
            is_error: bool,
            usage: Option<(u64, u64)>,
        },
        Other,
    }

    pub fn status_for_tool(name: &str) -> String {
        match name {
            "WebSearch" => "Searching the web…".into(),
            "WebFetch" => "Reading a web page…".into(),
            other => format!("Using {other}…"),
        }
    }

    #[derive(Deserialize)]
    struct Line {
        #[serde(rename = "type")]
        kind: String,
        event: Option<StreamEvent>,
        result: Option<String>,
        is_error: Option<bool>,
        usage: Option<Usage>,
    }

    /// The `result` event's cost, when the CLI reports it.
    #[derive(Deserialize)]
    struct Usage {
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
    }

    #[derive(Deserialize)]
    struct StreamEvent {
        #[serde(rename = "type")]
        kind: String,
        delta: Option<Delta>,
        content_block: Option<ContentBlock>,
    }

    #[derive(Deserialize)]
    struct Delta {
        #[serde(rename = "type")]
        kind: Option<String>,
        text: Option<String>,
    }

    #[derive(Deserialize)]
    struct ContentBlock {
        #[serde(rename = "type")]
        kind: String,
        name: Option<String>,
    }

    pub fn parse(line: &str) -> Option<Event> {
        let parsed: Line = serde_json::from_str(line).ok()?;
        Some(match parsed.kind.as_str() {
            "stream_event" => {
                let Some(event) = parsed.event else {
                    return Some(Event::Other);
                };
                match event.kind.as_str() {
                    "content_block_delta" => match event.delta {
                        Some(Delta {
                            kind: Some(k),
                            text: Some(text),
                        }) if k == "text_delta" => Event::Text(text),
                        _ => Event::Other,
                    },
                    "content_block_start" => match event.content_block {
                        Some(ContentBlock {
                            kind,
                            name: Some(name),
                        }) if kind == "tool_use" => Event::ToolUse(name),
                        _ => Event::Other,
                    },
                    "message_start" => Event::MessageStart,
                    _ => Event::Other,
                }
            }
            "result" => Event::Result {
                text: parsed.result.unwrap_or_default(),
                is_error: parsed.is_error.unwrap_or(false),
                usage: parsed
                    .usage
                    .and_then(|u| Some((u.input_tokens?, u.output_tokens?))),
            },
            _ => Event::Other,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::stream::{Event, parse, status_for_tool};
    use super::*;
    use contracts::ContextBundle;
    use inference::api::ANTHROPIC_DEFAULT_MODEL;
    use media_manager::api::ConversationTurn;

    #[test]
    fn stream_text_delta() {
        let line = r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}}"#;
        assert_eq!(parse(line), Some(Event::Text("Hi".into())));
    }

    #[test]
    fn tool_use_start() {
        let line = r#"{"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t1","name":"WebSearch","input":{}}}}"#;
        assert_eq!(parse(line), Some(Event::ToolUse("WebSearch".into())));
        assert_eq!(status_for_tool("WebSearch"), "Searching the web…");
    }

    #[test]
    fn message_start() {
        let line =
            r#"{"type":"stream_event","event":{"type":"message_start","message":{"id":"m"}}}"#;
        assert_eq!(parse(line), Some(Event::MessageStart));
    }

    #[test]
    fn result_error() {
        let line = r#"{"type":"result","subtype":"success","is_error":true,"result":"Failed to authenticate"}"#;
        assert_eq!(
            parse(line),
            Some(Event::Result {
                text: "Failed to authenticate".into(),
                is_error: true,
                usage: None,
            })
        );
    }

    #[test]
    fn result_usage_is_reported_when_the_cli_gives_it() {
        let line = r#"{"type":"result","subtype":"success","result":"Hi","usage":{"input_tokens":1200,"output_tokens":34}}"#;
        assert_eq!(
            parse(line),
            Some(Event::Result {
                text: "Hi".into(),
                is_error: false,
                usage: Some((1200, 34)),
            })
        );
    }

    #[test]
    fn non_json_ignored() {
        assert_eq!(parse("not json"), None);
    }

    #[test]
    fn the_cli_reports_image_support() {
        // `input_line` always sends image blocks and Settings hides the switch for this choice,
        // so the hunt must plan its image tiers.
        let provider = ClaudeCodeProvider {
            executable: PathBuf::from("claude"),
            system_proxy: ProxySettings::default(),
            endpoint: None,
        };
        assert!(provider.supports_images());
    }

    fn request(question: &str, bundle: ContextBundle) -> AskRequest {
        AskRequest {
            question: question.into(),
            bundle,
            history: vec![],
        }
    }

    fn packet() -> ContextBundle {
        crate::render::fixtures::bundle(vec![
            crate::render::fixtures::window("Preview"),
            crate::render::fixtures::image("Current screen", &[0xFF, 0xD8]),
        ])
    }

    #[test]
    fn input_line_carries_image_and_question() {
        let data = ClaudeCodeProvider::input_line(&request("What is this?", packet()));
        assert_eq!(data.last(), Some(&b'\n'));
        let json: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(json["type"], "user");
        let types: Vec<_> = json["message"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["type"].as_str())
            .collect();
        assert_eq!(types, [Some("text"), Some("image"), Some("text")]);
    }

    #[test]
    fn sends_earlier_turns_as_text() {
        let mut req = request("And the river?", ContextBundle::default());
        req.history = vec![ConversationTurn::new(
            "What is this?",
            "A map of Paris.",
            "app: Preview",
        )];
        let json: serde_json::Value =
            serde_json::from_slice(&ClaudeCodeProvider::input_line(&req)).unwrap();
        let content = json["message"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        let past = content[0]["text"].as_str().unwrap();
        assert!(past.starts_with("<conversation_history>"));
        assert!(
            past.contains("<user>\n<context>\napp: Preview\n</context>\n\nWhat is this?\n</user>")
        );
        assert!(past.contains("<assistant>\nA map of Paris.\n</assistant>"));
        assert!(
            content[1]["text"]
                .as_str()
                .unwrap()
                .ends_with("And the river?")
        );
    }

    #[test]
    fn arguments_allow_only_web_tools_and_no_user_settings() {
        let args = ClaudeCodeProvider::arguments();
        let after = |flag: &str| &args[args.iter().position(|a| a == flag).unwrap() + 1];
        assert!(args.iter().any(|a| a == "-p"));
        assert_eq!(after("--tools"), "WebSearch,WebFetch");
        assert_eq!(after("--allowedTools"), "WebSearch,WebFetch");
        assert_eq!(after("--setting-sources"), "");
        assert!(after("--system-prompt").contains("search the web"));
    }

    fn system() -> ProxySettings {
        ProxySettings {
            https: Some(("127.0.0.1".into(), 7897)),
            http: None,
        }
    }

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn uses_system_proxy_when_env_has_none() {
        let e = ClaudeCodeProvider::environment(env(&[("HOME", "/tmp")]), &system());
        assert_eq!(e["HTTPS_PROXY"], "http://127.0.0.1:7897");
        assert_eq!(e["HOME"], "/tmp");
    }

    #[test]
    fn keeps_explicit_env_proxy() {
        let e =
            ClaudeCodeProvider::environment(env(&[("HTTPS_PROXY", "http://proxy:1")]), &system());
        assert_eq!(e["HTTPS_PROXY"], "http://proxy:1");
    }

    #[test]
    fn no_proxy_when_system_disabled() {
        let e = ClaudeCodeProvider::environment(env(&[]), &ProxySettings::default());
        assert!(!e.contains_key("HTTPS_PROXY"));
    }

    #[test]
    fn strips_host_session_variables() {
        let e = ClaudeCodeProvider::environment(
            env(&[
                ("CLAUDECODE", "1"),
                ("CLAUDE_CODE_ENTRYPOINT", "desktop"),
                ("CLAUDE_CODE_SESSION_ID", "x"),
                ("CLAUDE_AGENT_SDK_VERSION", "1"),
                ("CLAUDE_PID", "1"),
                ("CLAUDE_EFFORT", "high"),
                ("ANTHROPIC_BASE_URL", "http://host"),
                ("CLAUDE_CONFIG_DIR", "/cfg"),
                ("ANTHROPIC_API_KEY", "k"),
                ("HOME", "/h"),
            ]),
            &ProxySettings::default(),
        );
        let mut keys: Vec<_> = e.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["ANTHROPIC_API_KEY", "CLAUDE_CONFIG_DIR", "HOME"]);
    }

    #[test]
    fn keeps_base_url_without_host_marker() {
        let e = ClaudeCodeProvider::environment(
            env(&[
                ("ANTHROPIC_BASE_URL", "http://gw"),
                ("CLAUDE_CONFIG_DIR", "/cfg"),
            ]),
            &ProxySettings::default(),
        );
        assert_eq!(e["ANTHROPIC_BASE_URL"], "http://gw");
        assert_eq!(e["CLAUDE_CONFIG_DIR"], "/cfg");
    }

    fn endpoint(base_url: Option<&str>) -> ClaudeCodeEndpoint {
        ClaudeCodeEndpoint {
            base_url: base_url.map(String::from),
            api_key: " sk-test ".into(),
            model: None,
        }
    }

    #[test]
    fn gateway_endpoint_replaces_inherited_provider_variables() {
        let mut e = env(&[
            ("ANTHROPIC_API_KEY", "old"),
            ("ANTHROPIC_BASE_URL", "http://old"),
            ("ANTHROPIC_MODEL", "old-model"),
            ("HOME", "/h"),
        ]);
        endpoint(Some(" https://gw.example/api ")).apply(&mut e);
        let mut keys: Vec<_> = e.keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL", "HOME"]);
        assert_eq!(e["ANTHROPIC_AUTH_TOKEN"], "sk-test");
        assert_eq!(e["ANTHROPIC_BASE_URL"], "https://gw.example/api");
    }

    #[test]
    fn official_endpoint_sends_an_api_key() {
        for url in [
            None,
            Some("https://api.anthropic.com/"),
            Some("https://api.anthropic.com/v1"),
            Some("HTTPS://API.Anthropic.com"),
        ] {
            let mut e = env(&[("ANTHROPIC_AUTH_TOKEN", "old")]);
            endpoint(url).apply(&mut e);
            assert_eq!(
                e.get("ANTHROPIC_API_KEY").map(String::as_str),
                Some("sk-test"),
                "{url:?}"
            );
            assert!(!e.contains_key("ANTHROPIC_AUTH_TOKEN"), "{url:?}");
        }
    }

    #[test]
    fn endpoint_debug_hides_the_key() {
        assert!(!format!("{:?}", endpoint(None)).contains("sk-test"));
    }

    #[test]
    fn display_name_says_which_login() {
        let mut provider = ClaudeCodeProvider::new("/bin/claude");
        assert_eq!(provider.display_name(), "Claude Code (subscription)");
        provider.endpoint = Some(endpoint(None));
        assert_eq!(provider.display_name(), "Claude Code (API key)");
        provider.endpoint = Some(ClaudeCodeEndpoint {
            model: Some("glm-5".into()),
            ..endpoint(None)
        });
        assert_eq!(provider.display_name(), "Claude Code (glm-5)");
    }

    #[test]
    fn candidates_cover_home_installs_then_path() {
        let c = ClaudeCodeProvider::candidates(
            Some(Path::new("/home/u")),
            Some(std::ffi::OsStr::new("/x/bin")),
        );
        assert!(c[0].starts_with("/home/u/.local/bin"));
        assert!(c.last().unwrap().starts_with("/x/bin"));
    }

    #[test]
    fn a_subscription_login_explains_it_has_no_one_shot_endpoint() {
        let provider = ClaudeCodeProvider::new("/bin/claude");
        let Err(issue) = provider.structured() else {
            panic!("a subscription login has no one-shot endpoint");
        };
        assert_eq!(issue.kind, IssueKind::Unsupported);
        assert!(issue.message.contains("subscription"), "{issue}");
        assert!(issue.message.contains("API key"), "{issue}");
    }

    #[test]
    fn an_api_key_endpoint_serves_structured_calls() {
        let provider = ClaudeCodeProvider {
            endpoint: Some(ClaudeCodeEndpoint {
                base_url: Some("http://relay.example".into()),
                api_key: "sk-test".into(),
                model: Some("glm-5".into()),
            }),
            ..ClaudeCodeProvider::new("/bin/claude")
        };
        let agent = provider.structured().expect("a one-shot endpoint");
        assert_eq!(agent.model().as_deref(), Some("glm-5"));
    }

    #[test]
    fn a_gateway_without_a_model_cannot_share_the_asks_model() {
        // The CLI's own default is not nameable from Settings, so the look would call some other
        // model; say so instead of reporting Ready and staying silent on every call.
        let provider = ClaudeCodeProvider {
            endpoint: Some(ClaudeCodeEndpoint {
                base_url: Some("http://relay.example".into()),
                api_key: "sk-test".into(),
                model: None,
            }),
            ..ClaudeCodeProvider::new("/bin/claude")
        };
        let Err(issue) = provider.structured() else {
            panic!("a gateway needs a model id");
        };
        assert_eq!(issue.kind, IssueKind::Unsupported);
        assert!(issue.message.contains("model id"), "{issue}");
    }

    #[test]
    fn an_official_endpoint_without_a_model_uses_the_judge_default() {
        let provider = ClaudeCodeProvider {
            endpoint: Some(endpoint(None)),
            ..ClaudeCodeProvider::new("/bin/claude")
        };
        let agent = provider.structured().expect("a one-shot endpoint");
        assert_eq!(
            agent.model().as_deref(),
            Some(ANTHROPIC_DEFAULT_MODEL),
            "Anthropic's API serves the small judge default"
        );
    }

    /// Live end-to-end call through the local Claude Code CLI. Opt in with TWEAKIE_LIVE=1.
    #[tokio::test]
    async fn live_answers_and_follows_up() {
        if std::env::var("TWEAKIE_LIVE").as_deref() != Ok("1") {
            return;
        }
        let provider = ClaudeCodeProvider::new(ClaudeCodeProvider::locate().expect("claude CLI"));
        let mut req = request(
            "Reply with exactly: pong",
            crate::render::fixtures::bundle(vec![crate::render::fixtures::window("Preview")]),
        );
        let answer = provider.ask(req.clone()).collect_text().await.unwrap();
        assert!(answer.to_lowercase().contains("pong"), "{answer}");

        req.history = vec![ConversationTurn::new(
            "Remember this code word for later: PELICAN-42.",
            "Got it, I'll remember PELICAN-42.",
            "app: Notes",
        )];
        req.question = "What was the code word I gave you? Reply with just the word.".into();
        let answer = provider.ask(req).collect_text().await.unwrap();
        assert!(answer.contains("PELICAN-42"), "{answer}");
    }
}
