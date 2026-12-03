//! 設定 → 使用量: the sums of what tasks used, and the Claude bill from a fake Admin API.

mod common;

use std::sync::{Arc, Mutex};

use ad_config::model_value::model_value;
use ad_config::{ApiKeyKind, CredentialFile};
use ad_core::{
    AssistantMessage, CancellationToken, ContentBlock, Context, ModelRef, Provider, StopReason,
    StreamEvent, StreamOptions, Usage,
};
use ad_provider_openai::auth::{ChatGptCredential, CredentialStore, SIWC_PLAN_SCOPE};
use ad_server::server::Running;
use ad_server::setup::{Selection, Setup};
use async_trait::async_trait;
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::routing::{get, post};
use common::{
    FakeDesktop, Folder, TOKEN, Window, config, offline, services_at, start_config, start_server,
};
use futures::StreamExt;
use futures::stream::BoxStream;
use serde_json::{Value, json};

const ADMIN: &str = "sk-ant-admin-test-0001";
const MODEL: &str = r#"["deepseek","priced"]"#;

/// What the fake Admin API was asked: the key and the query of each request.
type Asked = Arc<Mutex<Vec<(String, String)>>>;

async fn cost_report(
    State(asked): State<Asked>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> (StatusCode, String) {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string()
    };
    let key = header("x-api-key");
    let query = query.unwrap_or_default();
    asked.lock().unwrap().push((key.clone(), query.clone()));
    let refuse = |status: StatusCode, message: &str| {
        (
            status,
            json!({ "error": { "message": message } }).to_string(),
        )
    };
    if header("anthropic-version") != "2023-06-01" {
        return refuse(StatusCode::BAD_REQUEST, "no version");
    }
    match key.as_str() {
        ADMIN => {}
        "sk-ant-api-workspace" => return refuse(StatusCode::NOT_FOUND, "not found"),
        "sk-ant-admin-narrow" => return refuse(StatusCode::FORBIDDEN, "no access"),
        _ => return refuse(StatusCode::UNAUTHORIZED, "invalid x-api-key"),
    }
    let today = chrono::Utc::now().format("%Y-%m-%dT00:00:00Z").to_string();
    // Two pages.
    let body = if query.contains("page=second") {
        json!({ "data": [{ "starting_at": today, "results": [
            { "amount": "25", "currency": "USD", "model": "claude-b" },
        ] }], "has_more": false })
    } else {
        json!({ "data": [{ "starting_at": today, "results": [
            { "amount": "150", "currency": "USD", "model": "claude-a" },
        ] }], "has_more": true, "next_page": "second" })
    };
    (StatusCode::OK, body.to_string())
}

async fn fake_admin_api() -> (String, Asked) {
    let asked = Asked::default();
    let router = axum::Router::new()
        .route("/v1/organizations/cost_report", get(cost_report))
        .with_state(asked.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    (base, asked)
}

/// One answer with token counts.
struct OneReply;

#[async_trait]
impl Provider for OneReply {
    fn id(&self) -> &str {
        "deepseek"
    }

    async fn stream(
        &self,
        _model: &ModelRef,
        _context: &Context,
        _options: &StreamOptions,
        _cancel: CancellationToken,
    ) -> anyhow::Result<BoxStream<'static, StreamEvent>> {
        let message = AssistantMessage {
            content: vec![ContentBlock::text("done")],
            provider: "deepseek".into(),
            model: "priced".into(),
            usage: Usage {
                input: 1_000_000,
                output: 100_000,
                cache_read: 7,
                ..Usage::default()
            },
            stop_reason: StopReason::Stop,
            error: None,
            provider_state: None,
            timestamp: ad_core::now_ms(),
        };
        let events = [
            StreamEvent::Start,
            StreamEvent::TextDelta {
                index: 0,
                delta: "done".into(),
            },
            StreamEvent::Done { message },
        ];
        Ok(futures::stream::iter(events).boxed())
    }
}

struct PricedSetup;

