//! Ordinary tasks through the WebSocket, with a scripted model instead of a real one.

mod common;

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use ad_config::model_value::model_value;
use ad_core::{
    AssistantMessage, CancellationToken, ContentBlock, Context, Message, ModelRef, Provider,
    StopReason, StreamEvent, StreamOptions, Usage,
};
use ad_server::server::Running;
use ad_server::setup::{Selection, Setup};
use async_trait::async_trait;
use common::{Folder, TOKEN, Window, serve_with};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use tokio::sync::Notify;

const MODEL: &str = r#"["local-llm","scripted"]"#;

#[derive(Clone)]
enum Step {
    Text(&'static str),
    /// A tool call with these arguments.
    Tool(&'static str, Value),
    /// Streams the start of an answer and waits to be stopped.
    Hang,
    /// Fails with this error.
    Fail(&'static str),
    /// Streams an answer over almost two seconds.
    Paced,
    /// Waits before the first delta (about 120 ms), then streams for about 160 ms.
    Timed,
    /// `update_goal` with this action on the goal the `/goal` message named.
    Goal(&'static str),
    /// Waits for the test, then answers with the step.
    After(Arc<Notify>, Box<Step>),
}

#[derive(Default)]
struct Script {
    steps: Mutex<VecDeque<Step>>,
    /// What the model was sent, request by request.
    seen: Mutex<Vec<Vec<Message>>>,
    /// The names of the tools offered with each request.
    offered: Mutex<Vec<Vec<String>>>,
    /// The system prompt of each request.
    systems: Mutex<Vec<String>>,
    /// The user's standing instructions in the settings.
    custom: Mutex<String>,
    /// An `{"mcpServers": …}` object for the setup to hand to the tasks.
    mcp: Mutex<Option<Value>>,
}

impl Script {
    fn new(steps: impl IntoIterator<Item = Step>) -> Arc<Self> {
        let script = Script::default();
        script.steps.lock().unwrap().extend(steps);
        Arc::new(script)
    }

    fn push(&self, step: Step) {
        self.steps.lock().unwrap().push_back(step);
    }

    fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// The texts of the messages of one request, tool results included.
    fn texts(&self, request: usize) -> Vec<String> {
        self.seen.lock().unwrap()[request]
            .iter()
            .map(|message| {
                let content = match message {
                    Message::User(user) => &user.content,
                    Message::Assistant(reply) => &reply.content,
                    Message::ToolResult(result) => &result.content,
                };
                content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .collect()
    }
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

fn answer(step: &Step, call: usize) -> Vec<StreamEvent> {
    match step {
        Step::Text(text) => vec![
            StreamEvent::Start,
            StreamEvent::TextDelta {
                index: 0,
                delta: text.to_string(),
            },
            StreamEvent::Done {
                message: reply(vec![ContentBlock::text(*text)], StopReason::Stop),
            },
        ],
        Step::Tool(name, arguments) => {
            let id = format!("call-{call}");
            vec![
                StreamEvent::Start,
                StreamEvent::ToolCallStart {
                    index: 0,
                    id: id.clone(),
                    name: name.to_string(),
                },
                StreamEvent::ToolCallEnd { index: 0 },
                StreamEvent::Done {
                    message: reply(
                        vec![ContentBlock::ToolCall {
                            id,
                            name: name.to_string(),
                            arguments: arguments.clone(),
                        }],
                        StopReason::ToolUse,
                    ),
                },
            ]
        }
        Step::Fail(error) => {
            let mut message = reply(Vec::new(), StopReason::Error);
            message.error = Some(error.to_string());
            vec![StreamEvent::Start, StreamEvent::Error { message }]
        }
        Step::Hang | Step::Paced | Step::Timed | Step::Goal(_) | Step::After(..) => {
            unreachable!()
        }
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
        cancel: CancellationToken,
    ) -> anyhow::Result<BoxStream<'static, StreamEvent>> {
        self.systems
            .lock()
            .unwrap()
            .push(context.system_prompt.clone());
        self.offered
            .lock()
            .unwrap()
            .push(context.tools.iter().map(|tool| tool.name.clone()).collect());
        let call = {
            let mut seen = self.seen.lock().unwrap();
            seen.push(context.messages.clone());
            seen.len()
        };
        let mut step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Step::Text("（台本の終わり）"));
        while let Step::After(gate, next) = step {
            gate.notified().await;
            step = *next;
        }
        if let Step::Goal(action) = step {
            let (id, revision) = named_goal(&context.messages);
            let arguments = json!({ "goal_id": id, "revision": revision, "action": action });
            step = Step::Tool("update_goal", arguments);
        }
        if let Step::Paced = step {
            let text = "x".repeat(200);
            let delta = |text: &str| StreamEvent::TextDelta {
                index: 0,
                delta: text.into(),
            };
            let message = reply(
                vec![ContentBlock::text(format!("a{text}"))],
                StopReason::Stop,
            );
            let events = [
                (0, StreamEvent::Start),
                (0, delta("a")),
                (1100, delta(&text)),
                (700, StreamEvent::Done { message }),
            ];
            return Ok(futures::stream::iter(events)
                .then(|(wait, event)| async move {
                    tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                    event
                })
                .boxed());
        }
        if let Step::Timed = step {
            let delta = |text: &str| StreamEvent::TextDelta {
                index: 0,
                delta: text.into(),
            };
            let message = reply(vec![ContentBlock::text("ab")], StopReason::Stop);
            let events = [
                (0, StreamEvent::Start),
                (120, delta("a")),
                (160, delta("b")),
                (0, StreamEvent::Done { message }),
            ];
            return Ok(futures::stream::iter(events)
                .then(|(wait, event)| async move {
                    tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                    event
                })
                .boxed());
        }
        if let Step::Hang = step {
            let start = futures::stream::iter([
                StreamEvent::Start,
                StreamEvent::TextDelta {
                    index: 0,
                    delta: "考え中".into(),
                },
            ]);
            let end = futures::stream::once(async move {
                cancel.cancelled().await;
                let mut message = reply(vec![ContentBlock::text("考え中")], StopReason::Aborted);
                message.error = Some("aborted".into());
                StreamEvent::Error { message }
            });
            return Ok(start.chain(end).boxed());
        }
        Ok(futures::stream::iter(answer(&step, call)).boxed())
    }
}

/// The goal the model knows: from the latest goal tool result, or else the `/goal` message.
fn named_goal(messages: &[Message]) -> (String, u64) {
    let seen = messages.iter().rev().find_map(|message| match message {
        Message::ToolResult(result) => result.content.iter().find_map(|block| match block {
            ContentBlock::Text { text } => serde_json::from_str::<Value>(text)
                .ok()
                .filter(|value| value["goal"]["id"].is_string()),
            _ => None,
        }),
        _ => None,
    });
    if let Some(seen) = seen {
        let goal = &seen["goal"];
        return (
            goal["id"].as_str().unwrap().to_string(),
            goal["revision"].as_u64().unwrap(),
        );
    }
    let told = messages
        .iter()
        .filter_map(|message| match message {
            Message::User(user) => Some(&user.content),
            _ => None,
        })
        .flatten()
        .find_map(|block| match block {
            ContentBlock::Text { text } => text.split_once("session's goal: "),
            _ => None,
        })
        .expect("no /goal message")
        .1;
    let data: Value = serde_json::Deserializer::from_str(told)
        .into_iter()
        .next()
        .unwrap()
        .unwrap();
    (
        data["id"].as_str().unwrap().to_string(),
        data["revision"].as_u64().unwrap(),
    )
}

struct ScriptSetup(Arc<Script>);

impl Setup for ScriptSetup {
    fn catalog(&self) -> Value {
        json!({ "providers": { "local-llm": "ローカル LLM" }, "effortsByModel": {},
            "fallbackEfforts": [], "models": [{ "value": MODEL, "provider": "local-llm",
            "id": "scripted", "name": "scripted", "description": null }] })
    }

    fn mcp_servers(&self) -> anyhow::Result<Vec<ad_mcp::McpServerConfig>> {
        let configured = self.0.mcp.lock().unwrap();
        Ok(configured
            .as_ref()
            .map(ad_mcp::parse_mcp_servers)
            .transpose()?
            .unwrap_or_default())
    }

    fn custom_instructions(&self, _model: &str) -> String {
        self.0.custom.lock().unwrap().clone()
    }

    fn select(&self, model: &str, effort: &str) -> anyhow::Result<Selection> {
        anyhow::ensure!(model == MODEL, "このモデルは利用できません: {model}");
        Ok(Selection {
            provider: self.0.clone(),
            model: ModelRef {
                provider: "local-llm".into(),
                id: "scripted".into(),
                // The model has no level above `high`.
                reasoning: Some(if effort == "xhigh" { "high" } else { effort }.to_string()),
                context_window: 100_000,
                max_output: 0,
                supports_images: false,
            },
            price: None,
        })
    }
}

async fn start(folder: &Folder, script: &Arc<Script>) -> (Running, Window) {
    let running = serve_with(folder, "s", TOKEN, Arc::new(ScriptSetup(script.clone()))).await;
    let window = Window::open(&running).await;
    (running, window)
}

fn workspace(folder: &Folder) -> std::path::PathBuf {
    let path = folder.0.join("work");
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn create_params(work: &Path, mode: &str, text: &str, create_id: &str) -> Value {
    json!({
        "workspace": work.to_string_lossy(), "model": MODEL, "effort": "medium",
        "permissionMode": mode, "toolMode": "native", "text": text, "images": [],
        "createId": create_id,
    })
}

async fn create(window: &mut Window, work: &Path, mode: &str, text: &str) -> String {
    let created = window
        .ok("thread.create", create_params(work, mode, text, &new_id()))
        .await;
    created["thread"]["id"].as_str().unwrap().to_string()
}

fn tool_items(turn: &Value) -> Vec<&Value> {
    turn["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "tool")
        .collect()
}

/// The turn frame in which a call waits for an answer, other than `answered`.
async fn asking(window: &mut Window, thread: &str, answered: &[String]) -> (Value, String) {
    let frame = window
        .wait_for("approval card", |frame| {
            frame["event"] == "turn"
                && frame["threadId"] == thread
                && tool_items(&frame["turn"]).iter().any(|item| {
                    item["permission"]["requestId"]
                        .as_str()
                        .is_some_and(|id| !answered.iter().any(|old| old == id))
                })
        })
        .await;
    let item = tool_items(&frame["turn"])
        .into_iter()
        .find(|item| item["permission"].is_object())
        .unwrap()
        .clone();
    let request = item["permission"]["requestId"]
        .as_str()
        .unwrap()
        .to_string();
    (item, request)
}

async fn busy(running: &Running) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", running.port))
        .await
        .unwrap();
    let request = format!(
        "GET /api/ping HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
        running.port
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).await.unwrap();
    let body = text.split_once("\r\n\r\n").unwrap().1;
    serde_json::from_str::<Value>(body).unwrap()["busy"] == true
}

#[tokio::test]
async fn the_context_ring_moves_while_the_turn_runs() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let gate = Arc::new(Notify::new());
    let read = Step::Tool(
        "read",
        json!({ "file_path": work.join("none.txt").to_string_lossy() }),
    );
    let last = Step::After(gate.clone(), Box::new(Step::Text("終わり")));
    let script = Script::new([read, last]);
    let (_running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "workspace-write", "調べて").await;
    // The first response is in; the second waits for the gate.
    let frame = window
        .wait_for("the context of the first response", |frame| {
            frame["event"] == "thread"
                && frame["thread"]["id"] == thread.as_str()
                && !frame["thread"]["usage"].is_null()
        })
        .await;
    assert_eq!(frame["thread"]["status"], "running");
    assert_eq!(
        frame["thread"]["usage"],
        json!({ "used": 110, "size": 100000 })
    );
    gate.notify_one();
    assert_eq!(window.turn_ended(&thread).await["status"], "done");
}

#[tokio::test]
async fn a_task_runs_is_saved_and_continues_after_a_restart() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new([Step::Text("返事です")]);
    let (running, mut window) = start(&folder, &script).await;
    assert_eq!(window.hello["catalog"]["models"][0]["value"], MODEL);

    let create_id = new_id();
    let params = create_params(&work, "workspace-write", "  こんにちは\n本文", &create_id);
    let created = window.ok("thread.create", params.clone()).await;
    let thread = created["thread"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["thread"]["title"], "こんにちは");
    assert_eq!(created["thread"]["toolMode"], "native");
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert_eq!(turn["stopReason"], "end_turn");
    assert_eq!(turn["items"][0]["type"], "agent");
    assert_eq!(turn["items"][0]["text"], "返事です");
    assert_eq!(turn["usage"]["requests"], 1);
    assert_eq!(turn["usage"]["input"], 100);
    let notify = window
        .wait_for("notification", |frame| frame["event"] == "notify")
        .await;
    assert_eq!(notify["kind"], "turn-finished");
    assert_eq!(notify["status"], "done");

    let got = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert_eq!(got["thread"]["status"], "idle");
    assert_eq!(
        got["thread"]["usage"],
        json!({ "used": 110, "size": 100000 })
    );
    assert_eq!(got["turns"].as_array().unwrap().len(), 1);

    // The same creation key: the same task, no second request to the model.
    let again = window.ok("thread.create", params.clone()).await;
    assert_eq!(again["thread"]["id"], thread.as_str());
    let mut different = params;
    different["text"] = "ほかの内容".into();
    let refused = window
        .request("thread.create", different)
        .await
        .unwrap_err();
    assert_eq!(refused, "同じ初回作成キーに異なる内容は使えません");

    let status = window
        .ok(
            "thread.messageStatus",
            json!({ "threadId": thread, "messageId": create_id }),
        )
        .await;
    assert_eq!(status["status"], "accepted");
    assert_eq!(status["kind"], "send");
    let replayed = window
        .ok(
            "thread.send",
            json!({ "threadId": thread, "messageId": create_id.to_uppercase(),
                    "text": "  こんにちは\n本文", "images": [] }),
        )
        .await;
    assert_eq!(replayed, status);
    let mismatch = window
        .request(
            "thread.send",
            json!({ "threadId": thread, "messageId": create_id, "text": "x", "images": [] }),
        )
        .await
        .unwrap_err();
    assert_eq!(
        mismatch,
        "同じ messageId に異なるメッセージは送信できません"
    );
    assert_eq!(script.requests(), 1);
    let missing = window
        .ok(
            "thread.messageStatus",
            json!({ "threadId": thread, "messageId": new_id() }),
        )
        .await;
    assert_eq!(missing, json!({ "status": "missing" }));
    let planned = window
        .request(
            "thread.send",
            json!({ "threadId": thread, "text": "x", "images": [], "plan": true }),
        )
        .await
        .unwrap_err();
    assert!(planned.contains("相談のみ"), "{planned}");

    let home = folder.paths().home;
    assert!(
        home.join("threads")
            .join(format!("{thread}.json"))
            .is_file()
    );
    assert!(
        !home
            .join("threads")
            .join(format!("{thread}.live.json"))
            .exists()
    );
    running.stop().await.unwrap();

    let script = Script::new([Step::Text("続きです")]);
    let (running, mut window) = start(&folder, &script).await;
    assert_eq!(window.hello["threads"][0]["id"], thread.as_str());
    assert_eq!(window.hello["threads"][0]["status"], "idle");
    let got = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert_eq!(got["turns"][0]["items"][0]["text"], "返事です");
    window
        .ok(
            "thread.send",
            json!({ "threadId": thread, "messageId": new_id(), "text": "続けて", "images": [] }),
        )
        .await;
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    // The model got the whole earlier conversation.
    assert_eq!(
        script.texts(0),
        ["  こんにちは\n本文", "返事です", "続けて"]
    );
    // The title stays from the first message.
    let got = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert_eq!(got["thread"]["title"], "こんにちは");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn instruction_regression_native_first_write_waits_for_rules() {
    let folder = Folder::new();
    let work = workspace(&folder);
    std::fs::create_dir_all(work.join("src")).unwrap();
    std::fs::write(work.join("src/AGENTS.md"), "NATIVE-RULE").unwrap();
    let write = |file: &str| Step::Tool("write", json!({ "file_path": file, "content": "ok" }));
    let script = Script::new([
        write("src/first.txt"),
        write("src/second.txt"),
        Step::Text("done"),
    ]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "workspace-write", "test").await;
    window.turn_ended(&thread).await;
    running.stop().await.unwrap();
    assert!(!work.join("src/first.txt").exists());
    assert_eq!(
        std::fs::read_to_string(work.join("src/second.txt")).unwrap(),
        "ok"
    );
    assert_eq!(script.texts(2).join("\n").matches("NATIVE-RULE").count(), 1);
}
#[tokio::test]
async fn wider_access_needs_approval_for_that_call_only() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let write = |name: &str, escalate: bool| {
        let mut arguments =
            json!({ "file_path": work.join(name).to_string_lossy(), "content": "x" });
        if escalate {
            arguments["sandbox_permissions"] = "workspace-write".into();
            arguments["justification"] = "ファイルを作るため".into();
        }
        Step::Tool("write", arguments)
    };
    let script = Script::new([
        write("a.txt", false),
        write("a.txt", true),
        write("b.txt", true),
        write("c.txt", false),
        Step::Text("終わりました"),
    ]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "read-only", "ファイルを作って").await;

    let (item, first) = asking(&mut window, &thread, &[]).await;
    assert_eq!(item["status"], "pending");
    assert_eq!(item["name"], "write");
    assert_eq!(item["input"]["justification"], "ファイルを作るため");
    assert_eq!(item["permission"]["options"][0]["kind"], "allow_once");
    let notify = window
        .wait_for("approval notification", |frame| {
            frame["kind"] == "approval-needed"
        })
        .await;
    assert_eq!(notify["tool"], "write");
    window
        .wait_for("pending approval", |frame| {
            frame["event"] == "thread" && frame["thread"]["pendingApproval"] == true
        })
        .await;
    assert!(
        !work.join("a.txt").exists(),
        "nothing ran before the answer"
    );
    window
        .ok(
            "permission.respond",
            json!({ "requestId": first, "optionId": "allow-once" }),
        )
        .await;

    let (_, second) = asking(&mut window, &thread, std::slice::from_ref(&first)).await;
    window
        .ok(
            "permission.respond",
            json!({ "requestId": second, "optionId": "reject-once" }),
        )
        .await;
    let gone = window
        .request(
            "permission.respond",
            json!({ "requestId": first, "optionId": "allow-once" }),
        )
        .await
        .unwrap_err();
    assert_eq!(gone, "この承認リクエストはすでに終了しています");

    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let tools = tool_items(&turn);
    let output = |at: usize| tools[at]["output"].as_str().unwrap().to_string();
    assert_eq!(tools[0]["status"], "failed");
    assert!(output(0).contains("[sandbox: file access denied under read-only mode]"));
    assert!(output(0).contains("escalation available"), "{}", output(0));
    assert_eq!(tools[1]["status"], "completed", "{}", output(1));
    assert_eq!(tools[1]["decision"], "allowed");
    assert_eq!(tools[2]["status"], "failed");
    assert_eq!(tools[2]["decision"], "rejected");
    assert!(output(2).contains("the user rejected escalating this operation"));
    // The approval did not widen the task.
    assert_eq!(tools[3]["status"], "failed");
    assert!(output(3).contains("read-only"));
    assert!(work.join("a.txt").is_file());
    assert!(!work.join("b.txt").exists());
    assert!(!work.join("c.txt").exists());
    let results = script.texts(4);
    assert!(
        results
            .iter()
            .any(|text| text.contains("the user rejected"))
    );
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_running_turn_takes_steers_and_can_be_stopped() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let gate = Arc::new(Notify::new());
    let read = Step::Tool(
        "read",
        json!({ "file_path": work.join("none.txt").to_string_lossy() }),
    );
    let script = Script::new([Step::After(gate.clone(), Box::new(read)), Step::Hang]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "workspace-write", "調べて").await;
    assert!(busy(&running).await);

    let busy_send = window
        .request(
            "thread.send",
            json!({ "threadId": thread, "text": "別件", "images": [] }),
        )
        .await
        .unwrap_err();
    assert_eq!(busy_send, "このタスクはまだ作業中です");
    let queued = json!({
        "threadId": thread, "messageId": new_id(), "text": "もう一度", "deferIfBusy": true,
    });
    assert_eq!(
        window.ok("thread.send", queued.clone()).await,
        json!({ "status": "busy" })
    );
    let widen = window
        .request(
            "thread.update",
            json!({ "threadId": thread, "permissionMode": "danger-full-access" }),
        )
        .await
        .unwrap_err();
    assert_eq!(widen, "実行中は権限モードを変更できません");
    let renamed = window
        .ok(
            "thread.update",
            json!({ "threadId": thread, "title": "調査", "pinned": true }),
        )
        .await;
    assert_eq!(renamed["thread"]["title"], "調査");
    assert_eq!(renamed["thread"]["pinned"], true);
    assert_eq!(renamed["thread"]["status"], "running");

    // A command is not a steer: the window sends it again once the turn has ended.
    let command = window
        .ok(
            "thread.steer",
            json!({ "threadId": thread, "messageId": new_id(), "text": "/compact", "images": [] }),
        )
        .await;
    assert_eq!(command["steered"], false, "{command}");

    let steer_id = new_id();
    let steer =
        json!({ "threadId": thread, "messageId": steer_id, "text": "READMEも見て", "images": [] });
    let steered = window.ok("thread.steer", steer.clone()).await;
    assert_eq!(steered["steered"], true, "{steered}");
    assert_eq!(steered["kind"], "steer");
    assert_eq!(window.ok("thread.steer", steer).await, steered);
    gate.notify_one();
    // The steer reaches the model with the tool's result.
    window
        .wait_for("the second answer", |frame| {
            frame["event"] == "turn"
                && frame["turn"]["items"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item["text"] == "考え中"))
        })
        .await;
    assert!(script.texts(1).iter().any(|text| text == "READMEも見て"));

    // A steer that arrives too late is reported, not lost silently.
    window
        .ok(
            "thread.steer",
            json!({ "threadId": thread, "messageId": new_id(), "text": "もう一つ", "images": [] }),
        )
        .await;
    window
        .ok("thread.cancel", json!({ "threadId": thread }))
        .await;
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "cancelled", "{turn}");
    assert_eq!(turn["usage"]["requests"], 2);
    assert_eq!(turn["usage"]["interruptedRequests"], 1);
    let items = turn["items"].as_array().unwrap();
    assert!(items.iter().any(|item| item["type"] == "steer"));
    assert!(
        items.iter().any(|item| item["type"] == "notice"
            && item["text"].as_str().unwrap().contains("追加の指示")),
        "{turn}"
    );
    assert!(!busy(&running).await);
    let idle = window
        .ok(
            "thread.steer",
            json!({ "threadId": thread, "messageId": new_id(), "text": "x", "images": [] }),
        )
        .await;
    assert_eq!(idle, json!({ "steered": false }));

    script.push(Step::Text("再開しました"));
    let accepted = window.ok("thread.send", queued.clone()).await;
    assert_eq!(accepted["status"], "accepted");
    assert_eq!(window.ok("thread.send", queued).await, accepted);
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let sent = script.texts(2);
    assert_eq!(sent[0], "調べて");
    assert_eq!(sent.last().unwrap(), "もう一度");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn removing_a_task_deletes_its_files_and_keeps_the_creation_receipt() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new([Step::Hang]);
    let (running, mut window) = start(&folder, &script).await;
    // Only the PNG signature: no model would accept it, so the message is not sent.
    let broken = window
        .ok(
            "attachment.add",
            json!({ "name": "b.png", "mimeType": "image/png", "data": "iVBORw0KGgo=" }),
        )
        .await;
    let mut params = create_params(&work, "workspace-write", "", &new_id());
    params["images"] = json!([broken]);
    let refused = window.request("thread.create", params).await.unwrap_err();
    assert!(
        refused.starts_with("添付の画像を読めません: b.png"),
        "{refused}"
    );
    window
        .wait_for("removed", |frame| frame["event"] == "removed")
        .await;
    let one_pixel = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
    let picture = window
        .ok(
            "attachment.add",
            json!({ "name": "a.png", "mimeType": "image/png", "data": one_pixel }),
        )
        .await;
    let document = window
        .ok(
            "attachment.add",
            json!({ "name": "メモ.txt", "mimeType": "text/plain", "data": "aGVsbG8=" }),
        )
        .await;
    let create_id = new_id();
    let mut params = create_params(&work, "workspace-write", "", &create_id);
    params["images"] = json!([picture, document]);
    let created = window.ok("thread.create", params.clone()).await;
    let thread = created["thread"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["thread"]["title"], "a.png");
    window
        .wait_for("the answer", |frame| {
            frame["event"] == "turn"
                && frame["turn"]["items"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item["text"] == "考え中"))
        })
        .await;
    // Not an image model: the user is told, the file's path is in the text.
    let got = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert!(
        got["turns"][0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "notice"),
        "{got}"
    );
    assert!(
        script.texts(0)[0].contains("メモ.txt"),
        "{:?}",
        script.texts(0)
    );

    let attachments = folder.paths().attachments;
    let picture_file = attachments.join(picture["file"].as_str().unwrap());
    let document_file = attachments.join(document["file"].as_str().unwrap());
    assert!(picture_file.is_file() && document_file.is_file());
    let removed = window
        .ok("thread.remove", json!({ "threadId": thread }))
        .await;
    assert_eq!(removed, Value::Null);
    window
        .wait_for("removed", |frame| frame["event"] == "removed")
        .await;
    assert!(!picture_file.exists() && !document_file.exists());
    let home = folder.paths().home;
    assert!(!home.join("threads").join(format!("{thread}.json")).exists());
    assert_eq!(std::fs::read_dir(home.join("sessions")).unwrap().count(), 0);
    // Retrying the creation does not bring it back, even after a restart.
    assert_eq!(
        window.ok("thread.create", params.clone()).await,
        json!({ "removed": true })
    );
    running.stop().await.unwrap();
    let (running, mut window) = start(&folder, &script).await;
    assert_eq!(window.hello["threads"], json!([]));
    assert_eq!(
        window.ok("thread.create", params).await,
        json!({ "removed": true })
    );
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_turn_stopped_by_the_shutdown_is_reported_as_cut_off() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new([Step::Hang]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "workspace-write", "長い作業").await;
    window
        .wait_for("the answer", |frame| {
            frame["event"] == "turn"
                && frame["turn"]["items"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item["text"] == "考え中"))
        })
        .await;
    drop(window);
    running.stop().await.unwrap();

