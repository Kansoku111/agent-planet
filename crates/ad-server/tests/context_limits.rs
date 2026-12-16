//! The context size chosen per Rpi model (設定 → モデル) as a task and its side chat use it: the
//! reply limit of each request, when the automatic summary starts, the recent part it keeps and
//! the size the context ring shows. A fake OpenCode Go on this PC answers; nothing reaches the
//! internet.

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ad_agent::CompactionPolicy;
use ad_config::catalog::{Accounts, Catalog};
use ad_config::credentials::ApiKeyKind;
use ad_config::model_value::model_value;
use ad_config::settings::Settings;
use ad_core::StreamOptions;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, Uri, header};
use common::{Folder, Opened, TOKEN, Window, services_at, start_server};
use serde_json::{Value, json};

const MODEL_ID: &str = "deepseek-v4-pro";
/// The start of the summarizer's instruction (ad-agent's compaction).
const SUMMARY: &str = "acting as a compaction engine";
const SIDE: &str = "[Agent Desk side chat]";

#[derive(Clone, Default)]
struct Fake {
    /// The prompt size every reply reports, which the next request's summary check reads.
    prompt_tokens: Arc<AtomicU64>,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl Fake {
    fn taken(&self) -> Vec<Value> {
        std::mem::take(&mut self.requests.lock().unwrap())
    }
}

async fn answer(
    State(fake): State<Fake>,
    uri: Uri,
    body: Bytes,
) -> (StatusCode, [(header::HeaderName, &'static str); 1], String) {
    let json_type = [(header::CONTENT_TYPE, "application/json")];
    match uri.path() {
        // The key check and the list of served models.
        "/opencode-go/models" | "/opencode/models" => (
            StatusCode::OK,
            json_type,
            json!({ "data": [{ "id": MODEL_ID }] }).to_string(),
        ),
        "/opencode/openai/v1/chat/completions" => {
            let request: Value = serde_json::from_slice(&body).unwrap();
            fake.requests.lock().unwrap().push(request);
            let usage = json!({
                "prompt_tokens": fake.prompt_tokens.load(Ordering::SeqCst),
                "completion_tokens": 2,
            });
            let chunks = [
                json!({ "choices": [{ "index": 0,
                    "delta": { "role": "assistant", "content": "OK" }, "finish_reason": null }] }),
                json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                    "usage": usage }),
            ];
            let mut stream: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
            stream.push_str("data: [DONE]\n\n");
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/event-stream")],
                stream,
            )
        }
        _ => (StatusCode::NOT_FOUND, json_type, String::new()),
    }
}

async fn fake_opencode() -> (String, Fake) {
    let fake = Fake::default();
    let router = axum::Router::new()
        .fallback(answer)
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    (base, fake)
}

/// The text of the newest user message of a Chat Completions request.
fn last_user(request: &Value) -> String {
    let message = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .cloned()
        .unwrap_or_default();
    match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn is_summary(request: &Value) -> bool {
    last_user(request).contains(SUMMARY)
}

/// The task's own request for the turn that `text` started.
fn turn_request<'a>(requests: &'a [Value], text: &str) -> &'a Value {
    requests
        .iter()
        .find(|request| !is_summary(request) && last_user(request).contains(text))
        .unwrap_or_else(|| panic!("no request for {text}: {requests:#?}"))
}

async fn send(window: &mut Window, thread: &str, text: &str) {
    window
        .ok(
            "thread.send",
            json!({ "threadId": thread, "text": text, "images": [] }),
        )
        .await;
    finished(window, text).await;
}

async fn finished(window: &mut Window, text: &str) {
    let frame = window
        .wait_for(text, |frame| {
            frame["event"] == "turn"
                && frame["turn"]["user"]["text"] == text
                && frame["turn"]["status"] != "running"
        })
        .await;
    assert_eq!(frame["turn"]["status"], "done", "{frame}");
}

async fn ring_size(window: &mut Window, thread: &str, size: u64) {
    window
        .wait_for("the context ring", |frame| {
            frame["event"] == "thread"
                && frame["thread"]["id"] == thread
                && frame["thread"]["usage"]["size"] == size
        })
        .await;
}

async fn limit(window: &mut Window, model: &str, size: Value) {
    window
        .ok(
            "settings.update",
            json!({ "patch": { "contextLimits": { "models": { model: size } } } }),
        )
        .await;
}

