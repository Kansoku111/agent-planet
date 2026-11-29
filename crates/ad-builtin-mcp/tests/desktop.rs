//! The desktop server with stand-ins for the PowerShell helper and the UI CLI: nothing on
//! the real screen is read or touched.

mod common;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use ad_builtin_mcp::desktop::{DesktopServer, HelperCommand, UiCommand};
use ad_mcp::McpServer;
use base64::Engine as _;
use common::{App, call, config, connect, text};
use serde_json::{Value, json};

/// A folder of the test's own, removed when it ends.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Folder {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!(
            "ad-desktop-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Folder(dir)
    }

    fn log(&self) -> PathBuf {
        self.0.join("helper.log")
    }

    /// How often the helper was started, and the requests it was sent.
    fn seen(&self) -> (usize, Vec<Value>) {
        let log = std::fs::read_to_string(self.log()).unwrap_or_default();
        let starts = log.lines().filter(|line| *line == "started").count();
        let requests = log
            .lines()
            .filter(|line| *line != "started")
            .map(|line| {
                assert!(line.is_ascii(), "not ASCII: {line}");
                serde_json::from_str(line).unwrap()
            })
            .collect();
        (starts, requests)
    }

    fn requests(&self, cmd: &str) -> Vec<Value> {
        let (_, requests) = self.seen();
        requests.into_iter().filter(|r| r["cmd"] == cmd).collect()
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn node() -> PathBuf {
    ad_builtin_mcp::external::node().expect("these tests need Node.js")
}

fn fake(name: &str) -> OsString {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fake")
        .join(name)
        .into_os_string()
}

fn helper(folder: &Folder, mode: &str, ready: Duration, per_call: Duration) -> HelperCommand {
    HelperCommand {
        program: node(),
        args: vec![fake("desktop-helper.cjs"), folder.log().into(), mode.into()],
        // Not the test's folder: the helper may outlive the test by a moment, and Windows
        // cannot remove a running program's working folder.
        cwd: std::env::temp_dir(),
        ready_timeout: ready,
        call_timeout: per_call,
    }
}

const PATIENT: Duration = Duration::from_secs(30);

async fn serve(server: DesktopServer) -> (App, McpServer) {
    let app = App::start().await;
    let grant = app.host.grant(Arc::new(server)).unwrap();
    let client = connect(config(grant.spec("desktop", &app.base())))
        .await
        .unwrap();
    (app, client)
}

fn names(server: &McpServer) -> Vec<String> {
    server
        .tools()
        .iter()
        .map(|tool| tool.name.clone())
        .collect()
}

/// What the fake helper was asked to capture, from the screenshot in a result.
fn captured(result: &Value) -> String {
    let image = result["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|block| block["type"] == "image")
        .unwrap_or_else(|| panic!("no image in {result}"));
    assert_eq!(image["mimeType"], "image/jpeg");
    let data = base64::engine::general_purpose::STANDARD
        .decode(image["data"].as_str().unwrap())
        .unwrap();
    String::from_utf8(data).unwrap()
}

async fn ok(server: &McpServer, tool: &str, arguments: Value) -> Value {
    let result = call(server, tool, arguments).await.unwrap();
    assert_ne!(result["isError"], true, "{tool}: {result}");
    result
}

async fn failed(server: &McpServer, tool: &str, arguments: Value) -> String {
    let result = call(server, tool, arguments).await.unwrap();
    assert_eq!(result["isError"], true, "{tool}: {result}");
    text(&result)
}

#[tokio::test]
async fn screenshot_coordinates_reach_the_screen_as_physical_pixels() {
    let folder = Folder::new();
    let command = helper(&folder, "", PATIENT, PATIENT);
    let (_app, server) = serve(DesktopServer::with_commands(command, None)).await;
    let mut listed = names(&server);
    listed.sort();
    assert_eq!(
        listed,
        [
            "click",
            "drag",
            "focus_window",
            "list_windows",
            "move_mouse",
            "press_keys",
            "screenshot",
            "scroll",
            "type_text",
            "wait",
            "zoom"
        ]
    );
    // Without the UI CLI, its tools are not mentioned either.
    let instructions = server.instructions().unwrap();
    assert!(instructions.contains("screenshot"), "{instructions}");
    assert!(!instructions.contains("ui_snapshot"), "{instructions}");
    // The helper starts with the first call, not with the session.
    assert_eq!(folder.seen().0, 0);

    let shot = ok(&server, "screenshot", json!({})).await;
    assert!(
        text(&shot).contains("Display 0 (primary): screenshot is 1280x720 px (screen 2560x1440)"),
        "{shot}"
    );
    assert_eq!(captured(&shot), "0,0 2560x1440 -> 1280x720 cursor=true");
    let at = json!({ "x": 640, "y": 360, "settle_ms": 0 });
    let clicked = ok(&server, "click", at).await;
    assert_eq!(text(&clicked), "Clicked left at (640, 360).");
    assert!(captured(&clicked).starts_with("0,0 2560x1440"));
    let click = &folder.requests("click")[0];
    assert_eq!((&click["x"], &click["y"]), (&json!(1280), &json!(720)));
    let outside = failed(&server, "click", json!({ "x": 1280, "y": 0 })).await;
    assert!(outside.contains("範囲外"), "{outside}");

    let windows = ok(&server, "list_windows", json!({})).await;
    assert_eq!(
        text(&windows),
        "handle=42 [CalculatorApp] \"Calc — 計算\" (focused) display 1 at (40, 40) 400x600"
    );
    // Focusing follows the window to its display.
    let by_title = json!({ "title": "calc", "screenshot": false });
    let focused = ok(&server, "focus_window", by_title).await;
    assert_eq!(text(&focused), "Focused \"Calc — 計算\".");
    let quiet_move = json!({ "x": 10, "y": 10, "screenshot": false });
    ok(&server, "move_mouse", quiet_move).await;
    let moved = &folder.requests("move")[0];
    assert_eq!((&moved["x"], &moved["y"]), (&json!(2570), &json!(10)));

    let twice = json!({ "keys": "ctrl+;", "repeat": 2, "screenshot": false });
    ok(&server, "press_keys", twice).await;
    let keys = folder.requests("keys");
    assert_eq!(keys.len(), 2);
    assert_eq!(keys[0]["keys"], json!([17, 16, 187]));
    let japanese = json!({ "text": "日本語 😀", "screenshot": false });
    ok(&server, "type_text", japanese).await;
    assert_eq!(folder.requests("type")[0]["text"], "日本語 😀");
    assert_eq!(folder.seen().0, 1);
    server.shutdown().await;
}

#[tokio::test]
async fn a_broken_helper_is_replaced_and_a_refusal_is_not() {
    let folder = Folder::new();
    let command = helper(&folder, "", PATIENT, Duration::from_secs(5));
    let (_app, server) = serve(DesktopServer::with_commands(command, None)).await;
    let typing = |text: &str| json!({ "text": text, "screenshot": false });

    let refused = failed(&server, "type_text", typing("refuse")).await;
    assert_eq!(refused, "入力できません");
    ok(&server, "type_text", typing("again")).await;
    assert_eq!(folder.seen().0, 1);

    let crashed = failed(&server, "type_text", typing("crash")).await;
    assert!(crashed.contains("終了しました"), "{crashed}");
    ok(&server, "type_text", typing("back")).await;
    assert_eq!(folder.seen().0, 2);

    let stuck = failed(&server, "type_text", typing("hang")).await;
    assert!(
        stuck.contains("時間内に終わりませんでした（type）"),
        "{stuck}"
    );
    ok(&server, "type_text", typing("and again")).await;
    assert_eq!(folder.seen().0, 3);
    server.shutdown().await;
}

#[tokio::test]
async fn a_helper_that_never_gets_ready_fails_the_call() {
    let folder = Folder::new();
    let command = helper(&folder, "silent", Duration::from_secs(2), PATIENT);
    let (_app, server) = serve(DesktopServer::with_commands(command, None)).await;
    for starts in 1..=2 {
        let error = failed(&server, "screenshot", json!({})).await;
        assert!(error.contains("時間内に起動しませんでした"), "{error}");
        assert_eq!(folder.seen().0, starts);
    }
    server.shutdown().await;
}

#[tokio::test]
async fn the_ui_tools_run_the_cli_with_its_own_state_folder() {
    let folder = Folder::new();
    let ui = UiCommand {
        program: node(),
        prefix: vec![fake("agent-desktop.cjs")],
        state: Some(folder.0.join("desktop-ui")),
        cwd: folder.0.clone(),
    };
    let command = helper(&folder, "", PATIENT, PATIENT);
    let (_app, server) = serve(DesktopServer::with_commands(command, Some(ui))).await;
    let listed = names(&server);
    for tool in ["ui_list", "ui_snapshot", "ui_find", "ui_act"] {
        assert!(listed.iter().any(|name| name == tool), "{listed:?}");
    }
    assert!(server.instructions().unwrap().contains("ui_snapshot"));

    let query = json!({ "app": "calc.exe", "name": "-1" });
    let found = ok(&server, "ui_find", query).await;
    let envelope: Value = serde_json::from_str(&text(&found)).unwrap();
    let argv = envelope["data"]["argv"].as_array().unwrap();
    assert_eq!(argv[0], "find");
    assert!(argv.contains(&json!("--name=-1")), "{argv:?}");
    assert_eq!(
        Path::new(envelope["data"]["home"].as_str().unwrap()),
        folder.0.join("desktop-ui")
    );
    // The CLI creates that folder itself, with its own permissions.
    assert!(!folder.0.join("desktop-ui").exists());
    let refused = failed(&server, "ui_snapshot", json!({ "app": "refuse" })).await;
    assert!(refused.contains("APP_NOT_FOUND"), "{refused}");
    let unqualified = json!({ "action": "click", "ref": "e1" });
    let invalid = failed(&server, "ui_act", unqualified).await;
    assert!(invalid.contains("ref"), "{invalid}");
    // The UI tools need no helper.
    assert_eq!(folder.seen().0, 0);
    server.shutdown().await;
}

/// The real helper (and, when installed, the real UI CLI), only reading: it moves and
/// types nothing. Run by hand with
/// `cargo test -p ad-builtin-mcp --test desktop -- --ignored`. What is on the screen is
/// never printed, also not by a failing check.
#[cfg(windows)]
#[tokio::test]
#[ignore = "reads the real screen of this PC"]
async fn the_real_helper_reads_the_screen() {
    let folder = Folder::new();
    let app = App::start().await;
    let desktop = DesktopServer::new(&folder.0).unwrap();
    let grant = app.host.grant(Arc::new(desktop)).unwrap();
    let server = connect(config(grant.spec("desktop", &app.base())))
        .await
        .unwrap();
    let image_size = |result: &Value| {
        assert_ne!(result["isError"], true, "{}", text(result));
        let data = base64::engine::general_purpose::STANDARD
            .decode(result["content"][1]["data"].as_str().expect("no image"))
            .unwrap();
        assert_eq!(&data[..2], [0xff, 0xd8], "not a JPEG");
        data.len()
    };
    let shot = call(&server, "screenshot", json!({})).await.unwrap();
    assert!(text(&shot).starts_with("Display 0"), "{}", text(&shot));
    println!("{} ({} bytes)", text(&shot), image_size(&shot));
    let corner = json!({ "x1": 0, "y1": 0, "x2": 100, "y2": 100 });
    let zoomed = call(&server, "zoom", corner).await.unwrap();
    println!("zoom: {} bytes", image_size(&zoomed));

    let windows = call(&server, "list_windows", json!({})).await.unwrap();
    assert_ne!(windows["isError"], true);
    let listed = text(&windows);
    let count = listed
        .lines()
        .filter(|line| line.starts_with("handle="))
        .count();
    assert!(count > 0, "no window line");
    println!("windows: {count}");

    if names(&server).iter().any(|name| name == "ui_list") {
        let apps = call(&server, "ui_list", json!({ "kind": "windows" }))
            .await
            .unwrap();
        let envelope: Value = serde_json::from_str(&text(&apps)).expect("no JSON envelope");
        assert_eq!(
            envelope["ok"], true,
            "ui_list failed: {}",
            envelope["error"]
        );
        println!("ui_list: ok");
    } else {
        println!("ui_list: agent-desktop is not installed");
    }

    server.shutdown().await;
    // The helper ends with the grant's sessions; then its folder can go.
    app.host.revoke(&grant.id);
    for _ in 0..100 {
        if std::fs::remove_dir_all(&folder.0).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!folder.0.exists(), "the helper did not end");
}