    let (running, mut window) = start(&folder, &script).await;
    let got = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert_eq!(got["turns"][0]["status"], "error", "{got}");
    assert_eq!(
        got["turns"][0]["error"]["message"],
        "アプリの終了により中断されました。"
    );
    assert_eq!(got["turns"][0]["items"][0]["text"], "考え中");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_task_the_restart_cut_off_continues_by_itself() {
    use ad_server::ops::update::resume::{self, Cut, Kind};

    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new([
        Step::Text("終わりました"),
        Step::Hang,
        Step::Text("続きです"),
    ]);
    let (running, mut window) = start(&folder, &script).await;
    // A task whose turn had ended stays as it is.
    let done = create(&mut window, &work, "workspace-write", "短い作業").await;
    window.turn_ended(&done).await;
    let thread = create(&mut window, &work, "workspace-write", "長い作業").await;
    window
        .wait_for("the answer", |frame| {
            frame["event"] == "turn"
                && frame["threadId"] == thread
                && frame["turn"]["items"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item["text"] == "考え中"))
        })
        .await;
    resume::record(&running.app);
    drop(window);
    running.stop().await.unwrap();

    // Only a start that followed the restart takes the note up, and either start drops it.
    let home = folder.paths().home;
    let note = home.join("app-update").join("resume.json");
    let noted = std::fs::read(&note).unwrap();
    assert!(resume::take(&home, false).is_empty());
    assert!(!note.exists());
    std::fs::write(&note, noted).unwrap();
    let cut = resume::take(&home, true);
    assert_eq!(
        cut,
        vec![Cut {
            kind: Kind::Thread,
            id: thread.clone()
        }]
    );
    assert!(!note.exists());

