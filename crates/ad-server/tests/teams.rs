//! Agent teams through the WebSocket: a scripted model leads and works as ordinary-task
//! children, the fake claude as Claude children and ad-codex's scripted app-server as Codex
//! members. No model, network or sign-in of the user's is used.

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
use ad_mcp::{McpServer, McpServerConfig, McpTransport};
use ad_server::server::Running;
use ad_server::setup::{Selection, Setup};
use ad_server::teams::Timing;
use async_trait::async_trait;
use common::{Folder, Opened, TOKEN, Window, claude_options, services_at};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};

const MODEL: &str = r#"["local-llm","scripted"]"#;
/// The scripted model again, as Claude through the app's own agent (`claudeApi`).
const CLAUDE_API: &str = r#"["anthropic","scripted-claude"]"#;
const LEAD: &str = "lead";
const TOOL: &str = "mcp__agent-team__";

#[derive(Clone)]
enum Step {
    Text(&'static str),
    /// A tool call with these arguments.
    Tool(&'static str, Value),
    /// Answer the approval in the message the leader just received.
    Approve(&'static str, bool),
    /// Fails the request with this error.
    Error(&'static str),
    /// Hold a response until the panel has changed the team settings.
    Paused(Arc<tokio::sync::Notify>, Box<Step>),
    /// Waits to be stopped.
    Hang,
}

fn team_tool(name: &'static str, arguments: Value) -> Step {
    let name: &'static str = Box::leak(format!("{TOOL}{name}").into_boxed_str());
    Step::Tool(name, arguments)
}

fn spawn(name: &str, provider: &str) -> Step {
    team_tool(
        "spawn",
        json!({ "name": name, "title": format!("{name} の仕事"), "task": "数を数えてください",
            "provider": provider }),
    )
}

/// One request the scripted model got.
#[derive(Clone)]
struct Request {
    agent: String,
    /// The provider of the model the request went to.
    provider: String,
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

    /// The text of its last message.
    fn last(&self) -> String {
        self.texts().pop().unwrap_or_default()
    }

    fn has(&self, part: &str) -> bool {
        self.texts().iter().any(|text| text.contains(part))
    }
}

#[derive(Default)]
struct Script {
    /// Steps by agent: `lead`, or a child's name.
    lanes: Mutex<HashMap<String, VecDeque<Step>>>,
    requests: Mutex<Vec<Request>>,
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

    /// The leader's first request with `part` in its last message.
    async fn lead_heard(&self, part: &str) -> Request {
        eventually(&format!("the leader hearing {part}"), || {
            self.requests(LEAD)
                .into_iter()
                .find(|request| request.last().contains(part))
        })
        .await
    }
}

/// A leader's instructions say so; a child is named by its first message.
fn agent_of(system: &str, messages: &[Message]) -> String {
    if system.contains("# Agent Planet team: you are the leader") {
        return LEAD.into();
    }
    let first = Request {
        agent: String::new(),
        provider: String::new(),
        system: String::new(),
        tools: Vec::new(),
        messages: messages.to_vec(),
    };
    first
        .texts()
        .iter()
        .find_map(|text| text.split_once("You are the child agent \""))
        .and_then(|(_, after)| after.split_once('"'))
        .map_or_else(|| "?".into(), |(name, _)| name.to_string())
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
        Step::Error(error) => {
            let mut message = reply(Vec::new(), StopReason::Error);
            message.error = Some(error.to_string());
            vec![StreamEvent::Start, StreamEvent::Error { message }]
        }
        Step::Hang | Step::Approve(..) | Step::Paused(..) => unreachable!(),
    }
}

#[async_trait]
impl Provider for Script {
    fn id(&self) -> &str {
        "local-llm"
    }

    async fn stream(
        &self,
        model: &ModelRef,
        context: &Context,
        _options: &StreamOptions,
        cancel: CancellationToken,
    ) -> anyhow::Result<BoxStream<'static, StreamEvent>> {
        let agent = agent_of(&context.system_prompt, &context.messages);
        let mut step = self
            .lanes
            .lock()
            .unwrap()
            .get_mut(&agent)
            .and_then(VecDeque::pop_front)
            .unwrap_or(Step::Text("（台本の終わり）"));
        let request = Request {
            agent,
            provider: model.provider.clone(),
            system: context.system_prompt.clone(),
            tools: context.tools.iter().map(|tool| tool.name.clone()).collect(),
            messages: context.messages.clone(),
        };
        if let Step::Approve(child, allow) = step {
            let notice = request.last();
            let id = notice
                .lines()
                .find_map(|line| line.strip_prefix("approval_id: "))
                .expect("approval_id in the leader's message");
            step = team_tool(
                "approve",
                json!({ "child": child, "approval_id": id, "allow": allow }),
            );
        }
        let call = {
            let mut requests = self.requests.lock().unwrap();
            requests.push(request);
            format!("call-{}", requests.len())
        };
        if let Step::Paused(resume, next) = step {
            resume.notified().await;
            step = *next;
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

const PAIR_VALUE: &str = "custom:pair";

/// A custom model whose orchestrator and worker are both the scripted model.
fn pair() -> ad_config::settings::CustomModel {
    ad_config::settings::CustomModel {
        id: "pair".into(),
        name: "ペア".into(),
        orchestrator: MODEL.into(),
        orchestrator_effort: String::new(),
        worker: MODEL.into(),
        worker_effort: String::new(),
        max_calls: 2,
        max_revisions: 3,
        check_command: String::new(),
    }
}

impl Setup for ScriptSetup {
    fn custom_model(&self, value: &str) -> Option<ad_config::settings::CustomModel> {
        (value == PAIR_VALUE).then(pair)
    }

    fn catalog(&self) -> Value {
        json!({ "providers": { "local-llm": "ローカル LLM", "anthropic": "Anthropic" },
            "effortsByModel": {}, "fallbackEfforts": [], "models": [
                { "value": MODEL, "provider": "local-llm", "id": "scripted", "name": "台本モデル",
                    "description": null },
                { "value": CLAUDE_API, "provider": "anthropic", "id": "scripted-claude",
                    "name": "台本モデル（Claude）", "description": null },
            ] })
    }

    fn select(&self, model: &str, effort: &str) -> anyhow::Result<Selection> {
        // A custom model's own turns run on its orchestrator.
        let model = if model == PAIR_VALUE { MODEL } else { model };
        let (provider, id) = match model {
            MODEL => ("local-llm", "scripted"),
            CLAUDE_API => ("anthropic", "scripted-claude"),
            _ => anyhow::bail!("このモデルは利用できません: {model}"),
        };
        Ok(Selection {
            provider: self.0.clone(),
            model: ModelRef {
                provider: provider.into(),
                id: id.into(),
                reasoning: Some(effort.to_string()),
                context_window: 100_000,
                max_output: 0,
                supports_images: false,
            },
            price: None,
        })
    }
}

fn test_timing() -> Timing {
    Timing {
        gather: Duration::from_millis(200),
        resume_delay: Duration::from_millis(100),
        approval_wait: Duration::from_secs(60),
        typing_quiet: Duration::from_millis(100),
        // The fake's hooks start a process each.
        delivery_check: Duration::from_secs(5),
        delivery_give_up: Duration::from_secs(10),
        leader_settle: Duration::from_secs(1),
        settle_quiet: Duration::from_millis(100),
        retry: Duration::from_millis(100),
    }
}

/// What a test needs besides the scripted model.
#[derive(Default)]
struct Extras {
    claude: Option<PathBuf>,
    codex: Option<Fake>,
}

async fn start_with(folder: &Folder, script: &Arc<Script>, extras: &Extras) -> (Running, Window) {
    let backend = match &extras.codex {
        Some(fake) => fake.backend(),
        None => common::offline(),
    };
    let setup: Arc<dyn Setup> = Arc::new(ScriptSetup(script.clone()));
    let desktop = Arc::new(common::FakeDesktop::default());
    let mut config = common::config(folder, "s", TOKEN, backend, Some(setup), desktop);
    if let Some(program) = &extras.claude {
        let log = folder.0.join("starts.jsonl").to_string_lossy().into_owned();
        config.claude = claude_options(folder, Some(program.clone()), &[("FAKE_CLAUDE_LOG", &log)]);
    }
    let running = common::start_config(config).await;
    // The old app's pauses are too long for a test.
    running.app.teams.set_timing(test_timing());
    let window = Window::open(&running).await;
    (running, window)
}

async fn start(folder: &Folder, script: &Arc<Script>) -> (Running, Window) {
    start_with(folder, script, &Extras::default()).await
}

fn workspace(folder: &Folder) -> PathBuf {
    let path = folder.0.join("work");
    std::fs::create_dir_all(&path).unwrap();
    path
}

/// The scripted `local` child, and the others a test adds.
fn models(others: &[(&str, &str, Option<&str>)]) -> Value {
    [("local", "scripted", Some("medium"))]
        .iter()
        .chain(others)
        .map(|(provider, model, effort)| {
            json!({ "provider": provider, "model": model, "effort": effort })
        })
        .collect()
}

/// A team whose leader and `local` children are the scripted model.
fn choices(patch: Value) -> Value {
    let mut choices = json!({
        "leaderProvider": "local",
        "rpiLeader": { "provider": "local", "model": "scripted", "effort": "medium" },
        "models": models(&[]),
        // The team's own tasks follow it; PTC has a test of its own.
        "toolMode": "native",
    });
    if let Value::Object(patch) = patch {
        choices.as_object_mut().unwrap().extend(patch);
    }
    choices
}

struct Team {
    id: String,
    leader: String,
}

async fn create_team(window: &mut Window, params: Value) -> Team {
    let asked = params["choices"]["toolMode"].clone();
    let created = window.ok("team.create", params).await;
    let team = &created["team"];
    assert_eq!(team["config"]["toolMode"], asked, "{team}");
    let leader = team["leaderId"].as_str().unwrap().to_string();
    for key in ["thread", "codex", "terminal"] {
        if created[key].is_object() {
            assert_eq!(created[key]["id"], leader.as_str());
        }
    }
    Team {
        id: team["id"].as_str().unwrap().to_string(),
        leader,
    }
}

async fn tell_leader(window: &mut Window, team: &Team, text: &str) {
    let params = json!({ "threadId": team.leader, "messageId": uuid::Uuid::new_v4().to_string(),
        "text": text, "images": [] });
    window.ok("thread.send", params).await;
}

async fn eventually<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(value) = found() {
            return value;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn summary(running: &Running, team: &Team) -> Value {
    running.app.teams.summary(&team.id).unwrap()
}

fn child_of(summary: &Value, name: &str) -> Value {
    summary["children"]
        .as_array()
        .unwrap()
        .iter()
        .find(|child| child["name"] == name)
        .cloned()
        .unwrap_or(Value::Null)
}

/// Until the team has nothing more on its way and its leader waits.
async fn settled(running: &Running, team: &Team) -> Value {
    eventually("the team settling", || {
        let now = summary(running, team);
        let quiet = now["delivery"] == "idle"
            && !running.app.tasks.running(&team.leader)
            && now["children"]
                .as_array()
                .unwrap()
                .iter()
                .all(|child| child["state"] != "running" && child["state"] != "resuming");
        quiet.then_some(now)
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_leader_sees_the_current_limit_after_each_tool() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let resume = Arc::new(tokio::sync::Notify::new());
    let status = Step::Paused(resume.clone(), Box::new(team_tool("status", json!({}))));
    script.push(LEAD, [status.clone(), status, Step::Text("確認しました")]);
    let (running, mut window) = start(&folder, &script).await;
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({ "maxChildren": 2 })) }),
    )
    .await;
    tell_leader(&mut window, &team, "枠を確認して").await;
    let first = script.lead_heard("枠を確認して").await;
    assert!(first.system.contains("At most 2 children"));
    for (old, limit) in [(2, 4), (4, 1)] {
        let mut patch = json!({ "maxChildren": limit });
        if limit == 1 {
            patch["models"] = models(&[]);
            patch["models"][0]["tag"] = json!("調査役");
        }
        window
            .ok("team.update", json!({ "teamId": team.id, "patch": patch }))
            .await;
        resume.notify_one();
        let next = script
            .lead_heard(&format!("開いている子: 0 / {limit} 人"))
            .await;
        assert!(next.system.contains(&format!("At most {limit} children")));
        assert!(!next.system.contains(&format!("At most {old} children")));
        assert_eq!(next.system.contains("調査役"), limit == 1);
    }
    settled(&running, &team).await;
    assert_eq!(script.requests(LEAD).len(), 3);
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_leader_does_not_retry_silence_or_wake_for_settings() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push(LEAD, [spawn("alpha", "local"), Step::Text("")]);
    script.push("alpha", [Step::Hang]);
    let (running, mut window) = start(&folder, &script).await;
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({ "maxChildren": 2 })) }),
    )
    .await;
    tell_leader(&mut window, &team, "数えて").await;
    eventually("the leader waiting for alpha", || {
        (!script.requests("alpha").is_empty() && !running.app.tasks.running(&team.leader))
            .then_some(())
    })
    .await;
    assert_eq!(script.requests(LEAD).len(), 2, "no retry after delegation");
    let updated = window
        .ok(
            "team.update",
            json!({ "teamId": team.id, "patch": { "maxChildren": 1 } }),
        )
        .await;
    assert_eq!(updated["team"]["delivery"], "idle");

