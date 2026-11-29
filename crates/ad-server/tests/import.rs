//! Importing the old app's data through the WebSocket, from a made-up old folder, with a
//! scripted model: the imported task shows its conversation and goes on with it.

mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};

use ad_core::{
    AssistantMessage, CancellationToken, ContentBlock, Context, Message, ModelRef, Provider,
    StopReason, StreamEvent, StreamOptions, Usage,
};
use ad_server::server::Running;
use ad_server::setup::{Selection, Setup};
use async_trait::async_trait;
use common::{FakeDesktop, Folder, TOKEN, Window, offline, serve_with, start_on};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};

const MODEL: &str = r#"["local-llm","scripted"]"#;

/// Answers "了解しました。" and keeps what it was sent.
#[derive(Default)]
struct Script {
    seen: Mutex<Vec<Vec<Message>>>,
}

impl Script {
    /// The user messages of one request.
    fn asked(&self, request: usize) -> Vec<String> {
        self.seen.lock().unwrap()[request]
            .iter()
            .filter_map(|message| match message {
                Message::User(user) => Some(
                    user.content
                        .iter()
                        .filter_map(|block| match block {
                            ContentBlock::Text { text } => Some(text.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => None,
            })
            .collect()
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
        self.seen.lock().unwrap().push(context.messages.clone());
        let text = "了解しました。";
        let message = AssistantMessage {
            content: vec![ContentBlock::text(text)],
            provider: "local-llm".into(),
            model: "scripted".into(),
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error: None,
            provider_state: None,
            timestamp: ad_core::now_ms(),
        };
        let events = vec![
            StreamEvent::Start,
            StreamEvent::TextDelta {
                index: 0,
                delta: text.into(),
            },
            StreamEvent::Done { message },
        ];
        Ok(futures::stream::iter(events).boxed())
    }
}

struct Scripted(Arc<Script>);

impl Setup for Scripted {
    fn catalog(&self) -> Value {
        json!({ "models": [], "efforts": {} })
    }

    fn select(&self, model: &str, _effort: &str) -> anyhow::Result<Selection> {
        anyhow::ensure!(model == MODEL, "unknown model {model}");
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

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

/// An old data folder with one task in a project and one in "My PC".
fn old_data(folder: &Folder) -> String {
    let old = folder.0.join("old-data");
    let project = folder.0.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(old.join("dsh-home")).unwrap();
    write(&old.join("my-pc").join("memo.txt"), "memo");
    write(&old.join("settings.json"), r#"{"theme":"light"}"#);
    let task = |id: &str, title: &str, workspace: &Path| {
        json!({
            "id": id, "title": title, "workspace": workspace.to_string_lossy(), "model": MODEL,
            "effort": "low", "permissionMode": "read-only", "sessionId": format!("dsh-{id}"),
            "createdAt": 1000, "updatedAt": 2000, "archived": false,
        })
    };
    write(
        &old.join("threads.json"),
        &json!({ "version": 1, "threads": [
            task("old-project", "前の調査", &project),
            task("old-my-pc", "前のメモ", &old.join("my-pc")),
        ] })
        .to_string(),
    );
    for id in ["old-project", "old-my-pc"] {
        write(
            &old.join("threads").join(format!("{id}.json")),
            &json!({ "version": 1, "revision": "r", "turns": [{
                "id": "turn-1", "startedAt": 1000, "endedAt": 2000, "status": "done",
                "user": { "text": "合言葉は赤い鳥です", "images": [] },
                "items": [{ "type": "agent", "id": "a", "text": "覚えました。" }],
            }], "receipts": [] })
            .to_string(),
        );
    }
    old.to_string_lossy().into_owned()
}

async fn window(running: &Running) -> Window {
    Window::open(running).await
}

fn ids(hello: &Value) -> Vec<String> {
    let mut ids: Vec<String> = hello["threads"]
        .as_array()
        .unwrap()
        .iter()
        .map(|thread| thread["id"].as_str().unwrap().to_owned())
        .collect();
    ids.sort();
    ids
}

#[tokio::test]
async fn an_imported_task_shows_and_goes_on_with_its_conversation() {
    let folder = Folder::new();
    let old = old_data(&folder);
    let script = Arc::new(Script::default());
    let running = serve_with(&folder, "stamp", TOKEN, Arc::new(Scripted(script.clone()))).await;
    let mut ui = window(&running).await;

    let refused = ui.request("import.preview", json!({ "source": "" })).await;
    assert_eq!(
        refused.unwrap_err(),
        "旧版のデータフォルダーを指定してください"
    );
    let preview = ui.ok("import.preview", json!({ "source": old })).await;
    assert_eq!(preview["preview"]["tasks"]["toImport"], 2, "{preview}");
    assert_eq!(preview["preview"]["oldApp"], "stopped");
    assert!(ids(&window(&running).await.hello).is_empty());
    let status = ui.ok("import.status", json!({})).await;
    assert_eq!(status["running"], false);
    assert_eq!(status["report"], Value::Null);

    let done = ui.ok("import.run", json!({ "source": old })).await;
    let report = &done["report"];
    assert_eq!(report["tasks"]["imported"], 2, "{report}");
    assert_eq!(report["tasks"]["failed"], json!([]), "{report}");
    assert_eq!(report["settings"]["status"], "imported", "{report}");
    assert_eq!(report["credentials"]["requested"], false);
    assert_eq!(ui.hello["threads"], json!([]));
    ui.wait_for("the imported task", |frame| {
        frame["event"] == "thread" && frame["thread"]["id"] == "old-my-pc"
    })
    .await;
    ui.wait_for("the new theme", |frame| {
        frame["event"] == "settings" && frame["settings"]["theme"] == "light"
    })
    .await;
    let status = ui.ok("import.status", json!({})).await;
    assert_eq!(status["running"], false);
    assert_eq!(status["report"]["tasks"]["imported"], 2);

    // It moved into this app's "My PC".
    let my_pc = folder.paths().my_pc;
    assert_eq!(std::fs::read(my_pc.join("memo.txt")).unwrap(), b"memo");
    let opened = ui
        .ok("thread.get", json!({ "threadId": "old-my-pc" }))
        .await;
    assert_eq!(
        opened["turns"][0]["user"]["text"], "合言葉は赤い鳥です",
        "{opened}"
    );
    assert_eq!(opened["turns"][0]["items"][1]["id"], "imported-notice");
    let hello = window(&running).await.hello;
    assert_eq!(ids(&hello), ["old-my-pc", "old-project"]);

    // The next message carries the earlier conversation to the model, with no warning.
    ui.ok(
        "thread.send",
        json!({ "threadId": "old-project", "text": "合言葉は？",
                "messageId": "11111111-1111-4111-8111-111111111111" }),
    )
    .await;
    let turn = ui.turn_ended("old-project").await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert!(
        !turn["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "notice"),
        "{turn}"
    );
    let asked = script.asked(0);
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(
        asked[0].contains("User: 合言葉は赤い鳥です"),
        "{}",
        asked[0]
    );
    assert!(asked[0].contains("Assistant: 覚えました。"), "{}", asked[0]);
    assert_eq!(asked[1], "合言葉は？");

    // Again: nothing twice, and the new turn stays.
    let again = ui.ok("import.run", json!({ "source": old })).await;
    assert_eq!(again["report"]["tasks"]["imported"], 0, "{again}");
    assert_eq!(again["report"]["tasks"]["alreadyPresent"], 2);
    let opened = ui
        .ok("thread.get", json!({ "threadId": "old-project" }))
        .await;
    assert_eq!(opened["turns"].as_array().unwrap().len(), 2);

    // A deleted task stays deleted, also after a restart.
    ui.ok("thread.remove", json!({ "threadId": "old-my-pc" }))
        .await;
    let third = ui.ok("import.run", json!({ "source": old })).await;
    assert_eq!(third["report"]["tasks"]["deleted"], 1, "{third}");
    running.stop().await.unwrap();
    let running = serve_with(&folder, "stamp", TOKEN, Arc::new(Scripted(script.clone()))).await;
    let mut ui = window(&running).await;
    assert_eq!(ids(&ui.hello), ["old-project"]);
    let fourth = ui.ok("import.run", json!({ "source": old })).await;
    assert_eq!(fourth["report"]["tasks"]["alreadyPresent"], 1, "{fourth}");
    assert_eq!(fourth["report"]["tasks"]["deleted"], 1);
    assert!(!folder.paths().home.join("dsh-home").exists());
    running.stop().await.unwrap();
}

#[tokio::test]
async fn the_folder_dialog_gives_the_source() {
    let folder = Folder::new();
    let old = old_data(&folder);
    let desktop = Arc::new(FakeDesktop::default());
    *desktop.picked.lock().unwrap() = Some(old.clone());
    let running = start_on(
        &folder,
        "stamp",
        TOKEN,
        offline(),
        Some(Arc::new(Scripted(Arc::default()))),
        desktop.clone(),
    )
    .await;
    let mut ui = window(&running).await;
    let picked = ui.ok("import.pickSource", json!({})).await;
    assert_eq!(picked["path"], old.as_str());
    let calls = desktop.calls.lock().unwrap().clone();
    assert!(calls[0].starts_with("pick 旧版の Agent Desk"), "{calls:?}");
    // This app's own folder is never a source.
    let own = folder.paths().home.to_string_lossy().into_owned();
    let refused = ui.request("import.run", json!({ "source": own })).await;
    assert!(refused.unwrap_err().contains("重なっています"));
    let status = ui.ok("import.status", json!({})).await;
    assert_eq!(status["running"], false, "{status}");
    assert!(status["error"].as_str().unwrap().contains("重なっています"));
    running.stop().await.unwrap();
}
