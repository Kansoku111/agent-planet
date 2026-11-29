//! API keys checked with a fake service on this PC before they are saved.

mod common;

use std::sync::{Arc, Mutex};

use common::{Folder, Opened, TOKEN, Window, services_at, start_server};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// One request the fake service got: its path, key and workspace.
#[derive(Clone, Debug, PartialEq)]
struct Asked {
    path: String,
    key: String,
    workspace: Option<String>,
}

const SCOPE: &str = "This key is not scoped to a workspace; set anthropic-workspace-id.";

/// The Claude API and the other model lists, answering by the key and workspace.
fn answer_for(asked: &Asked) -> (u16, Value) {
    let error = |message: &str| json!({ "error": { "message": message } });
    let path = asked.path.as_str();
    if path.starts_with("/anthropic/v1/organizations/workspaces?") {
        let list = json!({ "data": [
            { "id": "wrkspc_good", "name": "Good" },
            { "id": "wrkspc_old", "name": "Old", "archived_at": "2026-01-01" },
        ] });
        return (200, list);
    }
    if path.starts_with("/anthropic/v1/models?") {
        return match (asked.key.as_str(), asked.workspace.as_deref()) {
            ("sk-ant-api-good", None) => (200, json!({ "data": [] })),
            ("sk-ant-api-good", Some(_)) => (400, error(SCOPE)),
            ("sk-ant-api-personal", Some("wrkspc_good")) => (200, json!({ "data": [] })),
            ("sk-ant-api-personal", _) => (400, error(SCOPE)),
            (key, _) => (401, error(&format!("invalid x-api-key {key}"))),
        };
    }
    match (path, asked.key.as_str()) {
        ("/deepseek/models", "Bearer sk-deep-good") => (200, json!({ "data": [] })),
        ("/openai/models", _) => (403, error("missing scope")),
        ("/opencode-go/models", _) => (500, error("broken")),
        _ => (401, error("no")),
    }
}

async fn serve(mut stream: TcpStream, asked: Arc<Mutex<Vec<Asked>>>) {
    let mut bytes = Vec::new();
    let mut buffer = [0u8; 4096];
    while !bytes.windows(4).any(|end| end == b"\r\n\r\n") {
        match stream.read(&mut buffer).await {
            Ok(0) | Err(_) => return,
            Ok(read) => bytes.extend_from_slice(&buffer[..read]),
        }
    }
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let header = |name: &str| {
        text.lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(found, _)| found.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim().to_string())
    };
    let request = Asked {
        path: text.split(' ').nth(1).unwrap_or_default().to_string(),
        key: header("x-api-key")
            .or_else(|| header("authorization"))
            .unwrap_or_default(),
        workspace: header("anthropic-workspace-id"),
    };
    let (status, body) = answer_for(&request);
    asked.lock().unwrap().push(request);
    let body = body.to_string();
    let reply = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(reply.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn fake_services() -> (String, Arc<Mutex<Vec<Asked>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let record = asked.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve(stream, record.clone()));
        }
    });
    (base, asked)
}

fn take(asked: &Mutex<Vec<Asked>>) -> Vec<Asked> {
    std::mem::take(&mut asked.lock().unwrap())
}

async fn set(window: &mut Window, provider: &str, key: &str, force: bool) -> Result<Value, String> {
    let params = json!({ "provider": provider, "key": key, "force": force });
    window.request("account.setKey", params).await
}