    // A direct question still needs an answer, even with a child working.
    script.push(LEAD, [Step::Text(""), Step::Text("作業中です")]);
    tell_leader(&mut window, &team, "進捗は？").await;
    let question = script.lead_heard("進捗は？").await;
    assert!(question.system.contains("At most 1 children"));
    eventually("the leader answering", || {
        (!running.app.tasks.running(&team.leader)).then_some(())
    })
    .await;
    assert_eq!(script.requests(LEAD).len(), 4);
    window
        .ok("team.stopAll", json!({ "teamId": team.id }))
        .await;
    script.lead_heard("ユーザーが全停止で止めました").await;
    settled(&running, &team).await;
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leader_hears_its_childs_report_and_answers_its_approval() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let file = work.join("out.txt");
    script.push(
        LEAD,
        [
            spawn("alpha", "local"),
            Step::Text("alpha を待ちます"),
            Step::Text("alpha の報告を受けました"),
            team_tool(
                "send",
                json!({ "child": "alpha", "message": "ファイルを書いてください" }),
            ),
            Step::Text("また待ちます"),
            Step::Approve("alpha", true),
            Step::Text("許可しました"),
            team_tool("close", json!({ "child": "alpha" })),
            Step::Text("完了です"),
        ],
    );
    script.push(
        "alpha",
        [
            Step::Text("3 個でした"),
            Step::Tool(
                "write",
                json!({ "file_path": file.to_string_lossy(), "content": "x",
                    "sandbox_permissions": "workspace-write", "justification": "ファイルを作るため" }),
            ),
            Step::Text("書きました"),
        ],
    );
    let (running, mut window) = start(&folder, &script).await;
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({})) }),
    )
    .await;
    assert_eq!(
        window
            .ok("thread.get", json!({ "threadId": team.leader }))
            .await["thread"]["team"],
        json!({ "id": team.id, "role": "leader" })
    );
    tell_leader(&mut window, &team, "数えて").await;

    let heard = script.lead_heard("3 個でした").await;
    assert!(
        heard.last().starts_with("[Agent Desk チーム]"),
        "{}",
        heard.last()
    );
    assert!(heard.last().contains("子「alpha」"));
    assert!(heard.last().contains("業務: alpha の仕事"));
    let first = &script.requests(LEAD)[0];
    assert!(
        first.tools.contains(&format!("{TOOL}spawn")),
        "{:?}",
        first.tools
    );
    let child = &script.requests("alpha")[0];
    assert!(
        child
            .system
            .contains("# Agent Planet team: you are a child agent")
    );
    assert!(child.has("# Task: alpha の仕事"));
    assert!(
        !child
            .tools
            .iter()
            .any(|tool| tool.starts_with(TOOL) || tool.starts_with("subagent")),
        "{:?}",
        child.tools
    );
    let now = settled(&running, &team).await;
    let alpha = child_of(&now, "alpha");
    assert_eq!(alpha["state"], "idle", "{now}");
    assert_eq!(alpha["reports"], 1);
    let task = alpha["taskId"].as_str().unwrap().to_string();
    let thread = window.ok("thread.get", json!({ "threadId": task })).await;
    assert_eq!(thread["thread"]["permissionMode"], "danger-full-access");
    assert_eq!(thread["thread"]["title"], "alpha: alpha の仕事");

    // With less access the child has to ask, and its leader answers.
    window
        .ok(
            "thread.update",
            json!({ "threadId": task, "permissionMode": "read-only" }),
        )
        .await;
    window.events.clear();
    tell_leader(&mut window, &team, "ファイルも作って").await;
    let asked = script.lead_heard("承認待ちで止まっています").await;
    assert!(asked.last().contains("操作: write: "), "{}", asked.last());
    script.lead_heard("書きました").await;
    let now = settled(&running, &team).await;
    assert!(file.exists(), "the approved write ran");
    assert_eq!(now["approvals"], json!([]));
    assert_eq!(now["queue"], json!([]));
    eventually("alpha being closed", || {
        (child_of(&summary(&running, &team), "alpha")["closed"] == true).then_some(())
    })
    .await;
    settled(&running, &team).await;
    assert!(
        !window
            .events
            .iter()
            .any(|frame| frame["kind"] == "approval-needed"),
        "a child's approval is the leader's, not the user's"
    );
    let reopened = Window::open(&running).await;
    assert_eq!(reopened.hello["teams"][0]["id"], team.id.as_str());
    running.stop().await.unwrap();
}

/// A child may run as a custom model: its orchestrator gets the worker tool instead of doing
/// the work itself, and the worker runs on the brief.
/// A command with blank lines and many lines reaches the leader and the team's panel whole,
/// not cut to one line: the part past them is what may matter.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_approval_shows_the_whole_command() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push(
        LEAD,
        [
            spawn("alpha", "local"),
            Step::Text("alpha を待ちます"),
            Step::Text("受けました"),
            team_tool("send", json!({ "child": "alpha", "message": "実行して" })),
            Step::Text("また待ちます"),
            Step::Hang,
        ],
    );
    script.push("alpha", [Step::Text("はい")]);
    let (running, mut window) = start(&folder, &script).await;
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({})) }),
    )
    .await;
    tell_leader(&mut window, &team, "数えて").await;
    script.lead_heard("はい").await;
    let now = settled(&running, &team).await;
    let task = child_of(&now, "alpha")["taskId"]
        .as_str()
        .unwrap()
        .to_string();
    let read_only = json!({ "threadId": task, "permissionMode": "read-only" });
    window.ok("thread.update", read_only).await;
    let tools = script.requests("alpha")[0].tools.clone();
    let shell = ["pwsh", "bash"]
        .into_iter()
        .find(|name| tools.iter().any(|tool| tool == name))
        .unwrap();
    let command = format!("echo one\n\necho after-blank\n{}", "x".repeat(9_000));
    let call = json!({ "command": command, "sandbox_permissions": "workspace-write",
        "justification": "要る" });
    script.push("alpha", [Step::Tool(shell, call), Step::Text("やめました")]);
    tell_leader(&mut window, &team, "実行させて").await;

    let asked = script.lead_heard("承認待ちで止まっています").await;
    let text = asked.last();
    assert!(text.contains("echo one\n\necho after-blank\n"), "{text}");
    let left = format!("{shell}: {command}").chars().count() - 8_000;
    let note = format!("（残り {left} 文字は省略。全文はチームの画面で確認できます）");
    assert!(text.contains(&note), "{text}");
    let now = summary(&running, &team);
    let approval = &now["approvals"][0];
    assert_eq!(approval["call"], format!("{shell}: {command}"), "{now}");
    assert!(!approval["tool"].as_str().unwrap().contains('\n'), "{now}");
    let deny = json!({ "teamId": team.id, "approvalId": approval["id"], "allow": false });
    window.ok("team.approve", deny).await;
    window
        .ok("thread.cancel", json!({ "threadId": team.leader }))
        .await;
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_of_a_custom_model_hands_its_work_to_the_worker() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push(
        LEAD,
        [
            team_tool(
                "spawn",
                json!({ "name": "g1", "title": "g1 の仕事", "task": "数を数えてください",
                    "provider": "custom", "model": "gpair" }),
            ),
            spawn("p1", "custom"),
            Step::Text("待ちます"),
        ],
    );
    script.push(
        "p1",
        [
            Step::Tool(
                "worker",
                json!({ "goal": "Count to three.", "steps": ["Count"] }),
            ),
            Step::Text("ペアの報告です"),
        ],
    );
    let (running, mut window) = start(&folder, &script).await;
    // An Antigravity orchestrator cannot be given its worker in a child's headless run.
    let agy = json!({ "id": "gpair", "name": "AG ペア", "orchestrator": "agy:gemini-test-high",
        "worker": MODEL });
    window
        .ok(
            "settings.update",
            json!({ "patch": { "customModelsBase": [], "customModels": [pair(), agy] } }),
        )
        .await;
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({
            "models": [{ "provider": "custom", "model": "pair", "effort": "medium" },
                { "provider": "custom", "model": "gpair", "effort": null }],
        })) }),
    )
    .await;
    tell_leader(&mut window, &team, "数えて").await;
    script.lead_heard("ペアの報告です").await;
    let refused = script.requests(LEAD)[1].last();
    assert!(refused.contains("チームの子にできません"), "{refused}");
    let lead = &script.requests(LEAD)[0];
    assert!(
        lead.system
            .contains(r#"provider "custom", model "pair": ペア"#),
        "{}",
        lead.system
    );

    let child = &script.requests("p1")[0];
    assert!(
        child.tools.iter().any(|tool| tool == "worker"),
        "{:?}",
        child.tools
    );
    assert!(
        child.system.contains("orchestrator of a custom model")
            && child
                .system
                .contains("You are a custom model's orchestrator")
            && !child.system.contains("do the whole task yourself"),
        "{}",
        child.system
    );
    // The worker starts from the brief alone.
    let worker = eventually("the worker's request", || {
        script.requests("?").into_iter().find(|request| {
            request.has(
                "# Goal
Count to three.",
            )
        })
    })
    .await;
    assert!(
        worker.system.contains("You are the worker"),
        "{}",
        worker.system
    );
    assert!(!worker.tools.iter().any(|tool| tool == "worker"));
    let results = script.requests("p1")[1].last();
    assert!(results.contains("Worker call 1 of 2"), "{results}");

    let now = settled(&running, &team).await;
    let p1 = child_of(&now, "p1");
    assert_eq!(
        (&p1["provider"], &p1["modelName"], &p1["kind"]),
        (&json!("custom"), &json!("ペア"), &json!("thread")),
        "{now}"
    );
    running.stop().await.unwrap();
}

