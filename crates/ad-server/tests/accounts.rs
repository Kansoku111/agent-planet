//! Settings, keys, the local server and the ChatGPT sign-in through the WebSocket, with
//! ad-config on a data folder of each test's own. Every service is a server on this PC.

mod common;

use std::sync::{Arc, Mutex};

use ad_config::model_value::model_value;
use common::{Folder, Opened, TOKEN, Window, offline, services_at, start_server};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MODEL: &str = "fake-model";

/// The `Authorization` header and request line of every request the fake server got.
type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// An OpenAI-compatible local server: a model list and one streamed answer.
async fn fake_server() -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!(
        "http://127.0.0.1:{}/v1",
        listener.local_addr().unwrap().port()
    );
    let seen = Seen::default();
    let record = seen.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(answer(stream, record.clone()));
        }
    });
    (base, seen)
}

async fn answer(mut stream: TcpStream, seen: Seen) {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    // The whole request: the headers, then as many bytes as they announce.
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
            if bytes.len() >= head.len() + 4 + length {
                break;
            }
        }
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let request = text.lines().next().unwrap_or_default().to_string();
    let key = text
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.trim().to_string());
    seen.lock().unwrap().push((request.clone(), key));
    let (kind, body) = if request.starts_with("GET /v1/models ") {
        let list = json!({ "data": [{ "id": MODEL, "context_length": 100000 }] });
        ("application/json", list.to_string())
    } else if request.starts_with("POST /v1/chat/completions ") {
        let chunks = [
            json!({ "choices": [{ "index": 0, "delta": { "role": "assistant", "content": "返事" },
                "finish_reason": null }] }),
            json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 10, "completion_tokens": 2 } }),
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

async fn start(folder: &Folder) -> (ad_server::server::Running, Window) {
    let running = start_server(folder, "s", TOKEN, offline(), None).await;
    let window = Window::open(&running).await;
    (running, window)
}

fn models_of<'a>(catalog: &'a Value, provider: &str) -> Vec<&'a str> {
    catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|model| model["provider"] == provider)
        .filter_map(|model| model["value"].as_str())
        .collect()
}

/// Whether `secret` appears in anything the window got.
fn leaked(window: &Window, replies: &[Value], secret: &str) -> bool {
    window
        .events
        .iter()
        .chain(replies)
        .chain([&window.hello])
        .any(|frame| frame.to_string().contains(secret))
}

