//! AGY tasks through the WebSocket, with the fake claude playing `agy acp`. The user's own agy
//! is never run: it would use their plan.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use common::{Folder, TOKEN, Window, claude_options, config, offline, start_config};
use serde_json::{Value, json};

fn fake_agy() -> PathBuf {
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
        "{} is missing: run `cargo test -p ad-server`",
        fake.display()
    );
    fake
}

async fn start(folder: &Folder) -> (ad_server::server::Running, Window) {
    let desktop = Arc::new(common::FakeDesktop::default());
    let mut config = config(folder, "s", TOKEN, offline(), None, desktop);
    let log = folder.0.join("agy.jsonl").to_string_lossy().into_owned();
    config.claude = claude_options(folder, Some(fake_agy()), &[("FAKE_CLAUDE_LOG", &log)]);
    let running = start_config(config).await;
    let window = Window::open(&running).await;
    (running, window)
}

/// The last `agyTurn` of a task that `done` accepts.
async fn turn(window: &mut Window, task: &str, done: impl Fn(&Value) -> bool) -> Value {
    let frame = window
        .wait_for("an AGY turn", |frame| {
            frame["event"] == "agyTurn" && frame["taskId"] == task && done(&frame["turn"])
        })
        .await;
    frame["turn"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agy_task_runs_asks_and_comes_back() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let (running, mut window) = start(&folder).await;
    assert_eq!(window.hello["agyTasks"], json!([]));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while running.app.agy.models().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "agy's models");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let refused = window
        .request(
            "agy.task.create",
            json!({ "workspace": work, "model": "gemini-gone" }),
        )
        .await
        .unwrap_err();
    assert!(refused.contains("gemini-gone"), "{refused}");
    let refused = window
        .request(
            "agy.task.create",
            json!({ "workspace": work, "mode": "yolo" }),
        )
        .await
        .unwrap_err();
    assert_eq!(refused, "AGY のモードが不正です");
    let created = window
        .ok(
            "agy.task.create",
            json!({ "workspace": work, "model": "gemini-test-low" }),
        )
        .await;
    let task = created["task"]["id"].as_str().unwrap().to_string();
    assert_eq!(created["task"]["model"], "gemini-test-low");
    assert_eq!(created["task"]["mode"], "default");

    window
        .ok("agy.task.send", json!({ "taskId": task, "text": "hello" }))
        .await;
    let ended = |text: &'static str| {
        move |turn: &Value| turn["status"] == "done" && turn["user"]["text"] == text
    };
    let done = turn(&mut window, &task, ended("hello")).await;
    assert_eq!(done["items"][0]["text"], "echo: hello");

    // A question of AGY's is answered on the ordinary tasks' card.
    window
        .ok("agy.task.send", json!({ "taskId": task, "text": "ask me" }))
        .await;
    let asked = turn(&mut window, &task, |turn| {
        turn["items"][0]["permission"].is_object()
    })
    .await;
    let request = asked["items"][0]["permission"]["requestId"].clone();
    window
        .ok(
            "permission.respond",
            json!({ "requestId": request, "optionId": "allow" }),
        )
        .await;
    let done = turn(&mut window, &task, ended("ask me")).await;
    assert_eq!(done["items"][0]["decision"], "allowed");
    assert!(done.to_string().contains("allowed"));

    let got = window.ok("agy.task.get", json!({ "taskId": task })).await;
    assert_eq!(got["turns"].as_array().unwrap().len(), 2);
    assert_eq!(got["task"]["title"], "hello");
    window
        .ok(
            "agy.task.update",
            json!({ "taskId": task, "pinned": true, "mode": "plan" }),
        )
        .await;
    running.stop().await.unwrap();

    // The task and its session are there after a restart.
    let (running, mut window) = start(&folder).await;
    let listed = &window.hello["agyTasks"][0];
    assert_eq!(listed["pinned"], true);
    assert_eq!(listed["mode"], "plan");
    window
        .ok("agy.task.send", json!({ "taskId": task, "text": "again" }))
        .await;
    turn(&mut window, &task, |turn| {
        turn["status"] == "done" && turn["user"]["text"] == "again"
    })
    .await;
    let log = std::fs::read_to_string(folder.0.join("agy.jsonl")).unwrap();
    assert!(log.contains("session/resume"), "{log}");
    window
        .ok("agy.task.remove", json!({ "taskId": task }))
        .await;
    window
        .wait_for("the removal", |frame| frame["event"] == "agyTaskRemoved")
        .await;
    running.stop().await.unwrap();
}

