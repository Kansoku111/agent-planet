//! The built-in MCP servers in the app: `ad-server mcp <name>` on stdio, the servers the
//! app serves over HTTP, and what a task gets from them. ad-mcp is the client throughout.
//! No test starts a browser or touches the screen.

mod common;

use std::collections::{BTreeMap, VecDeque};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ad_builtin_mcp::{ToolDef, ToolSet};
use ad_config::model_value::model_value;
use ad_core::{
    AssistantMessage, CancellationToken, ContentBlock, Context, Message, ModelRef, Provider,
    StopReason, StreamEvent, StreamOptions, ToolOutput, Usage,
};
use ad_mcp::{McpServer, McpServerConfig, McpTransport};
use ad_server::builtin_mcp::mcp_config;
use ad_server::server::Running;
use ad_server::setup::{Selection, Setup};
use async_trait::async_trait;
use common::{Folder, TOKEN, Window, serve, serve_with};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SERVER: &str = env!("CARGO_BIN_EXE_ad-server");

fn stdio(name: &str, args: &[&str], env: &[(&str, &str)]) -> McpServerConfig {
    let mut config = McpServerConfig::new(
        name,
        McpTransport::Stdio {
            command: SERVER.into(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            env: env
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect::<BTreeMap<_, _>>(),
            cwd: None,
        },
    );
    config.startup_timeout = Duration::from_secs(30);
    config.reconnect.enabled = false;
    config
}

async fn connect(config: McpServerConfig) -> McpServer {
    McpServer::start(config, &CancellationToken::new())
        .await
        .unwrap()
}

async fn call(server: &McpServer, tool: &str, arguments: Value) -> Value {
    server
        .call_tool(tool, arguments, &CancellationToken::new())
        .await
        .unwrap()
}

fn tool_names(server: &McpServer) -> Vec<String> {
    let mut names: Vec<String> = server
        .tools()
        .iter()
        .map(|tool| tool.name.clone())
        .collect();
    names.sort();
    names
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap_or_default()
}

fn save(file: &Path, content: Value) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, content.to_string()).unwrap();
}

#[tokio::test]
async fn the_server_executable_serves_the_history_search_on_stdio() {
    let folder = Folder::new();
    let home = folder.0.join("data");
    let work = folder.0.join("work");
    let workspace = work.to_string_lossy().into_owned();
    save(
        &home.join("threads.json"),
        json!({ "threads": [{ "id": "a", "workspace": workspace, "title": "前の仕事" }] }),
    );
    save(
        &home.join("threads/a.json"),
        json!({ "turns": [{ "id": "t", "user": { "text": "合言葉は青い鉛筆" }, "items": [] }] }),
    );
    // Claude Code's folder is the test's own: the real one is never read.
    let claude = folder.0.join("claude");
    let args = [
        "mcp",
        "history",
        "--home",
        &home.to_string_lossy(),
        "--workspace",
        &workspace,
        "--claude-home",
        &claude.to_string_lossy(),
    ];

    // Off until the setting says otherwise.
    let server = connect(stdio("history", &args, &[])).await;
    assert!(tool_names(&server).is_empty());
    let refused = call(&server, "search", json!({})).await;
    assert_eq!(refused["isError"], true);
    server.shutdown().await;

    save(&home.join("settings.json"), json!({ "historyTool": true }));
    let server = connect(stdio("history", &args, &[])).await;
    assert_eq!(tool_names(&server), ["read", "search"]);
    let found = call(&server, "search", json!({ "query": "青い鉛筆" })).await;
    let found: Value = serde_json::from_str(text(&found)).unwrap();
    assert_eq!(found["results"][0]["session_id"], "thread:a");
    server.shutdown().await;
}

