//! Switching an ordinary task to another model when a usage limit stops it, through the
//! WebSocket with a scripted model standing in for every provider.

mod common;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ad_config::model_value::parse_model_value;
use ad_config::settings::FallbackRoute;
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

const FIRST: &str = r#"["local-llm","scripted"]"#;
const SAME_PROVIDER: &str = r#"["local-llm","other"]"#;
const SECOND: &str = r#"["opencode-go","second"]"#;
const THIRD: &str = r#"["command-code","third"]"#;

const LIMIT: &str = "HTTP error 429: subscription_sharing_usage_limit_exceeded: used up";
const NOT_A_LIMIT: &str = "HTTP error 429: insufficient_quota: no credit";
const PROMPT: &str = "[Agent Desk] 利用上限のため指定されたモデルへ切り替えました。";

#[derive(Clone)]
enum Step {
    Text(&'static str),
    Fail(&'static str),
    /// Fails once the test lets it.
    FailWhenReleased(&'static str, Arc<Notify>),
}

#[derive(Clone)]
struct Request {
    model: ModelRef,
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

#[derive(Default)]
struct Script {
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<Request>>,
}

impl Script {
    fn play(&self, steps: impl IntoIterator<Item = Step>) {
        self.steps.lock().unwrap().extend(steps);
    }

    fn requests(&self) -> Vec<Request> {
        self.requests.lock().unwrap().clone()
    }
}

fn reply(
    model: &ModelRef,
    content: Vec<ContentBlock>,
    stop_reason: StopReason,
) -> AssistantMessage {
    AssistantMessage {
        content,
        provider: model.provider.clone(),
        model: model.id.clone(),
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
        "scripted"
    }

    async fn stream(
        &self,
        model: &ModelRef,
        context: &Context,
        _options: &StreamOptions,
        _cancel: CancellationToken,
    ) -> anyhow::Result<BoxStream<'static, StreamEvent>> {
        self.requests.lock().unwrap().push(Request {
            model: model.clone(),
            messages: context.messages.clone(),
        });
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Step::Text("（台本の終わり）"));
        let failed = |why: &str| {
            let mut message = reply(model, Vec::new(), StopReason::Error);
            message.error = Some(why.to_string());
            vec![StreamEvent::Start, StreamEvent::Error { message }]
        };
        let events = match step {
            Step::Text(text) => vec![
                StreamEvent::Start,
                StreamEvent::TextDelta {
                    index: 0,
                    delta: text.to_string(),
                },
                StreamEvent::Done {
                    message: reply(model, vec![ContentBlock::text(text)], StopReason::Stop),
                },
            ],
            Step::Fail(why) => failed(why),
            Step::FailWhenReleased(why, release) => {
                release.notified().await;
                failed(why)
            }
        };
        Ok(futures::stream::iter(events).boxed())
    }
}

struct ScriptSetup {
    script: Arc<Script>,
    routes: Mutex<Vec<FallbackRoute>>,
}

impl Setup for ScriptSetup {
    fn catalog(&self) -> Value {
        let models: Vec<Value> = [FIRST, SAME_PROVIDER, SECOND, THIRD]
            .into_iter()
            .map(|value| {
                let (provider, id) = parse_model_value(value).unwrap();
                let name = format!("台本 {id}");
                json!({ "value": value, "provider": provider, "id": id, "name": name,
                    "description": null })
            })
            .collect();
        json!({ "providers": { "opencode-go": "OpenCode Go" }, "effortsByModel": {},
            "fallbackEfforts": [], "models": models })
    }

    fn select(&self, model: &str, effort: &str) -> anyhow::Result<Selection> {
        let Some((provider, id)) = parse_model_value(model) else {
            anyhow::bail!("このモデルは利用できません: {model}");
        };
        Ok(Selection {
            provider: self.script.clone(),
            model: ModelRef {
                provider,
                id,
                reasoning: Some(effort.to_string()),
                context_window: 100_000,
                max_output: 0,
                supports_images: false,
            },
            price: None,
        })
    }

    fn fallback_routes(&self) -> Vec<FallbackRoute> {
        self.routes.lock().unwrap().clone()
    }
}

fn route(model: &str, effort: &str) -> FallbackRoute {
    FallbackRoute {
        model: model.into(),
        effort: effort.into(),
    }
}

fn setup(script: &Arc<Script>, routes: Vec<FallbackRoute>) -> Arc<ScriptSetup> {
    Arc::new(ScriptSetup {
        script: script.clone(),
        routes: Mutex::new(routes),
    })
}

async fn start(folder: &Folder, setup: &Arc<ScriptSetup>) -> (Running, Window) {
    let running = serve_with(folder, "s", TOKEN, setup.clone()).await;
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
        "workspace": work.to_string_lossy(), "model": FIRST, "effort": "medium",
        "permissionMode": "workspace-write", "text": text, "images": [],
        "createId": uuid::Uuid::new_v4().to_string(),
    });
    let created = window.ok("thread.create", params).await;
    created["thread"]["id"].as_str().unwrap().to_string()
}