    let (running, mut window) = start(&folder, &script).await;
    tokio::spawn(resume::continue_all(running.app.clone(), cut));
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert_eq!(turn["user"]["text"], resume::TEXT);
    let got = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert_eq!(got["turns"][0]["status"], "error");
    assert_eq!(got["turns"][1]["items"][0]["text"], "続きです");
    // The model reads the cut-off turn before the message to go on.
    let last = script.texts(script.requests() - 1);
    assert!(last.iter().any(|text| text == "長い作業"), "{last:?}");
    assert_eq!(last.last().map(String::as_str), Some(resume::TEXT));
    running.stop().await.unwrap();
}

#[tokio::test]
async fn automatic_continuation_after_a_restart_cannot_change_or_rearm_the_goal() {
    use ad_server::ops::update::resume;

    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new([Step::Hang]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "read-only", "/goal 調べ物").await;
    window
        .wait_for("the interrupted answer", |frame| {
            frame["event"] == "turn"
                && frame["threadId"] == thread
                && frame["turn"]["items"][0]["text"] == "考え中"
        })
        .await;
    resume::record(&running.app);
    drop(window);
    running.stop().await.unwrap();

    let cut = resume::take(&folder.paths().home, true);
    let (running, mut window) = start(&folder, &script).await;
    let goal = || running.app.tasks.record(&thread).unwrap().goal.unwrap();
    let before = goal();
    assert!(!before.armed);
    let edit = json!({
        "goal_id": before.id, "revision": before.revision,
        "action": "edit", "objective": "別の調べ物"
    });
    // Use the latest revision even if an update succeeds. Try resume before pause:
    // a paused goal cannot be resumed by the model even in a human turn.
    script.push(Step::Tool("get_goal", json!({})));
    script.push(Step::Tool("update_goal", edit));
    script.push(Step::Goal("resume"));
    script.push(Step::Goal("pause"));
    script.push(Step::Text("続きです"));
    resume::continue_all(running.app.clone(), cut).await;
    let turn = window.turn_ended(&thread).await;
    let after = goal();
    running.stop().await.unwrap();

    assert_eq!(turn["status"], "done", "{turn}");
    assert_eq!(turn["user"]["text"], resume::TEXT);
    let tools = tool_items(&turn);
    assert_eq!(tools.len(), 4, "{turn}");
    for tool in &tools[1..] {
        let output = tool["output"].as_str().unwrap();
        assert!(output.contains("requires a direct human turn"), "{tools:?}");
    }
    assert_eq!(after, before);
}

