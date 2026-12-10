//! Subagents of ordinary tasks through the WebSocket, with a scripted model that answers the
//! task's agent and each subagent from its own script.

mod common;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ad_config::settings::SubagentRoute;
use ad_core::{
    AssistantMessage, CancellationToken, ContentBlock, Context, Message, ModelRef, Provider,
    StopReason, StreamEvent, StreamOptions, Usage,
};
use ad_server::server::Running;
use ad_server::setup::{Selection, Setup};
use ad_server::tasks::subagents::SubagentSettings;
use async_trait::async_trait;
use common::{Folder, TOKEN, Window, serve_with};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};
use tokio::sync::Notify;

const MODEL: &str = r#"["local-llm","scripted"]"#;
const LEAD: &str = "lead";

#[derive(Clone)]
enum Step {
    Text(&'static str),
    /// A tool call with these arguments.
    Tool(&'static str, Value),
    /// Waits to be stopped.
    Hang,
    /// Waits for the test, then answers with the step.
    After(Arc<Notify>, Box<Step>),
}

fn after(gate: &Arc<Notify>, step: Step) -> Step {
    Step::After(gate.clone(), Box::new(step))
}

/// One request a scripted model got.
#[derive(Clone)]
struct Request {
    agent: String,
    system: String,
    tools: Vec<String>,
    messages: Vec<Message>,
}

impl Request {
    /// The texts of its messages, tool results included.
    fn texts(&self) -> Vec<String> {
        self.messages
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

    fn has(&self, part: &str) -> bool {
        self.texts().iter().any(|text| text.contains(part))
    }
}

#[derive(Default)]
struct Script {
    /// Steps by agent name.
    lanes: Mutex<HashMap<String, VecDeque<Step>>>,
    requests: Mutex<Vec<Request>>,
    subagents: Mutex<SubagentSettings>,
}

impl Script {
    fn new() -> Arc<Self> {
        Arc::default()
    }

    fn push(&self, agent: &str, steps: impl IntoIterator<Item = Step>) {
        let mut lanes = self.lanes.lock().unwrap();
        lanes.entry(agent.into()).or_default().extend(steps);
    }

    /// The requests of one agent.
    fn requests(&self, agent: &str) -> Vec<Request> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .filter(|request| request.agent == agent)
            .cloned()
            .collect()
    }

    fn route(&self, target: &str, model: &str) {
        self.subagents.lock().unwrap().route = SubagentRoute {
            target: target.into(),
            model: Some(model.into()),
            effort: None,
        };
    }
}

/// A child's system prompt names it; the task's own agent is the lead.
fn agent_of(system: &str) -> String {
    if !system.contains("You are a subagent delegated") {
        return LEAD.into();
    }
    let after = system.split_once("Your name is \"").unwrap().1;
    after.split_once('"').unwrap().0.to_string()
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

fn events(step: &Step, call: &str) -> Vec<StreamEvent> {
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
        Step::Tool(name, arguments) => vec![
            StreamEvent::Start,
            StreamEvent::ToolCallStart {
                index: 0,
                id: call.into(),
                name: name.to_string(),
            },
            StreamEvent::ToolCallEnd { index: 0 },
            StreamEvent::Done {
                message: reply(
                    vec![ContentBlock::ToolCall {
                        id: call.into(),
                        name: name.to_string(),
                        arguments: arguments.clone(),
                    }],
                    StopReason::ToolUse,
                ),
            },
        ],
        Step::Hang | Step::After(..) => unreachable!(),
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
        let agent = agent_of(&context.system_prompt);
        let call = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(Request {
                agent: agent.clone(),
                system: context.system_prompt.clone(),
                tools: context.tools.iter().map(|tool| tool.name.clone()).collect(),
                messages: context.messages.clone(),
            });
            format!("call-{}", requests.len())
        };
        let mut step = self
            .lanes
            .lock()
            .unwrap()
            .get_mut(&agent)
            .and_then(VecDeque::pop_front)
            .unwrap_or(Step::Text("（台本の終わり）"));
        while let Step::After(gate, next) = step {
            tokio::select! {
                _ = gate.notified() => step = *next,
                _ = cancel.cancelled() => step = Step::Hang,
            }
        }
        if let Step::Hang = step {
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
        Ok(futures::stream::iter(events(&step, &call)).boxed())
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

async fn create(window: &mut Window, work: &Path, mode: &str, text: &str) -> String {
    let params = json!({
        "workspace": work.to_string_lossy(), "model": MODEL, "effort": "medium",
        "permissionMode": mode, "text": text, "images": [],
        "createId": uuid::Uuid::new_v4().to_string(),
    });
    let created = window.ok("thread.create", params).await;
    created["thread"]["id"].as_str().unwrap().to_string()
}

async fn send(window: &mut Window, thread: &str, text: &str) {
    let params = json!({ "threadId": thread, "messageId": uuid::Uuid::new_v4().to_string(),
        "text": text, "images": [] });
    window.ok("thread.send", params).await;
}

fn tools_of(turn: &Value) -> Vec<&Value> {
    turn["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "tool")
        .collect()
}

/// Waits for the lead to say `text` while the turn goes on.
async fn said(window: &mut Window, thread: &str, text: &str) {
    window
        .wait_for(text, |frame| {
            frame["event"] == "turn"
                && frame["threadId"] == thread
                && frame["turn"]["items"].as_array().is_some_and(|items| {
                    items
                        .iter()
                        .any(|item| item["type"] == "agent" && item["text"] == text)
                })
        })
        .await;
}

async fn subagents(window: &mut Window, thread: &str) -> Vec<Value> {
    let list = window
        .ok("subagents.list", json!({ "threadId": thread }))
        .await;
    list["subagents"].as_array().unwrap().clone()
}

async fn status(window: &mut Window, thread: &str) -> String {
    let got = window.ok("thread.get", json!({ "threadId": thread })).await;
    got["thread"]["status"].as_str().unwrap().to_string()
}

fn spawn(description: &str, prompt: &str) -> Step {
    Step::Tool(
        "subagent",
        json!({ "description": description, "prompt": prompt }),
    )
}

#[tokio::test]
async fn the_turn_waits_for_a_subagent_and_hears_its_answer_even_after_a_restart() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let (first, second) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    script.push(
        LEAD,
        [
            spawn("数える", "数を数えてください"),
            Step::Text("待ちます"),
            Step::Text("まとめました"),
        ],
    );
    script.push("agent-1", [after(&first, Step::Text("3 個でした"))]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "workspace-write", "数えて").await;

    said(&mut window, &thread, "待ちます").await;
    // The lead has finished speaking, but its child still works.
    assert_eq!(status(&mut window, &thread).await, "running");
    let live = subagents(&mut window, &thread).await;
    assert_eq!(live[0]["status"], "running", "{live:?}");
    first.notify_one();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    // The lead's three requests and the child's one.
    assert_eq!(turn["usage"]["requests"], 4, "{turn}");
    assert_eq!(turn["usage"]["input"], 400);
    let call = tools_of(&turn)[0].clone();
    assert_eq!(call["output"], "started subagent agent-1");

    let lead = script.requests(LEAD);
    assert!(lead[0].system.contains("You are the root agent."));
    for tool in [
        "subagent",
        "subagent_fork",
        "send_message",
        "list_agents",
        "wait_agent",
        "interrupt_agent",
    ] {
        assert!(lead[0].tools.contains(&tool.to_string()), "{tool}");
    }
    assert!(lead[2].has("Background subagent agent-1 finished and will do no further work"));
    assert!(lead[2].has("Its closing message:\n3 個でした"));

    let child = &script.requests("agent-1")[0];
    assert!(child.system.contains("You are a delegated subagent"));
    assert!(
        !child.system.contains("sandbox_permissions"),
        "{}",
        child.system
    );
    assert!(child.has("数を数えてください"));
    assert!(child.has("Your final answer is delivered automatically"));
    // Neither more delegation nor the lead's goal tools.
    for tool in [
        "subagent",
        "subagent_fork",
        "interrupt_agent",
        "update_goal",
    ] {
        assert!(!child.tools.contains(&tool.to_string()), "{tool}");
    }
    assert!(child.tools.contains(&"send_message".to_string()));

    let done = subagents(&mut window, &thread).await;
    let one = &done[0];
    assert_eq!(done.len(), 1);
    assert_eq!(one["status"], "done");
    assert_eq!(one["title"], "agent-1");
    assert_eq!(one["label"], "数える");
    assert_eq!(one["prompt"], "数を数えてください");
    assert_eq!(one["modelName"], "台本モデル");
    assert_eq!(one["callId"], call["id"]);
    assert_eq!(one["depth"], 1);
    assert_eq!(one["usage"]["requests"], 1);
    assert_eq!(one["items"][0]["text"], "3 個でした");
    window
        .wait_for("subagent frame", |frame| {
            frame["event"] == "subagent"
                && frame["threadId"] == thread.as_str()
                && frame["subagent"]["status"] == "done"
        })
        .await;
    running.stop().await.unwrap();

    // A new process knows the child and continues it on `send_message`.
    script.push(
        LEAD,
        [
            Step::Tool(
                "send_message",
                json!({ "agent": "agent-1", "message": "もう一度" }),
            ),
            Step::Text("頼みました"),
            Step::Text("二回目も終わり"),
        ],
    );
    script.push("agent-1", [after(&second, Step::Text("やはり 3 個"))]);
    let (running, mut window) = start(&folder, &script).await;
    assert_eq!(subagents(&mut window, &thread).await[0]["status"], "done");
    send(&mut window, &thread, "確かめて").await;
    said(&mut window, &thread, "頼みました").await;
    second.notify_one();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert_eq!(
        tools_of(&turn)[0]["output"],
        "message delivered to agent agent-1"
    );
    let again = script.requests("agent-1");
    let texts = again[1].texts();
    assert!(texts.iter().any(|text| text.contains("数を数えてください")));
    assert!(texts.iter().any(|text| text == "3 個でした"));
    assert_eq!(
        texts.last().unwrap(),
        "Agent lead sent a message: \nもう一度"
    );
    let one = &subagents(&mut window, &thread).await[0];
    let items = one["items"].as_array().unwrap();
    assert_eq!(items[1]["type"], "steer", "{items:?}");
    assert_eq!(items[1]["from"], "agent");
    assert_eq!(items[1]["text"], "もう一度");
    assert_eq!(items[2]["text"], "やはり 3 個");

    // The files go with the task.
    let child = one["id"].as_str().unwrap().to_string();
    let history = folder
        .paths()
        .home
        .join("sessions")
        .join(format!("{child}.jsonl"));
    let records = folder
        .paths()
        .home
        .join("subagents")
        .join(format!("{thread}.json"));
    assert!(history.is_file() && records.is_file());
    window
        .ok("thread.remove", json!({ "threadId": thread }))
        .await;
    assert!(!history.exists() && !records.exists());
    running.stop().await.unwrap();
}

#[tokio::test]
async fn messages_pass_between_agents_and_wait_agent_returns_on_them() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let gate = Arc::new(Notify::new());
    script.push(
        LEAD,
        [
            spawn("調べる", "調べてください"),
            Step::Tool("wait_agent", json!({})),
            Step::Tool("list_agents", json!({})),
            Step::Text("待ちます"),
            Step::Text("終わりました"),
        ],
    );
    script.push(
        "agent-1",
        [
            Step::Tool(
                "send_message",
                json!({ "agent": "lead", "message": "途中経過です" }),
            ),
            after(&gate, Step::Text("送りました")),
        ],
    );
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "workspace-write", "調べて").await;
    said(&mut window, &thread, "待ちます").await;
    gate.notify_one();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let calls = tools_of(&turn);
    assert_eq!(calls[1]["output"], "{\"timedOut\":false}", "{turn}");
    assert_eq!(
        calls[2]["output"],
        "lead [running] — root agent\nagent-1 [running] — 調べる"
    );
    let lead = script.requests(LEAD);
    assert!(lead[2].has("Agent agent-1 sent a message: \n途中経過です"));
    assert!(
        lead.last()
            .unwrap()
            .has("It sent you a message just before finishing, so its closing message is omitted.")
    );
    assert!(!lead.last().unwrap().has("送りました"));
    running.stop().await.unwrap();
}

#[tokio::test]
async fn stopping_the_turn_stops_its_subagents_and_the_next_turn_hears_of_it() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push(
        LEAD,
        [spawn("長い作業", "終わらない作業"), Step::Text("待ちます")],
    );
    script.push("agent-1", [Step::Hang]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "workspace-write", "始めて").await;
    said(&mut window, &thread, "待ちます").await;
    // The child may still be on its way to its first request: stopped only once it works.
    while script.requests("agent-1").is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    window
        .ok("thread.cancel", json!({ "threadId": thread }))
        .await;
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "cancelled", "{turn}");
    // No warning about the user's own instructions: the notice is the app's.
    assert!(
        !turn["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "notice"),
        "{turn}"
    );
    assert_eq!(
        subagents(&mut window, &thread).await[0]["status"],
        "cancelled"
    );

    script.push(LEAD, [Step::Text("わかりました")]);
    send(&mut window, &thread, "どうなった？").await;
    window.turn_ended(&thread).await;
    let next = script.requests(LEAD);
    assert!(
        next.last()
            .unwrap()
            .has("Background subagent agent-1 was stopped before it finished."),
        "{:?}",
        next.last().unwrap().texts()
    );
    // The child was not started again by itself.
    assert_eq!(script.requests("agent-1").len(), 1);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_subagent_cannot_ask_for_more_access() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let gate = Arc::new(Notify::new());
    script.push(
        LEAD,
        [spawn("書く", "書いてください"), Step::Text("待ちます")],
    );
    script.push(
        "agent-1",
        [
            Step::Tool(
                "write",
                json!({ "path": "a.txt", "content": "x",
                    "sandbox_permissions": "workspace-write", "justification": "要る" }),
            ),
            Step::Tool("write", json!({ "path": "a.txt", "content": "x" })),
            after(&gate, Step::Text("書けません")),
        ],
    );
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "read-only", "書いて").await;
    said(&mut window, &thread, "待ちます").await;
    gate.notify_one();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let child = script.requests("agent-1");
    assert!(
        child[1].has("this subagent cannot ask for approval"),
        "{:?}",
        child[1].texts()
    );
    // Without asking, the mode still holds.
    let refused = child[2].messages.last().unwrap();
    assert!(
        matches!(refused, Message::ToolResult(result) if result.is_error),
        "{refused:?}"
    );
    assert!(!work.join("a.txt").exists());
    let items = subagents(&mut window, &thread).await[0]["items"].clone();
    assert_eq!(items[0]["status"], "failed", "{items}");
    assert!(
        !window
            .events
            .iter()
            .any(|frame| frame["event"] == "notify" && frame["kind"] == "approval-needed")
    );
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_child_made_outside_the_folder_does_not_start_again_once_the_task_writes_there() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let outside = folder.0.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    let script = Script::new();
    script.push(
        LEAD,
        [
            Step::Tool(
                "subagent",
                json!({ "description": "見る", "prompt": "見てください",
                    "cwd": outside.to_string_lossy() }),
            ),
            Step::Text("見ました"),
        ],
    );
    script.push("agent-1", [Step::Text("見ました")]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "read-only", "見て").await;
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");

