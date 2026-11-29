//! Side chats of ordinary tasks through the WebSocket, with a scripted model that answers the
//! task and its side chat from their own scripts.

mod common;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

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

const MODEL: &str = r#"["local-llm","scripted"]"#;
const MARK: &str = "[Agent Desk side chat]";

#[derive(Clone)]
enum Step {
    Text(&'static str),
    Tool(&'static str, Value),
    /// Waits to be stopped.
    Hang,
}

#[derive(Clone)]
struct Request {
    system: String,
    tools: Vec<String>,
    messages: Vec<Message>,
}

fn text_of(message: &Message) -> String {
    let content = match message {
        Message::User(user) => &user.content,
        Message::Assistant(reply) => &reply.content,
        Message::ToolResult(result) => &result.content,
    };
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl Request {
    /// The newest message of the user: what the last question went with.
    fn asked(&self) -> String {
        self.messages
            .iter()
            .rev()
            .find(|message| matches!(message, Message::User(_)))
            .map(text_of)
            .unwrap_or_default()
    }
}

#[derive(Default)]
struct Script {
    task: Mutex<VecDeque<Step>>,
    side: Mutex<VecDeque<Step>>,
    task_requests: Mutex<Vec<Request>>,
    side_requests: Mutex<Vec<Request>>,
}

impl Script {
    fn side_requests(&self) -> Vec<Request> {
        self.side_requests.lock().unwrap().clone()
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
        let side = context
            .messages
            .iter()
            .any(|message| text_of(message).contains(MARK));
        let (lane, requests) = match side {
            true => (&self.side, &self.side_requests),
            false => (&self.task, &self.task_requests),
        };
        let call = {
            let mut requests = requests.lock().unwrap();
            requests.push(Request {
                system: context.system_prompt.clone(),
                tools: context.tools.iter().map(|tool| tool.name.clone()).collect(),
                messages: context.messages.clone(),
            });
            format!("call-{side}-{}", requests.len())
        };
        let step = lane
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Step::Text("（台本の終わり）"));
        let events = match step {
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
            Step::Tool(name, arguments) => vec![
                StreamEvent::Start,
                StreamEvent::ToolCallStart {
                    index: 0,
                    id: call.clone(),
                    name: name.to_string(),
                },
                StreamEvent::ToolCallEnd { index: 0 },
                StreamEvent::Done {
                    message: reply(
                        vec![ContentBlock::ToolCall {
                            id: call,
                            name: name.to_string(),
                            arguments,
                        }],
                        StopReason::ToolUse,
                    ),
                },
            ],
            Step::Hang => {
                let end = futures::stream::once(async move {
                    cancel.cancelled().await;
                    let mut message = reply(Vec::new(), StopReason::Aborted);
                    message.error = Some("aborted".into());
                    StreamEvent::Error { message }
                });
                return Ok(futures::stream::iter([StreamEvent::Start])
                    .chain(end)
                    .boxed());
            }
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

    fn select(&self, model: &str, effort: &str) -> anyhow::Result<Selection> {
        anyhow::ensure!(model == MODEL, "このモデルは利用できません: {model}");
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

async fn start(folder: &Folder, script: &Arc<Script>) -> (Running, Window) {
    let running = serve_with(folder, "s", TOKEN, Arc::new(ScriptSetup(script.clone()))).await;
    let window = Window::open(&running).await;
    (running, window)
}

fn workspace(folder: &Folder) -> PathBuf {
    let path = folder.0.join("work");
    std::fs::create_dir_all(&path).unwrap();
    path
}

async fn create(window: &mut Window, work: &Path, text: &str) -> String {
    let params = json!({
        "workspace": work.to_string_lossy(), "model": MODEL, "effort": "medium",
        "permissionMode": "workspace-write", "text": text, "images": [],
        "createId": uuid::Uuid::new_v4().to_string(),
    });
    let created = window.ok("thread.create", params).await;
    created["thread"]["id"].as_str().unwrap().to_string()
}

fn of(id: &str) -> Value {
    json!({ "kind": "thread", "taskId": id })
}

async fn ask(window: &mut Window, id: &str, text: &str) -> Value {
    let params = json!({ "kind": "thread", "taskId": id, "text": text });
    window.ok("sideChat.send", params).await["chat"].clone()
}

/// The side chat's turn once it is over.
async fn answered(window: &mut Window, id: &str, question: &str) -> Value {
    let found = window
        .wait_for(question, |frame| {
            frame["event"] == "sideChatTurn"
                && frame["id"] == id
                && frame["turn"]["user"]["text"] == question
                && frame["turn"]["status"] != "running"
        })
        .await;
    // The side chat is idle again when its summary says so.
    window
        .wait_for("an idle side chat", |frame| {
            frame["event"] == "sideChat" && frame["chat"]["running"] == false
        })
        .await;
    found["turn"].clone()
}

fn side_files(folder: &Folder) -> Value {
    let text = std::fs::read_to_string(folder.0.join("home/side-chats.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn a_side_chat_reads_its_task_and_leaves_it_alone() {
    let folder = Folder::new();
    let work = workspace(&folder);
    std::fs::write(work.join("a.txt"), "一行目\n").unwrap();
    let script = Arc::new(Script::default());
    script.task.lock().unwrap().extend([
        Step::Tool("read", json!({ "file_path": "a.txt" })),
        Step::Hang,
    ]);
    let (running, mut window) = start(&folder, &script).await;
    let task = create(&mut window, &work, "a.txt を調べて").await;
    window
        .wait_for("the read", |frame| {
            frame["event"] == "turn"
                && frame["turn"]["items"][0]["status"] == "completed"
                && frame["threadId"] == task
        })
        .await;

    let empty = window.ok("sideChat.get", of(&task)).await;
    assert_eq!(empty, json!({ "chat": null, "turns": [] }));
    script
        .side
        .lock()
        .unwrap()
        .push_back(Step::Text("読み終わったところです"));
    let before = window.events.len();
    let chat = ask(&mut window, &task, "いま何をしていますか").await;
    assert_eq!(chat["kind"], "thread");
    assert_eq!(chat["id"], task.as_str());
    assert_eq!(chat["engine"], "dsh");
    assert_eq!(chat["model"], MODEL);
    assert_eq!(chat["effort"], "medium");
    let turn = answered(&mut window, &task, "いま何をしていますか").await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert_eq!(turn["items"][0]["text"], "読み終わったところです");

    let first = &script.side_requests()[0];
    let asked = first.asked();
    assert!(asked.contains("while it is still working"), "{asked}");
    assert!(asked.contains("<task_activity"), "{asked}");
    assert!(asked.contains("User: a.txt を調べて"), "{asked}");
    assert!(asked.contains("Tool read (completed)"), "{asked}");
    assert!(asked.contains("一行目"), "{asked}");
    assert!(asked.ends_with("\nいま何をしていますか"), "{asked}");
    assert!(first.system.contains("Permission mode: read-only"));
    assert!(
        !first.system.contains("sandbox_permissions"),
        "{}",
        first.system
    );
    for tool in ["update_goal", "get_goal"] {
        assert!(!first.tools.contains(&tool.to_string()), "{tool}");
    }
    assert!(first.tools.contains(&"read".to_string()));

    // Only side chat frames speak of it: no task, no turn, no notification.
    for frame in &window.events[before..] {
        match frame["event"].as_str().unwrap_or_default() {
            "thread" => assert_eq!(frame["thread"]["id"], task.as_str(), "{frame}"),
            "turn" | "turnSpeed" => assert_eq!(frame["threadId"], task.as_str(), "{frame}"),
            "notify" | "removed" => panic!("{frame}"),
            _ => {}
        }
    }
    let got = window.ok("sideChat.get", of(&task)).await;
    assert_eq!(got["chat"]["running"], false);
    assert_eq!(got["turns"][0]["user"]["text"], "いま何をしていますか");

    // The task stops: the next question hears only of that.
    window
        .ok("thread.cancel", json!({ "threadId": task }))
        .await;
    assert_eq!(window.turn_ended(&task).await["status"], "cancelled");
    script
        .side
        .lock()
        .unwrap()
        .push_back(Step::Text("止まりました"));
    ask(&mut window, &task, "その後は？").await;
    answered(&mut window, &task, "その後は？").await;
    let asked = script.side_requests()[1].asked();
    assert!(asked.contains("while it is idle"), "{asked}");
    assert!(asked.contains("(This turn ended: cancelled)"), "{asked}");
    assert!(!asked.contains("Tool read"), "{asked}");
    assert!(!asked.contains("<task_conversation>"), "{asked}");

    // The task's own conversation holds none of it.
    let source = window.ok("thread.get", json!({ "threadId": task })).await;
    assert_eq!(source["turns"].as_array().unwrap().len(), 1);

    // After a restart it is still beside the task, and in no list.
    running.stop().await.unwrap();
    let (running, mut window) = start(&folder, &script).await;
    let threads = window.hello["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 1, "{threads:?}");
    let got = window.ok("sideChat.get", of(&task)).await;
    assert_eq!(got["turns"].as_array().unwrap().len(), 2);
    ask(&mut window, &task, "変化は？").await;
    answered(&mut window, &task, "変化は？").await;
    let asked = script.side_requests()[2].asked();
    assert!(asked.contains("No new activity"), "{asked}");

    // Deleting the task takes the side chat and its files with it.
    let sessions = || {
        std::fs::read_dir(folder.0.join("home/sessions"))
            .unwrap()
            .count()
    };
    assert_eq!(sessions(), 2);
    window
        .ok("thread.remove", json!({ "threadId": task }))
        .await;
    assert_eq!(side_files(&folder), json!({ "chats": {} }));
    assert_eq!(sessions(), 0);
    let conversations = std::fs::read_dir(folder.0.join("home/threads")).unwrap();
    assert_eq!(conversations.count(), 0);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_side_chat_cannot_get_a_wider_mode_and_starts_over_after_a_reset() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Arc::new(Script::default());
    script
        .task
        .lock()
        .unwrap()
        .push_back(Step::Text("できました"));
    let (running, mut window) = start(&folder, &script).await;
    let task = create(&mut window, &work, "挨拶して").await;
    window.turn_ended(&task).await;

    script.side.lock().unwrap().extend([
        Step::Tool(
            "write",
            json!({ "file_path": "b.txt", "content": "x",
                    "sandbox_permissions": "danger-full-access", "justification": "書きたい" }),
        ),
        Step::Text("書けませんでした"),
    ]);
    ask(&mut window, &task, "b.txt を作って").await;
    let turn = answered(&mut window, &task, "b.txt を作って").await;
    assert_eq!(turn["status"], "done", "{turn}");
    let items = turn["items"].as_array().unwrap();
    assert!(
        items.iter().any(|item| item["type"] == "notice"
            && item["text"]
                == "サイドチャットは読み取り専用のため、権限が必要な操作は拒否しました。"),
        "{items:?}"
    );
    assert!(
        items.iter().all(|item| item["permission"].is_null()),
        "{items:?}"
    );
    assert!(!work.join("b.txt").exists());
    assert!(
        !window
            .events
            .iter()
            .any(|frame| frame["event"] == "notify" && frame["kind"] == "approval-needed")
    );
    // The first question carries the finished turn as an excerpt.
    let asked = script.side_requests()[0].asked();
    assert!(
        asked.contains(
            "<task_conversation>\nUser: 挨拶して\nAssistant: できました\n</task_conversation>"
        ),
        "{asked}"
    );

    // A goal command is only text here.
    ask(&mut window, &task, "/goal 全部直して").await;
    let turn = answered(&mut window, &task, "/goal 全部直して").await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert!(
        script
            .side_requests()
            .last()
            .unwrap()
            .asked()
            .ends_with("\n/goal 全部直して")
    );

    window.ok("sideChat.reset", of(&task)).await;
    window
        .wait_for("the end of the side chat", |frame| {
            frame["event"] == "sideChat" && frame["chat"].is_null()
        })
        .await;
    assert_eq!(side_files(&folder), json!({ "chats": {} }));
    let got = window.ok("sideChat.get", of(&task)).await;
    assert_eq!(got, json!({ "chat": null, "turns": [] }));

    // A new one starts from the excerpt again, without the old questions.
    ask(&mut window, &task, "もう一度").await;
    answered(&mut window, &task, "もう一度").await;
    let last = script.side_requests().pop().unwrap();
    assert!(last.asked().contains("<task_conversation>"));
    assert_eq!(last.messages.len(), 1);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn only_ordinary_tasks_have_side_chats() {
    let folder = Folder::new();
    let script = Arc::new(Script::default());
    let (running, mut window) = start(&folder, &script).await;
    for (kind, text, expected) in [
        ("thread", "x", "サイドチャットは通常のタスクでだけ使えます"),
        ("codex", "x", "サイドチャットは通常のタスクでだけ使えます"),
        (
            "terminal",
            "x",
            "サイドチャットは通常のタスクでだけ使えます",
        ),
        ("other", "x", "サイドチャットの対象が不正です"),
        ("thread", "  ", "メッセージが空です"),
    ] {
        let params = json!({ "kind": kind, "taskId": "missing", "text": text });
        let error = window.request("sideChat.send", params).await.unwrap_err();
        assert_eq!(error, expected);
    }
    let long = "あ".repeat(20_001);
    let params = json!({ "kind": "thread", "taskId": "missing", "text": long });
    let error = window.request("sideChat.send", params).await.unwrap_err();
    assert_eq!(error, "メッセージが長すぎます");
    for method in ["sideChat.get", "sideChat.stop", "sideChat.reset"] {
        let params = json!({ "kind": "terminal", "taskId": "missing" });
        let error = window.request(method, params).await.unwrap_err();
        assert_eq!(
            error, "サイドチャットは通常のタスクでだけ使えます",
            "{method}"
        );
    }
    running.stop().await.unwrap();
}
