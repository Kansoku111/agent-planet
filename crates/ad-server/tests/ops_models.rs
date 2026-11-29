//! The model lists kept current from fake services, and what 設定 → 情報 hears of it.

mod common;

use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{StatusCode, Uri};
use common::{Folder, Opened, TOKEN, Window, services_at, start_server};
use serde_json::{Value, json};

/// What OpenCode Go serves now; the test changes it.
type Served = Arc<Mutex<Vec<&'static str>>>;

async fn answer(State(served): State<Served>, uri: Uri) -> (StatusCode, String) {
    let body = match uri.path() {
        // The check of a typed OpenCode Go key and its model list.
        "/opencode-go/models" | "/opencode/models" => {
            let ids: Vec<Value> = served
                .lock()
                .unwrap()
                .iter()
                .map(|id| json!({ "id": id }))
                .collect();
            json!({ "data": ids })
        }
        "/command-code/models" => json!({ "data": [{
            "id": "maker/model", "name": "Maker Model", "context_length": 100000,
            "supported_endpoints": ["/chat/completions"],
        }, {
            "id": "embedding", "name": "E", "context_length": 100000,
            "supported_endpoints": ["/embeddings"],
        }] }),
        _ => return (StatusCode::NOT_FOUND, String::new()),
    };
    (StatusCode::OK, body.to_string())
}

async fn fake_services() -> (String, Served) {
    let served: Served = Arc::new(Mutex::new(vec!["glm-5.3"]));
    let router = axum::Router::new()
        .fallback(answer)
        .with_state(served.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    (base, served)
}

fn offered(window: &Window, provider: &str) -> bool {
    window.events.iter().any(|frame| {
        frame["event"] == "catalog"
            && frame["catalog"]["models"]
                .as_array()
                .is_some_and(|models| models.iter().any(|m| m["provider"] == provider))
    })
}

#[tokio::test]
async fn lists_follow_the_services_and_name_new_models() {
    let (base, served) = fake_services().await;
    let folder = Folder::new();
    let services = || services_at(&base, Opened::default());
    let running = start_server(&folder, "s", TOKEN, services(), None).await;
    let mut window = Window::open(&running).await;
    let update = &window.hello["modelUpdate"];
    assert_eq!(update["phase"], "idle");
    assert_eq!(update["checkedAt"], Value::Null);
    assert_eq!(update["commandCode"]["checkedAt"], Value::Null);
    assert_eq!(update["opencodeGo"], Value::Null);

    // The button works without any account; it says there is no ChatGPT sign-in.
    let reply = window.ok("modelUpdate.check", json!({})).await;
    assert_eq!(reply["busy"], false);
    assert_eq!(reply["modelUpdate"]["account"]["status"], "signed-out");
    assert!(reply["modelUpdate"]["checkedAt"].is_i64());
    assert_eq!(reply["modelUpdate"]["lastAdded"], Value::Null);

    window
        .ok(
            "account.setKey",
            json!({ "provider": "commandCode", "key": "user_test_command_code" }),
        )
        .await;
    window
        .wait_for("the Command Code check", |frame| {
            frame["event"] == "modelUpdate"
                && frame["modelUpdate"]["commandCode"]["checking"] == true
        })
        .await;
    let done = window
        .wait_for("the Command Code list", |frame| {
            frame["event"] == "modelUpdate"
                && frame["modelUpdate"]["phase"] == "idle"
                && frame["modelUpdate"]["commandCode"]["checkedAt"].is_i64()
        })
        .await;
    let command_code = &done["modelUpdate"]["commandCode"];
    assert_eq!(command_code["applied"], true);
    assert_eq!(command_code["skipped"], 1);
    assert_eq!(command_code["error"], false);

    window
        .ok(
            "account.setKey",
            json!({ "provider": "opencodeGo", "key": "sk-test-opencode-0123456789" }),
        )
        .await;
    window.ok("state.get", json!({})).await;
    assert!(offered(&window, "command-code"));
    assert!(offered(&window, "opencode-go"));
    // The first reading of a list announces nothing.
    let reply = window.ok("modelUpdate.check", json!({})).await;
    assert_eq!(reply["modelUpdate"]["lastAdded"], Value::Null);
    assert!(reply["modelUpdate"]["opencodeGo"]["checkedAt"].is_i64());

    served.lock().unwrap().push("claude-haiku-5-5");
    let reply = window.ok("modelUpdate.check", json!({})).await;
    let added = &reply["modelUpdate"]["lastAdded"];
    assert_eq!(added["source"], "OpenCode Go", "{added}");
    assert_eq!(added["models"].as_array().unwrap().len(), 1, "{added}");
    assert_eq!(added["models"][0]["id"], "claude-haiku-5-5");
    assert_eq!(added["models"][0]["name"], "Claude Haiku 5.5");

    // With the sync off, the OpenCode Go list is not followed.
    window
        .ok(
            "settings.update",
            json!({ "patch": { "modelAutoUpdate": false } }),
        )
        .await;
    window
        .wait_for("no OpenCode Go sync", |frame| {
            frame["event"] == "modelUpdate" && frame["modelUpdate"]["opencodeGo"] == Value::Null
        })
        .await;

    // What was seen stays after a restart.
    drop(window);
    running.stop().await.unwrap();
    let running = start_server(&folder, "s", TOKEN, services(), None).await;
    let window = Window::open(&running).await;
    assert_eq!(
        window.hello["modelUpdate"]["lastAdded"]["models"][0]["id"],
        "claude-haiku-5-5"
    );
    running.stop().await.unwrap();
}