    let change = json!({ "threadId": thread, "permissionMode": "workspace-write" });
    window.ok("thread.update", change).await;
    script.push(
        LEAD,
        [
            Step::Tool(
                "send_message",
                json!({ "agent": "agent-1", "message": "そこに書いて" }),
            ),
            Step::Text("断られました"),
        ],
    );
    send(&mut window, &thread, "書かせて").await;
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let output = tools_of(&turn)[0]["output"].as_str().unwrap().to_string();
    assert!(output.contains("agent-1 cannot start again"), "{output}");
    assert!(output.contains("inside the working directory"), "{output}");
    assert_eq!(script.requests("agent-1").len(), 1);
    assert_eq!(subagents(&mut window, &thread).await[0]["status"], "done");
    running.stop().await.unwrap();
}

/// In a goal's own round, a subagent's notice is not the user's instruction: the lead still may
/// not change the goal.
#[tokio::test]
async fn a_subagents_notice_does_not_count_as_the_users_turn_in_a_goal_round() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let gate = Arc::new(Notify::new());
    let pause = json!({ "goal_id": "elsewhere", "revision": 1, "action": "pause" });
    script.push(
        LEAD,
        [
            Step::Text("始めます"),
            spawn("調べる", "調べてください"),
            Step::Text("待ちます"),
            Step::Tool("update_goal", pause),
            Step::Hang,
        ],
    );
    script.push("agent-1", [after(&gate, Step::Text("調べました"))]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "read-only", "/goal 調べ物").await;
    said(&mut window, &thread, "待ちます").await;
    gate.notify_one();
    while script.requests(LEAD).len() < 5 {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    window
        .ok("thread.cancel", json!({ "threadId": thread }))
        .await;
    window.turn_ended(&thread).await;
    let lead = script.requests(LEAD);
    assert!(
        lead[3].has("Background subagent agent-1 finished"),
        "{:?}",
        lead[3].texts()
    );
    let answer = lead[4].texts().pop().unwrap();
    assert!(answer.contains("requires a direct human turn"), "{answer}");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_fork_sees_the_finished_turns_and_a_chosen_model_gets_its_own_tool() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.route("rpi", MODEL);
    let gate = Arc::new(Notify::new());
    script.push(LEAD, [Step::Text("前の返事")]);
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "workspace-write", "最初の依頼").await;
    window.turn_ended(&thread).await;
    let first = &script.requests(LEAD)[0];
    assert!(first.tools.contains(&"subagent_local".to_string()));
    assert!(first.system.contains(
        "- `subagent_local`: 台本モデル; run on the user's own machine, with no per-token charge."
    ));

    script.push(
        LEAD,
        [
            Step::Tool(
                "subagent_fork",
                json!({ "description": "見直す", "prompt": "見直してください", "name": "reviewer" }),
            ),
            Step::Tool(
                "subagent_local",
                json!({ "description": "別の目", "prompt": "確かめて", "name": "reviewer" }),
            ),
            Step::Text("待ちます"),
        ],
    );
    script.push("reviewer", [after(&gate, Step::Text("問題なし"))]);
    send(&mut window, &thread, "二回目の依頼").await;
    said(&mut window, &thread, "待ちます").await;
    gate.notify_one();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let calls = tools_of(&turn);
    assert_eq!(calls[0]["output"], "started subagent reviewer");
    assert!(
        calls[1]["output"]
            .as_str()
            .unwrap()
            .contains("already used"),
        "{turn}"
    );
    let fork = &script.requests("reviewer")[0];
    assert!(fork.has("最初の依頼"));
    assert!(fork.has("前の返事"));
    assert!(fork.has("見直してください"));
    // The turn that is running is not part of the copy.
    assert!(!fork.has("二回目の依頼"));
    running.stop().await.unwrap();
}