/// A custom model led by Claude Code runs as a Claude child: on the orchestrator's model, told
/// how to brief its worker, with the worker's server beside its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_child_of_a_custom_model_gets_its_worker() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push(LEAD, [spawn("c1", "custom"), Step::Text("待ちます")]);
    let extras = Extras {
        claude: Some(fake_claude()),
        ..Extras::default()
    };
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    window
        .ok(
            "settings.update",
            json!({ "patch": { "customModelsBase": [], "customModels": [{
                "id": "cpair", "name": "Claude ペア", "orchestrator": "claude:sonnet",
                "worker": MODEL, "maxCalls": 3 }] } }),
        )
        .await;
    let shown = window
        .ok("team.claudeAuth", json!({ "workspace": work }))
        .await;
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({
            "models": [{ "provider": "custom", "model": "cpair", "effort": null }],
        })), "authConfirmation": { "challenge": shown["challenge"] } }),
    )
    .await;
    tell_leader(&mut window, &team, "任せて").await;
    script.lead_heard("echo: # Task from the team leader").await;
    let now = settled(&running, &team).await;
    let child = child_of(&now, "c1");
    assert_eq!(
        (&child["kind"], &child["modelName"]),
        (&json!("agent"), &json!("Claude ペア")),
        "{now}"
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
        let at = args.iter().position(|arg| arg == flag).unwrap();
        args[at + 1].clone()
    };
    assert_eq!(after("--model"), "sonnet");
    let servers: Value =
        serde_json::from_str(&std::fs::read_to_string(after("--mcp-config")).unwrap()).unwrap();
    assert!(
        servers["mcpServers"]["agent-desk-worker"].is_object(),
        "{servers}"
    );
    let prompt = std::fs::read_to_string(after("--append-system-prompt-file")).unwrap();
    for wanted in [
        "You are a custom model's orchestrator",
        "mcp__agent-desk-worker__worker",
        "at most 3 times",
    ] {
        assert!(prompt.contains(wanted), "{wanted}: {prompt}");
    }
    assert!(!prompt.contains("do the whole task yourself"), "{prompt}");
    running.stop().await.unwrap();
}

/// As in the old app, the team's `toolMode` is that of its own tasks: the leader that is a task
/// and its task children get `js`; it changes from the team only, and not while they work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_team_set_to_ptc_runs_its_tasks_with_js() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push(
        LEAD,
        [
            spawn("alpha", "local"),
            Step::Text("alpha を待ちます"),
            // The report's turn stays open until stopped.
            Step::Hang,
        ],
    );
    script.push("alpha", [Step::Text("3 個でした")]);
    let (running, mut window) = start(&folder, &script).await;
    if window.hello["app"]["ptc"]["available"] != true {
        eprintln!("skipped: {}", window.hello["app"]["ptc"]["reason"]);
        running.stop().await.unwrap();
        return;
    }
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({ "toolMode": "ptc" })) }),
    )
    .await;
    let leader = window
        .ok("thread.get", json!({ "threadId": team.leader }))
        .await;
    assert_eq!(leader["thread"]["toolMode"], "ptc");
    tell_leader(&mut window, &team, "数えて").await;
    script.lead_heard("3 個でした").await;
    let first = &script.requests(LEAD)[0];
    assert!(first.tools.contains(&"js".to_string()), "{:?}", first.tools);
    assert!(
        first.tools.contains(&format!("{TOOL}spawn")),
        "{:?}",
        first.tools
    );
    assert!(
        !first.tools.contains(&"read".to_string()),
        "{:?}",
        first.tools
    );
    let child = &script.requests("alpha")[0];
    assert!(child.tools.contains(&"js".to_string()), "{:?}", child.tools);
    let task = child_of(&summary(&running, &team), "alpha")["taskId"]
        .as_str()
        .unwrap()
        .to_string();
    let thread = window.ok("thread.get", json!({ "threadId": task })).await;
    assert_eq!(thread["thread"]["toolMode"], "ptc");
    let refused = window
        .request(
            "thread.update",
            json!({ "threadId": task, "toolMode": "native" }),
        )
        .await
        .unwrap_err();
    assert!(refused.contains("チームの設定"), "{refused}");

    // The leader is still in its turn: the change waits.
    eventually("the leader working", || {
        (summary(&running, &team)["toolModeBusy"] == true).then_some(())
    })
    .await;
    let busy = window
        .request(
            "team.update",
            json!({ "teamId": team.id, "patch": { "toolMode": "native" } }),
        )
        .await
        .unwrap_err();
    assert!(busy.contains("実行中"), "{busy}");
    window
        .ok("thread.cancel", json!({ "threadId": team.leader }))
        .await;
    eventually("the team being quiet", || {
        (summary(&running, &team)["toolModeBusy"] == false).then_some(())
    })
    .await;
    let updated = window
        .ok(
            "team.update",
            json!({ "teamId": team.id, "patch": { "toolMode": "native" } }),
        )
        .await;
    assert_eq!(updated["team"]["config"]["toolMode"], "native");
    for id in [&team.leader, &task] {
        let thread = window.ok("thread.get", json!({ "threadId": id })).await;
        assert_eq!(thread["thread"]["toolMode"], "native", "{thread}");
    }
    running.stop().await.unwrap();
}

/// Claude through the app's own agent (`claudeApi`) is a task like the others: a team set to
/// PTC gives its leader and children `js` on the Anthropic provider, not the built-in tools. A
/// lean child loses the built-in MCP servers only: it used to run native without a word.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_api_team_set_to_ptc_runs_its_tasks_with_js() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push(
        LEAD,
        [spawn("alpha", "claudeApi"), Step::Text("alpha を待ちます")],
    );
    script.push("alpha", [Step::Text("3 個でした")]);
    let (running, mut window) = start(&folder, &script).await;
    if window.hello["app"]["ptc"]["available"] != true {
        eprintln!("skipped: {}", window.hello["app"]["ptc"]["reason"]);
        running.stop().await.unwrap();
        return;
    }
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({
            "toolMode": "ptc",
            "leanChildren": true,
            "leaderProvider": "claudeApi",
            "rpiLeader": { "provider": "claudeApi", "model": "scripted-claude", "effort": "medium" },
            "models": [{ "provider": "claudeApi", "model": "scripted-claude", "effort": "medium" }],
        })) }),
    )
    .await;
    tell_leader(&mut window, &team, "数えて").await;
    script.lead_heard("3 個でした").await;
    for (agent, request) in [
        (LEAD, &script.requests(LEAD)[0]),
        ("alpha", &script.requests("alpha")[0]),
    ] {
        assert_eq!(request.provider, "anthropic", "{agent}");
        assert!(
            request.tools.contains(&"js".to_string()),
            "{agent}: {:?}",
            request.tools
        );
        assert!(
            !request.tools.contains(&"read".to_string()),
            "{agent}: {:?}",
            request.tools
        );
    }
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_resumes_once_and_the_user_can_stop_and_remove() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push(
        LEAD,
        [
            spawn("alpha", "local"),
            Step::Text("alpha を待ちます"),
            Step::Text("alpha を受けました"),
            spawn("beta", "local"),
            Step::Text("beta を待ちます"),
            Step::Text("beta は失敗しました"),
            spawn("gamma", "local"),
            Step::Text("gamma を待ちます"),
        ],
    );
    // Errors the agent itself does not try again, but a team's one resume does.
    script.push(
        "alpha",
        [Step::Error("bad gateway"), Step::Text("再開してできました")],
    );
    script.push(
        "beta",
        [Step::Error("bad gateway"), Step::Error("bad gateway")],
    );
    script.push("gamma", [Step::Hang]);
    let (running, mut window) = start(&folder, &script).await;
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({})) }),
    )
    .await;

    tell_leader(&mut window, &team, "一つ目").await;
    let heard = script.lead_heard("再開してできました").await;
    assert!(
        !heard.last().contains("エラーで止まりました"),
        "{}",
        heard.last()
    );
    let resumed = script.requests("alpha");
    assert!(
        resumed[1].last().contains("自動で再開しました"),
        "{}",
        resumed[1].last()
    );
    settled(&running, &team).await;

    tell_leader(&mut window, &team, "二つ目").await;
    let failed = script.lead_heard("エラーで止まりました").await;
    assert!(
        failed.last().contains("自動で 1 回再開しましたが"),
        "{}",
        failed.last()
    );
    assert_eq!(script.requests("beta").len(), 2, "only one resume");
    let now = settled(&running, &team).await;
    assert_eq!(child_of(&now, "beta")["state"], "error", "{now}");

    tell_leader(&mut window, &team, "三つ目").await;
    eventually("gamma working", || {
        (!script.requests("gamma").is_empty()).then_some(())
    })
    .await;
    eventually("the leader's turn ending", || {
        (!running.app.tasks.running(&team.leader)).then_some(())
    })
    .await;
    let stopped = window
        .ok("team.stopAll", json!({ "teamId": team.id }))
        .await;
    assert_eq!(stopped["stopped"], 1);
    script.lead_heard("ユーザーが全停止で止めました").await;
    let now = settled(&running, &team).await;
    let gamma = child_of(&now, "gamma");
    assert_eq!(gamma["closed"], false);

    let removed = window
        .ok(
            "team.removeChild",
            json!({ "teamId": team.id, "childId": gamma["id"] }),
        )
        .await;
    assert_eq!(removed, json!({ "removed": true }));
    script
        .lead_heard("ユーザーが子「gamma」を削除しました")
        .await;
    let task = gamma["taskId"].as_str().unwrap();
    assert!(!running.app.tasks.exists(task));
    let now = settled(&running, &team).await;
    assert_eq!(now["children"].as_array().unwrap().len(), 2);

    // The leader goes with its whole team.
    let children: Vec<String> = now["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|child| child["taskId"].as_str().unwrap().to_string())
        .collect();
    window.events.clear();
    window
        .ok("thread.remove", json!({ "threadId": team.leader }))
        .await;
    window
        .wait_for("the team going", |frame| {
            frame["event"] == "teamRemoved" && frame["teamId"] == team.id.as_str()
        })
        .await;
    for task in children {
        assert!(!running.app.tasks.exists(&task), "{task}");
    }
    assert!(running.app.teams.list().is_empty());
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_reports_the_work_it_cut_off() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push(LEAD, [spawn("alpha", "local"), Step::Text("待ちます")]);
    script.push("alpha", [Step::Hang]);
    let (running, mut window) = start(&folder, &script).await;
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({})) }),
    )
    .await;
    tell_leader(&mut window, &team, "始めて").await;
    eventually("alpha working", || {
        (!script.requests("alpha").is_empty()).then_some(())
    })
    .await;
    eventually("the leader's turn ending", || {
        (!running.app.tasks.running(&team.leader)).then_some(())
    })
    .await;
    drop(window);
    running.stop().await.unwrap();

    let script = Script::new();
    script.push(LEAD, [Step::Text("再起動の報告を受けました")]);
    let (running, _window) = start(&folder, &script).await;
    let heard = script.lead_heard("Agent Planet が再起動したため").await;
    assert!(heard.last().contains("子「alpha」"), "{}", heard.last());
    let now = settled(&running, &team).await;
    assert_eq!(child_of(&now, "alpha")["awaiting"], false);
    running.stop().await.unwrap();
}