#[tokio::test]
async fn keys_are_checked_before_they_are_saved() {
    let (base, asked) = fake_services().await;
    let folder = Folder::new();
    let backend = services_at(&base, Opened::default());
    let running = start_server(&folder, "s", TOKEN, backend, None).await;
    let mut window = Window::open(&running).await;

    // Strings that are not API keys are refused without a request.
    let id = set(&mut window, "anthropic", "apikey_01ABC", false).await;
    assert!(id.unwrap_err().contains("API キーの ID"));
    let spaced = set(&mut window, "commandCode", "a b", false).await;
    assert!(spaced.unwrap_err().contains("空白"));
    assert_eq!(take(&asked), []);

    // A refused key is saved only when the user insists; the message never quotes it.
    let refused = set(&mut window, "anthropic", "sk-ant-api-bad", false).await;
    assert_eq!(
        refused.unwrap_err(),
        "この API キーは認証に失敗しました。キーを確認してください。"
    );
    let state = window.ok("state.get", json!({})).await;
    assert_eq!(state["accounts"]["claude"]["configured"], false);
    let forced = set(&mut window, "anthropic", "sk-ant-api-bad", true)
        .await
        .unwrap();
    assert_eq!(forced["check"]["status"], "invalid");
    assert_eq!(forced["check"]["message"], "invalid x-api-key …");
    assert_eq!(forced["accounts"]["claude"]["configured"], true);
    take(&asked);

    // A personal key asks for a workspace, and offers the live ones.
    let personal = set(&mut window, "anthropic", " sk-ant-api-personal ", false)
        .await
        .unwrap();
    assert_eq!(personal["check"]["status"], "needs-workspace");
    assert_eq!(
        personal["check"]["workspaces"],
        json!([{ "id": "wrkspc_good", "name": "Good" }])
    );
    let paths: Vec<String> = take(&asked).into_iter().map(|asked| asked.path).collect();
    assert_eq!(
        paths,
        [
            "/anthropic/v1/models?limit=1",
            "/anthropic/v1/organizations/workspaces?include_default=true&limit=100",
        ]
    );
    let wrong = window
        .request(
            "account.setWorkspace",
            json!({ "workspaceId": "wrkspc_bad" }),
        )
        .await;
    assert_eq!(
        wrong.unwrap_err(),
        "このワークスペースは見つからないか、キーの持ち主に利用権限がありません"
    );
    let chosen = window
        .ok(
            "account.setWorkspace",
            json!({ "workspaceId": "wrkspc_good" }),
        )
        .await;
    assert_eq!(chosen["check"], json!({ "status": "valid" }));
    assert_eq!(chosen["accounts"]["claude"]["workspaceId"], "wrkspc_good");
    let verified = window
        .ok("account.verify", json!({ "provider": "anthropic" }))
        .await;
    assert_eq!(verified, json!({ "check": { "status": "valid" } }));
    take(&asked);

    // A new key that the saved workspace does not fit is checked without it, and the
    // workspace forgotten.
    let other = set(&mut window, "anthropic", "sk-ant-api-good", false)
        .await
        .unwrap();
    assert_eq!(other["check"]["status"], "valid");
    let workspaces: Vec<_> = take(&asked)
        .into_iter()
        .map(|asked| asked.workspace)
        .collect();
    assert_eq!(workspaces, [Some("wrkspc_good".to_string()), None]);
    assert_eq!(other["accounts"]["claude"]["workspaceId"], Value::Null);

    let deep = set(&mut window, "deepseek", "sk-deep-good", false)
        .await
        .unwrap();
    assert_eq!(deep["check"], json!({ "status": "valid" }));
    // A restricted OpenAI key may not list models; OpenCode Go failing says nothing of the key.
    let openai = set(&mut window, "openai", "sk-restricted", false)
        .await
        .unwrap();
    assert_eq!(openai["check"]["status"], "unknown");
    assert_eq!(openai["check"]["httpStatus"], 403);
    let go = set(&mut window, "opencodeGo", "sk-go", false)
        .await
        .unwrap();
    assert_eq!(go["check"]["status"], "unknown");
    let command = set(&mut window, "commandCode", "cmd-key", false)
        .await
        .unwrap();
    assert_eq!(command["check"], json!({ "status": "unverified" }));
    let unchecked = window
        .ok("account.verify", json!({ "provider": "commandCode" }))
        .await;
    assert_eq!(unchecked, json!({ "check": null }));

    let frames = serde_json::to_string(&window.events).unwrap();
    for key in ["sk-ant-api", "sk-deep-good", "sk-restricted", "cmd-key"] {
        assert!(!frames.contains(key), "{key}");
    }
    running.stop().await.unwrap();
}