#[tokio::test]
async fn turned_off_subagents_are_not_offered_and_cannot_start() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let gate = Arc::new(Notify::new());
    script.push(
        LEAD,
        [
            after(&gate, spawn("作業", "して")),
            Step::Text("できません"),
        ],
    );
    let (running, mut window) = start(&folder, &script).await;
    let thread = create(&mut window, &work, "workspace-write", "頼む").await;
    // Turned off while the turn runs.
    window
        .wait_for("running turn", |frame| {
            frame["event"] == "turn" && frame["threadId"] == thread.as_str()
        })
        .await;
    while script.requests(LEAD).is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    script.subagents.lock().unwrap().enabled = false;
    gate.notify_one();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(
        tools_of(&turn)[0]["output"],
        "Subagents are disabled in Agent Planet settings."
    );
    assert!(subagents(&mut window, &thread).await.is_empty());

    script.push(LEAD, [Step::Text("はい")]);
    send(&mut window, &thread, "次").await;
    window.turn_ended(&thread).await;
    let last = script.requests(LEAD).pop().unwrap();
    assert!(!last.tools.iter().any(|tool| tool.starts_with("subagent")));
    assert!(!last.tools.contains(&"send_message".to_string()));

    // A route to another kind of task never falls back to the task's own subagents.
    {
        let mut settings = script.subagents.lock().unwrap();
        settings.enabled = true;
    }
    script.route("cl", "claude:haiku");
    script.push(LEAD, [Step::Text("はい")]);
    send(&mut window, &thread, "もう一度").await;
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let last = script.requests(LEAD).pop().unwrap();
    assert!(!last.tools.iter().any(|tool| tool.starts_with("subagent")));
    // The bridge's one tool instead (bridge.rs tries it).
    let bridged = "mcp__agent-desk-subagent__subagent".to_string();
    assert!(last.tools.contains(&bridged), "{:?}", last.tools);
    running.stop().await.unwrap();
}
