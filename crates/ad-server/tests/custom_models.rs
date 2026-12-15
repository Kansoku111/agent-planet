//! Custom models (設定 → カスタムモデル) end to end against a loopback OpenAI-compatible server
//! that plays both roles: the orchestrator's turn gets the worker tool and no other way to
//! delegate, each call runs the worker model on the brief in the app's layout, and the result
//! carries the diff, the check command's output when files changed and the calls left, up to
//! the cap.

mod common;

use std::sync::{Arc, Mutex};

use ad_config::model_value::model_value;
use common::{Folder, TOKEN, Window, claude_options, offline, start_config, start_server};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

type Bodies = Arc<Mutex<Vec<Value>>>;

async fn fake_server() -> (String, Bodies) {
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

fn tool_results(body: &Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| match &message["content"] {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .collect()
}

fn say(text: &str) -> Vec<Value> {
    vec![
        json!({ "choices": [{ "index": 0, "delta": { "role": "assistant", "content": text },
            "finish_reason": null }] }),
        json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 2 } }),
    ]
}

fn call(id: usize, name: &str, arguments: Value) -> Vec<Value> {
    vec![
        json!({ "choices": [{ "index": 0, "delta": { "role": "assistant", "tool_calls": [{
            "index": 0, "id": format!("call_{id}"), "type": "function",
            "function": { "name": name, "arguments": arguments.to_string() } }] },
            "finish_reason": null }] }),
        json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 2 } }),
    ]
}

/// The worker writes a file, then reports. The orchestrator hands work over three times (one
/// more than the cap), then answers.
fn script(body: &Value) -> Vec<Value> {
    let done = tool_results(body).len();
    if body["model"] == "work" {
        return match done {
            0 => call(
                0,
                "write",
                json!({ "file_path": "hello.txt", "content": "hello\n" }),
            ),
            _ => say("Wrote hello.txt."),
        };
    }
    match done {
        0..3 => call(
            done,
            "worker",
            json!({ "goal": "Create hello.txt.", "steps": ["Write hello to hello.txt"],
                    "doneWhen": "hello.txt exists" }),
        ),
        _ => say("完了しました。"),
    }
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
        let list = json!({ "data": [{ "id": "orch", "context_length": 32768 },
            { "id": "work", "context_length": 32768 }] });
        ("application/json", list.to_string())
    } else if request.starts_with("POST /v1/chat/completions ") {
        let parsed: Value = serde_json::from_slice(&bytes[body_start..]).unwrap();
        let chunks = script(&parsed);
        bodies.lock().unwrap().push(parsed);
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

fn tool_names(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn text_of(body: &Value, role: &str) -> String {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == role)
        .and_then(|message| message["content"].as_str())
        .unwrap_or_default()
        .to_owned()
}

#[tokio::test]
async fn a_custom_model_briefs_its_worker_and_sees_what_changed() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let dir = work.to_string_lossy().into_owned();
    let (base, bodies) = fake_server().await;
    let running = start_server(&folder, "custom", TOKEN, offline(), None).await;
    let mut window = Window::open(&running).await;
    window
        .ok("localLlm.set", json!({ "baseURL": base, "key": "" }))
        .await;

    // Nesting is refused: a role is never another custom model.
    let nested = window
        .request(
            "settings.update",
            json!({ "patch": { "customModelsBase": [], "customModels": [{
                "id": "pair", "name": "Pair", "orchestrator": "custom:other",
                "worker": model_value("local-llm", "work") }] } }),
        )
        .await
        .unwrap_err();
    assert!(nested.contains("指揮役"), "{nested}");

    let saved = window
        .ok(
            "settings.update",
            json!({ "patch": { "customModelsBase": [], "customModels": [{
                "id": "pair", "name": "Pair",
                "orchestrator": model_value("local-llm", "orch"), "orchestratorEffort": "high",
                "worker": model_value("local-llm", "work"),
                "workerEffort": "", "maxCalls": 2, "checkCommand": "echo CHECK-OK" }] } }),
        )
        .await;
    let models = saved["settings"]["customModels"].clone();
    assert_eq!(models[0]["name"], "Pair", "{models}");

    let created = window
        .ok(
            "thread.create",
            json!({ "workspace": dir, "model": "custom:pair",
                    "permissionMode": "danger-full-access", "text": "hello.txt を作って",
                    "images": [] }),
        )
        .await;
    let thread = created["thread"]["id"].as_str().unwrap().to_string();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert_eq!(
        std::fs::read_to_string(work.join("hello.txt")).unwrap(),
        "hello\n"
    );

    let bodies = bodies.lock().unwrap().clone();
    let orchestrator: Vec<&Value> = bodies
        .iter()
        .filter(|body| body["model"] == "orch")
        .collect();
    let worker: Vec<&Value> = bodies
        .iter()
        .filter(|body| body["model"] == "work")
        .collect();
    // Two worker runs of two requests each; the third hand-off never reached it.
    assert_eq!((orchestrator.len(), worker.len()), (4, 4));

    let names = tool_names(orchestrator[0]);
    assert!(names.iter().any(|name| name == "worker"), "{names:?}");
    assert!(
        !names
            .iter()
            .any(|name| name.contains("subagent") || name.ends_with("_agent")),
        "{names:?}"
    );
    let system = text_of(orchestrator[0], "system");
    assert!(
        system.contains("orchestrator of a custom model"),
        "{system}"
    );
    assert!(system.contains("at most 2 times"), "{system}");

    assert!(text_of(worker[0], "system").contains("You are the worker"));
    assert!(!tool_names(worker[0]).iter().any(|name| name == "worker"));
    let brief = text_of(worker[0], "user");
    assert!(
        brief.starts_with("# Goal\nCreate hello.txt.\n\n# Steps\n1. Write hello to hello.txt\n\n# Done when\nhello.txt exists\n\n# Report\n"),
        "{brief}"
    );

    let results = tool_results(orchestrator[3]);
    assert_eq!(results.len(), 3);
    for wanted in [
        "Worker call 1 of 2 (1 left).",
        "Wrote hello.txt.",
        "A hello.txt",
        "+hello",
        "CHECK-OK",
    ] {
        assert!(results[0].contains(wanted), "{wanted}: {}", results[0]);
    }
    assert!(
        results[1].contains("Worker call 2 of 2 (0 left)."),
        "{}",
        results[1]
    );
    assert!(results[1].contains("No files changed."), "{}", results[1]);
    // The check runs only after a call that changed files: the first shows its output beside
    // the command, the second names the command alone.
    assert!(
        results[0].matches("CHECK-OK").count() >= 2,
        "{}",
        results[0]
    );
    assert!(
        results[1].contains("Not run: no files changed in this call."),
        "{}",
        results[1]
    );
    assert_eq!(results[1].matches("CHECK-OK").count(), 1, "{}", results[1]);
    assert!(results[2].contains("used up"), "{}", results[2]);

    // The worker's runs show beside the task, as subagents do.
    let listed = window
        .ok("subagents.list", json!({ "threadId": thread }))
        .await;
    let views = listed["subagents"].as_array().unwrap();
    assert_eq!(views.len(), 2, "{listed}");
    assert_eq!(views[0]["model"], "work");
    assert_eq!(views[0]["status"], "done");

    assert_eq!(created["thread"]["effort"], "high");
    let changed = window
        .ok(
            "thread.update",
            json!({ "threadId": thread, "model": "custom:pair", "effort": "low" }),
        )
        .await;
    assert_eq!(changed["thread"]["effort"], "low");
    let reselected = window
        .ok(
            "thread.update",
            json!({ "threadId": thread, "model": "custom:pair" }),
        )
        .await;
    assert_eq!(reselected["thread"]["effort"], "high");

    // A removed custom model stops the turn instead of running some other model.
    window
        .ok(
            "settings.update",
            json!({ "patch": { "customModelsBase": models, "customModels": [] } }),
        )
        .await;
    let again = window
        .ok(
            "thread.create",
            json!({ "workspace": dir, "model": "custom:pair", "effort": "medium",
                    "permissionMode": "read-only", "text": "もう一度", "images": [] }),
        )
        .await;
    let again = again["thread"]["id"].as_str().unwrap().to_string();
    let turn = window.turn_ended(&again).await;
    assert_eq!(turn["status"], "error", "{turn}");
    let message = turn["error"]["message"].as_str().unwrap_or_default();
    assert!(message.contains("削除"), "{message}");

    running.stop().await.unwrap();
}