// ------------------------------------------------------------- Claude Code children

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

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_children_report_and_take_the_users_messages() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push(LEAD, [spawn("c1", "claude"), Step::Text("待ちます")]);
    let extras = Extras {
        claude: Some(fake_claude()),
        ..Extras::default()
    };
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    let claude = json!({ "models": models(&[("claude", "haiku", None)]) });
    let shown = window
        .ok("team.claudeAuth", json!({ "workspace": work }))
        .await;
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(claude),
            "authConfirmation": { "challenge": shown["challenge"] } }),
    )
    .await;
    tell_leader(&mut window, &team, "Claude に任せて").await;
    let heard = script.lead_heard("echo: # Task from the team leader").await;
    assert!(heard.last().contains("子「c1」"), "{}", heard.last());
    let now = settled(&running, &team).await;
    let child = child_of(&now, "c1");
    assert_eq!(child["kind"], "agent", "{now}");
    assert_eq!(child["state"], "idle");
    let child_id = child["id"].as_str().unwrap().to_string();
    let task = child["taskId"].as_str().unwrap().to_string();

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
        let at = args.iter().position(|arg| arg == flag).unwrap();
        args[at + 1].clone()
    };
    assert_eq!(after("--permission-mode"), "bypassPermissions");
    assert_eq!(after("--model"), "haiku");
    assert!(after("--disallowedTools").contains("Task,Agent"));
    let prompt = std::fs::read_to_string(after("--append-system-prompt-file")).unwrap();
    assert!(
        prompt.contains("you are the child agent \"c1\""),
        "{prompt}"
    );

    // A legacy denial can still give a Claude child instructions. A denial addressed
    // to a specific approval must not turn into an unrelated message to that child.
    let wrong = json!({ "child": "c1", "allow": false, "message": "別の操作の理由",
        "approval_id": uuid::Uuid::new_v4().to_string() });
    let legacy = json!({ "child": "c1", "allow": false, "message": "変更は不要です" });
    script.push(
        LEAD,
        [team_tool("approve", wrong), team_tool("approve", legacy)],
    );
    tell_leader(&mut window, &team, "理由を伝えて").await;
    script.lead_heard("理由: 変更は不要です").await;
    let now = settled(&running, &team).await;
    assert_eq!(child_of(&now, "c1")["reports"], 2, "{now}");

    // The user writes to the child: a second message waits while it works, and the user
    // can give it to the running turn.
    let message = |text: &str| json!({ "teamId": team.id, "childId": child_id, "text": text });
    window.ok("team.message", message("steer を待って")).await;
    let queued = window.ok("team.message", message("追加の依頼")).await;
    let followups = child_of(&queued["team"], "c1")["followups"].clone();
    assert_eq!(followups[0]["text"], "追加の依頼", "{queued}");
    let mut steered = false;
    for _ in 0..200 {
        let reply = window
            .ok(
                "team.steerFollowup",
                json!({ "teamId": team.id, "childId": child_id, "followupId": followups[0]["id"] }),
            )
            .await;
        if reply["steered"] == true {
            steered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(steered);
    // A turn the user asked for is reported to the leader while the child is open.
    let heard = script.lead_heard("got: 追加の依頼").await;
    assert!(heard.last().contains("追加の報告"), "{}", heard.last());
    settled(&running, &team).await;
    let turns = window
        .ok("team.childTurns", json!({ "taskId": task }))
        .await;
    assert!(turns["turns"].as_array().unwrap().len() >= 2, "{turns}");

    window.ok("team.message", message("hang して")).await;
    eventually("the child working", || {
        (child_of(&summary(&running, &team), "c1")["state"] == "running").then_some(())
    })
    .await;
    window
        .ok(
            "team.stopChild",
            json!({ "teamId": team.id, "childId": child_id }),
        )
        .await;
    script.lead_heard("作業が途中で止められました").await;
    settled(&running, &team).await;

    // Answered and waiting on the background, the child says what for. The app's end then
    // keeps the answer, which reaches the leader at the next start.
    const LEFT: &str = "終わっていないバックグラウンドの作業は止めました: npm test";
    let waiting = |running: &Running| {
        let child = child_of(&summary(running, &team), "c1");
        (child["backgroundWork"][0]["label"] == "npm test").then_some(())
    };
    window.ok("team.message", message("background 0")).await;
    eventually("the child waiting", || waiting(&running)).await;
    running.stop().await.unwrap();
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    let heard = script.lead_heard(LEFT).await;
    assert!(heard.last().contains("started"), "{}", heard.last());
    settled(&running, &team).await;

    // A message to a waiting child goes at once, and a stop keeps both answers.
    window.ok("team.message", message("background 0")).await;
    eventually("the child waiting", || waiting(&running)).await;
    let sent = window.ok("team.message", message("途中の質問")).await;
    assert_eq!(
        child_of(&sent["team"], "c1")["followups"],
        json!([]),
        "{sent}"
    );
    let mut answered = false;
    for _ in 0..200 {
        let turns = window
            .ok("team.childTurns", json!({ "taskId": task }))
            .await;
        let last = turns["turns"].as_array().unwrap().last().unwrap();
        answered =
            last["background"].is_array() && last["items"].to_string().contains("got: 途中の質問");
        if answered {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(answered);
    window
        .ok(
            "team.stopChild",
            json!({ "teamId": team.id, "childId": child_id }),
        )
        .await;
    let heard = script.lead_heard("got: 途中の質問").await;
    assert!(
        heard.last().contains("started") && heard.last().contains(LEFT),
        "{}",
        heard.last()
    );
    settled(&running, &team).await;

    // 全停止 keeps the answer too, and still tells the leader to leave the child alone.
    window.ok("team.message", message("background 0")).await;
    eventually("the child waiting", || waiting(&running)).await;
    window
        .ok("team.stopAll", json!({ "teamId": team.id }))
        .await;
    let heard = script
        .lead_heard("全停止の時点で返答は終わっていました")
        .await;
    assert!(
        heard.last().contains(LEFT) && heard.last().contains("続きの指示を送らないでください"),
        "{}",
        heard.last()
    );
    settled(&running, &team).await;

    window
        .ok("thread.remove", json!({ "threadId": team.leader }))
        .await;
    eventually("the team going", || {
        running.app.teams.list().is_empty().then_some(())
    })
    .await;
    running.stop().await.unwrap();
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn antigravity_children_take_their_instructions_once_and_resume() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push(LEAD, [spawn("g1", "agy"), Step::Text("待ちます")]);
    // The fake claude plays agy too.
    let extras = Extras {
        claude: Some(fake_claude()),
        ..Extras::default()
    };
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    eventually("agy's models", || {
        (!running.app.agy.models().is_empty()).then_some(())
    })
    .await;
    let agy = json!({ "models": models(&[("agy", "gemini-test-high", None)]) });
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(agy) }),
    )
    .await;
    tell_leader(&mut window, &team, "Antigravity に任せて").await;
    let heard = script
        .lead_heard("echo: # Agent Planet team: you are the child agent \"g1\"")
        .await;
    assert!(
        heard
            .last()
            .contains("子「g1」（Gemini Test (High)・agy・effort default）"),
        "{}",
        heard.last()
    );
    let now = settled(&running, &team).await;
    let child = child_of(&now, "g1");
    assert_eq!(child["kind"], "agent", "{now}");
    let child_id = child["id"].as_str().unwrap().to_string();

    window
        .ok(
            "team.message",
            json!({ "teamId": team.id, "childId": child_id, "text": "追加の依頼" }),
        )
        .await;
    let heard = script.lead_heard("echo: 追加の依頼").await;
    assert!(
        !heard.last().contains("Agent Planet team"),
        "{}",
        heard.last()
    );
    settled(&running, &team).await;

    let starts: Vec<Vec<String>> = std::fs::read_to_string(folder.0.join("starts.jsonl"))
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|start| serde_json::from_value::<Vec<String>>(start["args"].clone()).ok())
        .filter(|args| args.iter().any(|arg| arg == "--input-format"))
        .collect();
    assert_eq!(starts.len(), 2, "{starts:?}");
    for args in &starts {
        let at = args.iter().position(|arg| arg == "--model").unwrap();
        assert_eq!(args[at + 1], "gemini-test-high");
        assert!(
            args.iter()
                .any(|arg| arg == "--dangerously-skip-permissions")
        );
        assert!(!args.iter().any(|arg| arg == "--settings"), "{args:?}");
    }
    assert!(!starts[0].iter().any(|arg| arg == "--conversation"));
    assert!(
        starts[1].iter().any(|arg| arg == "--conversation"),
        "{starts:?}"
    );
    running.stop().await.unwrap();
}