impl Setup for PricedSetup {
    fn catalog(&self) -> Value {
        json!({ "providers": { "deepseek": "DeepSeek" }, "effortsByModel": {},
            "fallbackEfforts": [], "models": [{ "value": MODEL, "provider": "deepseek",
            "id": "priced", "name": "priced", "description": null }] })
    }

    fn select(&self, model: &str, _effort: &str) -> anyhow::Result<Selection> {
        anyhow::ensure!(
            model == model_value("deepseek", "priced"),
            "unknown {model}"
        );
        let rates = ad_config::pricing::Rates {
            input: Some(2.0),
            output: Some(10.0),
            cache_read: Some(1.0),
            ..Default::default()
        };
        Ok(Selection {
            provider: Arc::new(OneReply),
            model: ModelRef {
                provider: "deepseek".into(),
                id: "priced".into(),
                reasoning: None,
                context_window: 2_000_000,
                max_output: 1000,
                supports_images: false,
            },
            price: Some(ad_server::setup::Price {
                pricing: ad_config::pricing::Pricing::PerToken(ad_config::pricing::CostTable {
                    base: rates,
                    tiers: Vec::new(),
                }),
                metered: true,
            }),
        })
    }
}

async fn serve_ops(folder: &Folder, anthropic_api: &str) -> Running {
    let mut config = config(
        folder,
        "stamp",
        TOKEN,
        offline(),
        Some(Arc::new(PricedSetup)),
        Arc::new(FakeDesktop::default()),
    );
    config.ops.anthropic_api = anthropic_api.to_string();
    start_config(config).await
}

#[tokio::test]
async fn a_turn_is_added_to_the_totals_which_outlast_a_restart() {
    let folder = Folder::new();
    let running = serve_ops(&folder, "http://127.0.0.1:9").await;
    let mut window = Window::open(&running).await;
    assert_eq!(window.hello["usage"]["local"]["all"]["requests"], 0);
    assert_eq!(window.hello["usage"]["claude"]["status"], "none");
    assert_eq!(window.hello["claudeLimits"], Value::Null);

    let workspace = folder.0.join("work");
    std::fs::create_dir_all(&workspace).unwrap();
    let created = window
        .ok(
            "thread.create",
            json!({ "workspace": workspace, "model": MODEL, "effort": "medium",
                "permissionMode": "danger-full-access", "toolMode": "native", "text": "hi",
                "images": [], "createId": "6f1f8a52-2f0e-4a39-9d6a-4b3a2f1c0d11" }),
        )
        .await;
    let thread = created["thread"]["id"].as_str().unwrap().to_string();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");

    let event = window
        .wait_for("usage totals", |frame| {
            frame["event"] == "usage" && frame["usage"]["local"]["all"]["requests"] == 1
        })
        .await;
    let today = &event["usage"]["local"]["today"];
    assert_eq!(today["input"], 1_000_000);
    assert_eq!(today["cacheRead"], 7);
    assert_eq!(today["cost"], turn["usage"]["cost"]);
    assert_eq!(today["unpriced"], 0);
    assert_eq!(
        event["usage"]["local"]["models"][0]["model"],
        "deepseek/priced"
    );

    // Claude Code's reading reaches every window.
    running
        .app
        .ops
        .usage
        .claude_limits_reading(&json!({ "unifiedWindows": {
        "five_hour": { "utilization": 0.4, "resetsAt": 1_800_000_000 },
    } }));
    let limits = window
        .wait_for("claude limits", |frame| frame["event"] == "claudeLimits")
        .await;
    assert_eq!(limits["limits"]["windows"][0]["usedPercent"], 40.0);

    drop(window);
    running.stop().await.unwrap();
    let running = serve_ops(&folder, "http://127.0.0.1:9").await;
    let window = Window::open(&running).await;
    assert_eq!(window.hello["usage"]["local"]["all"]["requests"], 1);
    assert_eq!(window.hello["claudeLimits"]["windows"][0]["label"], "5時間");
    running.stop().await.unwrap();
}

