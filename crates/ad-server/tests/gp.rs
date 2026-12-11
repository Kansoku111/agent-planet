//! GP through the WebSocket, with ad-codex's scripted app-server (Node) instead of Codex:
//! no model, no network and no sign-in files.

mod common;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ad_codex::{CODEX_VERSION, Program};
use ad_config::model_value::model_value;
use ad_core::{
    AssistantMessage, CancellationToken, ContentBlock, Context, Message, ModelRef, Provider,
    StopReason, StreamEvent, StreamOptions, Usage,
};
use ad_server::backend::BackendOptions;
use ad_server::builtin_mcp::mcp_config;
use ad_server::gp::grant_image_server;
use ad_server::server::Running;
use ad_server::setup::{Selection, Setup};
use async_trait::async_trait;
use common::{Folder, Opened, TOKEN, Window, services_at, start_server};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};

const FAKE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../ad-codex/tests/fake/app-server.mjs"
);
const IMAGE_TOOL: &str = "mcp__imagegen__generate_image";
/// A 1×1 PNG's first bytes are enough for an attachment.
const PNG: &str = "iVBORw0KGgo=";

/// The scripted app-server of one test: what it is told and what it was sent.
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

    fn control(&self, value: Value) {
        std::fs::write(&self.control, value.to_string()).unwrap();
    }

    fn backend(&self, opened: Opened) -> BackendOptions {
        let program = Program {
            path: "node".into(),
            args: [
                FAKE.to_string(),
                "--log".into(),
                self.log.to_string_lossy().into_owned(),
                "--control".into(),
                self.control.to_string_lossy().into_owned(),
            ]
            .to_vec(),
        };
        let mut backend = services_at("http://127.0.0.1:9", opened);
        backend.codex = Some(Arc::new(move || Ok(program.clone())));
        backend
    }

    fn entries(&self) -> Vec<Value> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    /// The parameters of the app's requests of `method`.
    fn sent(&self, method: &str) -> Vec<Value> {
        self.entries()
            .into_iter()
            .filter(|entry| entry["in"]["method"] == method)
            .map(|entry| entry["in"]["params"].clone())
            .collect()
    }
}

async fn start(folder: &Folder, fake: &Fake, setup: Option<Arc<dyn Setup>>) -> (Running, Window) {
    let backend = fake.backend(Opened::default());
    let running = start_server(folder, "s", TOKEN, backend, setup).await;
    let window = Window::open(&running).await;
    (running, window)
}

fn workspace(folder: &Folder) -> PathBuf {
    let path = folder.0.join("work");
    std::fs::create_dir_all(&path).unwrap();
    path
}

async fn event(window: &mut Window, name: &str, found: impl Fn(&Value) -> bool) -> Value {
    window
        .wait_for(name, |frame| frame["event"] == name && found(frame))
        .await
}

/// The turn of `task` once it is over.
async fn ended(window: &mut Window, task: &str) -> Value {
    let frame = event(window, "codexTurn", |frame| {
        frame["taskId"] == task && frame["turn"]["status"] != "running"
    })
    .await;
    frame["turn"].clone()
}

async fn send(window: &mut Window, task: &str, text: &str) {
    window.events.clear();
    let reply = window
        .ok("codex.task.send", json!({ "taskId": task, "text": text }))
        .await;
    assert_eq!(reply, json!({ "sent": true }));
}