/// The ACP requests the fake agy was sent, by method.
fn acp_requests(folder: &Folder, method: &str) -> Vec<Value> {
    entries(&folder.0.join("starts.jsonl"))
        .into_iter()
        .filter(|entry| entry["acp"] == method)
        .map(|entry| entry["params"].clone())
        .collect()
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_antigravity_leader_runs_its_team_over_acp() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push("alpha", [Step::Text("数えました")]);
    let extras = Extras {
        claude: Some(fake_claude()),
        ..Extras::default()
    };
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    eventually("agy's models", || {
        (!running.app.agy.models().is_empty()).then_some(())
    })
    .await;
    let leader = |model: &str| {
        choices(json!({ "leaderProvider": "agy", "leaderBypass": true,
            "rpiLeader": { "provider": "agy", "model": model } }))
    };
    let refused = window
        .request(
            "team.create",
            json!({ "workspace": work, "choices": leader("gemini-gone") }),
        )
        .await
        .unwrap_err();
    assert!(refused.contains("gemini-gone"), "{refused}");
    let created = window
        .ok(
            "team.create",
            json!({ "workspace": work, "choices": leader("gemini-test-high") }),
        )
        .await;
    let team = Team {
        id: created["team"]["id"].as_str().unwrap().to_string(),
        leader: created["agy"]["id"].as_str().unwrap().to_string(),
    };
    assert_eq!(summary(&running, &team)["leaderKind"], "agy");
    assert_eq!(
        created["agy"]["team"],
        json!({ "id": team.id, "role": "leader" })
    );
    assert_eq!(created["agy"]["mode"], "full-access");
    let saved = running.app.backend.settings.get().agent_teams.clone();
    assert_eq!(saved.leader_provider, "agy");
    let hello = Window::open(&running).await.hello;
    assert!(
        hello["agyTasks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|task| task["id"] == team.leader.as_str())
    );

    window
        .ok(
            "agy.task.send",
            json!({ "taskId": team.leader, "text": "said" }),
        )
        .await;
    let turns = eventually("the leader's turn", || {
        let turns = running.app.agy_tasks.turns(&team.leader).ok()?;
        (turns.first()?["status"] != "running").then_some(turns)
    })
    .await;
    let answer = running
        .app
        .agy_tasks
        .last_answer(&team.leader)
        .unwrap_or_default();
    assert!(answer.contains("you are the leader"), "{turns:?}");
    let opened = &acp_requests(&folder, "session/new")[0];
    let server = &opened["mcpServers"][0];
    assert_eq!(server["name"], "agent-team", "{opened}");
    assert_eq!(
        acp_requests(&folder, "session/set_model")[0]["modelId"],
        "gemini-test-high"
    );
    // A leader without approvals: agy asks nothing, and runs in its own `default` mode.
    assert!(
        entries(&folder.0.join("starts.jsonl"))
            .iter()
            .any(|entry| entry["args"] == json!(["acp", "--dangerously-skip-permissions"]))
    );
    assert_eq!(
        acp_requests(&folder, "session/set_mode")[0]["modeId"],
        "default"
    );
    let headers: serde_json::Map<String, Value> = server["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|header| {
            (
                header["name"].as_str().unwrap().to_string(),
                header["value"].clone(),
            )
        })
        .collect();
    let tools = connect_tools(&server["url"], &Value::Object(headers)).await;
    let spawned = tools
        .call_tool(
            "spawn",
            json!({ "name": "alpha", "title": "数える", "task": "数を数えて" }),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(
        spawned.to_string().contains("子「alpha」を起動しました"),
        "{spawned}"
    );
    eventually("the report reaching the AGY leader", || {
        acp_requests(&folder, "session/prompt")
            .iter()
            .any(|params| {
                let text = params["prompt"].to_string();
                text.contains("[Agent Desk チーム]") && text.contains("数えました")
            })
            .then_some(())
    })
    .await;
    tools.shutdown().await;

    let refused = window
        .request(
            "agy.task.update",
            json!({ "taskId": team.leader, "model": "gemini-test-low" }),
        )
        .await;
    assert_eq!(
        refused.unwrap_err(),
        "チームの実行設定はチーム設定から変更してください"
    );
    eventually("the leader at rest", || {
        (!running.app.agy_tasks.running(&team.leader)).then_some(())
    })
    .await;
    window
        .ok("agy.task.remove", json!({ "taskId": team.leader }))
        .await;
    assert!(running.app.teams.list().is_empty());
    assert!(running.app.agy_tasks.meta(&team.leader).is_none());
    running.stop().await.unwrap();
}

/// A team led by AGY, without approvals.
#[cfg(windows)]
fn agy_led(patch: Value) -> Value {
    let mut leader = json!({ "leaderProvider": "agy", "leaderBypass": true,
        "rpiLeader": { "provider": "agy", "model": "gemini-test-high" } });
    if let Value::Object(patch) = patch {
        leader.as_object_mut().unwrap().extend(patch);
    }
    choices(leader)
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_user_moves_an_antigravity_leader_and_back() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push(LEAD, [Step::Text("引き継ぎました")]);
    let extras = Extras {
        claude: Some(fake_claude()),
        ..Extras::default()
    };
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    eventually("agy's models", || {
        (!running.app.agy.models().is_empty()).then_some(())
    })
    .await;
    let mut team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": agy_led(json!({})) }),
    )
    .await;
    let first = team.leader.clone();
    window
        .ok(
            "agy.task.send",
            json!({ "taskId": first, "text": "まず挨拶して" }),
        )
        .await;
    eventually("the leader at rest", || {
        let turns = running.app.agy_tasks.turns(&first).ok()?;
        (turns.len() == 1 && !running.app.agy_tasks.running(&first)).then_some(())
    })
    .await;

    // Another of AGY's models: the same leader, whose next agy opens on it.
    let change = json!({ "teamId": team.id, "model": "agy:gemini-test-low", "effort": "" });
    window.ok("team.changeLeader", change).await;
    assert_eq!(summary(&running, &team)["leaderId"], first.as_str());
    assert_eq!(
        running.app.agy_tasks.meta(&first).unwrap().model.as_deref(),
        Some("gemini-test-low")
    );

    // This app's own agent: a new leader, given an excerpt of the conversation.
    let change = json!({ "teamId": team.id, "model": MODEL, "effort": "medium" });
    window.ok("team.changeLeader", change).await;
    let now = new_leader(&running, &team, &first, "thread").await;
    team.leader = now["leaderId"].as_str().unwrap().to_string();
    let heard = script
        .lead_heard("ユーザーがリーダーをあなたに切り替えました")
        .await;
    assert!(heard.last().contains("まず挨拶して"), "{}", heard.last());
    assert!(running.app.agy_tasks.meta(&first).unwrap().archived);
    // The old leader does not run the team again.
    let refused = window
        .request(
            "agy.task.send",
            json!({ "taskId": first, "text": "続けて" }),
        )
        .await;
    assert!(refused.unwrap_err().contains("切り替え済み"));
    settled(&running, &team).await;

    // Back to AGY: a new AG task leads, with the team's tools and the excerpt.
    let second = team.leader.clone();
    let change = json!({ "teamId": team.id, "model": "agy:gemini-test-high", "effort": "" });
    window.ok("team.changeLeader", change).await;
    let now = new_leader(&running, &team, &second, "agy").await;
    team.leader = now["leaderId"].as_str().unwrap().to_string();
    let made = running.app.agy_tasks.meta(&team.leader).unwrap();
    assert_eq!(made.title, "リーダー（切り替え後）");
    assert_eq!(made.team, Some(json!({ "id": team.id, "role": "leader" })));
    assert_eq!(made.mode, "full-access");
    eventually("the excerpt reaching the new AGY leader", || {
        acp_requests(&folder, "session/prompt")
            .iter()
            .any(|params| {
                let text = params["prompt"].to_string();
                text.contains("ユーザーがリーダーをあなたに切り替えました")
                    && text.contains("引き継ぎました")
            })
            .then_some(())
    })
    .await;
    let opened = acp_requests(&folder, "session/new");
    assert_eq!(
        opened.last().unwrap()["mcpServers"][0]["name"],
        "agent-team"
    );
    assert!(running.app.tasks.record(&second).unwrap().archived);
    eventually("the leader at rest", || {
        (!running.app.agy_tasks.running(&team.leader)).then_some(())
    })
    .await;

    // Removing the team takes the old leaders with it.
    window
        .ok("agy.task.remove", json!({ "taskId": team.leader }))
        .await;
    eventually("the team going", || {
        running.app.teams.list().is_empty().then_some(())
    })
    .await;
    eventually("the old leaders going", || {
        (running.app.agy_tasks.meta(&first).is_none() && !running.app.tasks.exists(&second))
            .then_some(())
    })
    .await;
    running.stop().await.unwrap();
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_child_does_not_run_on_a_sign_in_nobody_confirmed() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push(LEAD, [spawn("c1", "claude"), Step::Text("待ちます")]);
    let extras = Extras {
        claude: Some(fake_claude()),
        ..Extras::default()
    };
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    let claude = json!({ "models": models(&[("claude", "haiku", None)]) });
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(claude) }),
    )
    .await;
    // What was shown for a team is no consent outside it.
    let shown = window
        .ok(
            "team.claudeAuth",
            json!({ "workspace": work, "teamId": team.id }),
        )
        .await;
    let refused = window
        .request(
            "claude.confirmAuth",
            json!({ "workspace": work, "confirmation": { "challenge": shown["challenge"] } }),
        )
        .await;
    assert_eq!(refused.unwrap_err(), ad_claude::auth::AUTH_REQUIRED);
    tell_leader(&mut window, &team, "任せて").await;
    let heard = script.lead_heard("認証方法の確認が必要です").await;
    assert!(
        heard.last().contains("エラーで止まりました"),
        "{}",
        heard.last()
    );
    settled(&running, &team).await;
    running.stop().await.unwrap();
}

// ------------------------------------------------------------- Codex members

const FAKE_CODEX: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../ad-codex/tests/fake/app-server.mjs"
);

struct Fake {
    log: PathBuf,
    control: PathBuf,
}

impl Fake {
    fn new(folder: &Folder) -> Fake {
        Fake {
            log: folder.0.join("codex.log"),
            control: folder.0.join("codex-control.json"),
        }
    }

    fn backend(&self) -> ad_server::backend::BackendOptions {
        let program = Program {
            path: "node".into(),
            args: [
                FAKE_CODEX.to_string(),
                "--log".into(),
                self.log.to_string_lossy().into_owned(),
                "--control".into(),
                self.control.to_string_lossy().into_owned(),
            ]
            .to_vec(),
        };
        let mut backend = services_at("http://127.0.0.1:9", Opened::default());
        backend.codex = Some(Arc::new(move || Ok(program.clone())));
        backend
    }
}