async fn gpt_reply(
    uri: Uri,
    headers: HeaderMap,
    axum::Json(request): axum::Json<Value>,
) -> impl axum::response::IntoResponse {
    let expected = match uri.path() {
        "/chatgpt/responses" => "Bearer fake-chatgpt-access",
        "/openai/v1/responses" => "Bearer sk-test-openai-pricing",
        other => panic!("unexpected response endpoint: {other}"),
    };
    assert_eq!(headers["authorization"], expected);
    assert_eq!(request["model"], "gpt-6.2-sol");
    let item = json!({ "type": "message", "id": "msg_usage", "role": "assistant",
        "content": [{ "type": "output_text", "text": "Done." }] });
    let events = [
        json!({ "type": "response.output_item.added", "output_index": 0, "item": item }),
        json!({ "type": "response.output_item.done", "output_index": 0, "item": item }),
        json!({ "type": "response.completed", "response": {
            "id": "test-response", "status": "completed", "usage": {
                "input_tokens": 272001, "output_tokens": 10000,
                "input_tokens_details": { "cached_tokens": 70000, "cache_write_tokens": 2000 },
                "output_tokens_details": { "reasoning_tokens": 5000 },
            },
        }}),
    ];
    let body: String = events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect();
    ([("content-type", "text/event-stream")], body)
}

#[tokio::test]
async fn gpt_equivalent_is_saved_separately_from_the_api_bill() {
    let router = axum::Router::new()
        .route("/chatgpt/responses", post(gpt_reply))
        .route("/openai/v1/responses", post(gpt_reply));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    let folder = Folder::new();
    let home = folder.paths().home;
    let credentials = CredentialFile::new(&home);
    credentials
        .set_api_key(ApiKeyKind::OpenAi, "sk-test-openai-pricing")
        .unwrap();
    credentials
        .save(&ChatGptCredential {
            issuer: format!("{base}/issuer"),
            subject: "subject".into(),
            client_id: "client".into(),
            access_token: Some("fake-chatgpt-access".into()),
            refresh_token: Some("fake-chatgpt-refresh".into()),
            expires_at: Some("2099-01-01T00:00:00Z".into()),
            scopes: vec![SIWC_PLAN_SCOPE.into()],
            ..ChatGptCredential::default()
        })
        .await
        .unwrap();
    std::fs::write(
        home.join("siwc-models.json"),
        json!({
            "identity": "client:subject", "fetchedAt": ad_core::now_ms(), "models": [{
                "id": "gpt-6.2-sol", "name": "GPT-6.2 Sol", "context_window": 500000,
                "max_context_window": 1050000, "max_output": 32768, "supports_images": true,
                "reasoning_efforts": ["medium"], "listed": true,
            }],
        })
        .to_string(),
    )
    .unwrap();
    let backend = || services_at(&base, Default::default());
    let running = start_server(&folder, "s", TOKEN, backend(), None).await;
    let mut window = Window::open(&running).await;
    let workspace = folder.0.join("work");
    std::fs::create_dir(&workspace).unwrap();
    let mut saved = Vec::new();
    let expected = 0.974004;
    for (provider, metered) in [("openai-codex", false), ("openai", true)] {
        let created = window.ok("thread.create", json!({
            "workspace": workspace, "model": model_value(provider, "gpt-6.2-sol"), "effort": "medium",
            "permissionMode": "read-only", "toolMode": "native", "text": "hi",
            "images": [], "createId": uuid::Uuid::new_v4().to_string(),
        })).await;
        let thread = created["thread"]["id"].as_str().unwrap().to_owned();
        let turn = window.turn_ended(&thread).await;
        assert_eq!(turn["status"], "done", "{turn}");
        let usage = &turn["usage"];
        assert_eq!(usage["models"], json!([format!("{provider}/gpt-6.2-sol")]));
        assert_eq!(usage["requests"], 1);
        let score = &usage["score"];
        assert_eq!(score["priced"], 1);
        assert_eq!(score["unpriced"], 0);
        assert!((score["points"].as_f64().unwrap() * 0.002 - expected).abs() < 1e-9);
        if metered {
            assert!((usage["cost"].as_f64().unwrap() - expected).abs() < 1e-9);
        } else {
            assert!(usage["cost"].is_null());
        }
        saved.push((thread, usage.clone()));
    }
    drop(window);
    running.stop().await.unwrap();
    let running = start_server(&folder, "s", TOKEN, backend(), None).await;
    let mut window = Window::open(&running).await;
    for (thread, usage) in saved {
        let opened = window.ok("thread.get", json!({ "threadId": thread })).await;
        assert_eq!(opened["turns"][0]["usage"], usage);
    }
    running.stop().await.unwrap();
}