#[cfg(windows)]
#[tokio::test]
async fn the_desktop_server_lists_its_tools_without_touching_the_screen() {
    let folder = Folder::new();
    let home = folder.0.join("data");
    // Without the UI CLI, whatever this PC has installed.
    let none = folder
        .0
        .join("no-agent-desktop")
        .to_string_lossy()
        .into_owned();
    let server = connect(stdio(
        "desktop",
        &["mcp", "desktop", "--home", &home.to_string_lossy()],
        &[("AGENT_PLANET_AGENT_DESKTOP", &none)],
    ))
    .await;
    let names = tool_names(&server);
    assert!(names.contains(&"screenshot".to_string()), "{names:?}");
    assert!(
        !names.iter().any(|name| name.starts_with("ui_")),
        "{names:?}"
    );
    server.shutdown().await;
    assert!(home.join("mcp-desktop/desktop-helper.ps1").is_file());
}

/// A listener that answers like Chrome's debugging port.
async fn fake_debugging_port() -> u16 {
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await;
        }
    });
    port
}

#[tokio::test]
async fn the_browser_server_runs_devtools_against_the_shared_chrome() {
    let folder = Folder::new();
    let home = folder.0.join("data");
    let port = fake_debugging_port().await;
    save(&home.join("chrome-tool.json"), json!({ "port": port }));
    let devtools = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake-devtools-mcp.cjs");
    // Naming a browser that does not exist means none can be started by this test.
    let no_browser = folder.0.join("no-browser").to_string_lossy().into_owned();
    let server = connect(stdio(
        "chrome",
        &[
            "mcp",
            "chrome",
            "--home",
            &home.to_string_lossy(),
            "--workspace",
            "project",
            "--headless",
        ],
        &[
            (
                "AGENT_PLANET_CHROME_DEVTOOLS_MCP",
                &devtools.to_string_lossy(),
            ),
            ("AGENT_PLANET_CHROME", &no_browser),
        ],
    ))
    .await;
    assert_eq!(tool_names(&server), ["navigate_page"]);
    let result = call(&server, "navigate_page", json!({})).await;
    let started: Value = serde_json::from_str(text(&result)).unwrap();
    let args = started["args"].as_array().unwrap();
    assert_eq!(args[0], format!("--browserUrl=http://127.0.0.1:{port}"));
    assert_eq!(args.last().unwrap(), "--workspace=project");
    assert_eq!(started["statistics"], "1");
    assert_eq!(started["updates"], "1");
    // The proxy ends when its client closes it.
    tokio::time::timeout(Duration::from_secs(20), server.shutdown())
        .await
        .expect("the proxy did not end");
}

#[test]
fn a_wrong_mcp_command_fails_with_nothing_on_stdout() {
    let folder = Folder::new();
    let old = folder.0.join("old-data");
    std::fs::create_dir_all(old.join("dsh-home")).unwrap();
    let old = old.to_string_lossy().into_owned();
    for (args, wanted) in [
        (vec!["mcp"], "mcp <name>"),
        (vec!["mcp", "nope"], "unknown MCP server: nope"),
        (vec!["mcp", "history"], "--home is required"),
        // The old app's data folder is not this app's to serve.
        (
            vec!["mcp", "history", "--home", &old, "--workspace", "w"],
            "旧版",
        ),
    ] {
        let output = std::process::Command::new(SERVER)
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {said}");
        assert!(output.stdout.is_empty(), "{args:?}");
        assert!(said.contains(wanted), "{args:?}: {said}");
    }
}

/// The status line of the answer to a raw request.
async fn status_line(port: u16, request: String) -> String {
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = [0u8; 12];
    stream.read_exact(&mut answer).await.unwrap();
    String::from_utf8_lossy(&answer).into_owned()
}