fn entries(log: &Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The parameters of the app's requests of `method`.
fn sent(log: &Path, method: &str) -> Vec<Value> {
    entries(log)
        .into_iter()
        .filter(|entry| entry["in"]["method"] == method)
        .map(|entry| entry["in"]["params"].clone())
        .collect()
}

/// The texts of the turns Codex was asked to run.
fn turn_texts(log: &Path) -> Vec<String> {
    sent(log, "turn/start")
        .iter()
        .map(|params| {
            params["input"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| item["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_children_report_and_their_leader_answers_what_they_ask() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let fake = Fake::new(&folder);
    let log = fake.log.clone();
    let script = Script::new();
    script.push(LEAD, [spawn("x1", "codex"), Step::Text("待ちます")]);
    let extras = Extras {
        codex: Some(fake),
        ..Extras::default()
    };
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    // The user's instructions for Codex, which this team keeps from its children.
    let items = json!([{ "id": "i1", "title": "口調", "body": "いつも丁寧に。", "enabled": true,
        "targets": { "rpi": true, "claude": false } }]);
    window
        .ok(
            "settings.update",
            json!({ "patch": { "customInstructionItems": items,
                "customInstructionItemsBase": [] } }),
        )
        .await;
    let codex = json!({ "personalizeMode": "leader",
        "models": models(&[("codex", "gpt-6-luna", Some("low"))]) });
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(codex) }),
    )
    .await;
    tell_leader(&mut window, &team, "Codex に任せて").await;
    script.lead_heard("Hello from the fake.").await;
    let now = settled(&running, &team).await;
    let child = child_of(&now, "x1");
    assert_eq!(child["kind"], "codex", "{now}");
    let task = child["taskId"].as_str().unwrap().to_string();
    let got = window.ok("codex.task.get", json!({ "taskId": task })).await;
    assert_eq!(
        got["task"]["team"],
        json!({ "id": team.id, "childId": child["id"] })
    );
    assert_eq!(got["task"]["permissionMode"], "danger-full-access");
    let refused = window
        .request("codex.task.send", json!({ "taskId": task, "text": "直接" }))
        .await;
    assert_eq!(
        refused.unwrap_err(),
        "この担当はチームの画面から操作してください"
    );
    let started = &sent(&log, "thread/start")[0];
    assert_eq!(
        started["config"]["model_reasoning_effort"], "low",
        "{started}"
    );
    let instructions = started["developerInstructions"].as_str().unwrap();
    assert!(
        instructions.contains("child agent \"x1\""),
        "{instructions}"
    );
    assert!(!instructions.contains("いつも丁寧に。"), "{instructions}");
    assert_eq!(
        started["config"]["features.default_mode_request_user_input"],
        false
    );
    let tell = |text: &str| json!({ "teamId": team.id, "childId": child["id"], "text": text });

    // Calls Codex asks about go to the leader.
    script.push(
        LEAD,
        [
            Step::Approve("x1", true),
            Step::Text("許可しました"),
            Step::Approve("x1", false),
            Step::Text("拒否しました"),
        ],
    );
    window.ok("team.message", tell("approve して")).await;
    let asked = script.lead_heard("操作: git push").await;
    assert!(asked.last().contains("承認待ち"), "{}", asked.last());
    script
        .lead_heard("子「x1」の「git push: /w」を許可しました。")
        .await;
    script
        .lead_heard("ファイル変更の承認: outside the workspace")
        .await;
    let done = script.lead_heard("approvals: ").await;
    assert!(
        done.last()
            .contains(r#"approvals: [{"decision":"accept"},{"decision":"decline"}]"#),
        "{}",
        done.last()
    );
    settled(&running, &team).await;

    // The user may answer in the child's view, or in the team's panel.
    window.ok("team.message", tell("approve して")).await;
    let waiting = |what: &str| {
        let what = what.to_string();
        let (running, team) = (&running, &team);
        eventually("the approval waiting", move || {
            let now = summary(running, team);
            let tool = now["approvals"][0]["tool"].as_str()?;
            tool.contains(&what).then_some(now)
        })
    };
    let now = waiting("git push").await;
    // Codex's request whole, as the panel shows it.
    let call = now["approvals"][0]["call"].as_str().unwrap();
    assert!(call.starts_with("git push"), "{now}");
    let got = window.ok("codex.task.get", json!({ "taskId": task })).await;
    let request = got["permissions"][0]["requestId"].clone();
    let answer = json!({ "taskId": task, "requestId": request, "decision": "accept" });
    window.ok("codex.task.respond", answer).await;
    let now = waiting("outside the workspace").await;
    assert_eq!(now["approvals"].as_array().unwrap().len(), 1, "{now}");
    let deny = json!({ "teamId": team.id, "approvalId": now["approvals"][0]["id"],
        "allow": false });
    window.ok("team.approve", deny).await;
    // The leader hears both rounds end the same way.
    let both = r#"approvals: [{"decision":"accept"},{"decision":"decline"}]"#;
    eventually("both answers reaching the leader", || {
        let heard = script
            .requests(LEAD)
            .iter()
            .filter(|request| request.last().contains(both))
            .count();
        (heard == 2 && summary(&running, &team)["approvals"] == json!([])).then_some(())
    })
    .await;
    settled(&running, &team).await;

    // A child is asked no questions, as in the old app: it never waits in a turn.
    window.ok("team.message", tell("question して")).await;
    let done = script.lead_heard("answers: ").await;
    assert!(
        done.last().contains(r#"answers: {"answers":{}}"#),
        "{}",
        done.last()
    );
    settled(&running, &team).await;
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_late_leader_approval_does_not_allow_the_childs_next_call() {
    let folder = Folder::new();
    let script = Script::new();
    script.push(
        LEAD,
        [
            spawn("x1", "codex"),
            spawn("other", "local"),
            Step::Text("待ちます"),
        ],
    );
    script.push("other", [Step::Text("調査できました")]);
    let extras = Extras {
        codex: Some(Fake::new(&folder)),
        ..Extras::default()
    };
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    let codex = json!({ "models": models(&[("codex", "gpt-6-luna", Some("low"))]) });
    let team = create_team(
        &mut window,
        json!({ "workspace": workspace(&folder), "choices": choices(codex) }),
    )
    .await;
    tell_leader(&mut window, &team, "Codex に任せて").await;
    script.lead_heard("Hello from the fake.").await;
    script.lead_heard("調査できました").await;
    let child = child_of(&settled(&running, &team).await, "x1");
    let tell = json!({ "teamId": team.id, "childId": child["id"], "text": "approve して" });
    window.ok("team.message", tell).await;

    // The leader saw the command, but the user answered it first in the panel.
    script.lead_heard("git push").await;
    let first = settled(&running, &team).await["approvals"][0]["id"].clone();
    let deny = |id: &Value| json!({ "teamId": team.id, "approvalId": id, "allow": false });
    window.ok("team.approve", deny(&first)).await;
    script.lead_heard("outside the workspace").await;
    let waiting = settled(&running, &team).await["approvals"].clone();
    assert_eq!(waiting.as_array().unwrap().len(), 1, "{waiting}");
    assert_ne!(waiting[0]["id"], first);

    // A stale or missing ID, or even the right ID with the wrong child, cannot decide it.
    for args in [
        json!({ "child": "x1", "approval_id": first, "allow": true }),
        json!({ "child": "x1", "allow": true }),
        json!({ "child": "other", "approval_id": waiting[0]["id"],
            "allow": false, "message": "別の操作の理由" }),
    ] {
        let before = script.requests(LEAD).len();
        script.push(LEAD, [team_tool("approve", args.clone())]);
        tell_leader(&mut window, &team, "先ほどのコマンドに回答して").await;
        let result = eventually("the leader's approve result", || {
            script
                .requests(LEAD)
                .into_iter()
                .skip(before)
                .find(|request| matches!(request.messages.last(), Some(Message::ToolResult(_))))
        })
        .await;
        let now = settled(&running, &team).await;
        assert_eq!(now["approvals"], waiting, "{args}: {}", result.last());
    }
    assert_eq!(
        script.requests("other").len(),
        1,
        "no denial sent to the wrong child"
    );
    window.ok("team.approve", deny(&waiting[0]["id"])).await;
    script
        .lead_heard(r#"approvals: [{"decision":"decline"},{"decision":"decline"}]"#)
        .await;
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_that_does_not_stop_leaves_the_others_stopped_by_stop_all() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let fake = Fake::new(&folder);
    let log = fake.log.clone();
    let script = Script::new();
    script.push(
        LEAD,
        [
            spawn("x1", "codex"),
            spawn("gamma", "local"),
            Step::Text("待ちます"),
            Step::Text("受けました"),
            Step::Text("止まりました"),
            Step::Text("はい"),
        ],
    );
    script.push("gamma", [Step::Hang]);
    let extras = Extras {
        codex: Some(fake),
        ..Extras::default()
    };
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    let codex = json!({ "models": models(&[("codex", "gpt-6-luna", Some("low"))]) });
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(codex) }),
    )
    .await;
    tell_leader(&mut window, &team, "二人に任せて").await;
    script.lead_heard("Hello from the fake.").await;
    let now = summary(&running, &team);
    let x1 = child_of(&now, "x1");
    let gamma = child_of(&now, "gamma");
    let gamma_task = gamma["taskId"].as_str().unwrap().to_string();
    eventually("gamma working", || {
        running.app.tasks.running(&gamma_task).then_some(())
    })
    .await;
    // The Codex child ignores being stopped: its stop fails after Codex's wait.
    let tell = json!({ "teamId": team.id, "childId": x1["id"], "text": "stubborn one" });
    window.ok("team.message", tell).await;
    eventually("x1 working again", || {
        (sent(&log, "turn/start").len() == 2).then_some(())
    })
    .await;

    let refused = window
        .request("team.stopAll", json!({ "teamId": team.id }))
        .await
        .unwrap_err();
    assert!(refused.contains("停止"), "{refused}");
    // gamma comes after x1, and was stopped all the same.
    eventually("gamma stopping", || {
        (!running.app.tasks.running(&gamma_task)).then_some(())
    })
    .await;
    running.stop().await.unwrap();
}

/// A client of the MCP server Codex was given, as Codex would be.
async fn leader_tools(log: &Path) -> McpServer {
    let params = eventually("the leader's tools", || {
        sent(log, "thread/start")
            .into_iter()
            .chain(sent(log, "thread/resume"))
            .rev()
            .find(|params| params["config"]["mcp_servers"]["agent-team"].is_object())
    })
    .await;
    let server = &params["config"]["mcp_servers"]["agent-team"];
    assert_eq!(server["tool_timeout_sec"], 300, "{server}");
    connect_tools(&server["url"], &server["http_headers"]).await
}

async fn connect_tools(url: &Value, headers: &Value) -> McpServer {
    let headers = headers
        .as_object()
        .unwrap()
        .iter()
        .map(|(name, value)| (name.clone(), value.as_str().unwrap().to_string()))
        .collect();
    let transport = McpTransport::Http {
        url: url.as_str().unwrap().to_string(),
        headers,
    };
    let mut config = McpServerConfig::new("agent-team", transport);
    config.startup_timeout = Duration::from_secs(30);
    config.reconnect.enabled = false;
    McpServer::start(config, &CancellationToken::new())
        .await
        .unwrap()
}

/// A custom model led by Codex runs as a Codex child with its worker's server, and is told how
/// to use it even when the team keeps the user's own instructions from its children.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_child_of_a_custom_model_gets_its_worker() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let fake = Fake::new(&folder);
    let log = fake.log.clone();
    let script = Script::new();
    script.push(LEAD, [spawn("x1", "custom"), Step::Text("待ちます")]);
    let extras = Extras {
        codex: Some(fake),
        ..Extras::default()
    };
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    window
        .ok(
            "settings.update",
            json!({ "patch": { "customModelsBase": [], "customModels": [{
                "id": "xpair", "name": "Codex ペア", "orchestrator": "codex:gpt-6-luna",
                "worker": MODEL }] } }),
        )
        .await;
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({ "personalizeMode": "leader",
            "models": [{ "provider": "custom", "model": "xpair", "effort": "low" }] })) }),
    )
    .await;
    tell_leader(&mut window, &team, "任せて").await;
    script.lead_heard("Hello from the fake.").await;
    let now = settled(&running, &team).await;
    let child = child_of(&now, "x1");
    assert_eq!(
        (&child["kind"], &child["modelName"]),
        (&json!("codex"), &json!("Codex ペア")),
        "{now}"
    );
    let started = &sent(&log, "thread/start")[0];
    assert_eq!(started["model"], "gpt-6-luna", "{started}");
    assert!(
        started.to_string().contains("agent_desk_worker")
            || started.to_string().contains("agent-desk-worker"),
        "{started}"
    );
    let instructions = started["developerInstructions"].as_str().unwrap();
    for wanted in [
        "child agent \"x1\"",
        "You are a custom model's orchestrator",
        "orchestrator of a custom model",
    ] {
        assert!(instructions.contains(wanted), "{wanted}: {instructions}");
    }
    running.stop().await.unwrap();

    // After a restart, the user's own message to the child mounts its servers again first.
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    let child_id = child["id"].as_str().unwrap();
    let message = json!({ "teamId": team.id, "childId": child_id, "text": "続けて", "images": [] });
    window.ok("team.message", message).await;
    eventually("the user's turn", || {
        turn_texts(&log)
            .iter()
            .any(|text| text.contains("続けて"))
            .then_some(())
    })
    .await;
    let resumed = sent(&log, "thread/resume").pop().unwrap();
    let (before, after) = (
        &started["config"]["mcp_servers"],
        &resumed["config"]["mcp_servers"],
    );
    for server in ["agent-desk-worker", "imagegen"] {
        let url = &after[server]["url"];
        assert!(
            url.is_string() && *url != before[server]["url"],
            "{server}: {after}"
        );
        assert!(
            after[server]["http_headers"]["authorization"].is_string(),
            "{after}"
        );
    }
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_leader_runs_its_team_over_mcp() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let fake = Fake::new(&folder);
    let log = fake.log.clone();
    let script = Script::new();
    script.push("alpha", [Step::Text("数えました")]);
    let extras = Extras {
        codex: Some(fake),
        ..Extras::default()
    };
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    let choices = choices(json!({
        "leaderProvider": "codex",
        "rpiLeader": { "provider": "codex", "model": "gpt-6-luna", "effort": "low" },
    }));
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices }),
    )
    .await;
    assert_eq!(summary(&running, &team)["leaderKind"], "codex");
    let hello = Window::open(&running).await.hello;
    let listed = hello["codexTasks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|task| task["id"] == team.leader.as_str())
        .unwrap()
        .clone();
    assert_eq!(listed["team"], json!({ "id": team.id, "role": "leader" }));
    window
        .ok(
            "codex.task.send",
            json!({ "taskId": team.leader, "text": "始めて" }),
        )
        .await;
    let tools = leader_tools(&log).await;
    let instructions = sent(&log, "thread/start")[0].to_string();
    assert!(
        instructions.contains("you are the leader"),
        "{instructions}"
    );
    let call = |name: &'static str, arguments: Value| {
        let tools = &tools;
        async move {
            tools
                .call_tool(name, arguments, &CancellationToken::new())
                .await
                .unwrap()
        }
    };
    let spawned = call(
        "spawn",
        json!({ "name": "alpha", "title": "数える", "task": "数を数えて" }),
    )
    .await;
    assert!(
        spawned.to_string().contains("子「alpha」を起動しました"),
        "{spawned}"
    );
    eventually("the report reaching the Codex leader", || {
        turn_texts(&log)
            .iter()
            .any(|text| text.contains("[Agent Desk チーム]") && text.contains("数えました"))
            .then_some(())
    })
    .await;
    let status = call("status", json!({})).await;
    assert!(status.to_string().contains("alpha"), "{status}");
    tools.shutdown().await;

    let refused = window
        .request(
            "codex.task.update",
            json!({ "taskId": team.leader, "model": "gpt-6.1-sol" }),
        )
        .await;
    assert_eq!(
        refused.unwrap_err(),
        "チームの実行設定はチーム設定から変更してください"
    );
    let task = child_of(&summary(&running, &team), "alpha")["taskId"]
        .as_str()
        .unwrap()
        .to_string();
    window
        .ok("codex.task.remove", json!({ "taskId": team.leader }))
        .await;
    assert!(running.app.teams.list().is_empty());
    assert!(!running.app.tasks.exists(&task));
    running.stop().await.unwrap();
}