#[tokio::test]
async fn the_admin_key_reads_the_bill() {
    let (base, asked) = fake_admin_api().await;
    let folder = Folder::new();
    let running = serve_ops(&folder, &base).await;
    let mut window = Window::open(&running).await;

    let error = window
        .request("usage.setAdminKey", json!({ "key": " " }))
        .await;
    assert_eq!(error.unwrap_err(), "Admin API キーを入力してください");
    let error = window
        .request("usage.setAdminKey", json!({ "key": "apikey_123" }))
        .await;
    assert!(error.unwrap_err().contains("ID"));
    assert!(asked.lock().unwrap().is_empty(), "nothing was sent");
    let error = window
        .request("usage.setAdminKey", json!({ "key": "sk-ant-admin-wrong" }))
        .await;
    assert!(error.unwrap_err().contains("認証に失敗"));
    let error = window
        .request("usage.setAdminKey", json!({ "key": "sk-ant-admin-narrow" }))
        .await;
    assert!(error.unwrap_err().contains("no access"));

    let reply = window
        .ok(
            "usage.setAdminKey",
            json!({ "key": format!("  {ADMIN}  ") }),
        )
        .await;
    assert_eq!(reply["check"], "ok");
    let claude = &reply["usage"]["claude"];
    assert_eq!(claude["status"], "ok", "{claude}");
    assert_eq!(claude["source"], "admin");
    assert_eq!(claude["summary"]["today"], 1.75);
    assert_eq!(claude["summary"]["models"][0]["label"], "claude-a");
    let accounts = window
        .wait_for("accounts", |frame| {
            frame["event"] == "accounts" && frame["accounts"]["claudeAdmin"]["configured"] == true
        })
        .await;
    assert!(!accounts.to_string().contains(ADMIN), "only the masked key");
    let first = asked.lock().unwrap().last().unwrap().1.clone();
    assert!(first.contains("bucket_width=1d") && first.contains("group_by%5B%5D=description"));

    // A recent reading is not read again; the refresh button reads.
    let before = asked.lock().unwrap().len();
    window.ok("usage.get", json!({})).await;
    assert_eq!(asked.lock().unwrap().len(), before);
    let reply = window.ok("usage.get", json!({ "maxAgeMs": 0 })).await;
    assert_eq!(asked.lock().unwrap().len(), before + 2);
    assert_eq!(reply["usage"]["claude"]["summary"]["all"], 1.75);

    // The key is gone, and so are the days it read.
    let reply = window.ok("usage.removeAdminKey", json!({})).await;
    assert_eq!(reply["usage"]["claude"]["status"], "none");
    assert_eq!(
        std::fs::read_to_string(folder.paths().home.join("claude-cost.json")).unwrap(),
        "{}"
    );

    // An ordinary Claude key that may not read costs asks for an Admin key.
    running
        .app
        .backend
        .credentials
        .set_api_key(ad_config::ApiKeyKind::Anthropic, "sk-ant-api-workspace")
        .unwrap();
    let reply = window.ok("usage.get", json!({ "maxAgeMs": 0 })).await;
    assert_eq!(reply["usage"]["claude"]["status"], "needs-admin");
    assert_eq!(reply["usage"]["claude"]["source"], "api");
    running.stop().await.unwrap();
}
