//! AGY tasks through the WebSocket, with the fake claude playing `agy acp`. The user's own agy
//! is never run: it would use their plan.

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::StatusCode;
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
async fn models_loaded(running: &ad_server::server::Running) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while running.app.agy.models().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "agy's models");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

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
    models_loaded(&running).await;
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
    // A send before the model list is read is refused, and a busy machine got there first.
    models_loaded(&running).await;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agy_task_the_restart_cut_off_continues_by_itself() {
    use ad_server::ops::update::resume::{self, Cut, Kind};

    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let (running, mut window) = start(&folder).await;
    models_loaded(&running).await;
    let task = create(&mut window, &work, json!({ "model": "gemini-test-low" })).await;
    let task = task["id"].as_str().unwrap().to_string();
    window
        .ok("agy.task.send", json!({ "taskId": task, "text": "slow" }))
        .await;
    turn(&mut window, &task, |turn| turn["status"] == "running").await;
    assert_eq!(
        resume::working(&running.app),
        vec![Cut {
            kind: Kind::Agy,
            id: task.clone()
        }]
    );
    resume::record(&running.app);
    running.stop().await.unwrap();

    let cut = resume::take(&folder.paths().home, true);
    let (running, mut window) = start(&folder).await;
    models_loaded(&running).await;
    resume::continue_all(running.app.clone(), cut).await;
    let done = turn(&mut window, &task, |turn| {
        turn["status"] == "done" && turn["user"]["text"] == resume::TEXT
    })
    .await;
    assert_eq!(done["items"][0]["text"], format!("echo: {}", resume::TEXT));
    running.stop().await.unwrap();
}

