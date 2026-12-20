//! Local LLM dedicated settings (設定 → ローカル LLM), verified end-to-end against a
//! loopback OpenAI-compatible server: context reduction defaults, explicit `/skill` expansion
//! without the skill catalog, pure chat mode, personalization separation, and inference params.

mod common;

use std::sync::{Arc, Mutex};

use ad_config::model_value::model_value;
use common::{Folder, TOKEN, Window, offline, start_server};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MODEL: &str = "qwen3:8b";

type Bodies = Arc<Mutex<Vec<Value>>>;

async fn fake_local_server() -> (String, Bodies) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!(
        "http://127.0.0.1:{}/v1",
        listener.local_addr().unwrap().port()
    );
    let bodies = Bodies::default();
    let record = bodies.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(answer(stream, record.clone()));
        }
    });
    (base, bodies)
}

async fn answer(mut stream: TcpStream, bodies: Bodies) {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    let body_start;
    loop {
        let read = stream.read(&mut buffer).await.unwrap_or(0);
        if read == 0 {
            return;
        }
        bytes.extend_from_slice(&buffer[..read]);
        let text = String::from_utf8_lossy(&bytes);
        if let Some((head, _)) = text.split_once("\r\n\r\n") {
            let length = head
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let start = head.len() + 4;
            if bytes.len() >= start + length {
                body_start = start;
                break;
            }
        }
    }
    let head = String::from_utf8_lossy(&bytes[..body_start]);
    let request = head.lines().next().unwrap_or_default().to_string();
    let (kind, body) = if request.starts_with("GET /v1/models ") {
        let list =
            json!({ "data": [{ "id": MODEL, "owned_by": "llamacpp", "context_length": 32768 }] });
        ("application/json", list.to_string())
    } else if request.starts_with("POST /v1/chat/completions ") {
        let parsed: Value = serde_json::from_slice(&bytes[body_start..]).unwrap();
        bodies.lock().unwrap().push(parsed);
        let chunks = [
            json!({ "choices": [{ "index": 0, "delta": { "role": "assistant", "content": "OK" },
                "finish_reason": null }] }),
            json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 10, "completion_tokens": 2 },
                "timings": { "predicted_per_second": 93.6 } }),
        ];
        let mut body: String = chunks
            .iter()
            .map(|chunk| format!("data: {chunk}\n\n"))
            .collect();
        body.push_str("data: [DONE]\n\n");
        ("text/event-stream", body)
    } else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return;
    };
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[tokio::test]
async fn named_connections_route_same_model_independently_and_refresh_without_starting_servers() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let (first, first_seen) = fake_local_server().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let second = format!("http://{address}/v1");
    let running = start_server(&folder, "local", TOKEN, offline(), None).await;
    let mut window = Window::open(&running).await;
    let a = window
        .ok("localLlm.save", json!({"name":"First", "baseURL":first}))
        .await;
    assert_eq!(a["connectionId"], "main");
    let b = window
        .ok("localLlm.save", json!({"name":"Second", "baseURL":second}))
        .await;
    let id = b["connectionId"].as_str().unwrap();
    assert_eq!(b["modelCount"], 0);
    let value = model_value("local-llm", &format!("@{id}:{MODEL}"));
    let state = window.ok("state.get", json!({})).await;
    let models = |s: &Value| {
        s["catalog"]["models"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["provider"] == "local-llm")
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(models(&state).len(), 1);
    assert_eq!(models(&state)[0]["value"], model_value("local-llm", MODEL));
    window.ok("settings.update", json!({"patch":{"localLlm":{"connectionId":id,"temperature":0.2,"basicTools":false,"maxOutput":1024}}})).await;
    let listener = TcpListener::bind(address).await.unwrap();
    let seen = Bodies::default();
    let record = seen.clone();
    let endpoint = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            answer(stream, record.clone()).await;
        }
    });
    window.ok("localLlm.refresh", json!({})).await;
    let state = window.ok("state.get", json!({})).await;
    assert_eq!(models(&state).len(), 2);
    assert_eq!(models(&state)[1]["name"], format!("Second / {MODEL}"));
    assert_eq!(state["settings"]["localLlm"]["temperature"], Value::Null);
    let created = window.ok("thread.create", json!({"workspace":work,"model":value,"effort":"medium","permissionMode":"read-only","text":"hello","images":[]})).await;
    let thread = created["thread"]["id"].as_str().unwrap();
    let turn = window.turn_ended(thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    let body = seen.lock().unwrap().remove(0);
    assert_eq!(body["model"], MODEL);
    assert_eq!(body["temperature"], 0.2);
    assert_eq!(body["max_tokens"], 1024);
    assert_eq!(body["timings_per_token"], true);
    assert!(body.get("tools").is_none());
    assert!(first_seen.lock().unwrap().is_empty());
    endpoint.abort();
    let _ = endpoint.await;
    window.ok("localLlm.refresh", json!({})).await;
    let state = window.ok("state.get", json!({})).await;
    assert_eq!(models(&state).len(), 1);
    assert_eq!(state["settings"]["localConnections"][id]["maxOutput"], 1024);
    window
        .ok("localLlm.remove", json!({"connectionId":id}))
        .await;
    let state = window.ok("state.get", json!({})).await;
    assert!(state["settings"]["localConnections"].get(id).is_none());
    assert_eq!(state["settings"]["localLlm"]["baseURL"], first);
    running.stop().await.unwrap();
}

fn tool_names(body: &Value) -> Vec<String> {
    body.get("tools")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn system_text(body: &Value) -> String {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "system")
        .and_then(|message| message["content"].as_str())
        .unwrap_or_default()
        .to_owned()
}