/// The figures of docs/rpi-context.md, from the catalog to the agent's summary budget.
#[test]
fn deepseek_v4_pro_on_opencode_go_at_272k_budgets_as_documented() {
    let folder = Folder::new();
    let catalog = Catalog::new(&folder.0);
    let accounts = Accounts {
        keys: [ApiKeyKind::OpencodeGo].into_iter().collect(),
        chatgpt_identity: None,
    };
    let mut settings = Settings::default();
    let value = model_value("opencode-go", MODEL_ID);
    settings
        .context_limits
        .models
        .insert(value.clone(), Some(272_000));
    let snapshot = catalog.snapshot(&settings, &accounts);
    let model = snapshot
        .find_value(&value)
        .unwrap()
        .model_ref(None, &settings);
    assert_eq!((model.context_window, model.max_output), (272_000, 54_400));
    let budget = CompactionPolicy::default()
        .budget(&model, &StreamOptions::default())
        .unwrap();
    assert_eq!(
        (budget.threshold, budget.eviction_basis, budget.retain),
        (209_568, 152_064, 34_816)
    );

    // The same model of DeepSeek's own API keeps its own size.
    let own = model_value("deepseek", MODEL_ID);
    let accounts = Accounts {
        keys: [ApiKeyKind::DeepSeek].into_iter().collect(),
        chatgpt_identity: None,
    };
    let snapshot = catalog.snapshot(&settings, &accounts);
    let model = snapshot
        .find_value(&own)
        .unwrap()
        .model_ref(None, &settings);
    assert_eq!(model.context_window, 1_048_576);
}

#[tokio::test]
async fn a_chosen_size_limits_the_reply_and_starts_the_summary_sooner() {
    let (base, fake) = fake_opencode().await;
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let running = start_server(
        &folder,
        "context",
        TOKEN,
        services_at(&base, Opened::default()),
        None,
    )
    .await;
    let mut window = Window::open(&running).await;
    window
        .ok(
            "account.setKey",
            json!({ "provider": "opencodeGo", "key": "sk-test-opencode-0123456789" }),
        )
        .await;
    let model = model_value("opencode-go", MODEL_ID);
    limit(&mut window, &model, json!(272_000)).await;

    // Below the start of the summary (209,568 at 272K; 85% would be 231,200).
    fake.prompt_tokens.store(205_000, Ordering::SeqCst);
    let created = window
        .ok(
            "thread.create",
            json!({ "workspace": work.to_string_lossy(), "model": model, "effort": "high",
                    "permissionMode": "read-only", "text": "一回目", "images": [] }),
        )
        .await;
    let thread = created["thread"]["id"].as_str().unwrap().to_string();
    finished(&mut window, "一回目").await;
    ring_size(&mut window, &thread, 272_000).await;
    let requests = fake.taken();
    assert_eq!(turn_request(&requests, "一回目")["max_tokens"], 54_400);

    fake.prompt_tokens.store(215_000, Ordering::SeqCst);
    send(&mut window, &thread, "二回目").await;
    let requests = fake.taken();
    assert!(!requests.iter().any(is_summary), "{requests:#?}");

    // 215,000 used: past the start, so the older part is summarized first.
    send(&mut window, &thread, "三回目").await;
    let requests = fake.taken();
    let summary = requests.iter().position(is_summary).expect("no summary");
    let task = requests
        .iter()
        .position(|request| !is_summary(request) && last_user(request).contains("三回目"))
        .unwrap();
    assert!(summary < task, "{requests:#?}");
    assert_eq!(requests[summary]["max_tokens"], 54_400);
    assert_eq!(requests[task]["max_tokens"], 54_400);

    // The side chat of the task runs on the same model and size.
    let question = "いまの状況は？";
    window
        .ok(
            "sideChat.send",
            json!({ "kind": "thread", "taskId": thread, "text": question }),
        )
        .await;
    window
        .wait_for("the side chat's answer", |frame| {
            frame["event"] == "sideChatTurn"
                && frame["turn"]["user"]["text"] == question
                && frame["turn"]["status"] != "running"
        })
        .await;
    let requests = fake.taken();
    let side = requests
        .iter()
        .find(|request| request["messages"].to_string().contains(SIDE))
        .unwrap_or_else(|| panic!("no side chat request: {requests:#?}"));
    assert_eq!(side["max_tokens"], 54_400);

    // Back to the model's own size: the same use no longer starts a summary.
    limit(&mut window, &model, Value::Null).await;
    send(&mut window, &thread, "四回目").await;
    ring_size(&mut window, &thread, 1_000_000).await;
    let requests = fake.taken();
    assert!(!requests.iter().any(is_summary), "{requests:#?}");
    assert_eq!(turn_request(&requests, "四回目")["max_tokens"], 384_000);

    running.stop().await.unwrap();
}