#[tokio::test]
async fn a_missing_model_fails_instead_of_switching() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new([]);
    let (running, mut window) = start(&folder, &script).await;
    let nowhere = window
        .request(
            "thread.create",
            create_params(&folder.0.join("none"), "read-only", "x", &new_id()),
        )
        .await
        .unwrap_err();
    assert!(nowhere.starts_with("フォルダが見つかりません"), "{nowhere}");

    let mut params = create_params(&work, "read-only", "x", &new_id());
    params["model"] = model_value("openai-codex", "gpt-5.5").into();
    let created = window.ok("thread.create", params).await;
    let thread = created["thread"]["id"].as_str().unwrap().to_string();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "error", "{turn}");
    assert!(
        turn["error"]["message"]
            .as_str()
            .unwrap()
            .contains("このモデルは利用できません")
    );
    assert_eq!(script.requests(), 0);
    let got = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert_eq!(got["thread"]["status"], "error");
    assert_eq!(
        got["thread"]["model"],
        model_value("openai-codex", "gpt-5.5")
    );

    // Changed by the user, the task works, with no false "history lost" notice.
    window
        .ok(
            "thread.update",
            json!({ "threadId": thread, "model": MODEL }),
        )
        .await;
    script.push(Step::Text("ok"));
    window
        .ok(
            "thread.send",
            json!({ "threadId": thread, "text": "もう一度", "images": [] }),
        )
        .await;
    let turn = window
        .wait_for("second turn", |frame| {
            frame["event"] == "turn"
                && frame["turn"]["user"]["text"] == "もう一度"
                && frame["turn"]["status"] != "running"
        })
        .await;
    assert_eq!(turn["turn"]["status"], "done", "{turn}");
    assert!(
        !turn["turn"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "notice"),
        "{turn}"
    );
    running.stop().await.unwrap();
}

/// Whether a process of this id is still running.
fn alive(pid: u32) -> bool {
    if cfg!(windows) {
        let listed = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&listed.stdout).contains(&format!("\"{pid}\""))
    } else {
        Path::new(&format!("/proc/{pid}")).exists()
    }
}