// ------------------------------------------------------------- a Claude Code terminal leads

/// The arguments of each start of the fake claude in a terminal.
#[cfg(windows)]
fn terminal_starts(folder: &Folder) -> Vec<Vec<String>> {
    entries(&folder.0.join("starts.jsonl"))
        .into_iter()
        .filter_map(|start| serde_json::from_value::<Vec<String>>(start["args"].clone()).ok())
        .filter(|args| {
            args.first().is_some_and(|first| first != "auth") && !args.iter().any(|arg| arg == "-p")
        })
        .collect()
}

#[cfg(windows)]
fn after<'a>(args: &'a [String], flag: &str) -> &'a str {
    let at = args.iter().position(|arg| arg == flag).unwrap();
    &args[at + 1]
}

/// Until the terminal's conversation has a message with `part`; its text.
#[cfg(windows)]
async fn terminal_heard(window: &mut Window, terminal: &str, part: &str) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let read = window
            .ok("terminal.conversation", json!({ "terminalId": terminal }))
            .await;
        let heard = read["turns"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|turn| turn["user"]["text"].as_str())
            .find(|text| text.contains(part));
        if let Some(text) = heard {
            return text.to_string();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the leader never heard {part}: {read}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[cfg(windows)]
fn terminal_status(running: &Running, team: &Team) -> ad_claude::manager::Status {
    running.app.claude.status(&team.leader).unwrap()
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_code_terminal_leads_its_team() {
    use ad_claude::manager::RunState;

    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push("alpha", [Step::Text("数えました")]);
    let extras = Extras {
        claude: Some(fake_claude()),
        ..Extras::default()
    };
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    let leader = choices(json!({ "leaderProvider": "claude",
        "leader": { "model": "haiku", "effort": "low" } }));

    // Its Claude Code does not start on a sign-in nobody confirmed.
    let refused = window
        .request(
            "team.create",
            json!({ "workspace": work, "choices": leader }),
        )
        .await
        .unwrap_err();
    assert!(refused.contains("確認"), "{refused}");
    assert!(running.app.teams.list().is_empty());
    assert!(terminal_starts(&folder).is_empty());
    let shown = window
        .ok("team.claudeAuth", json!({ "workspace": work }))
        .await;
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": leader,
            "authConfirmation": { "challenge": shown["challenge"] } }),
    )
    .await;
    let now = summary(&running, &team);
    assert_eq!(now["leaderKind"], "terminal", "{now}");

    let args = eventually("the leader starting", || terminal_starts(&folder).pop()).await;
    assert_eq!(after(&args, "--model"), "haiku");
    assert_eq!(after(&args, "--effort"), "low");
    assert_eq!(after(&args, "--permission-mode"), "bypassPermissions");
    assert_eq!(after(&args, "--allowedTools"), "mcp__agent-team");
    let instructions =
        std::fs::read_to_string(after(&args, "--append-system-prompt-file")).unwrap();
    assert!(
        instructions.contains("you are the leader"),
        "{instructions}"
    );
    let mcp = std::fs::read(after(&args, "--mcp-config")).unwrap();
    let mcp: Value = serde_json::from_slice(&mcp).unwrap();
    let server = &mcp["mcpServers"]["agent-team"];
    assert_eq!(server["timeout"], 300_000, "{server}");
    let tools = connect_tools(&server["url"], &server["headers"]).await;
    let call = |name: &'static str, arguments: Value| {
        let tools = &tools;
        async move {
            tools
                .call_tool(name, arguments, &CancellationToken::new())
                .await
                .unwrap()
        }
    };
    eventually("the leader ready", || {
        terminal_status(&running, &team).ready.then_some(())
    })
    .await;
    call(
        "spawn",
        json!({ "name": "alpha", "title": "数える", "task": "数を数えて" }),
    )
    .await;
    // The report is typed into the terminal, whose hook says it took it.
    let heard = terminal_heard(&mut window, &team.leader, "数えました").await;
    assert!(heard.starts_with("[Agent Desk チーム] #"), "{heard}");
    let now = settled(&running, &team).await;
    assert_eq!(now["queue"], json!([]), "{now}");

    // The user's own message answers the leader's questions.
    call("ask_user", json!({ "message": "どちらにしますか" })).await;
    eventually("the question", || {
        let asks = summary(&running, &team)["asks"].clone();
        (asks.as_array().unwrap().len() == 1).then_some(())
    })
    .await;
    window
        .ok(
            "terminal.send",
            json!({ "terminalId": team.leader, "text": "左でお願いします" }),
        )
        .await;
    eventually("the question answered", || {
        (summary(&running, &team)["asks"] == json!([])).then_some(())
    })
    .await;
    tools.shutdown().await;

    // A report waits for a leader the user ended.
    window
        .ok("terminal.stop", json!({ "terminalId": team.leader }))
        .await;
    eventually("the leader ending", || {
        (terminal_status(&running, &team).state == RunState::Exited).then_some(())
    })
    .await;
    let child = child_of(&summary(&running, &team), "alpha")["taskId"]
        .as_str()
        .unwrap()
        .to_string();
    script.push("alpha", [Step::Text("もう一度数えました")]);
    window
        .ok(
            "thread.send",
            json!({ "threadId": child, "messageId": uuid::Uuid::new_v4().to_string(),
                "text": "もう一度", "images": [] }),
        )
        .await;
    eventually("the report waiting", || {
        (summary(&running, &team)["delivery"] == "leader-stopped").then_some(())
    })
    .await;
    running.stop().await.unwrap();

    // After a restart of the app, the leader resumes its conversation on the report.
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    let arrived = "arrived while this session was stopped";
    let heard = terminal_heard(&mut window, &team.leader, arrived).await;
    assert!(heard.contains("[Agent Desk チーム] #"), "{heard}");
    let file = heard.rsplit("act on it: ").next().unwrap().trim();
    let report = std::fs::read_to_string(file).unwrap();
    assert!(report.contains("もう一度数えました"), "{report}");
    let now = settled(&running, &team).await;
    assert_eq!(now["queue"], json!([]), "{now}");
    let args = terminal_starts(&folder).pop().unwrap();
    assert!(args.iter().any(|arg| arg == "--resume"), "{args:?}");
    assert_eq!(after(&args, "--allowedTools"), "mcp__agent-team");

    // Removing the leader removes the team.
    window
        .ok("terminal.remove", json!({ "terminalId": team.leader }))
        .await;
    eventually("the team going", || {
        running.app.teams.list().is_empty().then_some(())
    })
    .await;
    assert!(running.app.claude.status(&team.leader).is_none());
    running.stop().await.unwrap();
}

/// Until the team has a leader of `kind` other than `old`, not switching any more.
#[cfg(windows)]
async fn new_leader(running: &Running, team: &Team, old: &str, kind: &str) -> Value {
    eventually("the new leader", || {
        let now = summary(running, team);
        (now["leaderKind"] == kind && now["leaderId"] != old).then_some(now)
    })
    .await
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_user_moves_the_leader_to_claude_code_and_back() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push(LEAD, [Step::Text("数えておきます")]);
    let extras = Extras {
        claude: Some(fake_claude()),
        ..Extras::default()
    };
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    let mut team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({})) }),
    )
    .await;
    tell_leader(&mut window, &team, "まず挨拶して").await;
    window.turn_ended(&team.leader).await;
    let first = team.leader.clone();

    // Claude Code starts only on a sign-in confirmed for this team.
    let change = json!({ "teamId": team.id, "model": "claude:haiku", "effort": "low" });
    let refused = window.request("team.changeLeader", change.clone()).await;
    assert!(refused.unwrap_err().contains("確認"));
    assert_eq!(summary(&running, &team)["leaderId"], first.as_str());
    let shown = window
        .ok(
            "team.claudeAuth",
            json!({ "workspace": work, "teamId": team.id }),
        )
        .await;
    let mut change = change;
    change["authConfirmation"] = json!({ "challenge": shown["challenge"] });
    window.ok("team.changeLeader", change).await;
    let now = new_leader(&running, &team, &first, "terminal").await;
    team.leader = now["leaderId"].as_str().unwrap().to_string();
    let heard = terminal_heard(
        &mut window,
        &team.leader,
        "ユーザーがリーダーをあなたに切り替えました",
    )
    .await;
    assert!(heard.contains("まず挨拶して"), "{heard}");
    assert!(
        heard.contains("the user switched the leader to another model and runtime"),
        "{heard}"
    );
    let made = running.app.claude.summary(&team.leader).unwrap();
    assert_eq!(made.title, "リーダー（切り替え後）");
    assert!(running.app.tasks.record(&first).unwrap().archived);
    // The old leader does not run the team again.
    let params = json!({ "threadId": first, "messageId": uuid::Uuid::new_v4().to_string(),
        "text": "続けて", "images": [] });
    let refused = window.request("thread.send", params).await;
    assert!(refused.unwrap_err().contains("切り替え済み"));

    // Claude Code takes another model where it is.
    eventually("the leader at rest", || {
        let status = terminal_status(&running, &team);
        (status.ready && status.activity == ad_claude::hooks::Activity::Idle).then_some(())
    })
    .await;
    let change = json!({ "teamId": team.id, "model": "claude:sonnet", "effort": "low" });
    window.ok("team.changeLeader", change).await;
    assert_eq!(summary(&running, &team)["leaderId"], team.leader.as_str());
    eventually("the restart", || {
        let args = terminal_starts(&folder).pop()?;
        (after(&args, "--model") == "sonnet").then_some(())
    })
    .await;

    // Back to this app's own agent, which gets what the terminal did.
    eventually("the leader at rest", || {
        let status = terminal_status(&running, &team);
        (status.ready && status.activity == ad_claude::hooks::Activity::Idle).then_some(())
    })
    .await;
    let second = team.leader.clone();
    script.push(LEAD, [Step::Text("引き継ぎました")]);
    let change = json!({ "teamId": team.id, "model": MODEL, "effort": "medium" });
    window.ok("team.changeLeader", change).await;
    let now = new_leader(&running, &team, &second, "thread").await;
    team.leader = now["leaderId"].as_str().unwrap().to_string();
    let heard = script
        .lead_heard("ユーザーがリーダーをあなたに切り替えました")
        .await;
    assert!(heard.last().contains("echo:"), "{}", heard.last());
    assert!(running.app.claude.summary(&second).unwrap().archived);
    let restart = window
        .request("terminal.restart", json!({ "terminalId": second }))
        .await;
    assert!(restart.unwrap_err().contains("切り替え済み"));
    settled(&running, &team).await;

    // Removing the team takes the old leaders with it.
    window
        .ok("thread.remove", json!({ "threadId": team.leader }))
        .await;
    eventually("the team going", || {
        running.app.teams.list().is_empty().then_some(())
    })
    .await;
    eventually("the old leaders going", || {
        (running.app.claude.status(&second).is_none() && !running.app.tasks.exists(&first))
            .then_some(())
    })
    .await;
    running.stop().await.unwrap();
}