/// The first pending request of `task` other than `answered`.
async fn pending(window: &mut Window, task: &str, answered: &str) -> Value {
    for _ in 0..500 {
        let reply = window
            .ok("codex.task.permissions", json!({ "taskId": task }))
            .await;
        if let Some(first) = reply["permissions"].as_array().unwrap().first()
            && first["requestId"] != answered
        {
            return first.clone();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no request of {task}");
}

fn said(turn: &Value) -> String {
    turn["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "agent")
        .filter_map(|item| item["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn gp_prices_gpt_6_2_without_a_chatgpt_connection() {
    let folder = Folder::new();
    let fake = Fake::new(&folder);
    fake.control(json!({"models": [{
        "id": "gpt-6.2-sol", "model": "gpt-6.2-sol", "displayName": "GPT-6.2 Sol", "isDefault": true,
        "defaultReasoningEffort": "medium", "supportedReasoningEfforts": [{"reasoningEffort": "medium"}],
    }]}));
    let (running, mut window) = start(&folder, &fake, None).await;
    window.ok("codex.models", json!({})).await;
    let created = window
        .ok("codex.task.create", json!({
            "workspace": workspace(&folder), "model": "gpt-6.2-sol", "permissionMode": "read-only",
        }))
        .await;
    let task = created["task"]["id"].as_str().unwrap();
    send(&mut window, task, "hello").await;
    let turn = ended(&mut window, task).await;
    let score = &turn["usage"]["score"];
    assert_eq!(score["priced"], 1, "{turn}");
    assert_eq!(score["unpriced"], 0);
    // 800 uncached + 200 cached input, and 100 output tokens (including reasoning).
    assert!((score["points"].as_f64().unwrap() - 1.31).abs() < 1e-9);
    assert!(turn["usage"]["cost"].is_null());
    running.stop().await.unwrap();
}

#[tokio::test]
async fn gp_prices_a_model_from_the_kept_registry_rates() {
    let folder = Folder::new();
    let home = folder.paths().home;
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("openai-registry-prices.json"),
        json!({
            "models": {"gpt-next": {"input": 3, "output": 15, "cacheRead": 0.3, "cacheWrite": 3.75}},
            "checked": ["gpt-next"], "checkedAt": 1,
        })
        .to_string(),
    )
    .unwrap();
    let fake = Fake::new(&folder);
    fake.control(json!({"models": [{
        "id": "gpt-next", "model": "gpt-next", "displayName": "GPT Next", "isDefault": true,
        "defaultReasoningEffort": "medium", "supportedReasoningEfforts": [{"reasoningEffort": "medium"}],
    }]}));
    let (running, mut window) = start(&folder, &fake, None).await;
    window.ok("codex.models", json!({})).await;
    let created = window
        .ok(
            "codex.task.create",
            json!({
                "workspace": workspace(&folder), "model": "gpt-next", "permissionMode": "read-only",
            }),
        )
        .await;
    let task = created["task"]["id"].as_str().unwrap();
    send(&mut window, task, "hello").await;
    let turn = ended(&mut window, task).await;
    let score = &turn["usage"]["score"];
    assert_eq!(score["priced"], 1, "{turn}");
    // 800 uncached + 200 cached input, and 100 output tokens.
    assert!((score["points"].as_f64().unwrap() - 1.98).abs() < 1e-9);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_gp_task_the_restart_cut_off_continues_by_itself() {
    use ad_server::ops::update::resume::{self, Cut, Kind};

    let folder = Folder::new();
    let fake = Fake::new(&folder);
    let (running, mut window) = start(&folder, &fake, None).await;
    let created = window
        .ok(
            "codex.task.create",
            json!({ "workspace": workspace(&folder) }),
        )
        .await;
    let task = created["task"]["id"].as_str().unwrap().to_string();
    send(&mut window, &task, "wait").await;
    event(&mut window, "codexTurn", |frame| {
        frame["taskId"] == task.as_str() && said(&frame["turn"]) == "waiting"
    })
    .await;
    assert_eq!(
        resume::working(&running.app),
        vec![Cut {
            kind: Kind::Codex,
            id: task.clone()
        }]
    );
    resume::record(&running.app);
    running.stop().await.unwrap();

    let cut = resume::take(&folder.paths().home, true);
    let (running, mut window) = start(&folder, &fake, None).await;
    window.events.clear();
    resume::continue_all(running.app.clone(), cut).await;
    let turn = ended(&mut window, &task).await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert_eq!(turn["user"]["text"], resume::TEXT);
    assert_eq!(said(&turn), "Hello from the fake.");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn gp_tasks_run_over_the_socket() {
    let folder = Folder::new();
    let fake = Fake::new(&folder);
    let work = workspace(&folder);
    let (running, mut window) = start(&folder, &fake, None).await;

    let hello = window.hello.clone();
    assert_eq!(hello["codexTasks"], json!([]));
    assert_eq!(hello["codexModels"], json!([]));
    assert_eq!(hello["codexLogin"], json!({ "phase": "idle" }));
    assert_eq!(hello["chatgptUsage"]["status"], "signed-out");
    assert_eq!(hello["accounts"]["codex"]["signedIn"], false);
    assert_eq!(hello["updates"]["codex"]["installed"], CODEX_VERSION);
    // Without an earlier sign-in, opening the app and asking for the allowance start nothing.
    let usage = window.ok("chatgpt.usage", json!({ "maxAgeMs": 0 })).await;
    assert_eq!(usage["usage"]["status"], "signed-out");
    assert!(fake.entries().is_empty(), "{:?}", fake.entries());

    let listed = window.ok("codex.models", json!({})).await;
    let ids: Vec<&str> = listed["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|model| model["id"].as_str())
        .collect();
    assert_eq!(ids, ["gpt-6-luna", "gpt-6.1-sol"]);
    let models = event(&mut window, "codexModels", |frame| {
        frame["models"].as_array().is_some_and(|m| m.len() == 2)
    })
    .await;
    assert_eq!(models["models"][0]["defaultEffort"], "medium");
    let catalog = window.ok("state.get", json!({})).await;
    let luna = catalog["catalog"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["value"] == "codex:gpt-6-luna")
        .expect("Codex models are in the catalog");
    assert_eq!(luna["provider"], "codex");
    assert_eq!(
        catalog["catalog"]["effortsByModel"]["codex:gpt-6-luna"][0],
        json!({ "value": "low", "name": "low" })
    );

    window.events.clear();
    let created = window
        .ok(
            "codex.task.create",
            json!({
                "workspace": work.to_string_lossy(), "model": "gpt-6-luna", "effort": "low",
                "permissionMode": "workspace-write",
            }),
        )
        .await;
    let task = created["task"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["task"]["state"], "idle");
    assert!(created["task"].get("accountKey").is_none(), "{created}");
    event(&mut window, "codexTask", |frame| {
        frame["task"]["id"] == task.as_str()
    })
    .await;
    let settings = event(&mut window, "settings", |frame| {
        frame["settings"]["codexDefaults"].is_object()
    })
    .await;
    assert_eq!(
        settings["settings"]["codexDefaults"],
        json!({ "model": "gpt-6-luna", "effort": "low", "permissionMode": "workspace-write" })
    );
    let workspaces = settings["settings"]["workspaces"].as_array().unwrap();
    assert_eq!(workspaces[0], created["task"]["workspace"]);

    // The next task starts the same way, and choosing nothing changes nothing.
    let second = window
        .ok(
            "codex.task.create",
            json!({ "workspace": work.to_string_lossy() }),
        )
        .await;
    assert_eq!(second["task"]["model"], "gpt-6-luna");
    assert_eq!(second["task"]["effort"], "low");

    let picture = window
        .ok(
            "attachment.add",
            json!({ "name": "a.png", "mimeType": "image/png", "data": PNG }),
        )
        .await;
    for (images, refusal) in [
        (
            json!([{ "file": "../secret.png" }]),
            "添付画像の参照が不正です",
        ),
        (
            json!([{ "file": "0a0a.png" }]),
            "添付画像が見つからないか、サイズが不正です",
        ),
        (
            json!(vec![picture.clone(); 21]),
            "画像は20件以内で指定してください",
        ),
    ] {
        let refused = window
            .request(
                "codex.task.send",
                json!({ "taskId": task, "text": "hello", "images": images }),
            )
            .await
            .unwrap_err();
        assert_eq!(refused, refusal);
    }
    assert!(fake.sent("turn/start").is_empty());

    window.events.clear();
    window
        .ok(
            "codex.task.send",
            json!({ "taskId": task, "text": "hello there", "images": [picture] }),
        )
        .await;
    let turn = ended(&mut window, &task).await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert_eq!(said(&turn), "Hello from the fake.");
    let notice = event(&mut window, "notify", |frame| frame["status"] == "done").await;
    assert_eq!(notice["kind"], "codex");
    assert_eq!(notice["taskId"], task.as_str());
    assert_eq!(notice["title"], "hello there");
    let input = fake.sent("turn/start")[0]["input"].to_string();
    assert!(input.contains(picture["file"].as_str().unwrap()), "{input}");

    let got = window.ok("codex.task.get", json!({ "taskId": task })).await;
    assert_eq!(got["task"]["status"], "done");
    assert_eq!(got["turns"].as_array().unwrap().len(), 1);
    assert_eq!(got["permissions"], json!([]));
    let skills = window.ok("codex.skills", json!({ "taskId": task })).await;
    let names: Vec<&str> = skills["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|skill| skill["name"].as_str())
        .collect();
    assert_eq!(names, ["alpha", "review"]);

    // Approvals.
    send(&mut window, &task, "approve it").await;
    event(&mut window, "notify", |frame| frame["status"] == "approval").await;
    let command = pending(&mut window, &task, "").await;
    assert_eq!(command["kind"], "command");
    let command_id = command["requestId"].as_str().unwrap();
    let reply = window
        .ok(
            "codex.task.respond",
            json!({ "taskId": task, "requestId": command_id, "decision": "accept" }),
        )
        .await;
    assert_eq!(reply, json!({ "accepted": true }));
    let file = pending(&mut window, &task, command_id).await;
    assert_eq!(file["kind"], "file");
    window
        .ok(
            "codex.task.respond",
            json!({ "taskId": task, "requestId": file["requestId"], "decision": "decline" }),
        )
        .await;
    let turn = ended(&mut window, &task).await;
    assert!(
        said(&turn).contains(r#"[{"decision":"accept"},{"decision":"decline"}]"#),
        "{turn}"
    );

    // A question.
    send(&mut window, &task, "question please").await;
    let question = pending(&mut window, &task, "").await;
    assert_eq!(question["kind"], "user-input");
    window
        .ok(
            "codex.task.answer",
            json!({
                "taskId": task, "requestId": question["requestId"],
                "answers": { "color": { "answers": ["blue"] }, "name": { "answers": ["Ao"] } },
            }),
        )
        .await;
    let turn = ended(&mut window, &task).await;
    assert!(
        said(&turn).contains(r#""color":{"answers":["blue"]}"#),
        "{turn}"
    );

    // A message to a running task steers its turn.
    send(&mut window, &task, "steer me").await;
    event(&mut window, "codexTurn", |frame| {
        frame["turn"].to_string().contains("waiting for more")
    })
    .await;
    send(&mut window, &task, "more words").await;
    let turn = ended(&mut window, &task).await;
    assert!(said(&turn).contains("steered: more words"), "{turn}");
    assert_eq!(fake.sent("turn/steer").len(), 1);

    // Stopping.
    send(&mut window, &task, "wait here").await;
    event(&mut window, "codexTurn", |frame| {
        frame["turn"].to_string().contains("waiting")
    })
    .await;
    let stopped = window
        .ok("codex.task.stop", json!({ "taskId": task }))
        .await;
    assert_eq!(stopped["task"]["status"], "stopped");
    event(&mut window, "notify", |frame| {
        frame["status"] == "cancelled"
    })
    .await;

    // Another model than the chosen one stops the turn.
    send(&mut window, &task, "reroute now").await;
    let turn = ended(&mut window, &task).await;
    assert_eq!(turn["status"], "error", "{turn}");
    assert!(
        turn["error"]["message"]
            .as_str()
            .unwrap()
            .contains("gpt-other"),
        "{turn}"
    );

    let renamed = window
        .ok(
            "codex.task.update",
            json!({ "taskId": task, "title": "renamed", "pinned": true }),
        )
        .await;
    assert_eq!(renamed["task"]["title"], "renamed");
    window
        .ok(
            "codex.task.update",
            json!({ "taskId": task, "effort": "high" }),
        )
        .await;
    let state = window.ok("state.get", json!({})).await;
    assert_eq!(state["settings"]["codexDefaults"]["effort"], "high");

    // What was saved comes back with the next server.
    running.stop().await.unwrap();
    let (running, mut window) = start(&folder, &fake, None).await;
    let tasks = window.hello["codexTasks"].as_array().unwrap().clone();
    assert_eq!(tasks.len(), 2);
    assert!(
        tasks
            .iter()
            .any(|entry| entry["title"] == "renamed" && entry["pinned"] == true),
        "{tasks:?}"
    );
    assert_eq!(window.hello["app"]["notices"], json!([]));

    window.events.clear();
    let removed = window
        .ok("codex.task.remove", json!({ "taskId": task }))
        .await;
    assert_eq!(removed, json!({ "removed": true }));
    event(&mut window, "codexTaskRemoved", |frame| {
        frame["taskId"] == task.as_str()
    })
    .await;
    let gone = window
        .request("codex.task.get", json!({ "taskId": task }))
        .await
        .unwrap_err();
    assert_eq!(gone, "Codex タスクが見つかりません");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn tasks_the_old_teams_left_are_only_kept() {
    let folder = Folder::new();
    let fake = Fake::new(&folder);
    let home = folder.paths().home;
    std::fs::create_dir_all(home.join("codex-tasks")).unwrap();
    std::fs::write(
        home.join("codex-tasks.json"),
        r#"["child","leader","hidden","broken"]"#,
    )
    .unwrap();
    let record = |id: &str, extra: Value| {
        let mut record = json!({
            "id": id, "title": id, "workspace": folder.0.to_string_lossy(),
            "permissionMode": "read-only", "status": "idle", "createdAt": 1, "updatedAt": 1,
            "turns": [],
        });
        record
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let file = home.join("codex-tasks").join(format!("{id}.json"));
        std::fs::write(file, record.to_string()).unwrap();
    };
    record("child", json!({ "team": { "id": "t", "childId": "c" } }));
    record("leader", json!({ "team": { "id": "t", "role": "leader" } }));
    record("hidden", json!({ "subagent": { "owner": "x" } }));
    std::fs::write(home.join("codex-tasks/broken.json"), "{").unwrap();

    let (running, mut window) = start(&folder, &fake, None).await;
    let listed: Vec<&str> = window.hello["codexTasks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|task| task["id"].as_str())
        .collect();
    assert_eq!(listed.len(), 2, "{listed:?}");
    let notices = window.hello["app"]["notices"].to_string();
    assert!(notices.contains("broken.json"), "{notices}");

    for (method, params, refusal) in [
        (
            "codex.task.send",
            json!({ "taskId": "child", "text": "hi" }),
            "この担当はチームの画面から操作してください",
        ),
        (
            "codex.task.stop",
            json!({ "taskId": "child" }),
            "この担当はチームの画面から停止してください",
        ),
        (
            "codex.task.update",
            json!({ "taskId": "child", "title": "x" }),
            "チームの担当設定はここでは変更できません",
        ),
        (
            "codex.task.update",
            json!({ "taskId": "leader", "effort": "low" }),
            "チームの実行設定はチーム設定から変更してください",
        ),
        (
            "codex.task.remove",
            json!({ "taskId": "child" }),
            "この担当はチームの画面から操作してください",
        ),
    ] {
        let error = window.request(method, params).await.unwrap_err();
        assert_eq!(error, refusal, "{method}");
    }
    window
        .ok("codex.task.remove", json!({ "taskId": "leader" }))
        .await;
    assert!(fake.entries().is_empty(), "nothing needed Codex");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn signing_in_to_codex_and_out() {
    let folder = Folder::new();
    let fake = Fake::new(&folder);
    fake.control(json!({ "signedIn": false, "completeLogin": 150 }));
    let opened = Opened::default();
    let backend = fake.backend(opened.clone());
    let running = start_server(&folder, "s", TOKEN, backend, None).await;
    let mut window = Window::open(&running).await;

    let state = window.ok("state.get", json!({})).await;
    assert_ne!(state["accounts"]["codex"]["signedIn"], true);
    window.events.clear();
    let started = window
        .ok("codex.login", json!({ "method": "browser" }))
        .await;
    assert_eq!(started["codexLogin"]["phase"], "browser", "{started}");
    event(&mut window, "codexLogin", |frame| {
        frame["codexLogin"]["phase"] == "done"
    })
    .await;
    assert_eq!(*opened.lock().unwrap(), ["https://auth.example/authorize"]);
    event(&mut window, "accounts", |frame| {
        frame["accounts"]["codex"]["signedIn"] == true
    })
    .await;
    let usage = event(&mut window, "chatgptUsage", |frame| {
        frame["usage"]["status"] == "ok"
    })
    .await;
    assert_eq!(usage["usage"]["plan"], "plus");
    // The account's models join the catalog by themselves.
    event(&mut window, "catalog", |frame| {
        frame["catalog"].to_string().contains("codex:gpt-6.1-sol")
    })
    .await;
    let second = Window::open(&running).await;
    assert_eq!(
        second.hello["accounts"]["codex"]["email"],
        "user@example.com"
    );
    assert_eq!(second.hello["codexModels"].as_array().unwrap().len(), 2);
    assert!(!second.hello.to_string().contains("auth.example"));

    window.events.clear();
    let signed_out = window.ok("codex.logout", json!({})).await;
    assert_eq!(signed_out["accounts"]["codex"]["signedIn"], false);
    event(&mut window, "accounts", |frame| {
        frame["accounts"]["codex"]["signedIn"] == false
    })
    .await;
    let usage = window.ok("chatgpt.usage", json!({})).await;
    assert_eq!(usage["usage"]["status"], "signed-out");

    // The device code goes to the window; cancelling ends the attempt.
    fake.control(json!({ "signedIn": false }));
    let device = window
        .ok("codex.login", json!({ "method": "device" }))
        .await;
    assert_eq!(device["codexLogin"]["userCode"], "ABCD-1234");
    window.events.clear();
    window.ok("codex.cancel", json!({})).await;
    let state = window.ok("state.get", json!({})).await;
    assert_eq!(state["codexLogin"], json!({ "phase": "idle" }));
    running.stop().await.unwrap();
}

// ------------------------------------------- generate_image in an ordinary task

/// An ordinary task's model: asks for a picture when told to, and answers.
#[derive(Default)]
struct Painter {
    calls: Mutex<VecDeque<Value>>,
    /// The tools offered with each request.
    offered: Mutex<Vec<Vec<String>>>,
}

#[async_trait]
impl Provider for Painter {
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
        let names = context.tools.iter().map(|tool| tool.name.clone()).collect();
        self.offered.lock().unwrap().push(names);
        let answered = matches!(context.messages.last(), Some(Message::ToolResult(_)));
        let call = (!answered)
            .then(|| self.calls.lock().unwrap().pop_front())
            .flatten();
        let (block, stop_reason) = match call {
            Some(arguments) => (
                ContentBlock::ToolCall {
                    id: "call-1".into(),
                    name: IMAGE_TOOL.into(),
                    arguments,
                },
                StopReason::ToolUse,
            ),
            None => (ContentBlock::text("done"), StopReason::Stop),
        };
        let message = AssistantMessage {
            content: vec![block],
            provider: "local-llm".into(),
            model: "painter".into(),
            usage: Usage {
                input: 100,
                output: 10,
                ..Usage::default()
            },
            stop_reason,
            error: None,
            provider_state: None,
            timestamp: ad_core::now_ms(),
        };
        Ok(futures::stream::iter([StreamEvent::Start, StreamEvent::Done { message }]).boxed())
    }
}

struct PainterSetup(Arc<Painter>);

impl Setup for PainterSetup {
    fn catalog(&self) -> Value {
        json!({ "providers": {}, "effortsByModel": {}, "fallbackEfforts": [], "models": [] })
    }

    fn select(&self, _model: &str, _effort: &str) -> anyhow::Result<Selection> {
        Ok(Selection {
            provider: self.0.clone(),
            model: ModelRef {
                provider: "local-llm".into(),
                id: "painter".into(),
                reasoning: None,
                context_window: 100_000,
                max_output: 0,
                supports_images: false,
            },
            price: None,
        })
    }
}

async fn paint(window: &mut Window, work: &Path) -> (String, Value) {
    window.events.clear();
    let created = window
        .ok(
            "thread.create",
            json!({
                "workspace": work.to_string_lossy(),
                "model": model_value("local-llm", "painter"), "effort": "low",
                "permissionMode": "read-only", "text": "draw", "images": [],
                "createId": uuid::Uuid::new_v4().to_string(),
            }),
        )
        .await;
    let thread = created["thread"]["id"].as_str().unwrap().to_string();
    let turn = window.turn_ended(&thread).await;
    (thread, turn)
}

#[tokio::test]
async fn ordinary_tasks_draw_pictures_with_the_codex_account() {
    let folder = Folder::new();
    let fake = Fake::new(&folder);
    let work = workspace(&folder);
    let painter = Arc::new(Painter::default());
    painter
        .calls
        .lock()
        .unwrap()
        .push_back(json!({ "prompt": "a red fox" }));
    let setup: Arc<dyn Setup> = Arc::new(PainterSetup(painter.clone()));
    let (running, mut window) = start(&folder, &fake, Some(setup)).await;

    let (thread, turn) = paint(&mut window, &work).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let tool = turn["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "tool")
        .unwrap();
    assert_eq!(tool["name"], IMAGE_TOOL, "{tool}");
    assert_eq!(tool["status"], "completed", "{tool}");
    let output = tool["output"].as_str().unwrap();
    assert!(
        output.starts_with("Saved the image to generated-images/a-red-fox.png ("),
        "{output}"
    );
    assert!(work.join("generated-images/a-red-fox.png").is_file());
    let preview = output
        .lines()
        .find_map(|line| line.strip_prefix("[agent-desk-preview] "))
        .expect("a preview for the task view");
    let preview = folder.paths().attachments.join(preview);
    assert!(preview.is_file());
    assert!(painter.offered.lock().unwrap()[0].contains(&IMAGE_TOOL.to_string()));
    assert_eq!(fake.sent("thread/start")[0]["sandbox"], "read-only");
    // The picture used the account's allowance, which is read again after the turn.
    event(&mut window, "chatgptUsage", |frame| {
        frame["usage"]["status"] == "ok"
    })
    .await;

    // The preview goes with the task; the picture in the workspace stays.
    window
        .ok("thread.remove", json!({ "threadId": thread }))
        .await;
    assert!(!preview.exists());
    assert!(work.join("generated-images/a-red-fox.png").is_file());

    window
        .ok(
            "settings.update",
            json!({ "patch": { "imageTool": false } }),
        )
        .await;
    let before = painter.offered.lock().unwrap().len();
    painter
        .calls
        .lock()
        .unwrap()
        .push_back(json!({ "prompt": "another fox" }));
    let (_, turn) = paint(&mut window, &work).await;
    let offered = painter.offered.lock().unwrap()[before].clone();
    assert!(!offered.contains(&IMAGE_TOOL.to_string()), "{offered:?}");
    // A call from habit finds no tool, and nothing is drawn.
    assert!(
        !work.join("generated-images/another-fox.png").exists(),
        "{turn}"
    );
    assert_eq!(fake.sent("thread/start").len(), 1);
    running.stop().await.unwrap();
}

// ------------------------------------------- generate_image for agents of their own

#[tokio::test]
async fn agents_with_their_own_programs_draw_over_mcp() {
    let folder = Folder::new();
    let fake = Fake::new(&folder);
    let work = workspace(&folder);
    let (running, mut window) = start(&folder, &fake, None).await;
    let app = running.app.clone();

    let (grant, spec) = grant_image_server(&app, work.clone()).unwrap().unwrap();
    assert_eq!(spec.name, "imagegen");
    assert!(spec.tool_timeout.unwrap() > ad_codex::images::TURN_TIMEOUT);
    let cancel = CancellationToken::new();
    let client = ad_mcp::McpServer::start(mcp_config(spec), &cancel)
        .await
        .unwrap();
    let listed: Vec<String> = client
        .tools()
        .iter()
        .map(|tool| tool.public_name.clone())
        .collect();
    assert_eq!(listed, [IMAGE_TOOL]);
    let result = client
        .call_tool(
            "generate_image",
            json!({ "prompt": "a blue bird" }),
            &cancel,
        )
        .await
        .unwrap();
    let said = result["content"][0]["text"].as_str().unwrap();
    assert!(
        said.starts_with("Saved the image to generated-images/a-blue-bird.png ("),
        "{result}"
    );
    assert!(work.join("generated-images/a-blue-bird.png").is_file());

    // Switched off, a call says so and the next agent gets no server.
    window
        .ok(
            "settings.update",
            json!({ "patch": { "imageTool": false } }),
        )
        .await;
    let refused = client
        .call_tool(
            "generate_image",
            json!({ "prompt": "another bird" }),
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(refused["isError"], true, "{refused}");
    assert!(!work.join("generated-images/another-bird.png").exists());
    assert!(grant_image_server(&app, work.clone()).unwrap().is_none());

    assert!(app.builtin_mcp.http.revoke(&grant.id));
    client.shutdown().await;
    running.stop().await.unwrap();
}