#[tokio::test]
async fn the_app_serves_a_server_to_whoever_holds_its_token() {
    let folder = Folder::new();
    let running = serve(&folder, "s", TOKEN).await;
    let team = ToolSet::new("agent-desk-team").tool(
        ToolDef::new("status", "The children.", json!({ "type": "object" })),
        |_arguments, _context| async { ToolOutput::text("no children") },
    );
    let (grant, spec) = running
        .app
        .builtin_mcp
        .grant("agent-team", Arc::new(team))
        .unwrap();
    let config = mcp_config(spec.with_tool_timeout(Duration::from_secs(600)));
    assert_eq!(config.tool_timeout, Some(Duration::from_secs(600)));
    let server = connect(config.clone()).await;
    assert_eq!(server.tools()[0].public_name, "mcp__agent-team__status");
    assert_eq!(
        text(&call(&server, "status", json!({})).await),
        "no children"
    );

    // The window's token does not open it.
    let post = |host: String, token: &str| {
        format!(
            "POST {} HTTP/1.1\r\nHost: {host}\r\nAuthorization: Bearer {token}\r\n\
             Content-Type: application/json\r\nAccept: application/json, text/event-stream\r\n\
             Content-Length: 2\r\nConnection: close\r\n\r\n{{}}",
            grant.path()
        )
    };
    let local = format!("127.0.0.1:{}", running.port);
    assert_eq!(
        status_line(running.port, post(local, TOKEN)).await,
        "HTTP/1.1 403"
    );
    let rebound = post("example.com".into(), &grant.token);
    assert_eq!(status_line(running.port, rebound).await, "HTTP/1.1 421");

    assert!(running.app.builtin_mcp.http.revoke(&grant.id));
    assert!(
        McpServer::start(config, &CancellationToken::new())
            .await
            .is_err()
    );
    server.shutdown().await;
    running.stop().await.unwrap();
}

const MODEL: &str = r#"["local-llm","scripted"]"#;

enum Step {
    Text(&'static str),
    Tool(&'static str, Value),
}

/// A model that answers from a script and records what it was sent.
#[derive(Default)]
struct Script {
    steps: Mutex<VecDeque<Step>>,
    /// The tool results of each request.
    results: Mutex<Vec<Vec<String>>>,
    /// The names of the tools offered with each request.
    offered: Mutex<Vec<Vec<String>>>,
    /// The user's own MCP servers.
    mcp: Mutex<Option<Value>>,
}

impl Script {
    fn push(&self, step: Step) {
        self.steps.lock().unwrap().push_back(step);
    }

    /// The built-in tools the latest request offered.
    fn mcp_tools(&self) -> Vec<String> {
        let offered = self.offered.lock().unwrap();
        let mut names: Vec<String> = offered
            .last()
            .unwrap()
            .iter()
            .filter(|name| name.starts_with("mcp__"))
            .cloned()
            .collect();
        names.sort();
        names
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
        self.offered
            .lock()
            .unwrap()
            .push(context.tools.iter().map(|tool| tool.name.clone()).collect());
        let results = context
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::ToolResult(result) => Some(
                    result
                        .content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect(),
                ),
                _ => None,
            })
            .collect();
        let call = {
            let mut seen = self.results.lock().unwrap();
            seen.push(results);
            seen.len()
        };
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Step::Text("（台本の終わり）"));
        let (content, stop_reason) = match step {
            Step::Text(text) => (ContentBlock::text(text), StopReason::Stop),
            Step::Tool(name, arguments) => (
                ContentBlock::ToolCall {
                    id: format!("call-{call}"),
                    name: name.into(),
                    arguments,
                },
                StopReason::ToolUse,
            ),
        };
        let message = AssistantMessage {
            content: vec![content],
            provider: "local-llm".into(),
            model: "scripted".into(),
            usage: Usage::default(),
            stop_reason,
            error: None,
            provider_state: None,
            timestamp: ad_core::now_ms(),
        };
        let events = [StreamEvent::Start, StreamEvent::Done { message }];
        Ok(futures::stream::iter(events).boxed())
    }
}

struct ScriptSetup(Arc<Script>);

impl Setup for ScriptSetup {
    fn catalog(&self) -> Value {
        json!({ "providers": { "local-llm": "ローカル LLM" }, "effortsByModel": {},
            "fallbackEfforts": [], "models": [{ "value": MODEL, "provider": "local-llm",
            "id": "scripted", "name": "scripted", "description": null }] })
    }