// ------------------------------------------------------------- a child's own folder

/// A leader may give a child a folder of its own (spawn's folder): the child works there
/// instead of the team's folder, and every conversation of it stays there, also after a
/// restart of the app.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_works_in_the_folder_the_leader_gives_it() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let own = work.join("task-copy");
    std::fs::create_dir_all(&own).unwrap();
    let own_text = own.to_string_lossy().into_owned();
    let nowhere = work.join("gone").to_string_lossy().into_owned();
    let script = Script::new();
    script.push(
        LEAD,
        [
            // Neither a relative path nor one that is not there starts a child.
            team_tool(
                "spawn",
                json!({ "name": "a1", "title": "相対", "task": "数を数えて",
                    "provider": "local", "folder": "task-copy" }),
            ),
            team_tool(
                "spawn",
                json!({ "name": "a2", "title": "無い", "task": "数を数えて",
                    "provider": "local", "folder": nowhere }),
            ),
            team_tool(
                "spawn",
                json!({ "name": "alpha", "title": "自分のフォルダ", "task": "数を数えて",
                    "provider": "local", "folder": own_text }),
            ),
            team_tool("status", json!({})),
            Step::Text("alpha を待ちます"),
            Step::Text("受け取りました"),
            // The user's next message brings the leader to send it more work.
            team_tool(
                "send",
                json!({ "child": "alpha", "message": "もう一度数えてください" }),
            ),
            Step::Text("また待ちます"),
            Step::Text("また受け取りました"),
        ],
    );
    script.push(
        "alpha",
        [Step::Text("数えました"), Step::Text("もう一度数えました")],
    );
    let (running, mut window) = start(&folder, &script).await;
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({})) }),
    )
    .await;
    tell_leader(&mut window, &team, "数えて").await;

    let refused = script.lead_heard("絶対パスで指定してください").await;
    assert!(
        refused
            .last()
            .contains("folder（作業フォルダー）は絶対パス"),
        "{}",
        refused.last()
    );
    let missing = script.lead_heard("フォルダが見つかりません").await;
    assert!(missing.last().contains("gone"), "{}", missing.last());
    // status names the folder of a child that has one of its own.
    let listed = script.lead_heard(&format!("・フォルダー {own_text}")).await;
    assert!(listed.last().contains("- alpha"), "{}", listed.last());

    let now = settled(&running, &team).await;
    assert_eq!(now["children"].as_array().unwrap().len(), 1, "{now}");
    let first = child_of(&now, "alpha")["taskId"]
        .as_str()
        .unwrap()
        .to_string();
    let thread = window.ok("thread.get", json!({ "threadId": first })).await;
    assert_eq!(thread["thread"]["workspace"], own_text.as_str());

    // send keeps the child's conversation, and its folder.
    tell_leader(&mut window, &team, "もう一度").await;
    script.lead_heard("もう一度数えました").await;
    let again = child_of(&summary(&running, &team), "alpha")["taskId"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(again, first);
    settled(&running, &team).await;
    running.stop().await.unwrap();

    // After a restart, a new conversation of the child is made in its folder again.
    let (running, mut window) = start(&folder, &script).await;
    script.push(
        LEAD,
        [
            team_tool(
                "send",
                json!({ "child": "alpha", "message": "再起動のあとで", "fresh": true }),
            ),
            Step::Text("三度待ちます"),
        ],
    );
    script.push("alpha", [Step::Text("再起動のあとも数えました")]);
    assert_eq!(
        child_of(&summary(&running, &team), "alpha")["taskId"],
        first.as_str()
    );
    tell_leader(&mut window, &team, "再起動のあとで").await;
    let third = eventually("the conversation after the restart", || {
        let child = child_of(&summary(&running, &team), "alpha");
        child["taskId"]
            .as_str()
            .filter(|id| *id != first)
            .map(str::to_string)
    })
    .await;
    let thread = window.ok("thread.get", json!({ "threadId": third })).await;
    assert_eq!(thread["thread"]["workspace"], own_text.as_str());
    script.lead_heard("再起動のあとも数えました").await;
    settled(&running, &team).await;
    running.stop().await.unwrap();
}

/// A child the leader gave no folder works in the team's folder, as before, and status
/// leaves the folder out for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_without_a_folder_works_in_the_teams_folder() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    script.push(
        LEAD,
        [
            spawn("alpha", "local"),
            team_tool("status", json!({})),
            Step::Text("待ちます"),
        ],
    );
    script.push("alpha", [Step::Text("数えました")]);
    let (running, mut window) = start(&folder, &script).await;
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({})) }),
    )
    .await;
    tell_leader(&mut window, &team, "数えて").await;
    let listed = script.lead_heard("- alpha ").await;
    let line = listed
        .last()
        .lines()
        .find(|line| line.starts_with("- alpha "))
        .unwrap()
        .to_string();
    assert!(!line.contains("フォルダー"), "{line}");
    let now = settled(&running, &team).await;
    let task = child_of(&now, "alpha")["taskId"]
        .as_str()
        .unwrap()
        .to_string();
    let thread = window.ok("thread.get", json!({ "threadId": task })).await;
    assert_eq!(
        thread["thread"]["workspace"],
        work.to_string_lossy().as_ref()
    );
    running.stop().await.unwrap();
}

/// Claude Code and Codex children take the folder too: each kind runs in the folder it was
/// given, not the team's.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_and_codex_children_work_in_the_folder_they_are_given() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let claude_copy = work.join("claude-copy");
    let codex_copy = work.join("codex-copy");
    std::fs::create_dir_all(&claude_copy).unwrap();
    std::fs::create_dir_all(&codex_copy).unwrap();
    let script = Script::new();
    script.push(
        LEAD,
        [
            team_tool(
                "spawn",
                json!({ "name": "c1", "title": "Claude の仕事", "task": "数を数えて",
                    "provider": "claude", "model": "haiku",
                    "folder": claude_copy.to_string_lossy() }),
            ),
            team_tool(
                "spawn",
                json!({ "name": "x1", "title": "Codex の仕事", "task": "数を数えて",
                    "provider": "codex", "model": "gpt-6-luna", "effort": "low",
                    "folder": codex_copy.to_string_lossy() }),
            ),
            Step::Text("二人を待ちます"),
        ],
    );
    let extras = Extras {
        claude: Some(fake_claude()),
        codex: Some(Fake::new(&folder)),
    };
    let (running, mut window) = start_with(&folder, &script, &extras).await;
    let shown = window
        .ok("team.claudeAuth", json!({ "workspace": work }))
        .await;
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({
            "models": models(&[("claude", "haiku", None), ("codex", "gpt-6-luna", Some("low"))]),
        })), "authConfirmation": { "challenge": shown["challenge"] } }),
    )
    .await;
    tell_leader(&mut window, &team, "任せて").await;
    let (claude_task, codex_task) = eventually("both children", || {
        let now = summary(&running, &team);
        let claude = child_of(&now, "c1")["taskId"].as_str().map(str::to_string);
        let codex = child_of(&now, "x1")["taskId"].as_str().map(str::to_string);
        Some((claude?, codex?))
    })
    .await;
    // The Claude child's own record names the folder it runs in.
    let session: Value = serde_json::from_str(
        &std::fs::read_to_string(
            folder
                .0
                .join("home/team-agents")
                .join(format!("{claude_task}.json")),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(session["workspace"], claude_copy.to_string_lossy().as_ref());
    let got = window
        .ok("codex.task.get", json!({ "taskId": codex_task }))
        .await;
    assert_eq!(
        got["task"]["workspace"],
        codex_copy.to_string_lossy().as_ref(),
        "{got}"
    );
    running.stop().await.unwrap();
}

#[tokio::test]
async fn an_interrupted_manual_leader_switch_holds_reports_until_the_user_writes() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Script::new();
    let (running, mut window) = start(&folder, &script).await;
    let team = create_team(
        &mut window,
        json!({ "workspace": work, "choices": choices(json!({})) }),
    )
    .await;
    running.stop().await.unwrap();

    // Simulate the app exiting mid-switch with a queued child report waiting.
    let teams_file = folder.paths().home.join("teams.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&teams_file).unwrap()).unwrap();
    let entry = saved["teams"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|entry| entry["id"] == team.id.as_str())
        .unwrap();
    entry["leaderSwitchPending"] = true.into();
    entry["queue"] = json!([{
        "id": "q-1",
        "childId": "c-1",
        "kind": "report",
        "at": 1,
        "text": "[Agent Desk チーム] #c-1 待機していた報告",
    }]);
    std::fs::write(&teams_file, serde_json::to_vec(&saved).unwrap()).unwrap();

    let script = Script::new();
    script.push(
        LEAD,
        [
            Step::Text("了解しました"),
            Step::Text("報告を受け取りました"),
        ],
    );
    let (running, mut window) = start(&folder, &script).await;
    let now = summary(&running, &team);
    assert!(
        now["leaderSwitchError"]
            .as_str()
            .is_some_and(|text| text.contains("切り替え中にアプリが終了")),
        "{now}"
    );
    // Queued report stays held while the interrupted switch error is uncleared.
    tokio::time::sleep(Duration::from_millis(120)).await;
    let now = summary(&running, &team);
    assert_eq!(now["queue"].as_array().unwrap().len(), 1, "{now}");

    // Once the user writes to the leader, the hold clears and the queued report is delivered.
    tell_leader(&mut window, &team, "状態を確認しました").await;
    let heard = script.lead_heard("待機していた報告").await;
    assert!(heard.has("待機していた報告"), "{:?}", heard.texts());
    let now = settled(&running, &team).await;
    assert_eq!(now["leaderSwitchError"], Value::Null, "{now}");
    running.stop().await.unwrap();
}