/// `agy.task.create` in `work` with `extra`'s choices; the task it made.
async fn create(window: &mut Window, work: &Path, extra: Value) -> Value {
    let mut params = json!({ "workspace": work });
    params
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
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
    assert_eq!(
        (first["model"].clone(), first["mode"].clone()),
        (Value::Null, json!("default"))
    );
    assert_eq!(saved(), json!({ "model": null, "mode": null }));

    let chosen = create(
        &mut window,
        &work,
        json!({ "model": "gemini-test-high", "mode": "auto" }),
    )
    .await;
    assert_eq!(
        saved(),
        json!({ "model": "gemini-test-high", "mode": "auto" })
    );
    let next = create(&mut window, &work, json!({})).await;
    assert_eq!(
        (next["model"].clone(), next["mode"].clone()),
        (json!("gemini-test-high"), json!("auto"))
    );
    // Choosing nothing changed nothing.
    assert_eq!(
        saved(),
        json!({ "model": "gemini-test-high", "mode": "auto" })
    );

    // A change in an open task is the next one's start too, each part on its own.
    let id = chosen["id"].as_str().unwrap();
    window
        .ok(
            "agy.task.update",
            json!({ "taskId": id, "model": "gemini-test-low" }),
        )
        .await;
    assert_eq!(
        saved(),
        json!({ "model": "gemini-test-low", "mode": "auto" })
    );
    window
        .ok("agy.task.update", json!({ "taskId": id, "mode": "plan" }))
        .await;
    assert_eq!(
        saved(),
        json!({ "model": "gemini-test-low", "mode": "plan" })
    );
    window
        .ok(
            "agy.task.update",
            json!({ "taskId": id, "title": "renamed" }),
        )
        .await;
    assert_eq!(
        saved(),
        json!({ "model": "gemini-test-low", "mode": "plan" })
    );
    let next = create(&mut window, &work, json!({})).await;
    assert_eq!(
        (next["model"].clone(), next["mode"].clone()),
        (json!("gemini-test-low"), json!("plan"))
    );
    // Back to AGY's own choice.
    window
        .ok("agy.task.update", json!({ "taskId": id, "model": "" }))
        .await;
    assert_eq!(saved(), json!({ "model": null, "mode": "plan" }));
    assert_eq!(
        create(&mut window, &work, json!({})).await["model"],
        Value::Null
    );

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
        .request(
            "agy.task.send",
            json!({ "taskId": gone["id"], "text": "hi" }),
        )
        .await
        .unwrap_err();
    assert!(refused.contains("gemini-gone"), "{refused}");
    drop(window);
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_skills_list_and_send_from_the_task_workspace() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    for (root, name, description, body) in [
        (
            "work/.agents/skills",
            "native-skill",
            "Native",
            "native body",
        ),
        (
            "user/.gemini/config/skills",
            "global-skill",
            "Global",
            "global body",
        ),
        (
            "user/.codex/skills",
            "native-skill",
            "Shadowed",
            "shadowed body",
        ),
        (
            "user/.codex/skills",
            "shared-skill",
            "Shared",
            "shared body",
        ),
        ("other/.agents/skills", "other-skill", "Other", "other body"),
    ] {
        let directory = folder.0.join(root).join(name);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n"),
        )
        .unwrap();
    }
    let (running, mut window) = start(&folder).await;
    let id = create(&mut window, &work, json!({})).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let args = json!({ "taskId": id });
    let expected = json!({ "skills": [
        { "name": "global-skill", "description": "Global" },
        { "name": "native-skill", "description": "Native" },
        { "name": "shared-skill", "description": "Shared" }
    ] });
    for _ in 0..2 {
        assert_eq!(window.ok("agy.skills", args.clone()).await, expected);
    }
    let unknown = window
        .request(
            "agy.skills",
            json!({ "taskId": "missing", "workspace": work }),
        )
        .await
        .unwrap_err();
    assert_eq!(unknown, "AGY タスクが見つかりません");
    for text in [
        "/shared-skill do something",
        "/native-skill do something",
        "talk about /shared-skill",
    ] {
        window
            .ok("agy.task.send", json!({ "taskId": id, "text": text }))
            .await;
        let ended = turn(&mut window, &id, |value| {
            value["status"] == "done" && value["user"]["text"] == text
        })
        .await;
        assert_eq!(ended["user"]["text"], text);
    }
    let log = std::fs::read_to_string(folder.0.join("agy.jsonl")).unwrap();
    let prompts: Vec<_> = log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|line| line["acp"] == "session/prompt")
        .collect();
    assert_eq!(prompts.len(), 3);
    let first = &prompts[0]["params"]["prompt"];
    assert!(first[0]["text"].as_str().unwrap().contains("shared body"));
    assert_eq!(first[1]["text"], "/shared-skill do something");
    assert_eq!(
        prompts[1]["params"]["prompt"],
        json!([{ "type": "text", "text": "/native-skill do something" }])
    );
    assert_eq!(
        prompts[2]["params"]["prompt"],
        json!([{ "type": "text", "text": "talk about /shared-skill" }])
    );
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_version_is_visible_even_when_models_fail_and_is_checked_again_on_request() {
    let folder = Folder::new();
    let desktop = Arc::new(common::FakeDesktop::default());
    let mut config = config(&folder, "s", TOKEN, offline(), None, desktop);
    let mut claude = claude_options(&folder, Some(fake_agy()), &[("FAKE_AGY_MODELS_FAIL", "1")]);
    let installed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let find = claude.find_agy.clone();
    claude.find_agy = Arc::new({
        let installed = installed.clone();
        move |env| {
            installed
                .load(std::sync::atomic::Ordering::Relaxed)
                .then(|| find(env))
                .flatten()
        }
    });
    config.claude = claude;
    let running = start_config(config).await;
    let mut window = Window::open(&running).await;
    let failed = |frame: &Value| frame["event"] == "agyModels" && frame["status"] == "failed";
    if window.hello["agyStatus"] != "failed" {
        let frame = window.wait_for("the probe", failed).await;
        assert_eq!(frame["version"], "1.5.20");
    }
    let after_probe = Window::open(&running).await;
    assert_eq!(after_probe.hello["agyStatus"], "failed");
    assert_eq!(after_probe.hello["agyVersion"], "1.5.20");
    assert_eq!(after_probe.hello["agyModels"], json!([]));
    let task = create(&mut window, &folder.0, json!({})).await;
    assert_eq!(task["model"], Value::Null);

    let id = task["id"].as_str().unwrap();
    window
        .ok("agy.task.send", json!({ "taskId": id, "text": "hello" }))
        .await;
    turn(&mut window, id, |value| value["status"] == "done").await;
    assert!(running.app.agy.read_only_refusal().await.is_none());

    installed.store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(running.app.agy.read_only_refusal().await.is_some());
    assert_eq!(running.app.agy.view()["version"], "1.5.20");
    window.ok("updates.check", json!({})).await;
    let frame = window
        .wait_for("the recheck", |frame| {
            frame["event"] == "agyModels" && frame["status"] == "missing"
        })
        .await;
    assert_eq!(frame["version"], Value::Null);
    assert_eq!(frame["models"], json!([]));
    drop(after_probe);
    running.stop().await.unwrap();
}