    fn mcp_servers(&self) -> anyhow::Result<Vec<McpServerConfig>> {
        let configured = self.0.mcp.lock().unwrap();
        Ok(configured
            .as_ref()
            .map(ad_mcp::parse_mcp_servers)
            .transpose()?
            .unwrap_or_default())
    }

    fn select(&self, model: &str, _effort: &str) -> anyhow::Result<Selection> {
        assert_eq!(model, model_value("local-llm", "scripted"));
        Ok(Selection {
            provider: self.0.clone(),
            model: ModelRef {
                provider: "local-llm".into(),
                id: "scripted".into(),
                reasoning: None,
                context_window: 100_000,
                max_output: 0,
                supports_images: false,
            },
            price: None,
        })
    }
}

/// Runs a new task to its end and gives the finished turn.
async fn task(window: &mut Window, work: &Path, text: &str) -> Value {
    let created = window
        .ok(
            "thread.create",
            json!({ "workspace": work.to_string_lossy(), "model": MODEL, "effort": "medium",
                    "permissionMode": "workspace-write", "text": text, "images": [],
                    "createId": uuid::Uuid::new_v4().to_string() }),
        )
        .await;
    let thread = created["thread"]["id"].as_str().unwrap().to_string();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    turn
}

fn notices(turn: &Value) -> Vec<&str> {
    turn["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "notice")
        .filter_map(|item| item["text"].as_str())
        .collect()
}

/// A server whose tasks get the built-in servers, with only the history search switched on:
/// the others need outside programs or the screen. The image tool (src/gp.rs) is off too, so
/// that a task's `mcp__` tools are the servers' alone.
async fn with_history(folder: &Folder, script: &Arc<Script>) -> (Running, Window) {
    let running = serve_with(folder, "s", TOKEN, Arc::new(ScriptSetup(script.clone()))).await;
    running.app.builtin_mcp.enable(SERVER.into());
    running
        .app
        .backend
        .settings
        .mutate(|settings| {
            settings.history_tool = true;
            settings.browser_tool = false;
            settings.desktop_tool = false;
            settings.image_tool = false;
            Ok(())
        })
        .unwrap();
    let window = Window::open(&running).await;
    (running, window)
}

#[tokio::test]
async fn a_task_searches_the_conversations_the_app_saved() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let script = Arc::new(Script::default());
    let (running, mut window) = with_history(&folder, &script).await;

    script.push(Step::Text("覚えておきます"));
    task(&mut window, &work, "合言葉は青い鉛筆です").await;
    assert_eq!(
        script.mcp_tools(),
        ["mcp__history__read", "mcp__history__search"]
    );

    script.push(Step::Tool(
        "mcp__history__search",
        json!({ "query": "青い鉛筆", "role": "user" }),
    ));
    script.push(Step::Text("見つかりました"));
    let turn = task(&mut window, &work, "前の合言葉を探して").await;
    assert!(notices(&turn).is_empty(), "{turn}");
    let answer = script.results.lock().unwrap().last().unwrap()[0].clone();
    let found: Value = serde_json::from_str(&answer).unwrap();
    let texts: Vec<&str> = found["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|hit| hit["snippet"].as_str())
        .collect();
    assert!(texts.contains(&"合言葉は青い鉛筆です"), "{answer}");

    // Switched off, the next turn does not get it.
    running
        .app
        .backend
        .settings
        .mutate(|settings| {
            settings.history_tool = false;
            Ok(())
        })
        .unwrap();
    script.push(Step::Text("はい"));
    task(&mut window, &work, "もう一度").await;
    assert!(script.mcp_tools().is_empty());
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_users_server_of_the_same_name_is_used_instead() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let script = Arc::new(Script::default());
    // The user's own "history": the same program on a folder where the search is off, so it
    // offers nothing.
    let elsewhere = folder.0.join("elsewhere").to_string_lossy().into_owned();
    *script.mcp.lock().unwrap() = Some(json!({ "mcpServers": { "history": {
        "command": SERVER,
        "args": ["mcp", "history", "--home", elsewhere, "--workspace", elsewhere],
    } } }));
    let (running, mut window) = with_history(&folder, &script).await;
    script.push(Step::Text("はい"));
    let turn = task(&mut window, &work, "こんにちは").await;
    let said = notices(&turn);
    assert_eq!(said.len(), 1, "{turn}");
    assert!(said[0].contains("mcp.json に history があるので"), "{turn}");
    assert!(script.mcp_tools().is_empty());
    running.stop().await.unwrap();
}

/// Closes the browser that `home`'s port file names, over its DevTools socket.
async fn close_browser(home: &Path) {
    let saved: Value =
        serde_json::from_slice(&std::fs::read(home.join("chrome-tool.json")).unwrap()).unwrap();
    let port = u16::try_from(saved["port"].as_u64().unwrap()).unwrap();
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("the browser is not running");
    let request = format!(
        "GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    // Chrome may keep the connection open, so the answer is complete once its JSON parses.
    let mut answer = Vec::new();
    let body = loop {
        let mut part = [0u8; 4096];
        let read = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut part))
            .await
            .expect("no answer from the browser")
            .unwrap();
        answer.extend_from_slice(&part[..read]);
        let said = String::from_utf8_lossy(&answer);
        if let Some((_, body)) = said.split_once("\r\n\r\n")
            && let Ok(body) = serde_json::from_str::<Value>(body)
        {
            break body;
        }
        assert!(read > 0, "the browser's answer: {said}");
    };
    let socket = body["webSocketDebuggerUrl"].as_str().unwrap();
    let (mut socket, _) = tokio_tungstenite::connect_async(socket).await.unwrap();
    let close = json!({ "id": 1, "method": "Browser.close" }).to_string();
    futures::SinkExt::send(&mut socket, close.into())
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(Ok(_)) = socket.next().await {}
    })
    .await;
}