/// `agy.task.create` in `work` with `extra`'s choices; the task it made.
async fn create(window: &mut Window, work: &Path, extra: Value) -> Value {
    let mut params = json!({ "workspace": work });
    params.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    window.ok("agy.task.create", params).await["task"].clone()
}

/// A new AG task starts with the model (and so the level) and the mode last chosen, in a new
/// task or an open one; a saved model AGY no longer lists stays as chosen, never swapped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_agy_task_starts_as_the_last_one_was_set() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let (running, mut window) = start(&folder).await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while running.app.agy.models().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "agy's models");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(window.hello["settings"]["agyDefaults"], Value::Null);
    let saved = || serde_json::to_value(&running.app.backend.settings.get().agy_defaults).unwrap();

    // Nothing chosen yet: AGY's own model and the asking mode, and nothing is saved.
    let first = create(&mut window, &work, json!({})).await;
    assert_eq!((first["model"].clone(), first["mode"].clone()), (Value::Null, json!("default")));
    assert_eq!(saved(), json!({ "model": null, "mode": null }));

    let chosen = create(&mut window, &work, json!({ "model": "gemini-test-high", "mode": "auto" })).await;
    assert_eq!(saved(), json!({ "model": "gemini-test-high", "mode": "auto" }));
    let next = create(&mut window, &work, json!({})).await;
    assert_eq!((next["model"].clone(), next["mode"].clone()), (json!("gemini-test-high"), json!("auto")));
    // Choosing nothing changed nothing.
    assert_eq!(saved(), json!({ "model": "gemini-test-high", "mode": "auto" }));

    // A change in an open task is the next one's start too, each part on its own.
    let id = chosen["id"].as_str().unwrap();
    window.ok("agy.task.update", json!({ "taskId": id, "model": "gemini-test-low" })).await;
    assert_eq!(saved(), json!({ "model": "gemini-test-low", "mode": "auto" }));
    window.ok("agy.task.update", json!({ "taskId": id, "mode": "plan" })).await;
    assert_eq!(saved(), json!({ "model": "gemini-test-low", "mode": "plan" }));
    window.ok("agy.task.update", json!({ "taskId": id, "title": "renamed" })).await;
    assert_eq!(saved(), json!({ "model": "gemini-test-low", "mode": "plan" }));
    let next = create(&mut window, &work, json!({})).await;
    assert_eq!((next["model"].clone(), next["mode"].clone()), (json!("gemini-test-low"), json!("plan")));
    // Back to AGY's own choice.
    window.ok("agy.task.update", json!({ "taskId": id, "model": "" })).await;
    assert_eq!(saved(), json!({ "model": null, "mode": "plan" }));
    assert_eq!(create(&mut window, &work, json!({})).await["model"], Value::Null);

    // A model AGY no longer lists is kept, not replaced; its turn says why it cannot run.
    running
        .app
        .backend
        .settings
        .mutate(|settings| {
            settings.agy_defaults.as_mut().unwrap().model = Some("gemini-gone".into());
            Ok(())
        })
        .unwrap();
    let gone = create(&mut window, &work, json!({})).await;
    assert_eq!(gone["model"], "gemini-gone");
    let refused = window
        .request("agy.task.send", json!({ "taskId": gone["id"], "text": "hi" }))
        .await
        .unwrap_err();
    assert!(refused.contains("gemini-gone"), "{refused}");
    drop(window);
    running.stop().await.unwrap();
}