/// npm and agy's release manifests on this PC; both answer 500 while `down`.
async fn serve_publishers(down: Arc<AtomicBool>) -> String {
    let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        let down = down.load(Ordering::Relaxed);
        async move {
            let version = match uri.path() {
                path if path.starts_with("/manifests/") => "1.5.21",
                "/@openai%2Fcodex/latest" => "999.0.0",
                _ => return (StatusCode::NOT_FOUND, String::new()),
            };
            if down {
                return (StatusCode::INTERNAL_SERVER_ERROR, String::new());
            }
            (StatusCode::OK, json!({ "version": version }).to_string())
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn newer_agy_and_codex_are_offered_and_agy_updates_from_the_settings() {
    let folder = Folder::new();
    let down = Arc::new(AtomicBool::new(false));
    let origin = serve_publishers(down.clone()).await;
    let installed = folder.0.join("agy-version");
    let file = installed.to_string_lossy().into_owned();
    let mut claude = claude_options(
        &folder,
        Some(fake_agy()),
        &[("FAKE_AGY_VERSION_FILE", &file)],
    );
    claude.find_claude = Arc::new(|_| None);
    let desktop = Arc::new(common::FakeDesktop::default());
    let mut config = config(&folder, "s", TOKEN, offline(), None, desktop);
    config.claude = claude.clone();
    config.ops.update.claude = Some(claude);
    config.ops.update.npm_registry = origin.clone();
    config.ops.update.agy_manifests = origin;
    let running = start_config(config).await;
    let mut window = Window::open(&running).await;

    let checked = window.ok("updates.check", json!({})).await["updates"].clone();
    let offered = json!({
        "installed": "1.5.20", "available": "1.5.21", "error": null, "updating": false
    });
    assert_eq!(checked["agy"], offered, "{checked}");
    assert_eq!(checked["codex"]["installed"], ad_codex::CODEX_VERSION);
    assert_eq!(checked["codex"]["available"], "999.0.0", "{checked}");

    // A failed update says why and can be tried again.
    std::fs::write(installed.with_extension("fail"), "").unwrap();
    let failed = window.ok("updates.updateAgy", json!({})).await["updates"].clone();
    assert_eq!(
        failed["agy"]["error"],
        "更新に失敗しました: Error: failed to check for updates: failed to fetch manifest",
        "{failed}"
    );
    assert_eq!(failed["agy"]["available"], "1.5.21");
    assert_eq!(failed["agy"]["updating"], false);
    std::fs::remove_file(installed.with_extension("fail")).unwrap();

    std::fs::write(installed.with_extension("hold"), "").unwrap();
    let mut other = Window::open(&running).await;
    let (updated, ()) = tokio::join!(window.ok("updates.updateAgy", json!({})), async {
        other
            .wait_for("the update under way", |frame| {
                frame["event"] == "updates" && frame["updates"]["agy"]["updating"] == true
            })
            .await;
        // A check meanwhile leaves the row to the update.
        down.store(true, Ordering::Relaxed);
        let during = other.ok("updates.check", json!({})).await["updates"].clone();
        assert_eq!(
            during["agy"],
            json!({ "installed": "1.5.20", "available": "1.5.21", "error": null, "updating": true }),
        );
        std::fs::remove_file(installed.with_extension("hold")).unwrap();
    });
    assert_eq!(
        updated["updates"]["agy"],
        json!({ "installed": "1.5.21", "available": null, "error": null, "updating": false })
    );
    // The model list and the version beside it are read again.
    assert_eq!(running.app.agy.view()["version"], "1.5.21");

    let unreachable = window.ok("updates.check", json!({})).await["updates"].clone();
    assert_eq!(unreachable["agy"]["installed"], "1.5.21");
    assert_eq!(unreachable["agy"]["available"], Value::Null);
    assert_eq!(
        unreachable["agy"]["error"],
        "確認に失敗しました: Antigravity の配布元が 500 を返しました"
    );
    assert_eq!(unreachable["codex"]["available"], Value::Null);
    assert_eq!(
        unreachable["codex"]["error"],
        "確認に失敗しました: npm が 500 を返しました"
    );
    drop(other);
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_side_chat_is_read_only_and_resumes_separately_from_its_parent() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let (running, mut window) = start(&folder).await;
    if window.hello["agyStatus"] != "ready" {
        window
            .wait_for("the AGY models", |frame| {
                frame["event"] == "agyModels" && frame["status"] == "ready"
            })
            .await;
    }
    let parent = create(&mut window, &work, json!({ "model": "gemini-test-low" })).await;
    let id = parent["id"].as_str().unwrap();
    let source = json!({ "kind": "agy", "taskId": id });
    let ask = |text: &str, choice: Value| json!({ "kind": "agy", "taskId": id, "text": text, "choice": choice });
    window
        .ok(
            "agy.task.send",
            json!({ "taskId": id, "text": "violet origami" }),
        )
        .await;
    turn(&mut window, id, |value| value["status"] == "done").await;

    let rejected = window
        .request(
            "sideChat.send",
            ask("refused", json!({ "model": "gemini-gone" })),
        )
        .await
        .unwrap_err();
    assert!(rejected.contains("gemini-gone"), "{rejected}");
    assert!(window.ok("sideChat.get", source.clone()).await["chat"].is_null());
    let first = window
        .ok("sideChat.send", ask("first question", Value::Null))
        .await;
    assert_eq!(first["chat"]["model"], "gemini-test-low");
    let answer = wait_for_side_answer(&mut window, id, "first question").await;
    assert!(
        answer["items"][0]["text"]
            .as_str()
            .unwrap()
            .contains("<task_conversation>\nUser: violet origami")
    );
    let got = window.ok("agy.task.get", json!({ "taskId": id })).await;
    assert_eq!(got["turns"].as_array().unwrap().len(), 1);
    running.stop().await.unwrap();

    let (running, mut window) = start(&folder).await;
    if window.hello["agyStatus"] != "ready" {
        window
            .wait_for("the AGY models", |frame| {
                frame["event"] == "agyModels" && frame["status"] == "ready"
            })
            .await;
    }
    let previous = window.ok("sideChat.get", source.clone()).await;
    assert_eq!(previous["turns"][0]["user"]["text"], "first question");
    window
        .ok(
            "sideChat.send",
            ask("second question", json!({ "model": "gemini-test-high" })),
        )
        .await;
    let answer = wait_for_side_answer(&mut window, id, "second question").await;
    assert!(
        !answer["items"][0]["text"]
            .as_str()
            .unwrap()
            .contains("<task_conversation>")
    );
    let got = window.ok("agy.task.get", json!({ "taskId": id })).await;
    assert_eq!(got["task"]["model"], "gemini-test-low");
    let log = std::fs::read_to_string(folder.0.join("agy.jsonl")).unwrap();
    let starts: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .filter(|entry: &Value| {
            entry["args"]
                .as_array()
                .is_some_and(|args| args.iter().any(|arg| arg == "--input-format"))
        })
        .collect();
    assert_eq!(starts.len(), 2, "{log}");
    for start in &starts {
        let args = start["args"].as_array().unwrap();
        assert!(
            args.iter()
                .any(|arg| arg.as_str().is_some_and(|arg| arg.contains("\"deny\"")))
        );
    }
    assert!(
        starts[1]["args"]
            .as_array()
            .unwrap()
            .iter()
            .any(|arg| arg == "--conversation")
    );
    window.ok("sideChat.reset", source.clone()).await;
    assert_eq!(
        window.ok("sideChat.get", source.clone()).await["turns"],
        json!([])
    );
    window
        .ok("sideChat.send", ask("another question", Value::Null))
        .await;
    wait_for_side_answer(&mut window, id, "another question").await;
    window.ok("agy.task.remove", json!({ "taskId": id })).await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let chats = folder.paths().home.join("side-chats.json");
    loop {
        let saved: Value = serde_json::from_slice(&std::fs::read(&chats).unwrap()).unwrap();
        if saved["chats"]
            .as_object()
            .is_some_and(|chats| chats.is_empty())
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{saved}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    running.stop().await.unwrap();
}

async fn wait_for_side_answer(window: &mut Window, id: &str, question: &str) -> Value {
    let frame = window
        .wait_for("AG side chat answer", |frame| {
            frame["event"] == "sideChatTurn"
                && frame["kind"] == "agy"
                && frame["id"] == id
                && frame["turn"]["status"] == "done"
                && frame["turn"]["user"]["text"] == question
        })
        .await;
    frame["turn"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_history_finds_saved_ag_messages_across_projects_without_enabling_the_mcp() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let (running, mut window) = start(&folder).await;
    let parent = create(&mut window, &work, json!({})).await;
    let id = parent["id"].as_str().unwrap();
    window
        .ok(
            "agy.task.send",
            json!({ "taskId": id, "text": "test-only origami" }),
        )
        .await;
    turn(&mut window, id, |value| value["status"] == "done").await;
    assert_ne!(window.hello["settings"]["historyTool"], true);
    let hits = window
        .ok("history.search", json!({ "query": "test-only origami" }))
        .await;
    let hits = hits["results"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "{hits:?}");
    assert!(
        hits.iter()
            .all(|hit| hit["session_id"] == format!("agy:{id}"))
    );
    assert!(
        hits.iter()
            .any(|hit| hit["role"] == "assistant" && hit["snippet"] == "echo: test-only origami")
    );
    assert!(
        window
            .request("history.search", json!({ "query": "é".repeat(201) }))
            .await
            .is_err()
    );
    window.ok("agy.task.remove", json!({ "taskId": id })).await;
    let gone = window
        .ok("history.search", json!({ "query": "test-only origami" }))
        .await;
    assert_eq!(gone["results"], json!([]));
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agy_shows_the_public_api_equivalent_for_a_reported_model_and_marks_missing_usage() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let launch = || {
        let mut config = config(
            &folder,
            "s",
            TOKEN,
            offline(),
            None,
            Arc::new(common::FakeDesktop::default()),
        );
        config.claude = claude_options(
            &folder,
            Some(fake_agy()),
            &[("FAKE_AGY_DEFAULT_MODEL", "gemini-4-neon-high")],
        );
        start_config(config)
    };
    let running = launch().await;
    let mut window = Window::open(&running).await;
    let task = create(&mut window, &work, json!({})).await;
    let id = task["id"].as_str().unwrap();
    window
        .ok("agy.task.send", json!({"taskId": id, "text": "count this"}))
        .await;
    let first = turn(&mut window, id, |turn| turn["status"] == "done").await;
    let score = &first["usage"]["score"];
    assert_eq!(first["usage"]["models"], json!(["agy/gemini-4-neon-high"]));
    assert_eq!(first["usage"]["output"], 20);
    assert_eq!(first["usage"]["reasoning"], 5);
    assert!(first["usage"]["cost"].is_null());
    assert_eq!(score["priced"], 1);
    let expected = (100.0 * 3.0 + 20.0 * 15.0 + 50.0 * 0.15) / 1_000_000.0 / 0.002;
    assert!((score["points"].as_f64().unwrap() - expected).abs() < 1e-9);
    assert_eq!(first["totalScore"], *score);
    running.stop().await.unwrap();

    let running = launch().await;
    let mut window = Window::open(&running).await;
    window
        .ok(
            "agy.task.send",
            json!({"taskId": id, "text": "fake-no-usage"}),
        )
        .await;
    let second = turn(&mut window, id, |turn| {
        turn["status"] == "done" && turn["user"]["text"] == "fake-no-usage"
    })
    .await;
    assert!(second["usage"].is_null());
    assert_eq!(second["totalScore"]["unpriced"], 1);
    assert_eq!(second["totalScore"]["priced"], 1);
    assert_eq!(second["totalScore"]["points"], score["points"]);
    running.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agy_task_runs_a_custom_model_as_its_orchestrator() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let (running, mut window) = start(&folder).await;
    models_loaded(&running).await;
    let patch = json!({ "patch": { "customModelsBase": [], "customModels": [{
        "id": "pair", "name": "Pair", "orchestrator": "agy:gemini-test-high",
        "worker": "agy:gemini-test-low" }] } });
    window.ok("settings.update", patch).await;
    let created = window
        .ok(
            "agy.task.create",
            json!({ "workspace": work, "custom": "custom:pair" }),
        )
        .await;
    assert_eq!(created["task"]["custom"], "custom:pair", "{created}");
    assert_eq!(created["task"]["model"], "gemini-test-high");
    let task = created["task"]["id"].as_str().unwrap().to_string();
    window
        .ok("agy.task.send", json!({ "taskId": task, "text": "hello" }))
        .await;
    turn(&mut window, &task, |turn| turn["status"] == "done").await;

    let log = std::fs::read_to_string(folder.0.join("agy.jsonl")).unwrap();
    let session: Value = log
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|line| line["acp"] == "session/new")
        .unwrap();
    let params = &session["params"];
    assert_eq!(
        params["mcpServers"][0]["name"], "agent-desk-worker",
        "{params}"
    );
    let told = params["_meta"]["antigravity"]["systemPrompt"]["append"]
        .as_str()
        .unwrap();
    assert!(told.contains("orchestrator of a custom model"), "{told}");

    // The next task starts as the same custom model; a model on its own ends it.
    let next = window
        .ok("agy.task.create", json!({ "workspace": work }))
        .await;
    assert_eq!(next["task"]["custom"], "custom:pair", "{next}");
    let plain = window
        .ok(
            "agy.task.update",
            json!({ "taskId": task, "model": "gemini-test-low" }),
        )
        .await;
    assert!(plain["task"]["custom"].is_null(), "{plain}");
    running.stop().await.unwrap();
}
