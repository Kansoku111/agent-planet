//! Subagents that run as another kind of task, with a scripted model for the ordinary task,
//! the fake claude and ad-codex's scripted app-server. No model, network or sign-in of the
//! user's is used.

mod common;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ad_config::settings::SubagentRoute;
use ad_core::{
    AssistantMessage, CancellationToken, ContentBlock, Context, Message, ModelRef, Provider,
    StopReason, StreamEvent, StreamOptions, Usage,
};
use ad_server::server::{self, Running, ServerConfig};
use ad_server::setup::{Selection, Setup};
use ad_server::tasks::subagents::SubagentSettings;
use async_trait::async_trait;
use common::{Folder, TOKEN, Window, claude_options, offline, start_server};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};

const MODEL: &str = r#"["local-llm","scripted"]"#;
const TOOL: &str = "mcp__agent-desk-subagent__subagent";
const SERVER: &str = "agent-desk-subagent";

#[derive(Clone)]
enum Step {
    Text(&'static str),
    /// A call of the subagent tool with this prompt.
    Delegate(&'static str),
}

/// What one request of the scripted model carried.
#[derive(Clone)]
struct Request {
    tools: Vec<(String, String)>,
    results: Vec<String>,
}

#[derive(Default)]
struct Script {
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<Request>>,
    subagents: Mutex<SubagentSettings>,
}

fn reply(content: Vec<ContentBlock>, stop_reason: StopReason) -> AssistantMessage {
    AssistantMessage {
        content,
        provider: "local-llm".into(),
        model: "scripted".into(),
        usage: Usage {
            input: 100,
            output: 10,
            ..Usage::default()
        },
        stop_reason,
        error: None,
        provider_state: None,
        timestamp: ad_core::now_ms(),
    }
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "local-llm"
    }

    async fn stream(
        &self,
        _model: &ModelRef,
        context: &Context,
        _options: &StreamOptions,
        _cancel: CancellationToken,
    ) -> anyhow::Result<BoxStream<'static, StreamEvent>> {
        let results = context
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::ToolResult(result) => Some(
                    result
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.clone()),
                            _ => None,
                        })
                        .collect(),
                ),
                _ => None,
            })
            .collect();
        let tools = context
            .tools
            .iter()
            .map(|tool| (tool.name.clone(), tool.description.clone()))
            .collect();
        let call = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(Request { tools, results });
            format!("call-{}", requests.len())
        };
        let step = self.steps.lock().unwrap().pop_front();
        let events = match step.unwrap_or(Step::Text("（台本の終わり）")) {
            Step::Text(text) => vec![
                StreamEvent::Start,
                StreamEvent::TextDelta {
                    index: 0,
                    delta: text.to_string(),
                },
                StreamEvent::Done {
                    message: reply(vec![ContentBlock::text(text)], StopReason::Stop),
                },
            ],
            Step::Delegate(prompt) => vec![
                StreamEvent::Start,
                StreamEvent::ToolCallStart {
                    index: 0,
                    id: call.clone(),
                    name: TOOL.into(),
                },
                StreamEvent::ToolCallEnd { index: 0 },
                StreamEvent::Done {
                    message: reply(
                        vec![ContentBlock::ToolCall {
                            id: call,
                            name: TOOL.into(),
                            arguments: json!({ "prompt": prompt }),
                        }],
                        StopReason::ToolUse,
                    ),
                },
            ],
        };
        Ok(futures::stream::iter(events).boxed())
    }
}

struct ScriptSetup(Arc<Script>);

impl Setup for ScriptSetup {
    fn catalog(&self) -> Value {
        json!({ "providers": { "local-llm": "ローカル LLM" }, "effortsByModel": {},
            "fallbackEfforts": [], "models": [{ "value": MODEL, "provider": "local-llm",
            "id": "scripted", "name": "台本モデル", "description": null }] })
    }

    fn subagents(&self) -> SubagentSettings {
        self.0.subagents.lock().unwrap().clone()
    }