#[tokio::test]
async fn a_saved_key_lists_its_models_and_never_goes_back_to_a_window() {
    const KEY: &str = "sk-test-0123456789abcdefghij";
    let folder = Folder::new();
    let (running, mut window) = start(&folder).await;
    assert!(models_of(&window.hello["catalog"], "deepseek").is_empty());
    assert_eq!(window.hello["accounts"]["deepseek"]["configured"], false);

    let unknown = window
        .request("account.setKey", json!({ "provider": "other", "key": KEY }))
        .await
        .unwrap_err();
    assert_eq!(unknown, "不明なプロバイダーです");
    let empty = window
        .request(
            "account.setKey",
            json!({ "provider": "deepseek", "key": " " }),
        )
        .await
        .unwrap_err();
    assert_eq!(empty, "API キーを入力してください");

    let saved = window
        .ok(
            "account.setKey",
            json!({ "provider": "deepseek", "key": KEY }),
        )
        .await;
    // No service is reachable here, which does not stop the key from being saved.
    assert_eq!(saved["check"]["status"], "unreachable");
    assert_eq!(saved["accounts"]["deepseek"]["configured"], true);
    assert_eq!(saved["accounts"]["codex"]["signedIn"], false);
    let catalog = window
        .wait_for("catalog", |frame| frame["event"] == "catalog")
        .await;
    assert!(
        !models_of(&catalog["catalog"], "deepseek").is_empty(),
        "{catalog}"
    );
    let accounts = window
        .wait_for("accounts", |frame| frame["event"] == "accounts")
        .await;
    assert_eq!(
        accounts["accounts"]["deepseek"],
        saved["accounts"]["deepseek"]
    );

    // The key is checked again but never shown.
    let verified = window
        .ok("account.verify", json!({ "provider": "deepseek" }))
        .await;
    assert_eq!(verified["check"]["status"], "unreachable");
    let state = window.ok("state.get", json!({})).await;
    assert!(!leaked(&window, &[saved, verified, state], KEY));
    let mut second = Window::open(&running).await;
    let again = second.ok("state.get", json!({})).await;
    assert!(!leaked(&second, &[again], KEY));

    let removed = window
        .ok("account.removeKey", json!({ "provider": "deepseek" }))
        .await;
    assert_eq!(removed["accounts"]["deepseek"]["configured"], false);
    let catalog = window
        .wait_for("catalog without the models", |frame| {
            frame["event"] == "catalog" && models_of(&frame["catalog"], "deepseek").is_empty()
        })
        .await;
    assert_eq!(catalog["event"], "catalog");

    let bad = window
        .request("account.setWorkspace", json!({ "workspaceId": "nope" }))
        .await
        .unwrap_err();
    assert!(bad.contains("wrkspc_"), "{bad}");
    let set = window
        .ok(
            "account.setWorkspace",
            json!({ "workspaceId": " wrkspc_abc1 " }),
        )
        .await;
    assert_eq!(set["accounts"]["claude"]["workspaceId"], "wrkspc_abc1");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn settings_and_projects_are_saved_and_shared() {
    let folder = Folder::new();
    let project = folder.0.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let dir = project.to_string_lossy().into_owned();
    let (running, mut window) = start(&folder).await;
    let mut other = Window::open(&running).await;

    let changed = window
        .ok("settings.update", json!({ "patch": { "theme": "light" } }))
        .await;
    assert_eq!(changed["settings"]["theme"], "light");
    let frame = other
        .wait_for("settings", |frame| frame["event"] == "settings")
        .await;
    assert_eq!(frame["settings"], changed["settings"]);
    let refused = window
        .request("settings.update", json!({ "patch": { "theme": "pink" } }))
        .await
        .unwrap_err();
    assert!(refused.contains("theme"), "{refused}");

    let empty = window
        .request("project.create", json!({ "name": "x", "path": "  " }))
        .await
        .unwrap_err();
    assert_eq!(empty, "フォルダを指定してください");
    let missing = window
        .request(
            "project.create",
            json!({ "name": "x", "path": folder.0.join("none").to_string_lossy() }),
        )
        .await
        .unwrap_err();
    assert!(missing.starts_with("フォルダが見つかりません"), "{missing}");
    let my_pc = folder.paths().my_pc.to_string_lossy().into_owned();
    let mine = window
        .request("project.create", json!({ "name": "x", "path": my_pc }))
        .await
        .unwrap_err();
    assert_eq!(mine, "My PC のフォルダはプロジェクトにできません");
    // A path copied from Explorer keeps its quotes.
    let created = window
        .ok(
            "project.create",
            json!({ "name": " 仕事 ", "path": format!("\"{dir}\\\"") }),
        )
        .await;
    assert_eq!(created, json!({ "path": dir }));
    let saved = window.ok("state.get", json!({})).await["settings"].clone();
    assert_eq!(saved["workspaces"], json!([dir]));
    assert_eq!(saved["lastWorkspace"], dir.as_str());
    assert_eq!(saved["projectNames"][&dir], "仕事");

    // The folder's own name is not kept as a label.
    let renamed = window
        .ok("project.rename", json!({ "path": dir, "name": "project" }))
        .await;
    assert!(renamed["settings"]["projectNames"][&dir].is_null());
    let colored = window
        .ok("project.color", json!({ "path": dir, "color": -1 }))
        .await;
    assert_eq!(colored["settings"]["projectColors"][&dir], -1);
    for color in [json!(24), json!(1.5), json!("1")] {
        let refused = window
            .request("project.color", json!({ "path": dir, "color": color }))
            .await
            .unwrap_err();
        assert_eq!(refused, "この色は選べません");
    }
    let hidden = window.ok("project.hide", json!({ "path": dir })).await;
    assert_eq!(hidden["settings"]["hiddenProjects"], json!([dir]));
    assert_eq!(hidden["settings"]["workspaces"], json!([]));
    assert!(hidden["settings"]["lastWorkspace"].is_null());
    window.ok("workspace.add", json!({ "path": dir })).await;
    let removed = window.ok("workspace.remove", json!({ "path": dir })).await;
    assert_eq!(removed["settings"]["workspaces"], json!([]));
    assert!(removed["settings"]["projectColors"][&dir].is_null());
    running.stop().await.unwrap();

    // Saved: the next start reads them.
    let (running, window) = start(&folder).await;
    assert_eq!(window.hello["settings"]["theme"], "light");
    running.stop().await.unwrap();
}

/// One patch per control of the settings screen, as the UI sends it.
#[tokio::test]
async fn every_settings_tab_saves_what_it_sends() {
    let folder = Folder::new();
    let (running, mut window) = start(&folder).await;
    let model = model_value("openai-codex", "gpt-6-luna");
    let instruction = json!([{ "id": "a1", "title": "口調", "body": "短く答える", "enabled": true,
        "targets": { "dsh": true, "claude": false, "agy": false } }]);
    let route = json!({ "target": "dsh", "model": &model, "effort": "low" });
    let patches = [
        // 一般
        json!({ "theme": "light" }),
        json!({ "notifications": false }),
        json!({ "browserTool": false }),
        json!({ "browserBackend": "browser-use" }),
        json!({ "browserHeadless": true }),
        json!({ "desktopTool": true }),
        json!({ "imageTool": false }),
        json!({ "historyTool": true }),
        json!({ "defaultPermissionMode": "read-only" }),
        json!({ "claudeCodeMode": true }),
        // アカウント
        json!({ "commandCodeZdr": true }),
        // モデル
        json!({ "contextLimits": { "openai-codex": 272000 } }),
        json!({ "subagentsEnabled": false }),
        json!({ "subagentRoutes": { "cl": route } }),
        json!({ "modelVisibility": { &model: false } }),
        json!({ "taskPresets": { "delegate": { "model": &model, "effort": "low" } } }),
        // エージェントチーム
        json!({ "agentTeams": { "defaultModelMode": "free" } }),
        json!({ "tmParentHarness": "親の指示" }),
        json!({ "tmParentHarnessEnabled": false }),
        json!({ "tmChildHarness": "子の指示" }),
        json!({ "tmChildHarnessEnabled": false }),
        // パーソナライズ
        json!({ "customInstructionItems": instruction, "customInstructionItemsBase": [] }),
        // Skills
        json!({ "skillButtons": ["review"] }),
        json!({ "favoriteSkills": { "plan": true } }),
        // 使用量
        json!({ "usageCurrency": "JPY", "usdJpyRate": 150.5 }),
        json!({ "usageFallbackRoutes": [{ "model": &model, "effort": "low" }],
            "usageFallbackRoutesBase": null }),
        // 情報
        json!({ "dshUpdateChannel": "next" }),
        json!({ "modelAutoUpdate": false }),
    ];
    for patch in &patches {
        window
            .ok("settings.update", json!({ "patch": patch }))
            .await;
    }
    let saved = window.ok("state.get", json!({})).await["settings"].clone();
    for (key, expected) in [
        ("theme", json!("light")),
        ("notifications", json!(false)),
        ("browserTool", json!(false)),
        ("browserBackend", json!("browser-use")),
        ("browserHeadless", json!(true)),
        ("desktopTool", json!(true)),
        ("imageTool", json!(false)),
        ("historyTool", json!(true)),
        ("defaultPermissionMode", json!("read-only")),
        ("claudeCodeMode", json!(true)),
        ("commandCodeZdr", json!(true)),
        ("subagentsEnabled", json!(false)),
        ("tmParentHarness", json!("親の指示")),
        ("tmParentHarnessEnabled", json!(false)),
        ("tmChildHarness", json!("子の指示")),
        ("tmChildHarnessEnabled", json!(false)),
        ("customInstructionItems", instruction.clone()),
        ("skillButtons", json!(["review", "plan"])),
        ("usageCurrency", json!("JPY")),
        ("usdJpyRate", json!(150.5)),
        (
            "usageFallbackRoutes",
            json!([{ "model": &model, "effort": "low" }]),
        ),
        ("dshUpdateChannel", json!("next")),
        ("modelAutoUpdate", json!(false)),
    ] {
        assert_eq!(saved[key], expected, "{key}");
    }
    assert_eq!(saved["contextLimits"]["openai-codex"], 272000);
    assert_eq!(saved["subagentRoutes"]["cl"], route);
    assert_eq!(saved["modelVisibility"][&model], false);
    assert_eq!(saved["taskPresets"]["delegate"]["effort"], "low");
    assert_eq!(saved["agentTeams"]["defaultModelMode"], "free");

    // A second window that still edits the old list does not undo the first one's change.
    let stale = window
        .request(
            "settings.update",
            json!({ "patch": { "customInstructionItems": [], "customInstructionItemsBase": [] } }),
        )
        .await
        .unwrap_err();
    assert!(stale.contains("別の画面"), "{stale}");
    running.stop().await.unwrap();

    let (running, window) = start(&folder).await;
    assert_eq!(window.hello["settings"], saved);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn damaged_files_are_set_aside_and_reported() {
    let folder = Folder::new();
    let home = folder.paths().home;
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("settings.json"), "\0\0\0\0").unwrap();
    std::fs::write(home.join("threads.json"), "{").unwrap();
    // The credential file is not moved or overwritten: the accounts say why they look empty.
    std::fs::write(home.join("credentials.json"), "{ secret-in-a-damaged-file").unwrap();
    let (running, mut window) = start(&folder).await;
    let error = window.hello["accounts"]["error"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(error.contains("credentials.json"), "{error}");
    assert!(!error.contains("secret-in-a-damaged-file"), "{error}");
    let refused = window
        .request(
            "account.setKey",
            json!({ "provider": "deepseek", "key": "sk-test-0123456789abcdefghij" }),
        )
        .await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(
        std::fs::read_to_string(home.join("credentials.json")).unwrap(),
        "{ secret-in-a-damaged-file"
    );
    let notices: Vec<&str> = window.hello["app"]["notices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|notice| notice.as_str().unwrap())
        .collect();
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert!(
        notices[0].contains("設定ファイルが壊れていた"),
        "{notices:?}"
    );
    assert!(
        notices[1].contains("タスクの一覧が壊れていた"),
        "{notices:?}"
    );
    // The damaged files are kept under other names.
    let kept: Vec<String> = std::fs::read_dir(&home)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("settings.json.") || name.starts_with("threads.json."))
        .collect();
    assert_eq!(kept.len(), 2, "{kept:?}");
    running.stop().await.unwrap();
}

#[tokio::test]
async fn a_task_on_the_local_server_runs_and_is_remembered() {
    const KEY: &str = "local-key-0123456789";
    let folder = Folder::new();
    let work = folder.0.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let dir = work.to_string_lossy().into_owned();
    let (first, first_seen) = fake_server().await;
    let (running, mut window) = start(&folder).await;

    let connected = window
        .ok("localLlm.set", json!({ "baseURL": first, "key": KEY }))
        .await;
    assert_eq!(connected["forgotKey"], false);
    assert_eq!(connected["models"][0]["id"], MODEL);
    assert_eq!(connected["settings"]["localLlm"]["baseURL"], first.as_str());
    let catalog = window
        .wait_for("catalog", |frame| frame["event"] == "catalog")
        .await;
    let model = model_value("local-llm", MODEL);
    assert_eq!(
        models_of(&catalog["catalog"], "local-llm"),
        [model.as_str()]
    );

    let created = window
        .ok(
            "thread.create",
            json!({ "workspace": dir, "model": model, "effort": "medium",
                    "permissionMode": "read-only", "text": "こんにちは", "images": [] }),
        )
        .await;
    let thread = created["thread"]["id"].as_str().unwrap().to_string();
    let turn = window.turn_ended(&thread).await;
    assert_eq!(turn["status"], "done", "{turn}");
    assert_eq!(turn["items"][0]["text"], "返事");
    let requests: Vec<String> = first_seen
        .lock()
        .unwrap()
        .iter()
        .map(|(request, _)| request.clone())
        .collect();
    assert_eq!(
        requests,
        [
            "GET /v1/models HTTP/1.1",
            "POST /v1/chat/completions HTTP/1.1"
        ]
    );
    assert!(
        first_seen
            .lock()
            .unwrap()
            .iter()
            .all(|(_, key)| key.as_deref() == Some(&format!("Bearer {KEY}"))),
        "{:?}",
        first_seen.lock().unwrap()
    );

    // The next new task starts the same way.
    let settings = window.ok("state.get", json!({})).await["settings"].clone();
    assert_eq!(settings["lastWorkspace"], dir.as_str());
    assert_eq!(settings["defaultModel"], model.as_str());
    assert_eq!(settings["defaultPermissionMode"], "read-only");
    assert_eq!(settings["workspaces"], json!([dir]));
    // Deleting its last task keeps the project listed.
    window
        .ok(
            "settings.update",
            json!({ "patch": { "lastWorkspace": null } }),
        )
        .await;
    window.ok("workspace.remove", json!({ "path": dir })).await;
    window
        .ok("thread.remove", json!({ "threadId": thread }))
        .await;
    let settings = window.ok("state.get", json!({})).await["settings"].clone();
    assert_eq!(settings["workspaces"], json!([dir]));

    // The key typed for one server never goes to another.
    let (second, second_seen) = fake_server().await;
    let moved = window
        .ok("localLlm.set", json!({ "baseURL": second, "key": "" }))
        .await;
    assert_eq!(moved["forgotKey"], true);
    assert_eq!(second_seen.lock().unwrap().len(), 1);
    assert!(
        second_seen
            .lock()
            .unwrap()
            .iter()
            .all(|(_, key)| key.is_none()),
        "{:?}",
        second_seen.lock().unwrap()
    );
    let state = window.ok("state.get", json!({})).await;
    assert_eq!(state["accounts"]["localLlm"]["keyed"], false);
    assert!(!leaked(&window, &[connected, moved, state], KEY));

    let removed = window.ok("localLlm.remove", json!({})).await;
    assert!(removed["settings"]["localLlm"]["baseURL"].is_null());
    running.stop().await.unwrap();
}

#[tokio::test]
async fn the_chatgpt_sign_in_opens_one_page_that_no_window_sees() {
    let folder = Folder::new();
    let opened = Opened::default();
    // Nothing listens there: the test never completes a sign-in.
    let backend = services_at("http://127.0.0.1:9", opened.clone());
    let running = start_server(&folder, "s", TOKEN, backend, None).await;
    let mut window = Window::open(&running).await;

    let started = window.ok("chatgpt.login", json!({})).await;
    assert_eq!(started["login"]["phase"], "starting");
    let again = window
        .request("chatgpt.login", json!({}))
        .await
        .unwrap_err();
    assert_eq!(again, "ChatGPT sign-in already running");
    window
        .wait_for("the browser phase", |frame| {
            frame["event"] == "login" && frame["login"]["phase"] == "browser"
        })
        .await;
    // Opened right after the phase was published.
    let url = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(url) = opened.lock().unwrap().first() {
                return url.clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(url.starts_with("http://127.0.0.1:9/issuer"), "{url}");
    let second = Window::open(&running).await;
    assert_eq!(second.hello["login"]["phase"], "browser");

    window.ok("chatgpt.cancel", json!({})).await;
    window
        .wait_for("idle again", |frame| {
            frame["event"] == "login" && frame["login"]["phase"] == "idle"
        })
        .await;
    assert!(!leaked(&window, &[started], "code_challenge"));
    assert!(!second.hello.to_string().contains("code_challenge"));

    // Signing out without a sign-in needs no server.
    let signed_out = window.ok("chatgpt.logout", json!({})).await;
    assert_eq!(signed_out["accounts"]["chatgpt"]["signedIn"], false);
    let usage = window.ok("chatgpt.usage", json!({})).await;
    assert_eq!(usage, json!({ "usage": { "status": "signed-out" } }));
    // Signing in again works after a cancelled attempt.
    window.ok("chatgpt.login", json!({})).await;
    window.ok("chatgpt.logout", json!({})).await;
    running.stop().await.unwrap();
}