/// MCP servers run outside the sandbox, so the old app did not gate their tools by mode.
/// Needs Node.js on `PATH` (as the tests of ad-mcp do).
#[tokio::test]
async fn mcp_tools_run_even_in_read_only_and_their_server_stops_with_the_app() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../ad-mcp/tests/fixtures/mcp-test-server.mjs");
    let script = Script::new([
        Step::Tool("mcp__test__echo", json!({ "text": "mcp ok" })),
        Step::Tool("mcp__test__pid", json!({})),
        Step::Text("done"),
    ]);
    *script.mcp.lock().unwrap() = Some(json!({
        "mcpServers": { "test": { "command": "node", "args": [fixture.to_string_lossy()] } }
    }));
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "read-only", "MCP を使って").await;
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let tools = tool_items(&turn);
    assert_eq!(tools[0]["status"], "completed", "{turn}");
    assert_eq!(tools[0]["output"], "mcp ok");
    assert!(tools[0]["decision"].is_null());
    assert!(script.offered.lock().unwrap()[0].contains(&"mcp__test__echo".to_string()));
    let pid: u32 = tools[1]["output"].as_str().unwrap().trim().parse().unwrap();
    assert!(alive(pid), "the server stays up between turns");
    drop(window);
    running.stop().await.unwrap();
    assert!(!alive(pid), "the MCP server outlived the app");
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn a_shell_command_runs_in_the_sandbox_and_writes_in_the_workspace() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let command = "Set-Content -Path made.txt -Value sandboxed; \
                   Write-Output \"read back: $(Get-Content made.txt)\"";
    let script = Script::new([
        Step::Tool(
            "pwsh",
            json!({ "description": "Write a file", "command": command }),
        ),
        Step::Text("done"),
    ]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "workspace-write", "コマンドを実行して").await;
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let tools = tool_items(&turn);
    assert_eq!(tools[0]["status"], "completed", "{turn}");
    let output = tools[0]["output"].as_str().unwrap();
    assert!(output.contains("read back: sandboxed"), "{turn}");
    assert!(work.join("made.txt").is_file());
    assert!(
        script
            .texts(1)
            .iter()
            .any(|text| text.contains("read back: sandboxed"))
    );
    drop(window);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn compact_summarizes_on_request_without_sending_the_command() {
    let folder = Folder::new();
    let work = workspace(&folder);
    std::fs::write(
        work.join("long.txt"),
        format!("{}\n", "row ".repeat(25)).repeat(300),
    )
    .unwrap();
    let script = Script::new([
        Step::Tool("read", json!({ "file_path": "long.txt" })),
        Step::Text("読みました"),
    ]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "read-only", "長いファイルを読んで").await;
    window.turn_ended(&thread).await;

    // The initial view is unchanged. Only the summary request may use a marker.
    assert!(
        script
            .texts(1)
            .iter()
            .any(|text| text.contains("row ") && text.len() > 20_000)
    );
    script.push(Step::Fail("401 unauthorized"));
    let send = |text: &str| json!({ "threadId": thread, "messageId": new_id(), "text": text, "images": [] });
    window
        .ok("thread.send", send("/compact keep the file names"))
        .await;
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert_eq!(turn["user"]["text"], "/compact keep the file names");
    let notices: Vec<&str> = turn["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["text"].as_str())
        .collect();
    assert!(
        !notices.iter().any(|text| text.contains("長いツール結果")),
        "{notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|text| text.contains("要約に失敗しました")),
        "{notices:?}"
    );
    let asked = script.texts(2);
    assert!(asked.last().unwrap().contains("keep the file names"));
    assert!(asked.iter().all(|text| !text.starts_with("/compact")));
    assert!(asked.iter().any(|text| text.contains("recall action=read")));

    script.push(Step::Text(
        "## Primary Request and Intent\n- read the long file",
    ));
    window.ok("thread.send", send("/compact")).await;
    let turn = window.turn_ended(&thread).await;
    let said = turn["items"].to_string();
    assert!(said.contains("古い会話を要約しました"), "{said}");
    assert_eq!(turn["usage"]["requests"], 1);
    let compacted = turn["id"].clone();

    script.push(Step::Text("次の返事"));
    window.ok("thread.send", send("次は？")).await;
    window.turn_ended(&thread).await;
    let asked = script.texts(4);
    assert!(asked[0].contains("<compacted-summary>"), "{asked:?}");
    assert!(
        asked.iter().all(|text| !text.starts_with("/compact")),
        "{asked:?}"
    );
    assert_eq!(asked.last().unwrap(), "次は？");

    // 「セッションのデータ」 counts the summary at its turn, not the one that failed. The
    // conversation is saved a moment after the turn ends.
    let ask = json!({ "kind": "thread", "taskId": thread });
    let mut data = Value::Null;
    for _ in 0..100 {
        data = window.ok("session.data", ask.clone()).await;
        if data["turns"] == 4 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        data["compactions"],
        json!({ "count": 1, "turns": [{ "n": 3, "id": compacted }] })
    );

    // A new task has nothing to summarize, and the model is not asked.
    let before = script.requests();
    let fresh = create(&mut window, &work, "read-only", "/compact").await;
    let turn = window.turn_ended(&fresh).await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert!(
        turn["items"]
            .to_string()
            .contains("要約できる古い会話はまだありません")
    );
    assert_eq!(script.requests(), before);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn standing_instructions_end_the_system_prompt_and_follow_the_settings() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new([Step::Text("はい"), Step::Text("はい")]);
    *script.custom.lock().unwrap() = "  常に敬語で答える。\n".into();
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "read-only", "挨拶して").await;
    window.turn_ended(&thread).await;
    script.custom.lock().unwrap().clear();
    window
        .ok(
            "thread.send",
            json!({ "threadId": thread, "messageId": new_id(), "text": "もう一度", "images": [] }),
        )
        .await;
    window.turn_ended(&thread).await;
    let systems = script.systems.lock().unwrap().clone();
    assert!(
        systems[0].ends_with("<user_instructions>\n常に敬語で答える。\n</user_instructions>"),
        "{}",
        systems[0]
    );
    assert!(systems[0].contains("# User instructions\n\nThe user wrote these"));
    assert!(!systems[1].contains("User instructions"), "{}", systems[1]);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn skills_are_listed_loaded_by_the_model_or_a_slash_word_and_deleted() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let write = |file: &str, name: &str, extra: &str| {
        let path = folder.0.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text =
            format!("---\nname: {name}\ndescription: about {name}\n{extra}---\nDo {name}.\n");
        std::fs::write(&path, text).unwrap();
        path
    };
    write("work/.claude/skills/review/SKILL.md", "review", "");
    let notes = write(
        "user/.agents/skills/notes.md",
        "notes",
        "disable-model-invocation: true\n",
    );
    let gate = Arc::new(Notify::new());
    let script = Script::new([
        Step::Tool("skill", json!({ "name": "review" })),
        Step::Tool("skill", json!({ "name": "notes" })),
        Step::After(gate.clone(), Box::new(Step::Tool("ls", json!({})))),
        Step::Text("見ました"),
    ]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "read-only", "/missing を確認して").await;
    while script.requests() < 3 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let steered = window
        .ok(
            "thread.steer",
            json!({ "threadId": thread, "messageId": new_id(), "text": "/notes も", "images": [] }),
        )
        .await;
    assert_eq!(steered["steered"], true, "{steered}");
    gate.notify_one();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    // The window shows the user's words, not what came with them.
    assert!(
        !turn.to_string().contains("<skill_content name=\\\"notes"),
        "{turn}"
    );

    let system = script.systems.lock().unwrap()[0].clone();
    assert!(
        system.contains("<available_skills>\n- `review`: about review\n</available_skills>"),
        "{system}"
    );
    assert!(script.offered.lock().unwrap()[0].contains(&"skill".to_string()));
    assert_eq!(script.texts(0), ["/missing を確認して"]);
    let loaded = script.texts(1);
    assert!(
        loaded
            .last()
            .unwrap()
            .starts_with("<skill_content name=\"review\">"),
        "{loaded:?}"
    );
    assert!(loaded.last().unwrap().contains("Do review."));
    let refused = script.texts(2);
    assert!(
        refused
            .last()
            .unwrap()
            .contains("not available for model invocation"),
        "{refused:?}"
    );
    let steered = script.texts(3).join("\n");
    assert!(
        steered.contains("/notes も\n<skill_content name=\"notes\">"),
        "{steered}"
    );

    let listed = window
        .ok("skills.list", json!({ "threadId": thread }))
        .await;
    assert_eq!(
        listed["skills"],
        json!([
            { "name": "notes", "description": "about notes" },
            { "name": "review", "description": "about review" },
        ])
    );
    let place = json!({ "workspace": work.to_string_lossy() });
    let overview = window.ok("skills.overview", place).await;
    let row = &overview["skills"][1];
    assert_eq!(row["name"], "notes");
    assert_eq!(row["scope"], "user");
    assert_eq!(row["root"], ".agents/skills");
    assert_eq!(row["modelInvocable"], false);
    assert_eq!(row["translatable"], true);
    let delete =
        |target: &str| json!({ "threadId": thread, "file": row["file"], "target": target });
    let moved = window
        .request("skills.delete", delete(&work.to_string_lossy()))
        .await
        .unwrap_err();
    assert_eq!(moved, "削除対象が変わりました。一覧を確認してください");
    let target = row["target"].as_str().unwrap();
    let deleted = window.ok("skills.delete", delete(target)).await;
    assert_eq!(deleted["deleted"], target);
    assert!(!notes.exists() && work.exists());
    let again = window
        .request("skills.delete", delete(target))
        .await
        .unwrap_err();
    assert_eq!(again, "この skill は見つかりません");
    let nowhere = window
        .request("skills.list", json!({ "workspace": "relative" }))
        .await
        .unwrap_err();
    assert_eq!(nowhere, "ワークスペースがありません");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_used_skill_and_agents_md_are_improved_from_past_turns_and_put_back() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let skill = folder.0.join("work/.claude/skills/review/SKILL.md");
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    let original = "---\nname: review\ndescription: about review\n---\nDo review.\n";
    std::fs::write(&skill, original).unwrap();
    let script = Script::new([
        Step::Tool("skill", json!({ "name": "review" })),
        Step::Text("レビューしました"),
    ]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "read-only", "PR をレビューして").await;
    window.turn_ended(&thread).await;
    let asked = script.requests();
    let place = json!({ "workspace": work.to_string_lossy() });

    // The conversation is saved a moment after the turn ends.
    let mut counts = Value::Null;
    for _ in 0..100 {
        counts = window.ok("skills.usage", place.clone()).await["counts"].clone();
        if counts["review"] == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(counts, json!({ "review": 1 }));
    let overview = window.ok("skills.overview", place.clone()).await;
    let row = &overview["skills"][0];
    assert_eq!(row["name"], "review");
    assert!(row.get("improved").is_none(), "{row}");
    let target = json!({ "workspace": work.to_string_lossy(), "file": row["file"], "target": row["target"] });
    let improved = window.ok("skills.improve", target.clone()).await;
    let material = folder.paths().home.join("improve").join("skill-review.md");
    let prompt = improved["prompt"].as_str().unwrap();
    assert!(prompt.contains(&material.display().to_string()), "{prompt}");
    assert!(prompt.contains(row["file"].as_str().unwrap()), "{prompt}");
    let text = std::fs::read_to_string(&material).unwrap();
    assert!(
        text.contains("> PR をレビューして") && text.contains("> レビューしました"),
        "{text}"
    );
    // The skill's text came back as the tool's output, which the material leaves out.
    assert!(!text.contains("Do review."), "{text}");
    // Preparing asks no model.
    assert_eq!(script.requests(), asked);

    std::fs::write(&skill, original.replace("Do review.", "Do it better.")).unwrap();
    std::fs::write(skill.with_file_name("added.md"), "new").unwrap();
    let overview = window.ok("skills.overview", place.clone()).await;
    assert_eq!(overview["skills"][0]["improved"], true);
    window.ok("skills.restore", target).await;
    assert_eq!(std::fs::read_to_string(&skill).unwrap(), original);
    assert!(!skill.with_file_name("added.md").exists());

    let agents = work.join("AGENTS.md");
    assert_eq!(
        window.ok("agentsMd.state", place.clone()).await["changed"],
        false
    );
    let improved = window.ok("agentsMd.improve", place.clone()).await;
    assert_eq!(improved["count"], 1);
    assert!(
        improved["prompt"]
            .as_str()
            .unwrap()
            .contains(&agents.display().to_string())
    );
    std::fs::write(&agents, "rules").unwrap();
    assert_eq!(
        window.ok("agentsMd.state", place.clone()).await["changed"],
        true
    );
    window.ok("agentsMd.restore", place).await;
    assert!(!agents.exists());
    assert_eq!(script.requests(), asked);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn audits_span_registered_projects_without_requiring_usage_or_creating_restore_points() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let other = folder.0.join("other");
    let nested = other.join("nested");
    std::fs::create_dir_all(other.join(".git")).unwrap();
    std::fs::create_dir_all(&nested).unwrap();
    let script = Script::new([]);
    let (running, mut window) = start(&folder, &script).await;
    for dir in [&work, &other, &nested] {
        window.ok("project.create", json!({"path": dir})).await;
    }
    for method in ["skills.audit", "agentsMd.audit"] {
        assert!(
            window
                .request(method, json!({}))
                .await
                .unwrap_err()
                .contains("監査対象")
        );
    }
    let home = folder.paths().home;
    for dir in [
        work.join(".agents/skills"),
        other.join(".claude/skills"),
        home.join("skills"),
    ] {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("shared.md"),
            "---\nname: shared\ndescription: test\n---\nTest.",
        )
        .unwrap();
    }
    for file in [
        work.join("AGENTS.md"),
        other.join("CLAUDE.md"),
        home.join("AGENTS.md"),
    ] {
        std::fs::write(file, "rule").unwrap();
    }
    let material = home.join("improve");
    for (method, file) in [
        ("skills.audit", "audit-skills.md"),
        ("agentsMd.audit", "audit-agents.md"),
    ] {
        let result = window.ok(method, json!({})).await;
        assert_eq!(result["count"], 3);
        let prompt = result["prompt"].as_str().unwrap();
        assert!(
            prompt.contains(file) && prompt.contains("報告のみ") && prompt.contains("通し番号")
        );
        let text = std::fs::read_to_string(material.join(file)).unwrap();
        if method == "skills.audit" {
            assert_eq!(text.matches("shared.md").count(), 3);
            assert_eq!(text.matches("0回").count(), 3);
        } else {
            assert!(text.contains("CLAUDE.md") && text.contains("nested"));
            assert_eq!(text.matches("AGENTS.md").count(), 2);
        }
    }
    assert!(!material.join("snapshots").exists());
    assert_eq!(script.requests(), 0);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn session_data_names_the_skills_a_task_loaded_by_turn() {
    let folder = Folder::new();
    let work = workspace(&folder);
    for name in ["review", "notes"] {
        let skill = folder
            .0
            .join(format!("work/.claude/skills/{name}/SKILL.md"));
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(
            &skill,
            format!("---\nname: {name}\ndescription: d\n---\nDo.\n"),
        )
        .unwrap();
    }
    let script = Script::new([
        Step::Tool("skill", json!({ "name": "review" })),
        Step::Text("レビューしました"),
        Step::Text("メモしました"),
    ]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "read-only", "PR をレビューして").await;
    let first = window.turn_ended(&thread).await["id"].clone();
    let send = json!({ "threadId": thread, "messageId": new_id(), "text": "/notes で残して", "images": [] });
    window.ok("thread.send", send).await;
    let second = window.turn_ended(&thread).await["id"].clone();

    let ask = json!({ "kind": "thread", "taskId": thread });
    let mut data = Value::Null;
    for _ in 0..100 {
        data = window.ok("session.data", ask.clone()).await;
        if data["turns"] == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(
        data,
        json!({
            "turns": 2,
            "skills": [
                { "name": "review", "read": false, "turns": [{ "n": 1, "id": first }] },
                { "name": "notes", "read": false, "turns": [{ "n": 2, "id": second }] },
            ],
            "compactions": { "count": 0, "turns": [] },
            "ptc": null,
        })
    );
    // A task with nothing saved yet, and a kind the panel does not show.
    let empty = window
        .ok("session.data", json!({ "kind": "codex", "taskId": "none" }))
        .await;
    assert_eq!(
        empty,
        json!({ "turns": 0, "skills": [], "compactions": { "count": 0, "turns": [] }, "ptc": null })
    );
    let unknown = window
        .request("session.data", json!({ "kind": "team", "taskId": thread }))
        .await
        .unwrap_err();
    assert_eq!(unknown, "不明な種類のタスクです");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn the_speed_of_an_answer_is_sent_while_it_arrives_and_kept_with_the_turn() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new([Step::Paced]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "read-only", "長く答えて").await;
    let live = window
        .wait_for("live speed", |frame| {
            frame["event"] == "turnSpeed" && frame["speed"].is_object()
        })
        .await;
    assert_eq!(live["threadId"], thread.as_str());
    assert_eq!(live["speed"]["state"], "streaming", "{live}");
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert_eq!(turn["outputSpeed"]["state"], "done", "{turn}");
    // 10 reported output tokens over the response.
    assert_eq!(turn["outputSpeed"]["basis"], "usage", "{turn}");
    let rate = turn["outputSpeed"]["tokensPerSecond"].as_f64().unwrap();
    assert!((1.0..10.0).contains(&rate), "{rate}");
    let kept = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert_eq!(kept["turns"][0]["outputSpeed"], turn["outputSpeed"]);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_turn_keeps_its_time_breakdown_after_a_restart() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new([Step::Timed]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "read-only", "計測して").await;
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let timing = &turn["timing"];
    let ttft = timing["ttftMs"]
        .as_u64()
        .unwrap_or_else(|| panic!("{timing}"));
    let generation = timing["generationMs"]
        .as_u64()
        .unwrap_or_else(|| panic!("{timing}"));
    assert!((90..500).contains(&ttft), "{timing}");
    assert!((110..600).contains(&generation), "{timing}");
    assert_eq!(timing["toolsMs"], 0, "{timing}");
    assert_eq!(timing["retryMs"], 0, "{timing}");
    assert_eq!(timing["requests"], 1, "{timing}");
    assert_eq!(timing["retries"], 0, "{timing}");

    // Saved with the turn, and read back by a restarted server.
    let file = folder
        .paths()
        .home
        .join("threads")
        .join(format!("{thread}.json"));
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    assert_eq!(&saved["turns"][0]["timing"], timing);
    running.stop().await.unwrap();
    let (running, mut window) = start(&folder, &script).await;
    let got = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert_eq!(&got["turns"][0]["timing"], timing);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_goal_goes_on_by_rounds_until_it_is_complete() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new([
        Step::Text("途中です"),
        Step::Goal("complete"),
        Step::Text("完了しました"),
    ]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "read-only", "/goal テストを通す").await;
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert_eq!(turn["user"]["text"], "/goal テストを通す");
    assert_eq!(script.requests(), 3);
    let first = script.texts(0).join("\n");
    assert!(
        first.contains("[Agent Desk /goal]\nThe app has already created and armed"),
        "{first}"
    );
    let system = script.systems.lock().unwrap()[0].clone();
    assert!(system.contains("Only the user starts a goal"), "{system}");
    let offered = script.offered.lock().unwrap()[0].clone();
    assert!(offered.contains(&"get_goal".to_string()));
    assert!(offered.contains(&"update_goal".to_string()));
    assert!(!offered.contains(&"create_goal".to_string()));
    let round = script.texts(1).pop().unwrap();
    assert!(
        round.starts_with("<goal_round>\nObjective: \"テストを通す\"\nRound: 1/256\n"),
        "{round}"
    );
    let result = script.texts(2).pop().unwrap();
    assert!(result.contains("\"phase\":\"complete\""), "{result}");
    assert!(result.contains("<goal_complete>"), "{result}");
    let listed = window.ok("thread.get", json!({ "threadId": thread })).await;
    let goal = &listed["thread"]["goal"];
    assert_eq!(goal["phase"], "complete", "{listed}");
    assert_eq!(goal["roundsStarted"], 1);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_stop_ends_the_goals_own_rounds_until_the_user_asks_again() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new([Step::Text("調べます"), Step::Hang]);
    let (running, mut window) = start(&folder, &script).await;
    let empty = window
        .request(
            "thread.create",
            create_params(&work, "read-only", "/goal  ", &new_id()),
        )
        .await
        .unwrap_err();
    assert_eq!(empty, "使い方: /goal 達成したい目標");
    assert_eq!(script.requests(), 0);
    let thread = create(&mut window, &work, "read-only", "/goal 長い仕事").await;
    while script.requests() < 2 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let command = json!({ "threadId": thread, "messageId": new_id(), "text": "/goal 別の仕事", "images": [] });
    let steered = window.ok("thread.steer", command.clone()).await;
    assert_eq!(steered["steered"], false, "{steered}");
    window
        .ok("thread.cancel", json!({ "threadId": thread }))
        .await;
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "cancelled", "{turn}");

    let refused = window.request("thread.send", command).await.unwrap_err();
    assert!(refused.starts_with("既存の目標があります"), "{refused}");
    // The goal is still there, but nothing continues it.
    script.push(Step::Text("続きはまだ"));
    window
        .ok(
            "thread.send",
            json!({ "threadId": thread, "messageId": new_id(), "text": "進み具合は？", "images": [] }),
        )
        .await;
    window.turn_ended(&thread).await;
    assert_eq!(script.requests(), 3);

    // Resuming it in the user's own turn arms it again, and the rounds go on.
    script.push(Step::Goal("resume"));
    script.push(Step::Text("再開します"));
    script.push(Step::Goal("complete"));
    script.push(Step::Text("終わりました"));
    // A stop does not change the goal, so the revision from the first message is current.
    window
        .ok(
            "thread.send",
            json!({ "threadId": thread, "messageId": new_id(), "text": "続けて", "images": [] }),
        )
        .await;
    window.turn_ended(&thread).await;
    let resumed = script.texts(4).pop().unwrap();
    assert!(resumed.contains("\"activation\":\"armed\""), "{resumed}");
    let round = script.texts(5).pop().unwrap();
    assert!(round.contains("Round: 2/256"), "{round}");
    let done = script.texts(6).pop().unwrap();
    assert!(done.contains("<goal_complete>"), "{done}");
    assert_eq!(script.requests(), 7);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_turn_the_app_starts_may_end_the_goal_but_not_change_it() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new([Step::Text("調べます"), Step::Hang]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "read-only", "/goal 調べ物").await;
    while script.requests() < 2 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    window
        .ok("thread.cancel", json!({ "threadId": thread }))
        .await;
    window.turn_ended(&thread).await;
    let listed = window.ok("thread.get", json!({ "threadId": thread })).await;
    let id = listed["thread"]["goal"]["id"].as_str().unwrap().to_string();

    // A team's report, say: the goal, active but disarmed by the stop, is the user's to
    // change, pause or resume, until they add an instruction to this very turn.
    let gate = Arc::new(Notify::new());
    let edit = json!({ "goal_id": id, "revision": 1, "action": "edit", "objective": "別の調べ物" });
    for step in [
        Step::Goal("edit"),
        Step::Goal("pause"),
        Step::Goal("resume"),
        Step::After(gate.clone(), Box::new(Step::Tool("get_goal", json!({})))),
        Step::Tool("update_goal", edit),
        Step::Text("変えました"),
    ] {
        script.push(step);
    }
    running
        .app
        .tasks
        .send_from_app(&thread, "子の報告です".into(), Vec::new())
        .await
        .unwrap();
    while script.requests() < 6 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let steer =
        json!({ "threadId": thread, "messageId": new_id(), "text": "目標を変えて", "images": [] });
    let steered = window.ok("thread.steer", steer).await;
    assert_eq!(steered["steered"], true, "{steered}");
    gate.notify_one();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    for request in [3, 4, 5] {
        let refused = script.texts(request).pop().unwrap();
        assert!(
            refused.contains("requires a direct human turn"),
            "{request}: {refused}"
        );
    }
    assert!(script.texts(6).iter().any(|text| text == "目標を変えて"));
    let edited = script.texts(7).pop().unwrap();
    assert!(edited.contains("\"objective\":\"別の調べ物\""), "{edited}");

    // Another report closes it, with no closing instruction: that is for a goal's own round.
    let complete = json!({ "goal_id": id, "revision": 2, "action": "complete" });
    script.push(Step::Tool("update_goal", complete));
    script.push(Step::Text("完了です"));
    running
        .app
        .tasks
        .send_from_app(&thread, "子の最後の報告です".into(), Vec::new())
        .await
        .unwrap();
    window.turn_ended(&thread).await;
    let done = script.texts(9).pop().unwrap();
    assert!(done.contains("\"phase\":\"complete\""), "{done}");
    assert!(!done.contains("<goal_complete>"), "{done}");
    let listed = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert_eq!(listed["thread"]["goal"]["phase"], "complete", "{listed}");
    assert_eq!(listed["thread"]["goal"]["objective"], "別の調べ物");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_task_shows_the_reasoning_level_that_is_really_used() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new([Step::Text("はい")]);
    let (running, mut window) = start(&folder, &script).await;
    let mut params = create_params(&work, "read-only", "質問", &new_id());
    params["effort"] = json!("xhigh");
    let created = window.ok("thread.create", params).await;
    let thread = created["thread"]["id"].as_str().unwrap().to_string();
    window.turn_ended(&thread).await;
    let listed = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert_eq!(listed["thread"]["effort"], "high", "{listed}");
    // The choice the next task starts with is still what the user picked.
    let settings = window.ok("state.get", json!({})).await["settings"].clone();
    assert_eq!(settings["defaultEffort"], "xhigh");
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn recall_native_only_finds_snapshots_of_the_same_task() {
    let folder = Folder::new();
    let work = workspace(&folder);
    std::fs::write(
        work.join("before.txt"),
        format!("{}\noriginal-value", "a".repeat(1200)),
    )
    .unwrap();
    let search = || {
        Step::Tool(
            "recall",
            json!({"action":"search", "query":"original-value"}),
        )
    };
    let script = Script::new([
        Step::Tool("read", json!({"file_path":"before.txt"})),
        search(),
        Step::Text("done"),
        search(),
        Step::Text("done"),
    ]);
    let (running, mut window) = start(&folder, &script).await;
    let id = create(&mut window, &work, "workspace-write", "first").await;
    window.turn_ended(&id).await;
    let hits = script.texts(2).pop().unwrap();
    assert!(hits.contains("snapshot=before.txt:1"), "{hits}");
    let other = create(&mut window, &work, "workspace-write", "second").await;
    window.turn_ended(&other).await;
    assert_eq!(
        script.texts(4).last().unwrap(),
        "No matching archived results."
    );
    window.ok("thread.remove", json!({"threadId":id})).await;
    assert_eq!(
        std::fs::read_dir(folder.paths().home.join("tool-history"))
            .unwrap()
            .count(),
        0
    );
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn recall_shell_has_the_middle_of_a_log_larger_than_the_previous_sandbox_tail() {
    let folder = Folder::new();
    let (shell, command) = if cfg!(windows) {
        (
            "pwsh",
            "'a' * 6000; 'lost-before-tail'; 'x' * 90000; exit 1",
        )
    } else {
        (
            "bash",
            "printf '%06000d\\nlost-before-tail\\n%090000d\\n' 0 0; exit 1",
        )
    };
    let script = Script::new([
        Step::Tool(shell, json!({"description":"make log", "command":command})),
        Step::Tool(
            "recall",
            json!({"action":"search", "query":"lost-before-tail"}),
        ),
        Step::Text("done"),
    ]);
    let (running, mut window) = start(&folder, &script).await;
    let id = create(&mut window, &workspace(&folder), "workspace-write", "logs").await;
    let turn = window.turn_ended(&id).await;
    let preview = script.texts(1).pop().unwrap();
    assert!((64_000..65_000).contains(&preview.len()) && !preview.contains("lost-before-tail"));
    assert!(
        preview.contains("recall action=read") && preview.contains("exit 1"),
        "{preview}"
    );
    let hits = script.texts(2).pop().unwrap();
    assert!(hits.contains("lost-before-tail"), "{hits}");
    assert!(!turn.to_string().contains("archiveText"));
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_evict_results_and_recall_after_restart_keeps_the_transcript() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let mut steps = Vec::new();
    for i in 0..16 {
        let name = format!("file{i}.txt");
        std::fs::write(
            work.join(&name),
            format!(
                "retained-{i}\n{}",
                // Only the first six can be evicted. Together they must free at least
                // 54k tokens to get from the 85k trigger to the unchanged 31k limit.
                format!("{}\n", "x".repeat(1750)).repeat(if i < 6 { 23 } else { 4 })
            ),
        )
        .unwrap();
        steps.push(Step::Tool("read", json!({"file_path":name})));
    }
    steps.push(Step::Text("logged"));
    let script = Script::new(steps);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "workspace-write", "inspect").await;
    let original = window.turn_ended(&thread).await;
    assert_eq!(original["status"], "done");
    assert_eq!(tool_items(&original).len(), 16);
    running.stop().await.unwrap();
    // Simulate the provider reporting context pressure for that request, including cache reads.
    let file = std::fs::read_dir(folder.paths().home.join("sessions"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut saved: Vec<Message> = std::fs::read_to_string(&file)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    let Message::Assistant(last) = saved.last_mut().unwrap() else {
        panic!()
    };
    last.usage.cache_read = 85_000;
    let before = ad_agent::context_breakdown("", &[], &saved);
    let mut lines = Vec::new();
    for message in &saved {
        serde_json::to_writer(&mut lines, message).unwrap();
        lines.push(b'\n');
    }
    std::fs::write(&file, lines).unwrap();
    let Message::ToolResult(oldest) = &saved[2] else {
        panic!()
    };
    let first = &oldest.archive.as_ref().unwrap().id;
    std::fs::write(work.join("file0.txt"), "changed").unwrap();
    let script = Script::new([
        Step::Tool(
            "recall",
            json!({"action":"read", "id":first,"from":4,"count":1}),
        ),
        Step::Text("ok"),
    ]);
    let (running, mut window) = start(&folder, &script).await;
    window
        .ok(
            "thread.send",
            json!({"threadId":thread,"messageId":new_id(),"text":"retrieve", "images":[]}),
        )
        .await;
    window.turn_ended(&thread).await;
    assert_eq!(script.requests(), 2, "no summary request");
    let first_request = script.seen.lock().unwrap()[0].clone();
    let after = ad_agent::context_breakdown("", &[], &first_request);
    eprintln!(
        "estimated tool result tokens before/after: {} / {}",
        before.tool_results, after.tool_results
    );
    assert!(after.tool_results < before.tool_results * 3 / 4);
    assert!(script.texts(0)[2].contains(first));
    assert!(script.texts(0)[32].contains("retained-15"));
    assert!(script.texts(1).last().unwrap().contains("retained-0"));
    running.stop().await.unwrap();
    let rewritten = std::fs::read_to_string(&file).unwrap();
    assert!(rewritten.contains("evicted_at"));
    let transcript = folder
        .paths()
        .home
        .join("threads")
        .join(format!("{thread}.json"));
    assert!(
        std::fs::read_to_string(transcript)
            .unwrap()
            .contains("retained-0")
    );
}

/// Waits until the model was asked at least `count` times.
async fn wait_requests(script: &Script, count: usize) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while script.requests() < count {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the model was not called {count} times"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

async fn wait_idle(running: &Running) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while busy(running).await {
        assert!(tokio::time::Instant::now() < deadline, "still busy");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_follow_up_queued_on_the_server_runs_after_the_window_closed() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let gate = Arc::new(Notify::new());
    let script = Script::new([
        Step::After(gate.clone(), Box::new(Step::Text("一回目"))),
        Step::Text("二回目"),
    ]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "workspace-write", "最初の依頼").await;
    wait_requests(&script, 1).await;
    let follow = new_id();
    let queued = json!({
        "threadId": thread, "messageId": follow, "text": "次の依頼", "images": [],
        "queue": true, "deferIfBusy": true,
    });
    assert_eq!(
        window.ok("thread.send", queued.clone()).await,
        json!({ "status": "queued", "messageId": follow })
    );
    // The same ID and text give the same answer; another text is refused.
    assert_eq!(
        window.ok("thread.send", queued.clone()).await,
        json!({ "status": "queued", "messageId": follow })
    );
    let mut different = queued;
    different["text"] = "別の内容".into();
    assert_eq!(
        window.request("thread.send", different).await.unwrap_err(),
        "同じ messageId に異なるメッセージは送信できません"
    );
    let got = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert_eq!(got["thread"]["status"], "running");
    assert_eq!(got["thread"]["queued"][0]["id"], follow.as_str());
    assert_eq!(got["thread"]["queued"][0]["text"], "次の依頼");
    let status = window
        .ok(
            "thread.messageStatus",
            json!({ "threadId": thread, "messageId": follow }),
        )
        .await;
    assert_eq!(status["status"], "accepted", "{status}");
    assert_eq!(status["queued"], true);

    // No window is open when the first turn ends; the server starts the queued message.
    drop(window);
    gate.notify_one();
    wait_requests(&script, 2).await;
    wait_idle(&running).await;
    assert_eq!(script.texts(1).last().unwrap(), "次の依頼");

    let mut window = Window::open(&running).await;
    let got = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert_eq!(got["thread"]["status"], "idle");
    assert!(got["thread"]["queued"].is_null(), "{got}");
    let turns = got["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0]["status"], "done");
    assert_eq!(turns[1]["status"], "done");
    assert_eq!(turns[1]["user"]["text"], "次の依頼");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_queued_follow_up_starts_even_when_the_turn_failed() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let gate = Arc::new(Notify::new());
    let script = Script::new([
        Step::After(gate.clone(), Box::new(Step::Fail("401 unauthorized"))),
        Step::Text("続きをやりました"),
    ]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "workspace-write", "最初の依頼").await;
    wait_requests(&script, 1).await;
    let follow = new_id();
    window
        .ok(
            "thread.send",
            json!({
                "threadId": thread, "messageId": follow, "text": "続けて", "images": [],
                "queue": true, "deferIfBusy": true,
            }),
        )
        .await;
    gate.notify_one();
    let failed = window.turn_ended(&thread).await;
    assert_eq!(failed["status"], "error", "{failed}");
    let next = window.turn_ended(&thread).await;
    assert_eq!(next["status"], "done", "{next}");
    assert_eq!(next["user"]["text"], "続けて");
    assert_eq!(script.texts(1).last().unwrap(), "続けて");
    let got = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert_eq!(got["thread"]["status"], "idle");
    assert!(got["thread"]["queued"].is_null(), "{got}");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_queued_follow_up_can_be_steered_or_dropped() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let gate = Arc::new(Notify::new());
    let read = Step::Tool(
        "read",
        json!({ "file_path": work.join("none.txt").to_string_lossy() }),
    );
    let script = Script::new([
        Step::After(gate.clone(), Box::new(read)),
        Step::Text("割り込みを読みました"),
    ]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "workspace-write", "最初の依頼").await;
    wait_requests(&script, 1).await;
    let steer_id = new_id();
    let drop_id = new_id();
    for (id, text) in [(&steer_id, "割り込む指示"), (&drop_id, "取り消す指示")] {
        window
            .ok(
                "thread.send",
                json!({
                    "threadId": thread, "messageId": id, "text": text, "images": [],
                    "queue": true, "deferIfBusy": true,
                }),
            )
            .await;
    }
    let frame = window
        .wait_for("two queued follow-ups", |frame| {
            frame["event"] == "thread"
                && frame["thread"]["id"] == thread.as_str()
                && frame["thread"]["queued"]
                    .as_array()
                    .is_some_and(|queued| queued.len() == 2)
        })
        .await;
    assert_eq!(frame["thread"]["queued"][0]["id"], steer_id.as_str());
    assert_eq!(frame["thread"]["queued"][1]["id"], drop_id.as_str());

    let dropped = window
        .ok(
            "thread.dropQueued",
            json!({ "threadId": thread, "messageId": drop_id }),
        )
        .await;
    assert_eq!(dropped, json!({ "removed": true }));
    let steered = window
        .ok(
            "thread.steerQueued",
            json!({ "threadId": thread, "messageId": steer_id }),
        )
        .await;
    assert_eq!(steered["steered"], true, "{steered}");
    assert_eq!(steered["kind"], "steer");
    let got = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert!(got["thread"]["queued"].is_null(), "{got}");

    gate.notify_one();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let asked = script.texts(1);
    assert!(asked.iter().any(|text| text == "割り込む指示"), "{asked:?}");
    assert!(
        asked.iter().all(|text| !text.contains("取り消す指示")),
        "{asked:?}"
    );
    assert_eq!(script.requests(), 2, "the dropped follow-up made no turn");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn queued_follow_ups_survive_a_restart_and_start_on_their_own() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new([Step::Hang]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "workspace-write", "最初の依頼").await;
    wait_requests(&script, 1).await;
    window
        .ok(
            "thread.send",
            json!({
                "threadId": thread, "messageId": new_id(), "text": "再開の依頼", "images": [],
                "queue": true, "deferIfBusy": true,
            }),
        )
        .await;
    let got = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert_eq!(got["thread"]["queued"][0]["text"], "再開の依頼");
    running.stop().await.unwrap();

    let script = Script::new([Step::Text("再開しました")]);
    let (running, mut window) = start(&folder, &script).await;
    wait_requests(&script, 1).await;
    wait_idle(&running).await;
    let got = window.ok("thread.get", json!({ "threadId": thread })).await;
    assert!(got["thread"]["queued"].is_null(), "{got}");
    let turns = got["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0]["status"], "error", "{}", turns[0]);
    assert_eq!(turns[1]["status"], "done", "{}", turns[1]);
    assert_eq!(turns[1]["user"]["text"], "再開の依頼");
    assert_eq!(script.texts(0).last().unwrap(), "再開の依頼");
    running.stop().await.unwrap();
}