    fn select(&self, _model: &str, effort: &str) -> anyhow::Result<Selection> {
        Ok(Selection {
            provider: self.0.clone(),
            model: ModelRef {
                provider: "local-llm".into(),
                id: "scripted".into(),
                reasoning: Some(effort.to_string()),
                context_window: 100_000,
                max_output: 0,
                supports_images: false,
            },
            price: None,
        })
    }
}

/// Cargo builds the example beside the tests' folder.
fn fake_claude() -> PathBuf {
    let test = std::env::current_exe().unwrap();
    let fake = test
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .join("examples")
        .join(format!(
            "fake-claude-server{}",
            std::env::consts::EXE_SUFFIX
        ));
    assert!(
        fake.is_file(),
        "{} is missing: run `cargo test -p ad-server` (it builds the examples)",
        fake.display()
    );
    fake
}

fn workspace(folder: &Folder) -> PathBuf {
    let path = folder.0.join("work");
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn lines(file: &Path) -> Vec<Value> {
    std::fs::read_to_string(file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

async fn create(window: &mut Window, work: &Path, mode: &str, text: &str) -> String {
    let params = json!({
        "workspace": work.to_string_lossy(), "model": MODEL, "effort": "medium",
        "permissionMode": mode, "text": text, "images": [],
        "createId": uuid::Uuid::new_v4().to_string(),
    });
    let created = window.ok("thread.create", params).await;
    created["thread"]["id"].as_str().unwrap().to_string()
}

async fn subagents(window: &mut Window, task: &str) -> Vec<Value> {
    let list = window
        .ok("subagents.list", json!({ "threadId": task }))
        .await;
    list["subagents"].as_array().unwrap().clone()
}

fn tool_output(turn: &Value) -> String {
    let item = turn["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "tool")
        .unwrap_or_else(|| panic!("no tool call: {turn}"));
    item["output"].as_str().unwrap_or_default().to_string()
}

/// Waits until `done` is true, for what other tasks of the server do after a reply.
async fn eventually(what: &str, done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{what} never happened");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ordinary_task_delegates_to_claude_code_once_its_sign_in_is_agreed_to() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Arc::new(Script::default());
    let route = SubagentRoute {
        target: "cl".into(),
        model: Some("claude:haiku".into()),
        effort: Some("low".into()),
    };
    script.subagents.lock().unwrap().route = route;
    let log = folder.0.join("starts.jsonl");
    let log_name = log.to_string_lossy().into_owned();
    let config = ServerConfig {
        paths: folder.paths(),
        web_dist: folder.0.join("ui"),
        dev: false,
        code_stamp: "stamp".into(),
        token: TOKEN.into(),
        backend: offline(),
        setup: Some(Arc::new(ScriptSetup(script.clone()))),
        desktop: Arc::new(common::FakeDesktop::default()),
        ops: ad_server::ops::OpsOptions::offline(),
        user: ad_server::config::UserFolders {
            home: Some(folder.0.join("user")),
            agents: Some(folder.0.join("user").join(".agents")),
        },
        claude: claude_options(
            &folder,
            Some(fake_claude()),
            &[("FAKE_CLAUDE_LOG", &log_name)],
        ),
    };
    let running = server::start(config, server::bind(0, 1).await.unwrap()).unwrap();
    let mut window = Window::open(&running).await;
    let patch = json!({ "patch": { "subagentRoutes": { "rpi":
        { "target": "cl", "model": "claude:haiku", "effort": "low" } } } });
    window.ok("settings.update", patch).await;

    // A task limited to its folder gets no Claude Code, which would not be limited.
    script
        .steps
        .lock()
        .unwrap()
        .extend([Step::Delegate("書き換えて"), Step::Text("断られました")]);
    let limited = create(&mut window, &work, "workspace-write", "任せて").await;
    let turn = window.turn_ended(&limited).await;
    let output = tool_output(&turn);
    assert!(
        output.starts_with("Ran on: Claude Code haiku (reasoning low)\n"),
        "{output}"
    );
    assert!(
        output.contains("may only write in its working folder"),
        "{output}"
    );
    let lead = script.requests.lock().unwrap()[0].clone();
    let (_, description) = lead
        .tools
        .iter()
        .find(|(name, _)| name == TOOL)
        .unwrap_or_else(|| panic!("no {TOOL}"));
    assert!(description.contains("Claude Code haiku"), "{description}");
    assert!(!lead.tools.iter().any(|(name, _)| name == "subagent"));
    let refused = subagents(&mut window, &limited).await;
    assert_eq!(refused[0]["status"], "error", "{refused:?}");
    assert_eq!(refused[0]["items"][0]["type"], "notice");

    // Before the user agreed to how Claude Code is paid, nothing runs.
    script
        .steps
        .lock()
        .unwrap()
        .extend([Step::Delegate("一つ目の仕事"), Step::Text("同意が必要です")]);
    window.events.clear();
    let task = create(&mut window, &work, "danger-full-access", "任せて").await;
    let turn = window.turn_ended(&task).await;
    assert!(
        tool_output(&turn).contains(ad_claude::auth::AUTH_REQUIRED),
        "{turn}"
    );

    let ask = json!({ "workspace": work });
    let shown = window.ok("team.claudeAuth", ask).await;
    let confirm = json!({ "workspace": work,
        "confirmation": { "challenge": shown["challenge"] } });
    window.ok("claude.confirmAuth", confirm).await;

    script
        .steps
        .lock()
        .unwrap()
        .extend([Step::Delegate("二つ目の仕事"), Step::Text("できました")]);
    window.events.clear();
    let params = json!({ "threadId": task, "messageId": uuid::Uuid::new_v4().to_string(),
        "text": "もう一度", "images": [] });
    window.ok("thread.send", params).await;
    let turn = window.turn_ended(&task).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let expected = "Ran on: Claude Code haiku (reasoning low)\n\necho: 二つ目の仕事";
    let results = script
        .requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .results
        .clone();
    assert_eq!(results.last().unwrap(), expected);

    let children = subagents(&mut window, &task).await;
    assert_eq!(children.len(), 2, "{children:?}");
    let child = &children[1];
    assert_eq!(child["status"], "done", "{child}");
    assert_eq!(child["mode"], "one-shot");
    assert_eq!(child["modelName"], "Claude Code haiku");
    assert_eq!(child["effort"], "low");
    assert_eq!(child["prompt"], "二つ目の仕事");
    assert_eq!(child["usage"]["input"], 100, "{child}");
    let text = child["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "agent")
        .unwrap();
    assert_eq!(text["text"], "echo: 二つ目の仕事");
    // The subscription's limits the child reported reach the windows.
    window
        .wait_for("the limits", |frame| {
            frame["event"] == "claudeLimits" && frame["limits"]["windows"][0]["usedPercent"] == 25.0
        })
        .await;
    window
        .wait_for("the child's frame", |frame| {
            frame["event"] == "subagent"
                && frame["threadId"] == task.as_str()
                && frame["subagent"]["status"] == "done"
        })
        .await;

    // It ran without a terminal, on the chosen model and level, and with no further
    // delegation.
    let started = lines(&log)
        .into_iter()
        .rfind(|start| {
            start["args"]
                .as_array()
                .unwrap()
                .iter()
                .any(|arg| arg == "-p")
        })
        .unwrap();
    let args: Vec<&str> = started["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let after = |flag: &str| args[args.iter().position(|arg| *arg == flag).unwrap() + 1];
    assert_eq!(after("--model"), "haiku");
    assert_eq!(after("--effort"), "low");
    assert!(
        after("--disallowedTools")
            .split(',')
            .any(|tool| tool == "Agent")
    );
    assert!(after("--append-system-prompt").contains("You are a subagent another agent started."));
    assert!(!args.contains(&"--tools"), "{args:?}");
    // Nothing of the child is kept.
    let kept = folder.paths().home.join("subagent-agents");
    eventually("the child's record going", || {
        std::fs::read_dir(&kept).unwrap().all(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .is_none_or(|e| e != "json")
        })
    })
    .await;

    window
        .ok("thread.remove", json!({ "threadId": task }))
        .await;
    assert_eq!(subagents(&mut window, &task).await, Vec::<Value>::new());
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ordinary_task_delegates_to_antigravity_on_the_model_chosen() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Arc::new(Script::default());
    script.subagents.lock().unwrap().route = SubagentRoute {
        target: "agy".into(),
        model: Some("agy:gemini-test-high".into()),
        effort: None,
    };
    let log = folder.0.join("starts.jsonl");
    let log_name = log.to_string_lossy().into_owned();
    let mut config = common::config(
        &folder,
        "stamp",
        TOKEN,
        offline(),
        Some(Arc::new(ScriptSetup(script.clone()))),
        Arc::new(common::FakeDesktop::default()),
    );
    // The fake claude plays agy too.
    config.claude = claude_options(
        &folder,
        Some(fake_claude()),
        &[("FAKE_CLAUDE_LOG", &log_name)],
    );
    let running = server::start(config, server::bind(0, 1).await.unwrap()).unwrap();
    let mut window = Window::open(&running).await;
    // AGY refuses work until its model list is read, which a busy machine reaches late.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while running.app.agy.models().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "agy's models");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let patch = json!({ "patch": { "subagentRoutes": { "rpi":
        { "target": "agy", "model": "agy:gemini-test-high" } } } });
    window.ok("settings.update", patch).await;

    // AGY has no sandbox that keeps it in the folder.
    script
        .steps
        .lock()
        .unwrap()
        .extend([Step::Delegate("書き換えて"), Step::Text("断られました")]);
    let limited = create(&mut window, &work, "workspace-write", "任せて").await;
    let output = tool_output(&window.turn_ended(&limited).await);
    assert!(
        output.starts_with("Ran on: Antigravity gemini-test-high\n"),
        "{output}"
    );
    assert!(output.contains("an Antigravity subagent"), "{output}");

    script
        .steps
        .lock()
        .unwrap()
        .extend([Step::Delegate("調べて"), Step::Text("できました")]);
    let task = create(&mut window, &work, "read-only", "任せて").await;
    let turn = window.turn_ended(&task).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let output = tool_output(&turn);
    assert!(
        output.starts_with("Ran on: Antigravity gemini-test-high\n\necho: You run headless"),
        "{output}"
    );
    assert!(output.ends_with("\n\n調べて"), "{output}");
    let children = subagents(&mut window, &task).await;
    assert_eq!(children[0]["status"], "done", "{children:?}");
    assert_eq!(children[0]["modelName"], "Antigravity gemini-test-high");

    // A read-only task's child may not write or run commands.
    let args: Vec<String> = lines(&log)
        .into_iter()
        .filter_map(|start| serde_json::from_value::<Vec<String>>(start["args"].clone()).ok())
        .rfind(|args| args.iter().any(|arg| arg == "--input-format"))
        .unwrap();
    let after = |flag: &str| args[args.iter().position(|arg| arg == flag).unwrap() + 1].clone();
    assert_eq!(after("--model"), "gemini-test-high");
    assert!(after("--settings").contains("write(**)"), "{args:?}");
    assert!(!args.iter().any(|arg| arg == "--effort"), "{args:?}");

    // The setting changed after the tool was described: nothing runs on the other model.
    let patch = json!({ "patch": { "subagentRoutes": { "rpi":
        { "target": "agy", "model": "agy:gemini-test-low" } } } });
    window.ok("settings.update", patch).await;
    let started = lines(&log).len();
    script
        .steps
        .lock()
        .unwrap()
        .extend([Step::Delegate("後から"), Step::Text("止まりました")]);
    let task = create(&mut window, &work, "danger-full-access", "任せて").await;
    let output = tool_output(&window.turn_ended(&task).await);
    assert!(
        output.contains("setting changed after this tool was described"),
        "{output}"
    );
    assert_eq!(lines(&log).len(), started, "nothing started");

    // Without a model the task gets no other subagent instead, and the tool says why.
    script.subagents.lock().unwrap().route = SubagentRoute {
        target: "agy".into(),
        model: None,
        effort: None,
    };
    let patch =
        json!({ "patch": { "subagentRoutes": { "rpi": { "target": "agy", "model": null } } } });
    window.ok("settings.update", patch).await;
    script
        .steps
        .lock()
        .unwrap()
        .extend([Step::Delegate("モデルなし"), Step::Text("止まりました")]);
    let task = create(&mut window, &work, "danger-full-access", "任せて").await;
    let output = tool_output(&window.turn_ended(&task).await);
    assert!(
        output.starts_with("Ran on: Antigravity (no model chosen)"),
        "{output}"
    );
    assert!(output.contains("モデルが選ばれていません"), "{output}");
    assert_eq!(lines(&log).len(), started, "nothing started");
    running.stop().await.unwrap();
}

/// ad-codex's scripted app-server, writing what it is sent to `codex.log`.
fn scripted_codex(folder: &Folder) -> ad_server::backend::BackendOptions {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ad-codex/tests/fake/app-server.mjs"
    );
    let file = |name: &str| folder.0.join(name).to_string_lossy().into_owned();
    let program = ad_codex::Program {
        path: "node".into(),
        args: vec![
            script.into(),
            "--log".into(),
            file("codex.log"),
            "--control".into(),
            file("codex-control.json"),
        ],
    };
    let mut backend = offline();
    backend.codex = Some(Arc::new(move || Ok(program.clone())));
    backend
}

