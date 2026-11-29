//! A GPT task that searches the web, against a fake ChatGPT Responses server on 127.0.0.1:
//! the task's request offers the `web_search` function, the search is its own request with
//! the hosted tool, the UI shows the call with its sources, and the call and its result are
//! sent again with every later request (`store: false`).

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ad_core::{ModelRef, Tool};
use ad_provider_openai::auth::{ChatGptAuth, ChatGptCredential, MemoryCredentialStore};
use ad_provider_openai::{CodexProvider, Transport};
use ad_server::setup::{Selection, Setup};
use common::{Folder, TOKEN, Window, serve_with};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

const MODEL: &str = r#"["openai-codex","gpt-6.1-terra"]"#;

/// What the fake service saw, and a gate that holds the search until the test opens it.
#[derive(Default)]
struct Service {
    task_requests: Mutex<Vec<Value>>,
    search_requests: Mutex<Vec<Value>>,
    gate: Notify,
}

fn sse_body(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

fn completed() -> Value {
    json!({ "type": "response.completed", "response": { "id": "resp_1", "status": "completed",
            "usage": { "input_tokens": 10, "output_tokens": 5, "total_tokens": 15 } } })
}

fn text(text: &str) -> Vec<Value> {
    vec![
        json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "message", "id": "msg_1", "role": "assistant", "content": [] } }),
        json!({ "type": "response.output_text.delta", "output_index": 0, "delta": text }),
        json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "message", "id": "msg_1", "role": "assistant",
                          "content": [{ "type": "output_text", "text": text }] } }),
        completed(),
    ]
}

fn call_search() -> Vec<Value> {
    let arguments = r#"{"queries":["rust 2027"]}"#;
    vec![
        json!({ "type": "response.output_item.added", "output_index": 0, "item": {
            "type": "function_call", "id": "fc_1", "call_id": "call_ws", "name": "web_search",
            "namespace": "agent_desk", "arguments": "" } }),
        json!({ "type": "response.function_call_arguments.done", "output_index": 0, "arguments": arguments }),
        json!({ "type": "response.output_item.done", "output_index": 0, "item": {
            "type": "function_call", "id": "fc_1", "call_id": "call_ws", "name": "web_search",
            "namespace": "agent_desk", "arguments": arguments } }),
        completed(),
    ]
}

fn searched() -> Vec<Value> {
    let digest = "Rust 2027 is planned ([Blog](https://blog.example/r?utm_source=openai)).";
    vec![
        json!({ "type": "response.output_item.added", "output_index": 0,
                "item": { "type": "web_search_call", "id": "ws_1", "status": "in_progress" } }),
        json!({ "type": "response.output_item.done", "output_index": 0,
                "item": { "type": "web_search_call", "id": "ws_1", "status": "completed",
                          "action": { "type": "search", "query": "rust 2027",
                                      "sources": [{ "type": "url", "url": "https://read.example/page" }] } } }),
        json!({ "type": "response.output_item.done", "output_index": 1,
                "item": { "type": "message", "id": "msg_s", "role": "assistant",
                          "content": [{ "type": "output_text", "text": digest,
                                        "annotations": [{ "type": "url_citation", "title": "Blog",
                                                          "url": "https://blog.example/r?utm_source=openai" }] }] } }),
        completed(),
    ]
}

async fn read_request(stream: &mut TcpStream) -> Option<(String, String)> {
    let mut data = Vec::new();
    let mut buffer = [0u8; 8192];
    let head_end = loop {
        let n = stream.read(&mut buffer).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buffer[..n]);
        if let Some(at) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
    };
    let head = String::from_utf8_lossy(&data[..head_end]).to_string();
    let length: usize = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())?
        })
        .unwrap_or(0);
    while data.len() < head_end + length {
        let n = stream.read(&mut buffer).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buffer[..n]);
    }
    let line = head.lines().next().unwrap_or_default().to_string();
    Some((
        line,
        String::from_utf8_lossy(&data[head_end..head_end + length]).to_string(),
    ))
}

