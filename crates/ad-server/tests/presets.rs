//! Task presets through the WebSocket: a scripted model is the parent and the ordinary
//! worker, the fake claude a Claude Code worker and parent, the fake claude's `agy acp` an
//! Antigravity parent, ad-codex's scripted app-server a Codex parent. The check and the
//! snapshots run for real in the test's own folder. No model, network or sign-in of the
//! user's is used.

mod common;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ad_codex::Program;
use ad_core::{
    AssistantMessage, CancellationToken, ContentBlock, Context, Message, ModelRef, Provider,
    StopReason, StreamEvent, StreamOptions, Usage,
};
use ad_server::server::Running;
use ad_server::setup::{Selection, Setup};
use async_trait::async_trait;
use common::{Folder, Opened, TOKEN, Window, claude_options, services_at};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};

/// Two local models, so the parent and worker can use the same or different selections.
const MODEL: &str = r#"["local-llm","scripted"]"#;
const REVIEWER: &str = r#"["local-llm","reviewer"]"#;
const PARENT: &str = "parent";
const WORKER: &str = "worker";

#[derive(Clone)]
enum Step {
    Text(&'static str),
    /// The parent's answer to the request for a brief.
    Brief(&'static str),
    /// The worker's answer: status, what remains, what blocks it, its report.
    Report(&'static str, &'static str, &'static str, &'static str),
    /// Writes a file in the workspace.
    Write(&'static str, &'static str),
    /// Waits to be stopped.
    Hang,
    /// Waits for the test, then answers with the step.
    #[cfg_attr(not(windows), allow(dead_code))]
    After(Arc<tokio::sync::Notify>, Box<Step>),
}

/// A fixed-form answer, as the prompts ask for it.
fn block(value: Value) -> String {
    format!("```task-preset\n{value}\n```")
}

fn report_block(run: &str, status: &str, remaining: &str, blocker: &str, summary: &str) -> String {
    block(
        json!({ "version": 1, "requestId": run, "status": status, "remaining": remaining,
        "blocker": blocker, "summary": summary }),
    )
}

#[derive(Clone)]
struct Request {
    agent: &'static str,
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

    fn last(&self) -> String {
        self.texts().pop().unwrap_or_default()
    }

    fn has(&self, part: &str) -> bool {
        self.texts().iter().any(|text| text.contains(part))
    }

    /// The run this conversation is about: the newest `requestId` shown to the model, or
    /// the one in the heading of the request for a brief.
    fn run_id(&self) -> String {
        let mut texts = self.texts();
        texts.insert(0, self.system.clone());
        let after = |text: &str, mark: &str| {
            text.rsplit_once(mark)
                .and_then(|(_, rest)| rest.get(..36))
                .map(str::to_string)
        };
        texts
            .iter()
            .rev()
            .find_map(|text| {
                after(text, "\"requestId\":\"")
                    .or_else(|| after(text, "requestId: "))
                    .or_else(|| after(text, "[Agent Desk: 子に委託 / "))
                    .or_else(|| after(text, "[Agent Desk: 独立レビュー / "))
            })
            .expect("no run id in the conversation")
    }
}

#[derive(Default)]
struct Script {
    lanes: Mutex<HashMap<&'static str, VecDeque<Step>>>,
    requests: Mutex<Vec<Request>>,
}

impl Script {
    fn new() -> Arc<Self> {
        Arc::default()
    }

    fn push(&self, agent: &'static str, steps: impl IntoIterator<Item = Step>) {
        let mut lanes = self.lanes.lock().unwrap();
        lanes.entry(agent).or_default().extend(steps);
    }

    fn requests(&self, agent: &str) -> Vec<Request> {
        let requests = self.requests.lock().unwrap();
        requests
            .iter()
            .filter(|request| request.agent == agent)
            .cloned()
            .collect()
    }

    /// The agent's first request with `part` in its last message.
    async fn heard(&self, agent: &str, part: &str) -> Request {
        eventually(&format!("{agent} hearing {part}"), || {
            self.requests(agent)
                .into_iter()
                .find(|request| request.last().contains(part))
        })
        .await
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

fn said(text: String) -> Vec<StreamEvent> {
    vec![
        StreamEvent::Start,
        StreamEvent::TextDelta {
            index: 0,
            delta: text.clone(),
        },
        StreamEvent::Done {
            message: reply(vec![ContentBlock::text(text)], StopReason::Stop),
        },
    ]
}

fn events(step: &Step, request: &Request, call: &str) -> Vec<StreamEvent> {
    match step {
        Step::Text(text) => said(text.to_string()),
        Step::Brief(brief) => {
            let run = request.run_id();
            let kind = match request.last().starts_with("[Agent Desk: 子に委託") {
                true => "delegate",
                false => "review",
            };
            said(format!(
                "まとめました。\n{}",
                block(json!({ "version": 1, "requestId": run, "kind": kind,
                    "status": "ready", "brief": brief, "questions": "" }))
            ))
        }
        Step::Report(status, remaining, blocker, summary) => said(format!(
            "{summary}\n{}",
            report_block(&request.run_id(), status, remaining, blocker, summary)
        )),
        Step::Write(path, content) => vec![
            StreamEvent::Start,
            StreamEvent::ToolCallStart {
                index: 0,
                id: call.into(),
                name: "write".into(),
            },
            StreamEvent::ToolCallEnd { index: 0 },
            StreamEvent::Done {
                message: reply(
                    vec![ContentBlock::ToolCall {
                        id: call.into(),
                        name: "write".into(),
                        arguments: json!({ "file_path": path, "content": content }),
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
        let worker = context
            .system_prompt
            .contains("You are the worker for a human-started task preset");
        let request = Request {
            agent: if worker { WORKER } else { PARENT },
            system: context.system_prompt.clone(),
            tools: context.tools.iter().map(|tool| tool.name.clone()).collect(),
            messages: context.messages.clone(),
        };
        let call = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(request.clone());
            format!("call-{}", requests.len())
        };
        let mut step = self
            .lanes
            .lock()
            .unwrap()
            .get_mut(request.agent)
            .and_then(VecDeque::pop_front)
            .unwrap_or(Step::Text("（台本の終わり）"));
        if let Step::After(gate, then) = step {
            gate.notified().await;
            step = *then;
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
        Ok(futures::stream::iter(events(&step, &request, &call)).boxed())
    }
}

struct ScriptSetup(Arc<Script>);

impl Setup for ScriptSetup {
    fn catalog(&self) -> Value {
        let model = |value: &str, id: &str| {
            json!({ "value": value, "provider": "local-llm", "id": id, "name": id,
                "description": null })
        };
        json!({ "providers": { "local-llm": "ローカル LLM" }, "effortsByModel": {},
            "fallbackEfforts": [],
            "models": [model(MODEL, "scripted"), model(REVIEWER, "reviewer")] })
    }

    fn select(&self, model: &str, effort: &str) -> anyhow::Result<Selection> {
        anyhow::ensure!(
            model == MODEL || model == REVIEWER,
            "このモデルは利用できません: {model}"
        );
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

#[derive(Default)]
struct Extras {
    claude: bool,
    /// Where the fake claude is looked for, when not where it was built.
    claude_at: Option<PathBuf>,
    /// The home folder the fake claude and agy see.
    home: Option<PathBuf>,
    codex: Option<PathBuf>,
}

#[cfg(windows)]
fn fake_claude() -> PathBuf {
    let test = std::env::current_exe().unwrap();
    let fake = test
        .parent()
        .and_then(Path::parent)
        .unwrap()
        .join("examples")
        .join("fake-claude-server.exe");
    assert!(fake.is_file(), "{} is missing", fake.display());
    fake
}

/// ad-codex's scripted app-server, logging to `log`.
fn fake_codex(folder: &Folder, log: &Path) -> Program {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../ad-codex/tests/fake/app-server.mjs"
    );
    let control = folder.0.join("codex-control.json");
    Program {
        path: "node".into(),
        args: [
            script.to_string(),
            "--log".into(),
            log.to_string_lossy().into_owned(),
            "--control".into(),
            control.to_string_lossy().into_owned(),
        ]
        .to_vec(),
    }
}

async fn start(folder: &Folder, script: &Arc<Script>, extras: &Extras) -> (Running, Window) {
    let backend = match &extras.codex {
        Some(log) => {
            let program = fake_codex(folder, log);
            let mut backend = services_at("http://127.0.0.1:9", Opened::default());
            backend.codex = Some(Arc::new(move || Ok(program.clone())));
            backend
        }
        None => common::offline(),
    };
    let setup: Arc<dyn Setup> = Arc::new(ScriptSetup(script.clone()));
    let desktop = Arc::new(common::FakeDesktop::default());
    let mut config = common::config(folder, "s", TOKEN, backend, Some(setup), desktop);
    #[cfg(windows)]
    if extras.claude {
        let log = folder.0.join("starts.jsonl").to_string_lossy().into_owned();
        let program = extras.claude_at.clone().unwrap_or_else(fake_claude);
        let home = extras
            .home
            .as_ref()
            .map(|home| home.to_string_lossy().into_owned());
        let mut env = vec![("FAKE_CLAUDE_LOG", log.as_str())];
        if let Some(home) = &home {
            env.push(("USERPROFILE", home.as_str()));
        }
        config.claude = claude_options(folder, Some(program), &env);
    }
    let running = common::start_config(config).await;
    let window = Window::open(&running).await;
    (running, window)
}

/// A folder with one file the user had before.
fn workspace(folder: &Folder) -> PathBuf {
    let path = folder.0.join("work");
    std::fs::create_dir_all(&path).unwrap();
    std::fs::write(path.join("kept.txt"), "before\r\n").unwrap();
    path
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

async fn eventually<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(value) = found() {
            return value;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The parent: an ordinary task that has had one turn.
async fn parent(window: &mut Window, script: &Script, work: &Path) -> String {
    script.push(PARENT, [Step::Text("直す方針を決めました")]);
    let created = window
        .ok(
            "thread.create",
            json!({ "workspace": work, "model": MODEL, "effort": "medium",
                "permissionMode": "danger-full-access", "text": "方針を決めて", "images": [],
                "creationId": new_id(), "messageId": new_id() }),
        )
        .await;
    let id = created["thread"]["id"].as_str().unwrap().to_string();
    window.turn_ended(&id).await;
    id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_waits_for_the_user_and_only_carries_context_once() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let (running, mut window) = start(&folder, &script, &Extras::default()).await;
    let id = parent(&mut window, &script, &work).await;
    let source = thread_source(&id);
    let bad = json!({"source": source, "choice":{"model":"claude:opus"}});
    assert!(window.request("handoff.create", bad).await.is_err());
    assert_eq!(script.requests(PARENT).len(), 1);
    let note = "設計相談。未承認の案：実装を開始する。";
    script.push(PARENT, [Step::Text(note)]);
    let result = window
        .ok(
            "handoff.create",
            json!({"source": source,"choice":{"model":REVIEWER,"effort":"high"}}),
        )
        .await;
    let task = &result["thread"];
    assert_eq!(task["handoffFrom"], id);
    assert_eq!(task["permissionMode"], "danger-full-access");
    assert_eq!(task["model"], REVIEWER);
    assert_eq!(task["effort"], "high");
    assert!(task["sessionId"].is_null() && task["goal"].is_null() && task.get("handoff").is_none());
    let next = task["id"].as_str().unwrap();
    assert_ne!(id, next);
    assert_eq!(
        window.ok("thread.get", json!({"threadId":next})).await["turns"],
        json!([])
    );
    let sent = script.requests(PARENT);
    assert_eq!(sent.len(), 2);
    assert!(sent[1].last().contains("文章作成のみ"));
    assert!(!sent[0].tools.is_empty());
    assert!(sent[1].tools.is_empty(), "{:?}", sent[1].tools);
    assert!(script.requests(WORKER).is_empty());
    running.stop().await.unwrap();
    let (running, mut window) = start(&folder, &script, &Extras::default()).await;
    assert_eq!(
        window
            .ok("handoff.get", json!({"source":thread_source(next)}))
            .await["text"],
        note
    );
    for text in ["まだ相談です", "もう少し詳しく"] {
        window
            .ok("thread.send", json!({"threadId":next,"text":text}))
            .await;
        window.turn_ended(next).await;
    }
    let sent = script.requests(PARENT);
    assert_eq!(sent.len(), 4);
    assert!(
        sent[2].last().contains(note) && sent[2].last().contains("新たな作業依頼ではありません")
    );
    assert!(sent[2].last().ends_with("まだ相談です"));
    assert!(!sent[2].has("方針を決めて"));
    assert!(!sent[2].tools.is_empty());
    assert_eq!(sent[3].last(), "もう少し詳しく");
    let got = window.ok("thread.get", json!({"threadId":next})).await;
    assert_eq!(got["turns"][0]["user"]["text"], "まだ相談です");
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_cancel_does_not_create_a_task_or_reuse_an_earlier_reply() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let (running, mut window) = start(&folder, &script, &Extras::default()).await;
    let id = parent(&mut window, &script, &work).await;
    let mut other = Window::open(&running).await;
    script.push(PARENT, [Step::Hang, Step::Text("やり直しました")]);
    let params = json!({"source":thread_source(&id)});
    let (result, ()) = tokio::join!(window.request("handoff.create", params.clone()), async {
        eventually("source generating a handoff", || {
            (script.requests(PARENT).len() == 2).then_some(())
        })
        .await;
        assert!(
            other
                .request("handoff.create", params.clone())
                .await
                .is_err()
        );
        assert!(ad_server::ops::update::resume::working(&running.app).is_empty());
        other.ok("thread.cancel", json!({"threadId":id})).await;
    });
    assert!(result.is_err());
    assert_eq!(running.app.tasks.summaries().len(), 1);
    let next = window.ok("handoff.create", params).await;
    assert_eq!(next["thread"]["model"], MODEL);
    assert_eq!(next["thread"]["effort"], "medium");
    assert_eq!(running.app.tasks.summaries().len(), 2);
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_gp_keeps_the_choice_without_starting_a_turn() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let log = folder.0.join("codex.log");
    let script = Script::new();
    let extras = Extras {
        codex: Some(log.clone()),
        ..Extras::default()
    };
    let (running, mut window) = start(&folder, &script, &extras).await;
    let created = window.ok("codex.task.create",json!({"workspace":work,"model":"gpt-6-luna","effort":"low", "permissionMode":"danger-full-access"})).await;
    let source = &created["task"]["id"];
    let got = window
        .ok(
            "handoff.create",
            json!({"source":{"kind":"codex","id":source}}),
        )
        .await;
    let task = &got["codex"];
    assert_eq!(task["handoffFrom"], *source);
    assert_eq!(task["permissionMode"], "danger-full-access");
    assert_eq!(task["effort"], "low");
    assert_eq!(task["model"], "gpt-6-luna");
    assert!(task["sessionId"].is_null());
    let next = &task["id"];
    let got = window.ok("codex.task.get", json!({"taskId":next})).await;
    assert_eq!(got["turns"], json!([]));
    window
        .ok(
            "codex.task.send",
            json!({"taskId":next,"text":"wait 相談を続けたい"}),
        )
        .await;
    let next_id = next.as_str().unwrap();
    eventually("GP received prompt", || {
        running
            .app
            .gp
            .runner
            .turns(next_id)
            .ok()
            .filter(|turns| turns[0]["items"].to_string().contains("waiting"))
    })
    .await;
    running.app.gp.runner.stop(next_id).await.unwrap();
    window
        .ok("codex.task.send", json!({"taskId":next,"text":"もう一度"}))
        .await;
    let calls = std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["in"]["method"] == "turn/start")
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 3);
    assert_eq!(
        calls[2]["in"]["params"]["input"].as_array().unwrap().len(),
        1
    );
    let input = &calls[1]["in"]["params"]["input"];
    assert!(
        input[0]["text"]
            .as_str()
            .unwrap()
            .contains("Hello from the fake.")
    );
    assert_eq!(input[1]["text"], "wait 相談を続けたい");
    assert_eq!(
        calls[0]["in"]["params"]["sandboxPolicy"]["type"],
        "readOnly"
    );
    assert_eq!(calls[0]["in"]["params"]["approvalPolicy"], "never");
    assert_eq!(
        calls[1]["in"]["params"]["sandboxPolicy"]["type"],
        "dangerFullAccess"
    );
    running.stop().await.unwrap();
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_ag_uses_acp_context_only_on_send() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let extras = Extras {
        claude: true,
        ..Extras::default()
    };
    let (running, mut window) = start(&folder, &script, &extras).await;
    agy_listed(&running).await;
    let source = agy_parent(&mut window, &work, Some("gemini-test-high"), "相談").await;
    let result = window
        .ok("handoff.create", json!({"source":agy_source(&source)}))
        .await;
    let task = &result["agy"];
    assert_eq!(task["handoffFrom"], source);
    assert_eq!(task["model"], "gemini-test-high");
    assert!(task["sessionId"].is_null());
    let next = task["id"].as_str().unwrap();
    assert!(agy_turns(&mut window, next).await.is_empty());
    // The fake asks for a command before writing the note, and reports the decision.
    let note = window
        .ok("handoff.get", json!({"source":agy_source(next)}))
        .await;
    assert_eq!(note["text"], "cancelled");
    for text in ["fake-refuse-prompt", "fake-cancel"] {
        window
            .ok("agy.task.send", json!({"taskId":next,"text":text}))
            .await;
        eventually("AG retry", || {
            (!running.app.agy_tasks.running(next)).then_some(())
        })
        .await;
    }
    window
        .ok("agy.task.send", json!({"taskId":next,"text":"質問です"}))
        .await;
    eventually("the new AG task's answer", || {
        (!running.app.agy_tasks.running(next)).then_some(())
    })
    .await;
    let turns = agy_turns(&mut window, next).await;
    assert_eq!(turns[0]["status"], "error");
    assert_eq!(turns[1]["status"], "cancelled");
    assert!(turns[1]["items"].to_string().contains("参考情報"));
    assert_eq!(turns[2]["user"]["text"], "質問です");
    assert!(!turns[2]["items"].to_string().contains("参考情報"));
    running.stop().await.unwrap();
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handoff_cl_waits_for_the_submit_hook() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let extras = Extras {
        claude: true,
        ..Extras::default()
    };
    let (running, mut window) = start(&folder, &script, &extras).await;
    let created = window
        .ok("terminal.create", json!({"workspace":work}))
        .await;
    let source = created["terminal"]["id"].as_str().unwrap();
    let ready = |id: &str| {
        running.app.claude.summary(id).ok().filter(|task| {
            task.model_in_use.is_some() && task.activity == ad_claude::hooks::Activity::Idle
        })
    };
    let parent = eventually("CL at prompt", || ready(source)).await;
    assert!(parent.model.is_none() && parent.model_in_use.is_some());
    let gate = work.join("hold-handoff");
    std::fs::write(&gate, "").unwrap();
    let mut other = Window::open(&running).await;
    let source_ref = json!({"kind":"terminal","id":source});
    let stopped = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::join!(
            window.request("handoff.create", json!({"source":source_ref})),
            async {
                eventually("CL handoff", || {
                    running
                        .app
                        .claude
                        .summary(source)
                        .ok()
                        .filter(|t| t.activity == ad_claude::hooks::Activity::Running)
                })
                .await;
                other
                    .ok("terminal.interrupt", json!({"terminalId":source}))
                    .await;
            }
        )
    })
    .await
    .expect("Esc should release the handoff");
    assert!(stopped.0.is_err());
    assert!(!running.app.presets.busy());
    std::fs::remove_file(gate).unwrap();
    let choice = json!({"model":"opus","effort":"high"});
    let result = window
        .ok(
            "handoff.create",
            json!({"source":source_ref,"choice":choice}),
        )
        .await;
    let task = &result["terminal"];
    assert_eq!(task["handoffFrom"], source);
    assert!(
        std::fs::read_to_string(folder.0.join("starts.jsonl"))
            .unwrap()
            .contains("\"permissionDecision\":\"deny\"")
    );
    assert_eq!(task["model"], "opus");
    assert_eq!(task["effort"], "high");
    assert_ne!(task["sessionId"], created["terminal"]["sessionId"]);
    let next = task["id"].as_str().unwrap();
    eventually("new CL at prompt", || ready(next)).await;
    let got = window
        .ok(
            "terminal.conversation",
            json!({"terminalId":next,"since":0}),
        )
        .await;
    assert_eq!(got["turns"], json!([]));
    let prompts = || {
        std::fs::read_to_string(folder.0.join("starts.jsonl"))
            .unwrap_or_default()
            .matches("additionalContext")
            .count()
    };
    window
        .ok("terminal.send", json!({"terminalId":next,"text":"limit"}))
        .await;
    eventually("CL initial failure", || {
        ready(next).filter(|_| prompts() == 1)
    })
    .await;
    window
        .ok(
            "terminal.send",
            json!({"terminalId":next,"text":"相談です"}),
        )
        .await;
    eventually("CL context", || {
        std::fs::read_to_string(folder.0.join("starts.jsonl"))
            .ok()
            .filter(|log| {
                log.contains("additionalContext") && log.contains("新たな作業依頼ではありません")
            })
    })
    .await;
    eventually("CL retry completed", || {
        ready(next).filter(|_| prompts() == 2)
    })
    .await;
    let last = ready(next).unwrap().updated_at;
    window
        .ok(
            "terminal.send",
            json!({"terminalId":next,"text":"続けて相談"}),
        )
        .await;
    eventually("CL follow up", || {
        running.app.claude.summary(next).ok().filter(|task| {
            task.activity == ad_claude::hooks::Activity::Idle && task.updated_at > last
        })
    })
    .await;
    assert_eq!(prompts(), 2);
    let defaults = window
        .ok("handoff.create", json!({"source":source_ref}))
        .await;
    assert_eq!(defaults["terminal"]["model"], created["terminal"]["model"]);
    assert_eq!(
        defaults["terminal"]["effort"],
        created["terminal"]["effort"]
    );
    running.stop().await.unwrap();
}

async fn choose(window: &mut Window, role: &str, model: &str, effort: &str) {
    let patch = json!({ "taskPresets": { role: { "model": model, "effort": effort } } });
    window
        .ok("settings.update", json!({ "patch": patch }))
        .await;
}

fn thread_source(id: &str) -> Value {
    json!({ "kind": "thread", "id": id })
}

/// The run once `found` accepts it, as `preset.get` shows it.
async fn run_where(
    window: &mut Window,
    id: &str,
    what: &str,
    found: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    loop {
        let got = window.ok("preset.get", json!({ "runId": id })).await;
        if found(&got["run"]) {
            return got["run"].clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out: {what}: {:#}",
            got["run"]
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

async fn in_phase(window: &mut Window, id: &str, phase: &str) -> Value {
    run_where(window, id, phase, |run| run["phase"] == phase).await
}

async fn evidence(window: &mut Window, run: &str, kind: &str, index: u64) -> String {
    let found = window
        .ok(
            "preset.evidence",
            json!({ "runId": run, "kind": kind, "index": index }),
        )
        .await;
    found["text"].as_str().unwrap().to_string()
}

/// A command of this system's shell that succeeds once `done.txt` exists.
const CHECK: &str = if cfg!(windows) {
    "if (Test-Path done.txt) { Write-Output 'found'; exit 0 } else { Write-Output 'missing done.txt'; exit 1 }"
} else {
    "if [ -f done.txt ]; then echo found; else echo 'missing done.txt'; exit 1; fi"
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delegate_works_is_checked_sent_back_and_returned_to_its_parent() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let (running, mut window) = start(&folder, &script, &Extras::default()).await;
    let source = parent(&mut window, &script, &work).await;
    choose(&mut window, "delegate", MODEL, "medium").await;

    let first = work.join("work.txt").to_string_lossy().into_owned();
    let done = work.join("done.txt").to_string_lossy().into_owned();
    let (first, done): (&'static str, &'static str) = (first.leak(), done.leak());
    script.push(PARENT, [Step::Brief("work.txt と done.txt を作る")]);
    script.push(
        WORKER,
        [
            Step::Write(first, "one\n"),
            // Claims to be done, but the check disagrees and sends it back.
            Step::Report("complete", "", "", "作りました"),
            Step::Write(done, "two\n"),
            Step::Report("complete", "", "", "done.txt も作りました"),
        ],
    );
    let shown = window
        .ok(
            "preset.inspect",
            json!({ "source": thread_source(&source) }),
        )
        .await;
    assert_eq!(shown["model"], MODEL, "{shown}");
    let request = json!({ "requestId": new_id(), "source": thread_source(&source),
        "kind": "delegate", "instruction": "小さく", "permissionMode": "danger-full-access",
        "command": CHECK, "expectedModel": MODEL, "expectedEffort": "medium" });
    let created = window.ok("preset.create", request.clone()).await;
    let id = created["run"]["id"].as_str().unwrap().to_string();
    // The same request again is the same run, and another with its ID is refused.
    let again = window.ok("preset.create", request.clone()).await;
    assert_eq!(again["run"]["id"], id.as_str());
    let mut other = request;
    other["instruction"] = "大きく".into();
    let refused = window.request("preset.create", other).await.unwrap_err();
    assert_eq!(refused, "同じ要求IDに異なる設定は使えません");

    let run = in_phase(&mut window, &id, "completed").await;
    assert_eq!(run["result"]["status"], "complete", "{run:#}");
    assert_eq!(run["verification"]["status"], "passed", "{run:#}");
    assert!(
        run["deliveredAt"].is_null(),
        "a delegate waits for the user"
    );
    let changed: Vec<&str> = run["changedFiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| file["path"].as_str().unwrap())
        .collect();
    assert_eq!(changed, ["done.txt", "work.txt"], "{run:#}");
    let patch = evidence(&mut window, &id, "patch", 0).await;
    assert!(patch.contains("+one") && patch.contains("+two"), "{patch}");
    assert!(!patch.contains("kept.txt"), "{patch}");
    let log = evidence(&mut window, &id, "check", 0).await;
    assert!(log.contains("found"), "{log}");

    // The brief was asked of the parent alone; the worker had none of its conversation.
    let asked = script.heard(PARENT, "[Agent Desk: 子に委託 / ").await;
    assert!(asked.last().contains("小さく"));
    let worker = script.requests(WORKER);
    assert!(worker[0].has("work.txt と done.txt を作る"));
    assert!(!worker[0].has("直す方針を決めました"));
    assert!(worker[0].last().starts_with("[Agent Desk: 委託の指示]"));
    assert!(worker[0].tools.iter().any(|tool| tool == "write"));
    assert!(
        !worker[0]
            .tools
            .iter()
            .any(|tool| tool.starts_with("subagent") || tool == "create_goal"),
        "{:?}",
        worker[0].tools
    );
    let sent_back = script.heard(WORKER, "アプリの検証が失敗しました").await;
    assert!(sent_back.last().contains(&id));

    // The worker is a task of the run's: only the result screen writes to it.
    let task = run["worker"]["id"].as_str().unwrap().to_string();
    let named = window.ok("thread.get", json!({ "threadId": task })).await;
    assert_eq!(named["thread"]["title"], "子に委託: 方針を決めて");
    let message = json!({ "threadId": task, "messageId": new_id(), "text": "直接", "images": [] });
    let refused = window.request("thread.send", message).await.unwrap_err();
    assert_eq!(refused, "委託の担当には結果画面から操作してください");
    let change = json!({ "threadId": task, "permissionMode": "read-only" });
    let refused = window.request("thread.update", change).await.unwrap_err();
    assert_eq!(refused, "委託担当のモデルと実行設定は変更できません");

    script.push(PARENT, [Step::Text("受け取りました")]);
    window.ok("preset.deliver", json!({ "runId": id })).await;
    let report = script.heard(PARENT, "done.txt も作りました").await;
    assert!(report.last().contains("検証: passed"), "{}", report.last());
    assert!(report.last().contains("changes.patch"), "{}", report.last());
    let heard = script.requests(PARENT).len();
    let again = window.ok("preset.deliver", json!({ "runId": id })).await;
    assert_eq!(again["sent"], true);
    let run = in_phase(&mut window, &id, "completed").await;
    assert!(run["deliveredAt"].is_number(), "{run:#}");
    window.turn_ended(&source).await;
    assert_eq!(script.requests(PARENT).len(), heard);
    assert!(
        window.hello["taskPresets"].as_array().unwrap().is_empty(),
        "the first window opened before the run"
    );
    let listed = Window::open(&running).await.hello["taskPresets"].clone();
    assert_eq!(listed[0]["id"], id.as_str());
    assert!(listed[0].get("baseline").is_none(), "{listed}");
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_holds_its_folder_until_it_is_stopped_and_can_go_on() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let (running, mut window) = start(&folder, &script, &Extras::default()).await;
    let source = parent(&mut window, &script, &work).await;
    choose(&mut window, "delegate", MODEL, "medium").await;
    script.push(PARENT, [Step::Brief("調べる")]);
    script.push(WORKER, [Step::Hang]);
    let created = window
        .ok(
            "preset.create",
            json!({ "requestId": new_id(), "source": thread_source(&source),
                "kind": "delegate", "permissionMode": "danger-full-access" }),
        )
        .await;
    let id = created["run"]["id"].as_str().unwrap().to_string();
    in_phase(&mut window, &id, "running").await;
    eventually("the worker working", || {
        (!script.requests(WORKER).is_empty()).then_some(())
    })
    .await;

    // The parent waits while another writes in its folder.
    let message = json!({ "threadId": source, "messageId": new_id(), "text": "並行して",
        "images": [] });
    let refused = window.request("thread.send", message).await.unwrap_err();
    assert!(refused.contains("子に委託が実行中です"), "{refused}");
    // A second writer from the same parent cannot start either.
    let second = window
        .request(
            "preset.create",
            json!({ "requestId": new_id(), "source": thread_source(&source),
                "kind": "delegate", "permissionMode": "danger-full-access" }),
        )
        .await
        .unwrap_err();
    assert!(second.contains("実行中です"), "{second}");

    let stopped = window.ok("preset.stop", json!({ "runId": id })).await;
    assert_eq!(stopped["run"]["phase"], "stopped", "{stopped:#}");
    let task = stopped["run"]["worker"]["id"].as_str().unwrap().to_string();
    assert!(!running.app.tasks.running(&task));
    assert!(!running.app.presets.busy());
    let undelivered = window
        .request("preset.deliver", json!({ "runId": id }))
        .await
        .unwrap_err();
    assert_eq!(
        undelivered,
        "担当からの報告はまだありません。結果画面で開始状況を確認してください。"
    );

    // A reply that changes nothing is only talk: the run stays stopped.
    script.push(WORKER, [Step::Text("まだ調べていません")]);
    window
        .ok(
            "preset.message",
            json!({ "runId": id, "text": "どこまで進んだ？" }),
        )
        .await;
    let heard = script.heard(WORKER, "どこまで進んだ？").await;
    assert_eq!(heard.last(), "どこまで進んだ？", "the user's own words");
    let after = run_where(&mut window, &id, "the reply", |run| {
        run["phase"] == "stopped" && run["report"] == ""
    })
    .await;
    assert!(after["replying"].is_null(), "{after:#}");

    // Going on sends the instructions and what was left again.
    script.push(
        WORKER,
        [Step::Report(
            "blocked",
            "残り",
            "鍵がありません",
            "調べました",
        )],
    );
    window.ok("preset.resume", json!({ "runId": id })).await;
    let blocked = in_phase(&mut window, &id, "needs-attention").await;
    assert_eq!(blocked["error"], "鍵がありません\n残り", "{blocked:#}");
    let resumed = script.heard(WORKER, "依頼を途中から再開し").await;
    assert!(resumed.last().starts_with("[Agent Desk: 委託の指示]"));

    // Unfinished work that makes no progress is not repeated for ever.
    script.push(
        WORKER,
        [
            Step::Report("continue", "残り", "", "途中"),
            Step::Report("continue", "残り", "", "途中のまま"),
        ],
    );
    window.ok("preset.resume", json!({ "runId": id })).await;
    let stuck = run_where(&mut window, &id, "no progress", |run| {
        run["phase"] == "needs-attention"
            && run["report"].as_str().unwrap_or("") != "調べました"
            && run["error"]
                .as_str()
                .is_some_and(|error| error.contains("進捗"))
    })
    .await;
    assert!(
        stuck["error"].as_str().unwrap().contains("残り"),
        "{stuck:#}"
    );

    // The parent may be used again once nothing of the run works.
    script.push(PARENT, [Step::Text("はい")]);
    let message = json!({ "threadId": source, "messageId": new_id(), "text": "続き",
        "images": [] });
    window.ok("thread.send", message).await;
    window.turn_ended(&source).await;

    // Its parent gone, the run stays to be read.
    window
        .ok("thread.remove", json!({ "threadId": source }))
        .await;
    let orphan = run_where(&mut window, &id, "the parent going", |run| {
        run["sourceGone"] == true
    })
    .await;
    assert_eq!(orphan["phase"], "needs-attention");
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_that_cannot_be_saved_still_stops_the_worker() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let (running, mut window) = start(&folder, &script, &Extras::default()).await;
    let source = parent(&mut window, &script, &work).await;
    choose(&mut window, "delegate", MODEL, "medium").await;
    script.push(PARENT, [Step::Brief("調べる")]);
    script.push(WORKER, [Step::Hang]);
    let created = window
        .ok(
            "preset.create",
            json!({ "requestId": new_id(), "source": thread_source(&source),
                "kind": "delegate", "permissionMode": "danger-full-access" }),
        )
        .await;
    let id = created["run"]["id"].as_str().unwrap().to_string();
    let started = in_phase(&mut window, &id, "running").await;
    let task = started["worker"]["id"].as_str().unwrap().to_string();
    eventually("the worker working", || {
        (!script.requests(WORKER).is_empty()).then_some(())
    })
    .await;
    assert!(running.app.tasks.running(&task));

    // A folder where the file goes: no save can replace it.
    let file = folder.paths().home.join("task-presets").join("state.json");
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir_all(file.join("in the way")).unwrap();
    let refused = window
        .request("preset.stop", json!({ "runId": id }))
        .await
        .unwrap_err();
    assert!(refused.contains("保存できませんでした"), "{refused}");
    assert!(!running.app.tasks.running(&task));
    std::fs::remove_dir_all(&file).unwrap();
    let got = window.ok("preset.get", json!({ "runId": id })).await;
    assert_eq!(got["run"]["phase"], "stopped", "{got:#}");
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_same_model_opinion_is_read_only_and_goes_back_by_itself() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let (running, mut window) = start(&folder, &script, &Extras::default()).await;
    let source = parent(&mut window, &script, &work).await;
    choose(&mut window, "reviewSelected", MODEL, "medium").await;
    let request = json!({ "requestId": new_id(), "source": thread_source(&source), "kind": "review",
        "reviewMode": "opinion", "expectedModel": MODEL, "expectedEffort": "medium" });
    script.push(
        PARENT,
        [
            Step::Brief("方針の是非を評価する"),
            Step::Text("意見を読みます"),
        ],
    );
    script.push(
        WORKER,
        [Step::Report("complete", "", "", "方針で問題ありません")],
    );
    let created = window.ok("preset.create", request).await;
    let id = created["run"]["id"].as_str().unwrap().to_string();
    let run = run_where(&mut window, &id, "delivered", |run| {
        run["deliveredAt"].is_number()
    })
    .await;
    assert_eq!(run["phase"], "completed", "{run:#}");
    assert_eq!(run["permissionMode"], "read-only");
    assert_eq!(run["changedFiles"], json!([]), "{run:#}");
    assert_eq!(run["verification"]["status"], "unverified", "{run:#}");
    let task = run["worker"]["id"].as_str().unwrap();
    assert_ne!(task, source);
    let thread = window.ok("thread.get", json!({ "threadId": task })).await;
    assert_eq!(thread["thread"]["model"], MODEL);
    assert_eq!(thread["thread"]["permissionMode"], "read-only");
    assert_eq!(thread["thread"]["effort"], "medium");
    let reviewer = script.heard(WORKER, "方針の是非を評価する").await;
    assert!(!reviewer.has("直す方針を決めました"));
    let report = script.heard(PARENT, "方針で問題ありません").await;
    assert!(report.last().contains("独立レビュー"), "{}", report.last());
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_can_reuse_a_completed_delegates_model_in_a_new_thread() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let (running, mut window) = start(&folder, &script, &Extras::default()).await;
    let source = parent(&mut window, &script, &work).await;
    choose(&mut window, "delegate", REVIEWER, "high").await;
    choose(&mut window, "reviewRpi", REVIEWER, "high").await;
    script.push(
        PARENT,
        [Step::Brief("内容を確認する"), Step::Brief("誤記を直す")],
    );
    let file = work.join("kept.txt").to_string_lossy().into_owned();
    script.push(
        WORKER,
        [
            Step::Report("complete", "", "", "確認しました"),
            Step::Write(file.leak(), "after\n"),
            Step::Report("complete", "", "", "修正しました"),
        ],
    );
    let request = json!({ "requestId": new_id(), "source": thread_source(&source),
        "kind": "delegate", "permissionMode": "danger-full-access" });
    let created = window.ok("preset.create", request).await;
    let id = created["run"]["id"].as_str().unwrap();
    let delegate = in_phase(&mut window, id, "completed").await;

    // A request that names the harness reads Rpi's own review model; `dsh` was its old name.
    let named = |harness: &str| {
        json!({ "requestId": new_id(), "source": thread_source(&source), "kind": "review",
            "reviewMode": "fix", "harness": harness, "permissionMode": "danger-full-access" })
    };
    let refused = window
        .request("preset.create", named("dsh"))
        .await
        .unwrap_err();
    assert_eq!(refused, "ハーネスの選択が不正です");
    let created = window.ok("preset.create", named("rpi")).await;
    let id = created["run"]["id"].as_str().unwrap();
    let review = in_phase(&mut window, id, "completed").await;
    assert_eq!(review["model"], delegate["model"]);
    assert_ne!(review["worker"]["id"], delegate["worker"]["id"]);
    assert!(review["deliveredAt"].is_null());
    assert_eq!(
        std::fs::read_to_string(work.join("kept.txt")).unwrap(),
        "after\n"
    );
    let reviewer = script.heard(WORKER, "誤記を直す").await;
    assert!(!reviewer.has("確認しました"));
    running.stop().await.unwrap();
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_code_worker_runs_only_on_a_confirmed_sign_in() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let extras = Extras {
        claude: true,
        ..Extras::default()
    };
    let (running, mut window) = start(&folder, &script, &extras).await;
    let source = parent(&mut window, &script, &work).await;
    choose(&mut window, "delegate", "claude:haiku", "low").await;
    let mut request = json!({ "requestId": new_id(), "source": thread_source(&source),
        "kind": "delegate" });
    let refused = window
        .request("preset.create", request.clone())
        .await
        .unwrap_err();
    assert!(refused.contains("認証方法の確認が必要です"), "{refused}");

    // The fake answers with the message it got, which has no result.
    script.push(PARENT, [Step::Brief("echo me")]);
    let shown = window
        .ok("team.claudeAuth", json!({ "workspace": work }))
        .await;
    request["authConfirmation"] = json!({ "challenge": shown["challenge"] });
    let created = window.ok("preset.create", request).await;
    let id = created["run"]["id"].as_str().unwrap().to_string();
    let run = run_where(&mut window, &id, "an answer without the block", |run| {
        run["phase"] == "needs-attention"
    })
    .await;
    // The echo has no result, twice: no progress was made.
    assert!(
        run["error"]
            .as_str()
            .unwrap()
            .contains("進捗を確認できません"),
        "{run:#}"
    );
    assert_eq!(run["worker"]["kind"], "claude");
    assert_eq!(run["permissionMode"], "danger-full-access");
    assert!(
        run["report"].as_str().unwrap().starts_with("echo: "),
        "{run:#}"
    );

    let starts: Vec<Value> = std::fs::read_to_string(folder.0.join("starts.jsonl"))
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let args: Vec<String> = starts
        .iter()
        .filter_map(|start| serde_json::from_value::<Vec<String>>(start["args"].clone()).ok())
        .find(|args| args.iter().any(|arg| arg == "-p"))
        .unwrap();
    let after = |flag: &str| {
        let at = args.iter().position(|arg| arg == flag);
        let at = at.unwrap_or_else(|| panic!("no {flag}: {args:?}"));
        args[at + 1].clone()
    };
    assert_eq!(after("--model"), "haiku");
    assert_eq!(after("--effort"), "low");
    assert_eq!(after("--permission-mode"), "bypassPermissions");
    assert!(after("--disallowedTools").starts_with("Agent,Task,"));
    assert!(!args.iter().any(|arg| arg == "--tools"), "{args:?}");
    let prompt = after("--append-system-prompt");
    assert!(prompt.contains("task-execution worker"), "{prompt}");

    // The user's reply reaches it in the same conversation.
    window
        .ok("preset.message", json!({ "runId": id, "text": "もう一度" }))
        .await;
    // It says nothing new, so what the run said before stands.
    let replied = run_where(&mut window, &id, "the reply", |run| {
        run["phase"] == "needs-attention" && run["replying"].is_null()
    })
    .await;
    assert_eq!(replied["report"], run["report"], "{replied:#}");
    let got = window.ok("preset.get", json!({ "runId": id })).await;
    let turns = got["turns"].to_string();
    assert!(turns.contains("echo: もう一度"), "{turns}");
    running.stop().await.unwrap();
}

/// The worker's first message did not go (its program was gone): going on gives it the brief,
/// which a resume would not carry.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_never_got_its_brief_gets_it_when_the_run_goes_on() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let program = folder.0.join("bin").join("claude.exe");
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    std::fs::copy(fake_claude(), &program).unwrap();
    let extras = Extras {
        claude: true,
        claude_at: Some(program.clone()),
        ..Extras::default()
    };
    let (running, mut window) = start(&folder, &script, &extras).await;
    let source = parent(&mut window, &script, &work).await;
    choose(&mut window, "delegate", "claude:haiku", "low").await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let brief = Step::After(gate.clone(), Box::new(Step::Brief("ひとつめの依頼")));
    script.push(PARENT, [brief]);
    let shown = window
        .ok("team.claudeAuth", json!({ "workspace": work }))
        .await;
    let request = json!({ "requestId": new_id(), "source": thread_source(&source),
        "kind": "delegate", "authConfirmation": { "challenge": shown["challenge"] } });
    let created = window.ok("preset.create", request).await;
    let id = created["run"]["id"].as_str().unwrap().to_string();
    // Gone once the sign-in was looked at, before the worker is sent its brief.
    std::fs::remove_file(&program).unwrap();
    gate.notify_one();
    // Its sign-in cannot be looked at again before it runs.
    let failed = in_phase(&mut window, &id, "needs-attention").await;
    assert!(
        failed["error"].as_str().unwrap().contains("認証方法の確認"),
        "{failed:#}"
    );
    assert_eq!(failed["worker"]["kind"], "claude");

    std::fs::copy(fake_claude(), &program).unwrap();
    window.ok("preset.resume", json!({ "runId": id })).await;
    // The fake answers with the message it got, which has no result.
    run_where(&mut window, &id, "the answer", |run| {
        run["phase"] == "needs-attention" && run["report"].as_str().is_some_and(|r| !r.is_empty())
    })
    .await;
    // Only what reached it is echoed: the failed attempt's message is in its turns too.
    let got = window.ok("preset.get", json!({ "runId": id })).await;
    let echoed = got["turns"].as_array().unwrap().iter().any(|turn| {
        turn["items"].as_array().unwrap().iter().any(|item| {
            item["text"].as_str().is_some_and(|text| {
                text.starts_with("echo: ") && text.contains("依頼:\nひとつめの依頼")
            })
        })
    });
    assert!(echoed, "{:#}", got["turns"]);
    running.stop().await.unwrap();
}

/// AGY that would spend AI credits past the plan's quota is refused when the run is made, as
/// an AGY leader is, not once the parent has written the brief.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_antigravity_worker_that_would_spend_credits_is_refused_at_once() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let home = folder.0.join("home");
    let settings = home.join(".gemini").join("antigravity-cli");
    std::fs::create_dir_all(&settings).unwrap();
    std::fs::write(settings.join("settings.json"), r#"{"useG1Credits": true}"#).unwrap();
    let extras = Extras {
        claude: true,
        home: Some(home),
        ..Extras::default()
    };
    let (running, mut window) = start(&folder, &script, &extras).await;
    let source = parent(&mut window, &script, &work).await;
    eventually("Antigravity's models", || {
        running.app.agy.offers("agy:gemini-test-high").then_some(())
    })
    .await;
    choose(&mut window, "reviewAgy", "agy:gemini-test-high", "").await;
    let request = json!({ "requestId": new_id(), "source": thread_source(&source),
        "kind": "review", "reviewMode": "opinion", "harness": "agy" });
    let refused = window.request("preset.create", request).await.unwrap_err();
    assert!(refused.contains("useG1Credits"), "{refused}");
    assert!(
        script.requests(PARENT).len() == 1,
        "the parent was not asked"
    );
    running.stop().await.unwrap();
}

/// The arguments of the fake's runs that played Antigravity's `agy`.
#[cfg(windows)]
fn agy_starts(folder: &Folder) -> Vec<Vec<String>> {
    std::fs::read_to_string(folder.0.join("starts.jsonl"))
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|start| serde_json::from_value::<Vec<String>>(start["args"].clone()).ok())
        .filter(|args| {
            args.iter().any(|arg| arg == "--input-format") && !args.iter().any(|arg| arg == "-p")
        })
        .collect()
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_antigravity_reviewer_reads_only_and_gets_its_instructions_first() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let extras = Extras {
        claude: true,
        ..Extras::default()
    };
    let (running, mut window) = start(&folder, &script, &extras).await;
    let source = parent(&mut window, &script, &work).await;
    // The fake answers `agy models` with two models.
    eventually("Antigravity's models", || {
        running.app.agy.offers("agy:gemini-test-high").then_some(())
    })
    .await;
    // Only the models of the user's plan run.
    choose(&mut window, "reviewAgy", "agy:gemini-not-offered", "").await;
    let request = |id: String| {
        json!({ "requestId": id, "source": thread_source(&source), "kind": "review",
            "reviewMode": "opinion", "harness": "agy" })
    };
    let refused = window
        .request("preset.create", request(new_id()))
        .await
        .unwrap_err();
    assert_eq!(
        refused,
        "Antigravity のモデル「gemini-not-offered」は、いまのプランで使えません。選び直してください。"
    );

    choose(&mut window, "reviewAgy", "agy:gemini-test-high", "").await;
    // Writing reaches past the folder, so it takes full access chosen as such.
    let fix = json!({ "requestId": new_id(), "source": thread_source(&source), "kind": "review",
        "reviewMode": "fix", "harness": "agy", "permissionMode": "workspace-write" });
    let refused = window.request("preset.create", fix).await.unwrap_err();
    assert!(refused.contains("フルアクセスを選んでから"), "{refused}");
    script.push(PARENT, [Step::Brief("echo me")]);
    let created = window.ok("preset.create", request(new_id())).await;
    let id = created["run"]["id"].as_str().unwrap().to_string();
    // The fake echoes the message, which has no result: the run asks the user to look.
    let run = run_where(&mut window, &id, "an answer without the block", |run| {
        run["phase"] == "needs-attention"
    })
    .await;
    assert_eq!(run["worker"]["kind"], "claude", "{run:#}");
    assert_eq!(run["effort"], "", "{run:#}");
    assert!(
        run["report"].as_str().unwrap().starts_with("echo: "),
        "{run:#}"
    );

    let starts = agy_starts(&folder);
    let first = &starts[0];
    let after = |flag: &str| {
        let at = first.iter().position(|arg| arg == flag);
        first[at.unwrap_or_else(|| panic!("no {flag}: {first:?}")) + 1].clone()
    };
    assert_eq!(after("--model"), "gemini-test-high");
    assert!(
        first
            .iter()
            .any(|arg| arg == "--dangerously-skip-permissions")
    );
    assert!(after("--settings").contains("command(*)"), "{first:?}");
    assert!(!first.iter().any(|arg| arg == "--conversation"));
    // The retry goes on in the same conversation, without the instructions again.
    let second = starts.last().unwrap();
    assert!(
        second.iter().any(|arg| arg == "--conversation"),
        "{starts:?}"
    );
    let got = window.ok("preset.get", json!({ "runId": id })).await;
    let turns = got["turns"].as_array().unwrap();
    assert!(turns.len() >= 2, "{turns:?}");
    let said = |turn: &Value| turn["items"][0]["text"].as_str().unwrap().to_string();
    assert!(
        said(&turns[0]).starts_with("echo: You run headless inside Agent Planet"),
        "{turns:?}"
    );
    assert!(
        !said(turns.last().unwrap()).contains("You run headless"),
        "{turns:?}"
    );
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_parents_answer_is_found_in_its_conversation() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let log = folder.0.join("codex.log");
    let script = Script::new();
    let extras = Extras {
        codex: Some(log.clone()),
        ..Extras::default()
    };
    let (running, mut window) = start(&folder, &script, &extras).await;
    let created = window
        .ok(
            "codex.task.create",
            json!({ "workspace": work, "model": "gpt-6-luna", "effort": "low",
                "permissionMode": "danger-full-access", "text": "方針を決めて", "images": [],
                "creationId": new_id() }),
        )
        .await;
    let source = created["task"]["id"].as_str().unwrap().to_string();
    eventually("the first turn", || {
        (!running.app.gp.runner.running(&source)).then_some(())
    })
    .await;
    choose(&mut window, "delegate", MODEL, "medium").await;
    let created = window
        .ok(
            "preset.create",
            json!({ "requestId": new_id(),
                "source": { "kind": "codex", "id": source }, "kind": "delegate",
                "permissionMode": "danger-full-access" }),
        )
        .await;
    let id = created["run"]["id"].as_str().unwrap().to_string();
    // The fake only greets, so the answer is found and then refused for its form.
    let run = in_phase(&mut window, &id, "needs-attention").await;
    assert_eq!(
        run["error"], "task-preset のJSONブロックを1つ返してください",
        "{run:#}"
    );
    assert_eq!(run["parentReport"], "Hello from the fake.", "{run:#}");
    assert!(script.requests(WORKER).is_empty());
    running.stop().await.unwrap();
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_code_terminal_parent_is_asked_in_its_terminal() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let extras = Extras {
        claude: true,
        ..Extras::default()
    };
    let (running, mut window) = start(&folder, &script, &extras).await;
    let created = window
        .ok(
            "terminal.create",
            json!({ "workspace": work, "size": { "cols": 100, "rows": 30 } }),
        )
        .await;
    let source = created["terminal"]["id"].as_str().unwrap().to_string();
    let ready = |running: &Running| {
        running.app.claude.summary(&source).ok().filter(|task| {
            task.model_in_use.is_some() && task.activity == ad_claude::hooks::Activity::Idle
        })
    };
    eventually("Claude Code at its prompt", || ready(&running)).await;
    choose(&mut window, "delegate", MODEL, "medium").await;
    let created = window
        .ok(
            "preset.create",
            json!({ "requestId": new_id(),
                "source": { "kind": "terminal", "id": source }, "kind": "delegate",
                "permissionMode": "danger-full-access" }),
        )
        .await;
    let id = created["run"]["id"].as_str().unwrap().to_string();
    // The fake echoes the request, which carries the example block: a brief that is the
    // example's, so the worker starts.
    script.push(
        WORKER,
        [Step::Report("complete", "", "", "端末の依頼を終えました")],
    );
    let run = in_phase(&mut window, &id, "completed").await;
    assert_eq!(run["brief"], "委託指示", "{run:#}");
    assert!(run["parentReport"].as_str().unwrap().starts_with("echo: "));

    // The report is typed into the terminal.
    eventually("Claude Code at its prompt again", || ready(&running)).await;
    window.ok("preset.deliver", json!({ "runId": id })).await;
    let delivered = in_phase(&mut window, &id, "completed").await;
    assert!(delivered["deliveredAt"].is_number(), "{delivered:#}");
    running.stop().await.unwrap();
}

/// The refusals of a preset that waits for the parent's turn.
#[cfg(windows)]
const BUSY_PARENT: &str = "元タスクが待機中になってから操作してください（作業中・承認待ち）";
#[cfg(windows)]
const NO_DEEPSEEK: &str = "Antigravity のタスクの会話は DeepSeek 系へ渡せないため、担当・レビューに使えません。モデルを選び直してください。";
/// The brief the fake agy gives: it echoes the request, whose example block carries this.
#[cfg(windows)]
const EXAMPLE_BRIEF: &str = "委託指示";

#[cfg(windows)]
fn agy_source(task: &str) -> Value {
    json!({ "kind": "agy", "id": task })
}

/// Antigravity's models, once the fake agy has listed them.
#[cfg(windows)]
async fn agy_listed(running: &Running) {
    eventually("Antigravity's models", || {
        running.app.agy.offers("agy:gemini-test-high").then_some(())
    })
    .await;
}

/// An Antigravity task that has had one turn (`first`), so that it can be a parent.
#[cfg(windows)]
async fn agy_parent(window: &mut Window, work: &Path, model: Option<&str>, first: &str) -> String {
    let created = window
        .ok(
            "agy.task.create",
            json!({ "workspace": work, "model": model }),
        )
        .await;
    let id = created["task"]["id"].as_str().unwrap().to_string();
    // A new task starts with the model last chosen, so AGY's own default (no model) is set
    // here by choosing none.
    if model.is_none() {
        window
            .ok("agy.task.update", json!({ "taskId": id, "model": "" }))
            .await;
    }
    window
        .ok("agy.task.send", json!({ "taskId": id, "text": first }))
        .await;
    let task = id.clone();
    window
        .wait_for("the first turn", move |frame| {
            frame["event"] == "agyTurn"
                && frame["taskId"] == task.as_str()
                && frame["turn"]["status"] == "done"
        })
        .await;
    id
}

/// The turns of an Antigravity task, as the window reads them.
#[cfg(windows)]
async fn agy_turns(window: &mut Window, task: &str) -> Vec<Value> {
    let got = window.ok("agy.task.get", json!({ "taskId": task })).await;
    got["turns"].as_array().unwrap().clone()
}

/// Whether a message the app sent to the task (a user text of its turns) has `part`.
#[cfg(windows)]
fn sent_to(turns: &[Value], part: &str) -> bool {
    turns.iter().any(|turn| {
        turn["user"]["text"]
            .as_str()
            .is_some_and(|text| text.contains(part))
    })
}

/// A delegate from an Antigravity task: its brief is written by the task itself, its report
/// goes back to it, and the worker has only the brief, never the task's conversation.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agy_task_is_the_parent_of_a_delegate_and_gets_its_report_back() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let extras = Extras {
        claude: true,
        ..Extras::default()
    };
    let (running, mut window) = start(&folder, &script, &extras).await;
    agy_listed(&running).await;
    let source = agy_parent(&mut window, &work, Some("gemini-test-high"), "方針を決めて").await;
    choose(&mut window, "delegate", MODEL, "medium").await;

    let first = work.join("work.txt").to_string_lossy().into_owned();
    let done = work.join("done.txt").to_string_lossy().into_owned();
    let (first, done): (&'static str, &'static str) = (first.leak(), done.leak());
    script.push(
        WORKER,
        [
            Step::Write(first, "one\n"),
            Step::Report("complete", "", "", "作りました"),
            Step::Write(done, "two\n"),
            Step::Report("complete", "", "", "done.txt も作りました"),
        ],
    );
    let request = json!({ "requestId": new_id(), "source": agy_source(&source),
        "kind": "delegate", "instruction": "小さく", "permissionMode": "danger-full-access",
        "command": CHECK, "expectedModel": MODEL, "expectedEffort": "medium" });
    let created = window.ok("preset.create", request).await;
    let id = created["run"]["id"].as_str().unwrap().to_string();
    let run = in_phase(&mut window, &id, "completed").await;
    assert_eq!(run["result"]["status"], "complete", "{run:#}");
    assert_eq!(run["verification"]["status"], "passed", "{run:#}");
    assert!(
        run["deliveredAt"].is_null(),
        "a delegate waits for the user"
    );

    // The request for the brief was the task's own message; the worker had the brief only.
    let turns = agy_turns(&mut window, &source).await;
    assert!(sent_to(&turns, "[Agent Desk: 子に委託 / "), "{turns:?}");
    let worker = script.requests(WORKER);
    assert!(worker[0].has(&format!("依頼:\n{EXAMPLE_BRIEF}")));
    assert!(
        !worker[0].has("方針を決めて"),
        "the worker had the conversation"
    );

    // While the task is busy its report waits: the button is refused, then goes once free.
    window
        .ok("agy.task.send", json!({ "taskId": source, "text": "slow" }))
        .await;
    let refused = window
        .request("preset.deliver", json!({ "runId": id }))
        .await
        .unwrap_err();
    assert_eq!(refused, BUSY_PARENT);
    window
        .ok("agy.task.stop", json!({ "taskId": source }))
        .await;
    window.ok("preset.deliver", json!({ "runId": id })).await;
    let turns = agy_turns(&mut window, &source).await;
    assert!(sent_to(&turns, "子に委託の結果"), "{turns:?}");
    assert!(sent_to(&turns, "done.txt も作りました"), "{turns:?}");
    assert!(sent_to(&turns, "検証: passed"), "{turns:?}");
    assert!(sent_to(&turns, "changes.patch"), "{turns:?}");
    let run = in_phase(&mut window, &id, "completed").await;
    assert!(run["deliveredAt"].is_number(), "{run:#}");

    // Its task gone, the run stays to be read.
    window
        .ok("agy.task.remove", json!({ "taskId": source }))
        .await;
    let orphan = run_where(&mut window, &id, "the parent going", |run| {
        run["sourceGone"] == true
    })
    .await;
    assert_eq!(orphan["phase"], "completed", "{orphan:#}");
    running.stop().await.unwrap();
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agy_reviewer_can_use_the_parents_model_or_another_level() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let extras = Extras {
        claude: true,
        ..Extras::default()
    };
    let (running, mut window) = start(&folder, &script, &extras).await;
    agy_listed(&running).await;
    choose(&mut window, "reviewSelected", "agy:gemini-test-high", "").await;
    for model in [Some("gemini-test-high"), Some("gemini-test-low"), None] {
        let source = agy_parent(&mut window, &work, model, "方針を決めて").await;
        let request = json!({ "requestId": new_id(), "source": agy_source(&source),
            "kind": "review", "reviewMode": "opinion" });
        let created = window.ok("preset.create", request).await;
        let id = created["run"]["id"].as_str().unwrap();
        // The fake echoes the brief instead of returning a result block.
        let run = in_phase(&mut window, id, "needs-attention").await;
        assert_eq!(run["sourceModel"], json!(model), "{run:#}");
        assert_eq!(run["model"], "agy:gemini-test-high");
        assert!(
            run["report"].as_str().unwrap().starts_with("echo: "),
            "{run:#}"
        );
    }
    running.stop().await.unwrap();
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agy_task_refuses_deepseek_and_any_preset_while_it_works() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let extras = Extras {
        claude: true,
        ..Extras::default()
    };
    let (running, mut window) = start(&folder, &script, &extras).await;
    agy_listed(&running).await;
    let source = agy_parent(&mut window, &work, Some("gemini-test-high"), "方針を決めて").await;
    let request_for = |kind: &str, review: Option<&str>| {
        let mut request = json!({ "requestId": new_id(), "source": agy_source(&source),
            "kind": kind, "permissionMode": "danger-full-access" });
        if let Some(mode) = review {
            request["reviewMode"] = mode.into();
        }
        request
    };

    // DeepSeek's own API, and DeepSeek's models through another service.
    choose(
        &mut window,
        "delegate",
        r#"["deepseek","deepseek-v4-pro"]"#,
        "high",
    )
    .await;
    let refused = window
        .request("preset.create", request_for("delegate", None))
        .await
        .unwrap_err();
    assert_eq!(refused, NO_DEEPSEEK);
    choose(
        &mut window,
        "reviewSelected",
        r#"["command-code","deepseek/deepseek-v4-pro"]"#,
        "",
    )
    .await;
    let refused = window
        .request("preset.create", request_for("review", Some("opinion")))
        .await
        .unwrap_err();
    assert_eq!(refused, NO_DEEPSEEK);

    // Busy: a preset waits for the task's turn to end.
    choose(&mut window, "delegate", MODEL, "medium").await;
    window
        .ok("agy.task.send", json!({ "taskId": source, "text": "slow" }))
        .await;
    let refused = window
        .request("preset.create", request_for("delegate", None))
        .await
        .unwrap_err();
    assert_eq!(refused, BUSY_PARENT);
    window
        .ok("agy.task.stop", json!({ "taskId": source }))
        .await;
    running.stop().await.unwrap();
}

/// An opinion review from an Antigravity task: a reviewer of another model reads it, and the
/// opinion goes back to the task by itself, into its conversation.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agy_task_gets_its_opinion_back_in_its_conversation() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let extras = Extras {
        claude: true,
        ..Extras::default()
    };
    let (running, mut window) = start(&folder, &script, &extras).await;
    agy_listed(&running).await;
    let source = agy_parent(&mut window, &work, Some("gemini-test-high"), "方針を決めて").await;
    choose(&mut window, "reviewSelected", REVIEWER, "high").await;
    script.push(
        WORKER,
        [Step::Report("complete", "", "", "方針で問題ありません")],
    );
    let request = json!({ "requestId": new_id(), "source": agy_source(&source),
        "kind": "review", "reviewMode": "opinion" });
    let created = window.ok("preset.create", request).await;
    let id = created["run"]["id"].as_str().unwrap().to_string();
    let run = run_where(&mut window, &id, "delivered", |run| {
        run["deliveredAt"].is_number()
    })
    .await;
    assert_eq!(run["phase"], "completed", "{run:#}");
    assert_eq!(run["permissionMode"], "read-only");
    assert_eq!(run["changedFiles"], json!([]), "{run:#}");
    assert_eq!(run["verification"]["status"], "unverified", "{run:#}");

    let turns = agy_turns(&mut window, &source).await;
    assert!(sent_to(&turns, "独立レビューの結果"), "{turns:?}");
    assert!(sent_to(&turns, "方針で問題ありません"), "{turns:?}");
    let worker = script.requests(WORKER);
    assert!(worker[0].has(&format!("依頼:\n{EXAMPLE_BRIEF}")));
    assert!(
        !worker[0].has("方針を決めて"),
        "the worker had the conversation"
    );
    running.stop().await.unwrap();
}

/// A writing delegate holds its Antigravity parent's folder: the parent's own messages wait
/// until the delegate has stopped.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agy_parent_waits_while_its_delegate_writes_in_the_folder() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let extras = Extras {
        claude: true,
        ..Extras::default()
    };
    let (running, mut window) = start(&folder, &script, &extras).await;
    agy_listed(&running).await;
    let source = agy_parent(&mut window, &work, Some("gemini-test-high"), "方針を決めて").await;
    choose(&mut window, "delegate", MODEL, "medium").await;
    script.push(WORKER, [Step::Hang]);
    let created = window
        .ok(
            "preset.create",
            json!({ "requestId": new_id(), "source": agy_source(&source),
                "kind": "delegate", "permissionMode": "danger-full-access" }),
        )
        .await;
    let id = created["run"]["id"].as_str().unwrap().to_string();
    in_phase(&mut window, &id, "running").await;
    eventually("the worker working", || {
        (!script.requests(WORKER).is_empty()).then_some(())
    })
    .await;

    let refused = window
        .request(
            "agy.task.send",
            json!({ "taskId": source, "text": "並行して" }),
        )
        .await
        .unwrap_err();
    assert!(refused.contains("子に委託が実行中です"), "{refused}");
    let stopped = window.ok("preset.stop", json!({ "runId": id })).await;
    assert_eq!(stopped["run"]["phase"], "stopped", "{stopped:#}");
    window
        .ok(
            "agy.task.send",
            json!({ "taskId": source, "text": "並行して" }),
        )
        .await;
    running.stop().await.unwrap();
}

/// An opinion that completes while its Antigravity task is busy waits for the task, and goes
/// back to it by itself once the task's turn ends (as a Claude Code parent's does).
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_opinion_waits_for_a_busy_agy_task_and_goes_back_when_its_turn_ends() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let extras = Extras {
        claude: true,
        ..Extras::default()
    };
    let (running, mut window) = start(&folder, &script, &extras).await;
    agy_listed(&running).await;
    let source = agy_parent(&mut window, &work, Some("gemini-test-high"), "方針を決めて").await;
    choose(&mut window, "reviewSelected", REVIEWER, "high").await;
    script.push(WORKER, [Step::Hang]);
    let created = window
        .ok(
            "preset.create",
            json!({ "requestId": new_id(), "source": agy_source(&source),
                "kind": "review", "reviewMode": "opinion" }),
        )
        .await;
    let id = created["run"]["id"].as_str().unwrap().to_string();
    in_phase(&mut window, &id, "running").await;
    eventually("the reviewer working", || {
        (!script.requests(WORKER).is_empty()).then_some(())
    })
    .await;

    // An opinion only reads, so its task may take a message while it runs; that turn keeps
    // the task busy until it is stopped.
    window
        .ok("agy.task.send", json!({ "taskId": source, "text": "slow" }))
        .await;
    let stopped = window.ok("preset.stop", json!({ "runId": id })).await;
    assert_eq!(stopped["run"]["phase"], "stopped", "{stopped:#}");
    script.push(
        WORKER,
        [Step::Report("complete", "", "", "方針で問題ありません")],
    );
    window.ok("preset.resume", json!({ "runId": id })).await;

    // Complete, but the task is busy: the opinion waits.
    let waiting = run_where(&mut window, &id, "the opinion waiting", |run| {
        run["phase"] == "completed"
            && run["deliveryError"]
                .as_str()
                .is_some_and(|error| error.contains("自動で返送します"))
    })
    .await;
    assert!(waiting["deliveredAt"].is_null(), "{waiting:#}");
    let turns = agy_turns(&mut window, &source).await;
    assert!(!sent_to(&turns, "独立レビューの結果"), "{turns:?}");

    // The task's turn ends: the opinion goes back by itself.
    window
        .ok("agy.task.stop", json!({ "taskId": source }))
        .await;
    let delivered = run_where(&mut window, &id, "the opinion going back", |run| {
        run["deliveredAt"].is_number()
    })
    .await;
    assert_eq!(delivered["deliveryError"], Value::Null, "{delivered:#}");
    let turns = agy_turns(&mut window, &source).await;
    assert!(sent_to(&turns, "独立レビューの結果"), "{turns:?}");
    assert!(sent_to(&turns, "方針で問題ありません"), "{turns:?}");
    running.stop().await.unwrap();
}