/// The fake claude, which plays agy too.
fn fake_agy() -> std::path::PathBuf {
    let test = std::env::current_exe().unwrap();
    let fake = test
        .parent()
        .and_then(std::path::Path::parent)
        .unwrap()
        .join("examples")
        .join(format!(
            "fake-claude-server{}",
            std::env::consts::EXE_SUFFIX
        ));
    assert!(fake.is_file(), "run `cargo test -p ad-server`");
    fake
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ordinary_orchestrator_hands_work_to_an_antigravity_worker() {
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let dir = work.to_string_lossy().into_owned();
    let (base, bodies) = fake_server().await;
    let desktop = Arc::new(common::FakeDesktop::default());
    let mut config = common::config(&folder, "s", TOKEN, offline(), None, desktop);
    config.claude = claude_options(&folder, Some(fake_agy()), &[]);
    let running = start_config(config).await;
    let mut window = Window::open(&running).await;
    // AGY refuses work until its model list is read.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while running.app.agy.models().is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "agy's models");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    window
        .ok("localLlm.set", json!({ "baseURL": base, "key": "" }))
        .await;
    window
        .ok(
            "settings.update",
            json!({ "patch": { "customModelsBase": [], "customModels": [{
                "id": "pair", "name": "Pair",
                "orchestrator": model_value("local-llm", "orch"),
                "worker": "agy:gemini-test-high", "maxCalls": 1 }] } }),
        )
        .await;
    let created = window
        .ok(
            "thread.create",
            json!({ "workspace": dir, "model": "custom:pair", "effort": "medium",
                    "permissionMode": "danger-full-access", "text": "頼む", "images": [] }),
        )
        .await;
    let thread = created["thread"]["id"].as_str().unwrap().to_string();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");

    let bodies = bodies.lock().unwrap().clone();
    let results = tool_results(bodies.last().unwrap());
    // The fake agy echoes what it was told and asked: the worker's note, then the brief.
    for wanted in [
        "Ran on: Antigravity gemini-test-high",
        "You are the worker",
        "# Goal\nCreate hello.txt.",
    ] {
        assert!(results[0].contains(wanted), "{wanted}: {}", results[0]);
    }
    running.stop().await.unwrap();
}