/// The parameters of the app's requests to Codex of `method`.
fn sent(folder: &Folder, method: &str) -> Vec<Value> {
    lines(&folder.0.join("codex.log"))
        .into_iter()
        .filter(|entry| entry["in"]["method"] == method)
        .map(|entry| entry["in"]["params"].clone())
        .collect()
}

async fn codex_ended(window: &mut Window, task: &str) -> Value {
    let frame = window
        .wait_for("a finished Codex turn", |frame| {
            frame["event"] == "codexTurn"
                && frame["taskId"] == task
                && frame["turn"]["status"] != "running"
        })
        .await;
    frame["turn"].clone()
}

async fn codex_send(window: &mut Window, task: &str, text: &str) -> Value {
    window.events.clear();
    window
        .ok("codex.task.send", json!({ "taskId": task, "text": text }))
        .await;
    codex_ended(window, task).await
}

/// A client of the MCP server a task was given.
async fn connect(entry: &Value) -> ad_mcp::McpServer {
    let url = entry["url"].as_str().unwrap().to_string();
    let headers = serde_json::from_value(entry["http_headers"].clone()).unwrap();
    let transport = ad_mcp::McpTransport::Http { url, headers };
    let mut config = ad_mcp::McpServerConfig::new(SERVER, transport);
    config.tool_timeout = Some(Duration::from_secs(60));
    ad_mcp::McpServer::start(config, &CancellationToken::new())
        .await
        .unwrap()
}