async fn task_of(window: &mut Window, id: &str) -> Value {
    window.ok("thread.get", json!({ "threadId": id })).await
}

fn notices(turn: &Value) -> Vec<String> {
    turn["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "notice")
        .map(|item| item["text"].as_str().unwrap_or_default().to_string())
        .collect()
}

/// The first turn once its switch is over, whatever came of it.
async fn switched(window: &mut Window, task: &str, status: &str) -> Value {
    let frame = window
        .wait_for(status, |frame| {
            frame["event"] == "turn"
                && frame["threadId"] == task
                && frame["turn"]["usageFallback"]["status"] == status
        })
        .await;
    frame["turn"].clone()
}

#[tokio::test]
async fn a_usage_limit_moves_the_task_to_the_chosen_model() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Arc::new(Script::default());
    script.play([Step::Fail(LIMIT), Step::Text("続きをやりました")]);
    // A route at the limit's own provider is passed over.
    let routes = vec![
        route(SAME_PROVIDER, "high"),
        route(SECOND, "low"),
        route(THIRD, "high"),
    ];
    let setup = setup(&script, routes.clone());
    let (running, mut window) = start(&folder, &setup).await;
    let task = create(&mut window, &work, "報告書を直して").await;

    let source = switched(&mut window, &task, "started").await;
    assert_eq!(source["status"], "error");
    assert_eq!(source["usageFallback"]["model"], SECOND);
    assert_eq!(source["usageFallback"]["effort"], "low");
    assert_eq!(
        notices(&source),
        ["利用上限のため 台本 second（OpenCode Go） に切り替えて続けます。"]
    );
    let next = window
        .wait_for("the continued turn", |frame| {
            frame["event"] == "turn"
                && frame["turn"]["id"] != source["id"]
                && frame["turn"]["status"] == "done"
        })
        .await["turn"]
        .clone();
    let said = next["user"]["text"].as_str().unwrap();
    assert!(said.starts_with(PROMPT), "{said}");
    assert!(said.ends_with("直前の入力:\n報告書を直して"), "{said}");
    assert_eq!(next["usageFallback"]["sourceTurnId"], source["id"]);
    assert!(next["usageFallbackRoutes"].is_null(), "{next}");

    let requests = script.requests();
    assert_eq!(requests.len(), 2);
    let second = &requests[1];
    assert_eq!(second.model.provider, "opencode-go");
    assert_eq!(second.model.id, "second");
    assert_eq!(second.model.reasoning.as_deref(), Some("low"));
    // It reads the whole conversation, then the word of the switch.
    assert_eq!(text_of(&second.messages[0]), "報告書を直して");
    assert!(text_of(second.messages.last().unwrap()).starts_with(PROMPT));

    let got = task_of(&mut window, &task).await;
    assert_eq!(got["thread"]["model"], SECOND);
    assert_eq!(got["thread"]["effort"], "low");
    assert_eq!(got["thread"]["status"], "idle");
    assert_eq!(got["turns"][0]["usageFallbackRoutes"], json!(routes));

    // It stays as it is after a restart.
    running.stop().await.unwrap();
    let (running, mut window) = start(&folder, &setup).await;
    let again = task_of(&mut window, &task).await;
    assert_eq!(again["turns"], got["turns"]);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn the_continued_turn_never_switches_again() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Arc::new(Script::default());
    script.play([Step::Fail(LIMIT), Step::Fail(LIMIT)]);
    let setup = setup(&script, vec![route(SECOND, "low"), route(THIRD, "low")]);
    let (running, mut window) = start(&folder, &setup).await;
    let task = create(&mut window, &work, "直して").await;
    let source = switched(&mut window, &task, "started").await;
    window
        .wait_for("the second limit", |frame| {
            frame["event"] == "turn"
                && frame["turn"]["id"] != source["id"]
                && frame["turn"]["status"] == "error"
        })
        .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let got = task_of(&mut window, &task).await;
    assert_eq!(got["turns"].as_array().unwrap().len(), 2);
    assert_eq!(got["thread"]["model"], SECOND);
    assert_eq!(script.requests().len(), 2);

    // The user's own next message may switch again: it is a new request of theirs.
    script.play([Step::Fail(LIMIT), Step::Text("できました")]);
    window
        .ok(
            "thread.send",
            json!({ "threadId": task, "text": "もう一度", "images": [],
                    "messageId": uuid::Uuid::new_v4().to_string() }),
        )
        .await;
    window
        .wait_for("the next switch", |frame| {
            frame["event"] == "turn"
                && frame["turn"]["status"] == "done"
                && frame["turn"]["user"]["text"]
                    .as_str()
                    .is_some_and(|text| text.ends_with("もう一度") && text.starts_with(PROMPT))
        })
        .await;
    assert_eq!(script.requests().last().unwrap().model.id, "third");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn some_failures_and_routes_never_switch() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Arc::new(Script::default());
    let setup = setup(&script, vec![route(SECOND, "low")]);
    let (running, mut window) = start(&folder, &setup).await;

    // A 429 that is not a used-up plan.
    script.play([Step::Fail(NOT_A_LIMIT)]);
    let task = create(&mut window, &work, "429 だけ").await;
    assert_eq!(window.turn_ended(&task).await["status"], "error");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let got = task_of(&mut window, &task).await;
    assert_eq!(got["turns"].as_array().unwrap().len(), 1);
    assert_eq!(got["thread"]["model"], FIRST);
    assert!(got["turns"][0]["usageFallback"].is_null());

    let refused = [
        (
            vec![route(SECOND, "low")],
            "/goal 全部直して",
            "ゴールの状態を確認できないため自動では切り替えません",
        ),
        // Claude Code would not be held to the folder this task is.
        (
            vec![route("claude:haiku", "low")],
            "直して",
            "Claude Codeへは元のサンドボックス権限を引き継げないため、自動切り替えできません",
        ),
        (
            vec![route(r#"["opencode-go","gone"]"#, "low")],
            "直して",
            "モデルを選び直してください",
        ),
    ];
    for (routes, text, why) in refused {
        *setup.routes.lock().unwrap() = routes;
        script.play([Step::Fail(LIMIT)]);
        let task = create(&mut window, &work, text).await;
        let source = switched(&mut window, &task, "failed").await;
        assert_eq!(
            notices(&source),
            [format!("フォールバックできませんでした: {why}")]
        );
        let got = task_of(&mut window, &task).await;
        assert_eq!(got["turns"].as_array().unwrap().len(), 1, "{got}");
        assert_eq!(got["thread"]["model"], FIRST);
        assert_eq!(got["thread"]["effort"], "medium");
        assert_eq!(got["turns"][0]["usageFallback"]["status"], "failed");
    }

    // Without routes nothing is recorded.
    setup.routes.lock().unwrap().clear();
    script.play([Step::Fail(LIMIT)]);
    let task = create(&mut window, &work, "候補なし").await;
    let turn = window.turn_ended(&task).await;
    assert!(turn["usageFallbackRoutes"].is_null(), "{turn}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let got = task_of(&mut window, &task).await;
    assert!(got["turns"][0]["usageFallback"].is_null());
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_choice_made_while_it_ran_is_kept() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Arc::new(Script::default());
    let release = Arc::new(Notify::new());
    script.play([Step::FailWhenReleased(LIMIT, release.clone())]);
    let setup = setup(&script, vec![route(SECOND, "low")]);
    let (running, mut window) = start(&folder, &setup).await;
    let task = create(&mut window, &work, "直して").await;
    // Chosen and taken back: still the user's own choice made meanwhile.
    for effort in ["high", "medium"] {
        window
            .ok(
                "thread.update",
                json!({ "threadId": task, "effort": effort }),
            )
            .await;
    }
    release.notify_one();
    let turn = window.turn_ended(&task).await;
    assert_eq!(
        notices(&turn),
        [
            "実行中にモデルまたは推論レベルが変更されたため、自動切り替えしません。選択と作業状態を確認してください。"
        ]
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let got = task_of(&mut window, &task).await;
    assert_eq!(got["turns"].as_array().unwrap().len(), 1);
    assert_eq!(got["thread"]["model"], FIRST);
    running.stop().await.unwrap();
}

fn rewrite(file: &Path, change: impl FnOnce(&mut Value)) {
    let mut value: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    change(&mut value);
    std::fs::write(file, value.to_string()).unwrap();
}

#[tokio::test]
async fn a_switch_the_app_did_not_finish_stays_off() {
    let folder = Folder::new();
    let work = workspace(&folder);
    let script = Arc::new(Script::default());
    script.play([Step::Fail(NOT_A_LIMIT)]);
    let setup = setup(&script, Vec::new());
    let (running, mut window) = start(&folder, &setup).await;
    let task = create(&mut window, &work, "直して").await;
    window.turn_ended(&task).await;
    running.stop().await.unwrap();

    // As the app leaves it when it ends in the middle of a switch.
    let file = folder.0.join("home/threads").join(format!("{task}.json"));
    rewrite(&file, |transcript| {
        transcript["turns"][0]["usageFallback"] =
            json!({ "status": "pending", "model": SECOND, "effort": "low" });
    });
    let (running, mut window) = start(&folder, &setup).await;
    for _ in 0..2 {
        let got = task_of(&mut window, &task).await;
        let turn = &got["turns"][0];
        assert_eq!(turn["usageFallback"]["status"], "interrupted");
        assert_eq!(
            notices(turn),
            [
                "切り替え中にアプリが終了しました。自動再開せず、現在のモデルと作業状態を確認してください。"
            ]
        );
    }
    assert_eq!(script.requests().len(), 1);
    running.stop().await.unwrap();

    // A task the old app handed over to Claude Code goes on there, not here.
    rewrite(&folder.0.join("home/threads.json"), |index| {
        index["threads"][0]["fallbackTo"] = json!({ "kind": "terminal", "id": "t1" });
    });
    let (running, mut window) = start(&folder, &setup).await;
    let handed_over = "このタスクは切り替え済みです。切り替え先で続けてください";
    let message = json!({ "threadId": task, "text": "続けて", "images": [], "messageId": uuid::Uuid::new_v4().to_string() });
    assert_eq!(
        window.request("thread.send", message).await.unwrap_err(),
        handed_over
    );
    for change in [
        json!({ "threadId": task, "model": SECOND }),
        json!({ "threadId": task, "effort": "high" }),
        json!({ "threadId": task, "permissionMode": "read-only" }),
    ] {
        let error = window.request("thread.update", change).await.unwrap_err();
        assert_eq!(error, handed_over);
    }
    let renamed = window
        .ok(
            "thread.update",
            json!({ "threadId": task, "title": "終わった分" }),
        )
        .await;
    assert_eq!(renamed["thread"]["title"], "終わった分");
    assert_eq!(renamed["thread"]["fallbackTo"]["id"], "t1");
    running.stop().await.unwrap();
}

/// Switches between ordinary and Claude Code tasks, with the fake claude in the Windows
/// terminal. The real claude is never run.
#[cfg(windows)]
mod claude_code {
    use super::*;
    use ad_server::server::{self, ServerConfig};
    use common::{claude_options, offline};

    /// Cargo builds the example beside the tests' folder.
    fn fake_claude() -> PathBuf {
        let test = std::env::current_exe().unwrap();
        let fake = test
            .parent()
            .and_then(Path::parent)
            .unwrap()
            .join("examples")
            .join("fake-claude-server.exe");
        assert!(
            fake.is_file(),
            "{} is missing: run `cargo test -p ad-server` (it builds the examples)",
            fake.display()
        );
        fake
    }

    async fn start(folder: &Folder, setup: &Arc<ScriptSetup>) -> (Running, Window) {
        let config = ServerConfig {
            paths: folder.paths(),
            web_dist: folder.0.join("ui"),
            dev: false,
            code_stamp: "stamp".into(),
            token: TOKEN.into(),
            backend: offline(),
            setup: Some(setup.clone()),
            desktop: Arc::new(common::FakeDesktop::default()),
            ops: ad_server::ops::OpsOptions::offline(),
            user: ad_server::config::UserFolders {
                home: Some(folder.0.join("user")),
                agents: Some(folder.0.join("user").join(".agents")),
            },
            claude: claude_options(folder, Some(fake_claude()), &[]),
        };
        let running = server::start(config, server::bind(0, 1).await.unwrap()).unwrap();
        let window = Window::open(&running).await;
        (running, window)
    }

    async fn agree_to_claude(window: &mut Window, work: &Path) {
        let shown = window
            .ok("team.claudeAuth", json!({ "workspace": work }))
            .await;
        let confirm = json!({ "workspace": work,
            "confirmation": { "challenge": shown["challenge"] } });
        window.ok("fallback.confirmClaude", confirm).await;
    }

    async fn terminal_where(
        window: &mut Window,
        what: &str,
        found: impl Fn(&Value) -> bool,
    ) -> Value {
        let frame = window
            .wait_for(what, |frame| {
                frame["event"] == "terminal" && found(&frame["terminal"])
            })
            .await;
        frame["terminal"].clone()
    }

    /// The conversation of a CL task once it has a reply.
    async fn conversation(window: &mut Window, id: &str) -> Value {
        for _ in 0..500 {
            let reply = window
                .ok("terminal.conversation", json!({ "terminalId": id }))
                .await;
            if reply["turns"][0]["status"] == "done" {
                return reply;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the switch's Claude Code never replied");
    }

    #[tokio::test]
    async fn a_usage_limit_moves_a_task_with_full_access_to_claude_code() {
        let folder = Folder::new();
        let work = workspace(&folder);
        let script = Arc::new(Script::default());
        let setup = setup(&script, vec![route("claude:haiku", "low")]);
        let (running, mut window) = start(&folder, &setup).await;
        let params = |text: &str| {
            json!({ "workspace": work.to_string_lossy(), "model": FIRST, "effort": "medium",
                "permissionMode": "danger-full-access", "text": text, "images": [],
                "createId": uuid::Uuid::new_v4().to_string() })
        };

        // Without the consent to how Claude Code is paid, nothing is made.
        script.play([Step::Fail(LIMIT)]);
        let created = window.ok("thread.create", params("直して")).await;
        let task = created["thread"]["id"].as_str().unwrap().to_string();
        let source = switched(&mut window, &task, "failed").await;
        assert_eq!(
            notices(&source).last().unwrap(),
            &format!(
                "フォールバックできませんでした: {}",
                ad_claude::auth::AUTH_REQUIRED
            )
        );
        assert!(
            !window
                .events
                .iter()
                .any(|frame| frame["event"] == "terminal")
        );

        agree_to_claude(&mut window, &work).await;
        script.play([Step::Fail(LIMIT)]);
        let message = json!({ "threadId": task, "text": "もう一度", "images": [],
            "messageId": uuid::Uuid::new_v4().to_string() });
        window.events.clear();
        window.ok("thread.send", message).await;
        let source = switched(&mut window, &task, "started").await;
        assert_eq!(
            notices(&source),
            ["利用上限のため claude:haiku に切り替えて続けます。"]
        );
        let terminal = terminal_where(&mut window, "the new CL task", |terminal| {
            terminal["usageFallbackFrom"]["id"] == task.as_str()
        })
        .await;
        assert_eq!(terminal["usageFallbackFrom"]["kind"], "thread");
        assert_eq!(terminal["usageFallbackFrom"]["turnId"], source["id"]);
        assert_eq!(terminal["title"], "直して（切り替え後）");
        let id = terminal["id"].as_str().unwrap().to_string();
        let said = conversation(&mut window, &id).await["turns"][0]["user"]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(said.starts_with("[Context from Agent Planet]"), "{said}");
        assert!(
            said.contains("User: もう一度\nAssistant: (error)"),
            "{said}"
        );
        assert!(
            said.contains("[Agent Desk 利用上限フォールバック] モデルが切り替わりました。"),
            "{said}"
        );

        let got = task_of(&mut window, &task).await;
        assert_eq!(
            got["thread"]["fallbackTo"],
            json!({ "kind": "terminal", "id": id })
        );
        assert!(got["thread"]["usageFallbackPreparing"].is_null(), "{got}");
        let refused = window
            .request(
                "thread.send",
                json!({ "threadId": task, "text": "続き", "images": [],
                    "messageId": uuid::Uuid::new_v4().to_string() }),
            )
            .await
            .unwrap_err();
        assert_eq!(
            refused,
            "このタスクは切り替え済みです。切り替え先で続けてください"
        );
        assert_eq!(script.requests().len(), 2);
        running.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_usage_limit_moves_a_claude_code_task_to_a_read_only_task() {
        let folder = Folder::new();
        let work = workspace(&folder);
        let script = Arc::new(Script::default());
        let setup = setup(&script, Vec::new());
        let (running, mut window) = start(&folder, &setup).await;
        let gone = r#"["opencode-go","gone"]"#;
        let routes = |model: &str| json!([{ "model": model, "effort": "low" }]);
        let patch = json!({ "patch": {
            "usageFallbackRoutes": routes(gone), "usageFallbackRoutesBase": null } });
        window.ok("settings.update", patch).await;
        let created = window
            .ok(
                "terminal.create",
                json!({ "workspace": work.to_string_lossy() }),
            )
            .await;
        let id = created["terminal"]["id"].as_str().unwrap().to_string();

        // A route that cannot run: the CL task goes on, and says why it was not switched.
        window
            .ok(
                "terminal.send",
                json!({ "terminalId": id, "text": "limit 一回目" }),
            )
            .await;
        let failed = terminal_where(&mut window, "the refused switch", |terminal| {
            terminal["usageFallbackError"].is_string()
        })
        .await;
        assert_eq!(failed["usageFallbackError"], "モデルを選び直してください");
        assert!(failed["fallbackTo"].is_null(), "{failed}");

        let patch = json!({ "patch": {
            "usageFallbackRoutes": routes(SECOND), "usageFallbackRoutesBase": routes(gone) } });
        window.ok("settings.update", patch).await;
        script.play([Step::Text("続きをやりました")]);
        window.events.clear();
        window
            .ok(
                "terminal.send",
                json!({ "terminalId": id, "text": "limit 二回目" }),
            )
            .await;
        let source = terminal_where(&mut window, "the switch", |terminal| {
            terminal["id"] == id.as_str() && terminal["fallbackTo"].is_object()
        })
        .await;
        assert_eq!(source["fallbackTo"]["kind"], "thread");
        assert!(source["usageFallbackError"].is_null(), "{source}");
        let target = source["fallbackTo"]["id"].as_str().unwrap().to_string();
        let turn = window.turn_ended(&target).await;
        assert_eq!(turn["status"], "done", "{turn}");
        let got = task_of(&mut window, &target).await;
        assert_eq!(got["thread"]["permissionMode"], "read-only");
        assert_eq!(got["thread"]["model"], SECOND);
        assert_eq!(
            got["thread"]["usageFallbackFrom"],
            json!({ "kind": "terminal", "id": id })
        );
        assert!(got["thread"]["usageFallbackPending"].is_null(), "{got}");
        let first = &got["turns"][0];
        assert_eq!(first["usageFallback"]["sourceTerminalId"], id.as_str());
        assert!(first["usageFallbackRoutes"].is_null(), "{first}");
        let said = first["user"]["text"].as_str().unwrap();
        assert!(said.contains("User: limit 二回目"), "{said}");
        assert!(said.contains("Claude Codeから切り替わりました。"), "{said}");
        assert_eq!(script.requests().len(), 1);

        // The source stays where its work went.
        let refused = window
            .request("terminal.restart", json!({ "terminalId": id }))
            .await
            .unwrap_err();
        assert_eq!(
            refused,
            "このタスクは切り替え済みです。切り替え先で続けてください"
        );
        running.stop().await.unwrap();
    }
}