/// The whole browser path with the real programs: run it by hand with
/// `cargo test -p ad-server --test integration mcp:: -- --ignored`. The browser is headless, has a profile
/// in a temporary folder and only opens a `data:` page.
#[tokio::test]
#[ignore = "starts a real headless Chrome; needs the chrome-devtools-mcp package"]
async fn a_task_drives_a_real_headless_chrome() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let script = Arc::new(Script::default());
    let (running, mut window) = with_history(&folder, &script).await;
    running
        .app
        .backend
        .settings
        .mutate(|settings| {
            settings.history_tool = false;
            settings.browser_tool = true;
            settings.browser_headless = true;
            Ok(())
        })
        .unwrap();
    script.push(Step::Tool(
        "mcp__chrome__navigate_page",
        // The first tab of a new browser is page 1.
        json!({ "pageId": 1, "type": "url", "url": "data:text/html,<title>ad-check-page</title>ok" }),
    ));
    script.push(Step::Tool("mcp__chrome__list_pages", json!({})));
    script.push(Step::Text("開きました"));
    let turn = task(&mut window, &work, "ページを開いて").await;
    let results = script.results.lock().unwrap().last().unwrap().clone();
    let tools = script.mcp_tools();
    // Closed before the checks, so that a failure leaves no browser behind.
    close_browser(&folder.paths().home).await;
    assert!(notices(&turn).is_empty(), "{turn}");
    assert!(
        tools.contains(&"mcp__chrome__take_snapshot".to_string()),
        "{tools:?}"
    );
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(results[1].contains("ad-check-page"), "{results:?}");
    running.stop().await.unwrap();
    // The closing browser holds files of its profile for a moment.
    let profile = folder.paths().home.join("chrome-tool-profile");
    for _ in 0..100 {
        if !profile.exists() || std::fs::remove_dir_all(&profile).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!profile.exists(), "the browser did not let its profile go");
}