/// The tool's answer: its text and whether it is an error.
async fn delegate(client: &ad_mcp::McpServer, prompt: &str) -> (String, bool) {
    let reply = client
        .call_tool(
            "subagent",
            json!({ "prompt": prompt }),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let text = reply["content"][0]["text"].as_str().unwrap().to_string();
    (text, reply["isError"] == true)
}

async fn start_with_codex(folder: &Folder) -> (Running, Window) {
    let running = start_server(folder, "s", TOKEN, scripted_codex(folder), None).await;
    running.app.gp.account.read().await.unwrap();
    let window = Window::open(&running).await;
    (running, window)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_task_gets_the_tool_and_its_child_runs_on_the_tasks_own_model() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let (running, mut window) = start_with_codex(&folder).await;
    let created = window
        .ok(
            "codex.task.create",
            json!({ "workspace": work, "model": "gpt-6-luna", "effort": "low",
                "permissionMode": "danger-full-access" }),
        )
        .await;
    let task = created["task"]["id"].as_str().unwrap().to_string();
    let turn = codex_send(&mut window, &task, "hello").await;
    assert_eq!(turn["status"], "done", "{turn}");

    let thread = sent(&folder, "thread/start")[0].clone();
    let entry = thread["config"]["mcp_servers"][SERVER].clone();
    let base = format!("http://127.0.0.1:{}/mcp/", running.port);
    assert!(entry["url"].as_str().unwrap().starts_with(&base), "{entry}");
    assert_eq!(entry["tool_timeout_sec"], 21_600);
    let instructions = thread["developerInstructions"].as_str().unwrap();
    assert!(instructions.contains("never use them"), "{instructions}");
    assert_eq!(thread["config"]["features.multi_agent"], false);

    let client = connect(&entry).await;
    let tools = client.tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "subagent");
    assert!(
        tools[0].description.contains("Codex gpt-6-luna"),
        "{}",
        tools[0].description
    );

    let (text, failed) = delegate(&client, "hello child").await;
    assert!(!failed, "{text}");
    assert_eq!(
        text,
        "Ran on: Codex gpt-6-luna (reasoning low)\n\nHello from the fake."
    );
    let child = sent(&folder, "thread/start")[1].clone();
    assert_eq!(child["model"], "gpt-6-luna");
    assert_eq!(child["config"]["model_reasoning_effort"], "low");
    assert_eq!(child["config"]["mcp_servers"], json!({}));
    assert_eq!(child["approvalPolicy"], "never");
    assert_eq!(child["sandbox"], "danger-full-access");
    let instructions = child["developerInstructions"].as_str().unwrap();
    assert!(
        instructions.contains("You are a subagent another agent started."),
        "{instructions}"
    );
    assert!(!instructions.contains("never use them"), "{instructions}");

    let (text, failed) = delegate(&client, "fail now").await;
    assert!(failed, "{text}");
    assert_eq!(
        text,
        "Ran on: Codex gpt-6-luna (reasoning low)\nthe model failed"
    );

    // A cancelled call stops its child.
    let interrupts = sent(&folder, "turn/interrupt").len();
    let cancel = CancellationToken::new();
    let call = client.call_tool("subagent", json!({ "prompt": "wait here" }), &cancel);
    let (result, ()) = tokio::join!(call, async {
        window
            .wait_for("the waiting child", |frame| {
                frame["event"] == "subagent"
                    && frame["subagent"]["prompt"] == "wait here"
                    && frame["subagent"]["items"]
                        .as_array()
                        .is_some_and(|items| !items.is_empty())
            })
            .await;
        cancel.cancel();
    });
    assert!(result.is_err(), "{result:?}");
    let cancelled = window
        .wait_for("the stopped child", |frame| {
            frame["event"] == "subagent"
                && frame["subagent"]["prompt"] == "wait here"
                && frame["subagent"]["status"] != "running"
        })
        .await;
    assert_eq!(cancelled["subagent"]["status"], "cancelled", "{cancelled}");
    assert_eq!(sent(&folder, "turn/interrupt").len(), interrupts + 1);

    let children = subagents(&mut window, &task).await;
    let statuses: Vec<&str> = children
        .iter()
        .map(|child| child["status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, ["done", "error", "cancelled"]);
    // The children's tasks are gone and were never listed.
    eventually("the children going", || {
        running.app.gp.runner.list().len() == 1
    })
    .await;
    assert!(
        !window
            .events
            .iter()
            .any(|frame| { frame["event"] == "codexTask" && frame["task"]["id"] != task.as_str() })
    );
    assert!(!running.app.busy());

    // Switched off, the next message goes without the tool.
    let off = json!({ "patch": { "subagentsEnabled": false } });
    window.ok("settings.update", off).await;
    let (text, failed) = delegate(&client, "hello again").await;
    assert!(failed && text.contains("disabled"), "{text}");
    codex_send(&mut window, &task, "hello").await;
    let resumed = sent(&folder, "thread/resume").pop().unwrap();
    assert_eq!(resumed["config"]["mcp_servers"], json!({}));

    // Removing the task takes its address away.
    window
        .ok("codex.task.remove", json!({ "taskId": task }))
        .await;
    let base = entry["url"].as_str().unwrap();
    let grant = base.rsplit('/').next().unwrap().to_string();
    eventually("the address going", || {
        !running.app.builtin_mcp.http.revoke(&grant)
    })
    .await;
    assert_eq!(subagents(&mut window, &task).await, Vec::<Value>::new());
    client.shutdown().await;
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_task_runs_a_custom_model_as_its_orchestrator() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let (running, mut window) = start_with_codex(&folder).await;
    let patch = json!({ "patch": { "customModelsBase": [], "customModels": [{
        "id": "pair", "name": "Pair", "orchestrator": "codex:gpt-6-luna", "orchestratorEffort": "high",
        "worker": "codex:gpt-6-luna", "workerEffort": "low", "maxCalls": 3, "maxRevisions": 1 }] } });
    window.ok("settings.update", patch).await;
    let created = window
        .ok(
            "codex.task.create",
            json!({ "workspace": work, "custom": "custom:pair",
                "permissionMode": "danger-full-access" }),
        )
        .await;
    assert_eq!(created["task"]["custom"], "custom:pair", "{created}");
    assert_eq!(created["task"]["effort"], "high");
    assert_eq!(created["task"]["model"], "gpt-6-luna");
    let task = created["task"]["id"].as_str().unwrap().to_string();
    codex_send(&mut window, &task, "hello").await;

    let thread = sent(&folder, "thread/start")[0].clone();
    let servers = &thread["config"]["mcp_servers"];
    assert!(servers[SERVER].is_null(), "{servers}");
    let entry = servers["agent-desk-worker"].clone();
    let instructions = thread["developerInstructions"].as_str().unwrap();
    assert!(
        instructions.contains("orchestrator of a custom model"),
        "{instructions}"
    );
    assert!(
        instructions.contains("mcp__agent_desk_worker__worker"),
        "{instructions}"
    );

    let client = connect(&entry).await;
    let call = async |brief: Value| {
        client
            .call_tool("worker", brief, &CancellationToken::new())
            .await
            .unwrap()
            .to_string()
    };
    let brief = json!({ "goal": "Say hello.", "steps": ["hello"] });
    let correction = json!({ "goal": "Fix the greeting.", "steps": ["hello"], "revisionOf": 1 });
    let first = call(brief.clone()).await;
    assert!(first.contains("Worker call 1 of 3"), "{first}");
    assert!(first.contains("Ran on: Codex gpt-6-luna"), "{first}");
    let child = sent(&folder, "thread/start")[1].clone();
    let note = child["developerInstructions"].as_str().unwrap();
    assert!(note.contains("You are the worker"), "{note}");
    let revised = call(correction.clone()).await;
    assert!(
        revised.contains("Assignment 1: 0 revisions left"),
        "{revised}"
    );
    assert!(call(correction.clone()).await.contains("reached its limit"));
    let next = call(json!({ "goal": "Say goodbye.", "steps": ["bye"] })).await;
    assert!(next.contains("Worker call 3 of 3"), "{next}");
    assert!(call(brief.clone()).await.contains("used up"));

    // The next request forgets both the assignments and the total.
    codex_send(&mut window, &task, "hello").await;
    assert!(call(correction).await.contains("previous worker call"));
    assert!(call(brief).await.contains("Worker call 1 of 3"));

    // A model chosen on its own takes the worker away from the next turn.
    let plain = window
        .ok(
            "codex.task.update",
            json!({ "taskId": task, "model": "gpt-6-luna", "effort": "low" }),
        )
        .await;
    assert!(plain["task"]["custom"].is_null(), "{plain}");
    codex_send(&mut window, &task, "hello").await;
    let resumed = sent(&folder, "thread/resume").pop().unwrap();
    assert!(
        resumed["config"]["mcp_servers"]["agent-desk-worker"].is_null(),
        "{resumed}"
    );
    client.shutdown().await;
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ordinary_child_of_a_codex_task_counts_in_the_usage_history() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Arc::new(Script::default());
    let setup = Some(Arc::new(ScriptSetup(script.clone())) as Arc<dyn Setup>);
    let running = start_server(&folder, "s", TOKEN, scripted_codex(&folder), setup).await;
    running.app.gp.account.read().await.unwrap();
    let mut window = Window::open(&running).await;
    let patch = json!({ "patch": { "subagentRoutes": { "gp":
        { "target": "rpi", "model": MODEL, "effort": "medium" } } } });
    window.ok("settings.update", patch).await;
    let created = window
        .ok(
            "codex.task.create",
            json!({ "workspace": work, "model": "gpt-6-luna", "effort": "low",
                "permissionMode": "danger-full-access" }),
        )
        .await;
    let task = created["task"]["id"].as_str().unwrap().to_string();
    codex_send(&mut window, &task, "hello").await;
    let thread = sent(&folder, "thread/start")[0].clone();
    let client = connect(&thread["config"]["mcp_servers"][SERVER]).await;

    script
        .steps
        .lock()
        .unwrap()
        .push_back(Step::Text("子の答え"));
    let (text, failed) = delegate(&client, "調べて").await;
    assert!(!failed && text.ends_with("\n\n子の答え"), "{text}");
    let child = subagents(&mut window, &task).await.remove(0);
    assert_eq!(child["usage"]["input"], 100, "{child}");

    // A Codex task's own turns are not counted, so this is the child's request alone.
    let history = &running.app.ops.usage.state()["local"];
    assert_eq!(history["all"]["requests"], 1, "{history}");
    assert_eq!(history["all"]["input"], 100);
    assert_eq!(history["models"][0]["model"], "local-llm/scripted");

    client.shutdown().await;
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_teams_codex_task_gets_no_subagent_tool_and_no_side_chat() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let (running, mut window) = start_with_codex(&folder).await;
    let created = window
        .ok(
            "codex.task.create",
            json!({ "workspace": work, "model": "gpt-6-luna", "effort": "low",
                "permissionMode": "danger-full-access" }),
        )
        .await;
    let task = created["task"]["id"].as_str().unwrap().to_string();
    drop(window);
    running.stop().await.unwrap();

    // Teams cannot be started from a window yet: the record of one the task leads.
    let teams = json!({ "version": 1, "teams": [{ "id": "team-1", "secret": "s",
        "workspace": work, "leaderId": task, "leaderKind": "codex",
        "children": [], "queue": [] }] });
    std::fs::write(folder.paths().home.join("teams.json"), teams.to_string()).unwrap();
    let (running, mut window) = start_with_codex(&folder).await;

    let ask = json!({ "kind": "codex", "taskId": task, "text": "どう？" });
    let refused = window.request("sideChat.send", ask).await.unwrap_err();
    assert!(
        refused.contains("サイドチャットは通常のタスクでだけ使えます"),
        "{refused}"
    );
    let turn = codex_send(&mut window, &task, "hello").await;
    assert_eq!(turn["status"], "done", "{turn}");
    let thread = sent(&folder, "thread/start").pop().unwrap();
    assert!(
        thread["config"]["mcp_servers"][SERVER].is_null(),
        "{thread}"
    );
    running.stop().await.unwrap();
}