async fn answer(service: Arc<Service>, mut stream: TcpStream) {
    let Some((line, body)) = read_request(&mut stream).await else {
        return;
    };
    let (kind, payload) = if line.starts_with("GET /v1/models") {
        let catalog = json!({ "models": [
            { "slug": "gpt-6.1-terra", "visibility": "list" },
            { "slug": "gpt-6-luna", "visibility": "list" },
        ] });
        ("application/json", catalog.to_string())
    } else {
        let body: Value = serde_json::from_str(&body).unwrap();
        let events = if body["tools"] == json!([{ "type": "web_search" }]) {
            service.search_requests.lock().unwrap().push(body);
            service.gate.notified().await;
            searched()
        } else {
            let mut seen = service.task_requests.lock().unwrap();
            seen.push(body);
            match seen.len() {
                1 => call_search(),
                2 => text("Rust 2027 is planned [Blog](https://blog.example/r)."),
                _ => text("Still planned."),
            }
        };
        ("text/event-stream", sse_body(&events))
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
        payload.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn fake_service(service: Arc<Service>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(answer(service.clone(), stream));
        }
    });
    base
}

fn codex(base: &str) -> CodexProvider {
    // Made up: nothing here reaches OpenAI.
    let credential = ChatGptCredential {
        issuer: "https://auth.openai.com".into(),
        subject: "subject-1".into(),
        client_id: "client-1".into(),
        access_token: Some("access-1".into()),
        refresh_token: Some("refresh-1".into()),
        expires_at: Some((chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339()),
        scopes: vec!["openid".into(), "chatgpt.tokens.use.direct".into()],
        ..Default::default()
    };
    let store = Arc::new(MemoryCredentialStore::new(Some(credential)));
    CodexProvider::new(ChatGptAuth::new(store).unwrap())
        .unwrap()
        .with_loopback_base_url(base)
        .unwrap()
        .with_transport(Transport::Http)
}

struct GptSetup {
    codex: CodexProvider,
    searching: bool,
}

impl Setup for GptSetup {
    fn catalog(&self) -> Value {
        json!({ "providers": { "openai-codex": "ChatGPT" }, "effortsByModel": {},
            "fallbackEfforts": [], "models": [{ "value": MODEL, "provider": "openai-codex",
            "id": "gpt-6.1-terra", "name": "Terra", "description": null }] })
    }

    fn select(&self, model: &str, _effort: &str) -> anyhow::Result<Selection> {
        anyhow::ensure!(model == MODEL, "このモデルは利用できません: {model}");
        Ok(Selection {
            provider: Arc::new(self.codex.clone()),
            model: ModelRef {
                provider: "openai-codex".into(),
                id: "gpt-6.1-terra".into(),
                reasoning: Some("low".into()),
                context_window: 100_000,
                max_output: 0,
                supports_images: false,
            },
            price: None,
        })
    }

    fn web_search(&self) -> Option<Arc<dyn Tool>> {
        self.searching
            .then(|| ad_server::web_search::WebSearchTool::shared(Arc::new(self.codex.clone())))
    }
}

fn work(folder: &Folder) -> String {
    let path = folder.0.join("work");
    std::fs::create_dir_all(&path).unwrap();
    path.to_string_lossy().into_owned()
}

fn tool_item(turn: &Value) -> Option<&Value> {
    turn["items"]
        .as_array()?
        .iter()
        .find(|item| item["type"] == "tool")
}

/// The input items of a task request, without the system prompt.
fn items_of(body: &Value, kind: &str) -> Vec<Value> {
    body["input"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == kind)
        .cloned()
        .collect()
}

fn offered_functions(body: &Value) -> Vec<String> {
    body["tools"][0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn a_gpt_task_searches_shows_the_sources_and_sends_them_again() {
    let service = Arc::new(Service::default());
    let base = fake_service(service.clone()).await;
    let folder = Folder::new();
    let setup = Arc::new(GptSetup {
        codex: codex(&base),
        searching: true,
    });
    let running = serve_with(&folder, "s", TOKEN, setup).await;
    let mut window = Window::open(&running).await;

    let created = window
        .ok(
            "thread.create",
            json!({
                "workspace": work(&folder), "model": MODEL, "effort": "low",
                "permissionMode": "read-only", "toolMode": "native", "text": "Rust 2027 は？",
                "images": [], "createId": uuid::Uuid::new_v4().to_string(),
            }),
        )
        .await;
    let thread = created["thread"]["id"].as_str().unwrap().to_string();

    // While the search runs, the call shows as running with its queries.
    let running_frame = window
        .wait_for("running search", |frame| {
            frame["event"] == "turn"
                && frame["threadId"] == thread
                && tool_item(&frame["turn"]).is_some_and(|item| item["status"] == "in_progress")
        })
        .await;
    let item = tool_item(&running_frame["turn"]).unwrap();
    assert_eq!(item["name"], "web_search");
    assert_eq!(item["kind"], "search");
    assert_eq!(item["input"], json!({ "queries": ["rust 2027"] }));
    service.gate.notify_one();

    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let item = tool_item(&turn).unwrap();
    assert_eq!(item["status"], "completed");
    let output = item["output"].as_str().unwrap();
    assert!(
        output.contains("Rust 2027 is planned ([Blog](https://blog.example/r))."),
        "{output}"
    );
    assert!(
        output.contains("Sources:\n- [Blog](https://blog.example/r)\n- [read.example](https://read.example/page)"),
        "{output}"
    );

    // The task's request: the function in the namespace, the guidance, no hosted tool.
    let first = service.task_requests.lock().unwrap()[0].clone();
    assert!(offered_functions(&first).contains(&"web_search".to_string()));
    assert_eq!(
        first["tools"].as_array().unwrap().len(),
        1,
        "{}",
        first["tools"]
    );
    let system = first["input"][0]["content"].as_str().unwrap();
    assert!(system.contains(ad_server::web_search::GUIDANCE));

    // The search: Luna with the hosted tool, on the same subscription.
    let searches = service.search_requests.lock().unwrap().clone();
    assert_eq!(searches.len(), 1);
    assert_eq!(searches[0]["model"], "gpt-6-luna");
    assert_eq!(
        searches[0]["include"],
        json!(["web_search_call.action.sources"])
    );
    assert_eq!(searches[0]["input"][0]["content"][0]["text"], "rust 2027");

    // The next request carries the call and what the search returned.
    let check_replay = |body: &Value| {
        let calls = items_of(body, "function_call");
        assert_eq!(calls.len(), 1, "{body}");
        assert_eq!(calls[0]["call_id"], "call_ws");
        assert_eq!(calls[0]["name"], "web_search");
        assert_eq!(calls[0]["namespace"], "agent_desk");
        let outputs = items_of(body, "function_call_output");
        assert_eq!(outputs.len(), 1, "{body}");
        assert_eq!(outputs[0]["call_id"], "call_ws");
        let text = outputs[0]["output"].as_str().unwrap();
        assert!(text.starts_with("External web content follows."), "{text}");
        assert!(text.contains("- [Blog](https://blog.example/r)"), "{text}");
        assert!(items_of(body, "web_search_call").is_empty());
    };
    check_replay(&service.task_requests.lock().unwrap()[1].clone());

    // A later turn sends the whole conversation again, the search included.
    window
        .ok(
            "thread.send",
            json!({ "threadId": thread, "messageId": uuid::Uuid::new_v4().to_string(),
                                    "text": "まだ？", "images": [] }),
        )
        .await;
    let turn = loop {
        let turn = window.turn_ended(&thread).await;
        if turn["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["text"] == "Still planned.")
        {
            break turn;
        }
    };
    assert_eq!(turn["status"], "done");
    let third = service.task_requests.lock().unwrap()[2].clone();
    check_replay(&third);
    assert_eq!(service.search_requests.lock().unwrap().len(), 1);
    drop(running);
}

#[tokio::test]
async fn without_a_chatgpt_sign_in_no_search_is_offered() {
    let service = Arc::new(Service::default());
    let base = fake_service(service.clone()).await;
    let folder = Folder::new();
    let setup = Arc::new(GptSetup {
        codex: codex(&base),
        searching: false,
    });
    let running = serve_with(&folder, "s", TOKEN, setup).await;
    let mut window = Window::open(&running).await;
    service.gate.notify_one();
    let created = window
        .ok(
            "thread.create",
            json!({
                "workspace": work(&folder), "model": MODEL, "effort": "low",
                "permissionMode": "read-only", "toolMode": "native", "text": "hi",
                "images": [], "createId": uuid::Uuid::new_v4().to_string(),
            }),
        )
        .await;
    let thread = created["thread"]["id"].as_str().unwrap().to_string();
    // The scripted first answer is a call the task does not have; it fails as unknown.
    let turn = tokio::time::timeout(Duration::from_secs(30), window.turn_ended(&thread))
        .await
        .unwrap();
    assert_eq!(turn["status"], "done", "{turn}");
    let first = service.task_requests.lock().unwrap()[0].clone();
    assert!(!offered_functions(&first).contains(&"web_search".to_string()));
    let system = first["input"][0]["content"].as_str().unwrap();
    assert!(!system.contains(ad_server::web_search::GUIDANCE));
    assert!(service.search_requests.lock().unwrap().is_empty());
    drop(running);
}