fn user_text(body: &Value) -> String {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .and_then(|message| message["content"].as_str())
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn local_llm_settings_trim_context_and_apply_overrides() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(work.join(".git")).unwrap();
    // Project instructions + a skill so we can verify both budget trimming and catalog omission.
    std::fs::write(work.join("AGENTS.md"), "PROJECT-RULE-MARKER").unwrap();
    let skill_dir = work.join(".agents").join("skills").join("hello");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: hello\ndescription: SKILL-CATALOG-MARKER\n---\nSKILL-BODY-MARKER\n",
    )
    .unwrap();

    let (base, bodies) = fake_local_server().await;
    let running = start_server(&folder, "local", TOKEN, offline(), None).await;
    let mut window = Window::open(&running).await;
    window
        .ok("localLlm.set", json!({ "baseURL": base, "key": "" }))
        .await;

    // Add a global personalize instruction that should NOT leak into local LLM by default.
    window
        .ok(
            "settings.update",
            json!({
                "patch": {
                    "customInstructionItems": [{
                        "id": "g1",
                        "title": "Cloud rule",
                        "body": "GLOBAL-PERSONALIZE-MARKER",
                        "enabled": true,
                        "targets": { "rpi": true, "claude": false, "agy": false }
                    }],
                    "customInstructionItemsBase": []
                }
            }),
        )
        .await;

    let model = model_value("local-llm", MODEL);
    let dir = work.to_string_lossy().into_owned();

    // 1. Lightweight coding defaults: basic tools only, no skill catalog / goals / personalize,
    //    but explicit `/hello` still expands the skill in the user message.
    let created = window
        .ok(
            "thread.create",
            json!({ "workspace": dir, "model": model, "effort": "medium",
                    "permissionMode": "read-only", "text": "/hello 確認", "images": [] }),
        )
        .await;
    let thread = created["thread"]["id"].as_str().unwrap().to_string();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");

    assert_eq!(
        turn["outputSpeed"],
        json!({
            "tokensPerSecond": 93.6, "estimated": false, "basis": "server", "state": "done"
        })
    );
    let first = bodies.lock().unwrap().remove(0);
    assert_eq!(first["timings_per_token"], true);
    let names = tool_names(&first);
    let shell_tool = if cfg!(windows) { "pwsh" } else { "bash" };
    assert_eq!(
        names,
        [
            "read", "write", "edit", "ls", "glob", "grep", shell_tool, "recall"
        ],
        "lightweight default sends only the basic coding tools and task recall: {names:?}"
    );
    let sys = system_text(&first);
    assert!(sys.contains("PROJECT-RULE-MARKER"), "{sys}");
    assert!(!sys.contains("SKILL-CATALOG-MARKER"), "{sys}");
    assert!(!sys.contains("GLOBAL-PERSONALIZE-MARKER"), "{sys}");
    assert!(!sys.contains("Tool guidance:"), "{sys}");
    assert!(
        user_text(&first).contains("SKILL-BODY-MARKER"),
        "explicit /skill still works when skillCatalog is off"
    );
    // Without the goal tools the model could never finish a goal: /goal is refused up front
    // instead of running empty rounds up to the cap.
    let refused = window
        .request(
            "thread.send",
            json!({ "threadId": thread, "text": "/goal テストを通す", "images": [] }),
        )
        .await
        .unwrap_err();
    assert!(refused.contains("/goal がオフ"), "{refused}");
    let refused = window
        .request(
            "thread.create",
            json!({ "workspace": dir, "model": model, "effort": "medium",
                    "permissionMode": "read-only", "text": "/goal テストを通す", "images": [] }),
        )
        .await
        .unwrap_err();
    assert!(refused.contains("/goal がオフ"), "{refused}");
    assert!(
        bodies.lock().unwrap().is_empty(),
        "the refused goal reached the model"
    );

    // 2. Chat-only preset + local-only instructions + thinking + temperature + maxOutput.
    window
        .ok(
            "settings.update",
            json!({
                "patch": {
                    "localLlm": {
                        "basicTools": false,
                        "instructionMaxBytes": 0,
                        "customInstructions": "LOCAL-ONLY-MARKER",
                        "applyPersonalize": true,
                        "thinking": "qwen",
                        "temperature": 0.4,
                        "contextWindow": 16384,
                        "maxOutput": 2048
                    }
                }
            }),
        )
        .await;

    let chat = window
        .ok(
            "thread.create",
            json!({ "workspace": dir, "model": model, "effort": "high",
                    "permissionMode": "read-only", "text": "雑談しよう", "images": [] }),
        )
        .await;
    let chat_id = chat["thread"]["id"].as_str().unwrap().to_string();
    let turn = window.turn_ended(&chat_id).await;
    assert_eq!(turn["status"], "done", "{turn}");

    let second = bodies.lock().unwrap().remove(0);
    assert!(
        second.get("tools").is_none(),
        "chat-only mode omits tools: {second}"
    );
    let sys = system_text(&second);
    assert!(sys.contains("helpful assistant"), "{sys}");
    assert!(!sys.contains("PROJECT-RULE-MARKER"), "{sys}");
    assert!(sys.contains("GLOBAL-PERSONALIZE-MARKER"), "{sys}");
    assert!(sys.contains("LOCAL-ONLY-MARKER"), "{sys}");
    assert_eq!(second["enable_thinking"], json!(true));
    assert_eq!(second["temperature"], json!(0.4));
    assert_eq!(second["max_tokens"], json!(2048));

    running.stop().await.unwrap();
}
