//! The server over real loopback connections, each test on its own data folder and port.

mod common;

use std::path::Path;
use std::time::Duration;

use ad_server::config::AppPaths;
use ad_server::instance::{Claim, Launch, ServerInfo, try_lock, write_json};
use ad_server::server::{self, Running};
use common::{Folder, TOKEN, call, next_frame, open, send, serve};
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

struct Answer {
    status: u16,
    head: String,
    body: String,
}

async fn http(port: u16, method: &str, path: &str, host: &str) -> Answer {
    http_with(port, method, path, host, "").await
}

/// `extra`: more header lines, each ending in \r\n.
async fn http_with(port: u16, method: &str, path: &str, host: &str, extra: &str) -> Answer {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await.unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    Answer {
        status: head[9..12].parse().unwrap(),
        head: head.to_ascii_lowercase(),
        body: body.into(),
    }
}

async fn get(running: &Running, path: &str) -> Answer {
    http(
        running.port,
        "GET",
        path,
        &format!("127.0.0.1:{}", running.port),
    )
    .await
}

#[tokio::test]
async fn serves_the_ui_and_health() {
    let folder = Folder::new();
    let running = serve(&folder, "stamp-1", TOKEN).await;

    let ping: Value = serde_json::from_str(&get(&running, "/api/ping").await.body).unwrap();
    assert_eq!(
        ping,
        json!({ "app": "agent-planet", "version": env!("CARGO_PKG_VERSION"), "codeStamp": "stamp-1",
                "busy": false, "clients": 0, "remoteClients": 0 })
    );

    let index = get(&running, "/?t=x").await;
    assert_eq!(index.status, 200);
    assert!(index.body.contains("<title>ui</title>"));
    assert!(index.head.contains("content-type: text/html"));
    assert!(index.head.contains("cache-control: no-cache"));
    for header in [
        "x-content-type-options: nosniff",
        "referrer-policy: no-referrer",
        "x-frame-options: deny",
    ] {
        assert!(index.head.contains(header), "{header}");
    }
    let asset = get(&running, "/assets/app.js").await;
    assert_eq!(asset.body, "console.log(1)");
    assert!(asset.head.contains("immutable"));
    // Unknown paths get the single page; paths that leave the folder get nothing.
    assert!(
        get(&running, "/some/page")
            .await
            .body
            .contains("<title>ui</title>")
    );
    for path in [
        "/../secret.txt",
        "/%2e%2e/secret.txt",
        "/assets/..%2F..%2Fsecret.txt",
    ] {
        let answer = get(&running, path).await;
        assert!(!answer.body.contains("secret"), "{path}: {}", answer.body);
    }

    assert_eq!(
        http(running.port, "GET", "/", "evil.example").await.status,
        421
    );
    let local = format!("localhost:{}", running.port);
    assert_eq!(http(running.port, "GET", "/", &local).await.status, 200);
    assert_eq!(http(running.port, "POST", "/", &local).await.status, 405);
    assert_eq!(
        get(&running, &format!("/api/auth?t={TOKEN}")).await.status,
        200
    );
    assert_eq!(get(&running, "/api/auth?t=wrong").await.status, 403);
    assert_eq!(get(&running, "/api/auth").await.status, 403);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn files_need_the_token() {
    let folder = Folder::new();
    let running = serve(&folder, "s", TOKEN).await;
    let attachments = folder.paths().attachments;
    std::fs::write(attachments.join("ab-1.png"), "png").unwrap();
    std::fs::write(attachments.join("notes.txt"), "text").unwrap();

    assert_eq!(get(&running, "/attachments/ab-1.png").await.status, 403);
    assert_eq!(
        get(&running, &format!("/attachments/ab-1.png?t={TOKEN}"))
            .await
            .body,
        "png"
    );
    assert_eq!(
        get(&running, &format!("/attachments/notes.txt?t={TOKEN}"))
            .await
            .status,
        404
    );

    let image = folder.0.join("a b.svg");
    std::fs::write(&image, "<svg/>").unwrap();
    let encoded: String = image
        .to_string_lossy()
        .bytes()
        .map(|byte| format!("%{byte:02X}"))
        .collect();
    assert_eq!(
        get(&running, &format!("/local-image?path={encoded}"))
            .await
            .status,
        403
    );
    let shown = get(&running, &format!("/local-image?t={TOKEN}&path={encoded}")).await;
    assert_eq!((shown.status, shown.body.as_str()), (200, "<svg/>"));
    assert!(
        shown
            .head
            .contains("content-security-policy: default-src 'none'")
    );
    // An unchanged picture is not downloaded again; a changed one is.
    let etag = shown
        .head
        .lines()
        .find_map(|line| line.strip_prefix("etag: "))
        .expect("an etag")
        .to_string();
    let host = format!("127.0.0.1:{}", running.port);
    let path = format!("/local-image?t={TOKEN}&path={encoded}");
    let again = http_with(
        running.port,
        "GET",
        &path,
        &host,
        &format!("If-None-Match: {etag}\r\n"),
    )
    .await;
    assert_eq!((again.status, again.body.as_str()), (304, ""));
    std::fs::write(&image, "<svg></svg>").unwrap();
    let changed = http_with(
        running.port,
        "GET",
        &path,
        &host,
        &format!("If-None-Match: {etag}\r\n"),
    )
    .await;
    assert_eq!(
        (changed.status, changed.body.as_str()),
        (200, "<svg></svg>")
    );
    // Not through a device or share, even to a local file.
    if cfg!(windows) {
        let device: String = format!("\\\\.\\{}", image.to_string_lossy())
            .bytes()
            .map(|byte| format!("%{byte:02X}"))
            .collect();
        let refused = get(&running, &format!("/local-image?t={TOKEN}&path={device}")).await;
        assert_eq!(refused.status, 404);
    }
    // Only images, and only by absolute path.
    assert_eq!(
        get(&running, &format!("/local-image?t={TOKEN}&path=a.svg"))
            .await
            .status,
        404
    );
    let secret: String = folder
        .0
        .join("secret.txt")
        .to_string_lossy()
        .bytes()
        .map(|byte| format!("%{byte:02X}"))
        .collect();
    assert_eq!(
        get(&running, &format!("/local-image?t={TOKEN}&path={secret}"))
            .await
            .status,
        404
    );
    running.stop().await.unwrap();
}

#[tokio::test]
async fn the_socket_needs_the_token_and_the_apps_origin() {
    let folder = Folder::new();
    let running = serve(&folder, "s", TOKEN).await;
    let own = format!("http://127.0.0.1:{}", running.port);
    assert_eq!(open(running.port, "wrong", &own).await.err(), Some(403));
    assert_eq!(
        open(running.port, TOKEN, "http://evil.example").await.err(),
        Some(403)
    );
    // The dev server's origin only with --dev.
    assert_eq!(
        open(running.port, TOKEN, "http://127.0.0.1:5173")
            .await
            .err(),
        Some(403)
    );
    assert!(open(running.port, TOKEN, &own).await.is_ok());
    // Either loopback name, as in the old app.
    assert!(
        open(
            running.port,
            TOKEN,
            &format!("http://localhost:{}", running.port)
        )
        .await
        .is_ok()
    );
    // A DNS name pointed at 127.0.0.1 arrives as the Host.
    let mut request = format!("ws://127.0.0.1:{}/ws?t={TOKEN}", running.port)
        .into_client_request()
        .unwrap();
    request.headers_mut().insert("origin", own.parse().unwrap());
    request
        .headers_mut()
        .insert("host", "evil.example".parse().unwrap());
    let refused = connect_async(request).await.err();
    assert!(
        matches!(&refused, Some(WsError::Http(response)) if response.status() == 403),
        "{refused:?}"
    );
    running.stop().await.unwrap();
}

#[tokio::test]
async fn requests_get_replies_after_hello() {
    let folder = Folder::new();
    let running = serve(&folder, "s", TOKEN).await;
    let mut socket = open(
        running.port,
        TOKEN,
        &format!("http://127.0.0.1:{}", running.port),
    )
    .await
    .unwrap();

    let hello = next_frame(&mut socket).await;
    assert_eq!(hello["event"], "hello");
    let state = &hello["state"];
    // Every key of docs/spec/protocol.md §3; the UI reads them without checking.
    let mut keys: Vec<&str> = state
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "accounts",
            "agyModels",
            "agyStatus",
            "agyTasks",
            "agyVersion",
            "app",
            "catalog",
            "chatgptUsage",
            "claudeLimits",
            "codexLogin",
            "codexModels",
            "codexTasks",
            "handoffs",
            "login",
            "modelUpdate",
            "openTargets",
            "permissionModes",
            "remoteAccess",
            "runtime",
            "settings",
            "taskPresets",
            "teams",
            "terminals",
            "threads",
            "updates",
            "usage",
        ]
    );
    assert_eq!(state["runtime"]["danger-full-access"], "ready");
    assert_eq!(
        state["app"]["dataDir"],
        folder.paths().home.to_string_lossy().as_ref()
    );
    assert_eq!(state["threads"], json!([]));
    assert_eq!(state["app"]["remote"], false);
    assert!(folder.paths().my_pc.is_dir());

    assert_eq!(state["app"]["notices"], json!([]));
    assert_eq!(
        state["settings"]["defaultPermissionMode"],
        "workspace-write"
    );
    assert_eq!(state["accounts"]["codex"]["signedIn"], false);
    assert_eq!(state["chatgptUsage"], json!({ "status": "signed-out" }));

    assert_eq!(
        call(&mut socket, 1, "state.get").await,
        json!({ "id": 1, "ok": true, "result": state })
    );
    assert_eq!(
        call(&mut socket, 7, "state.ping").await,
        json!({ "id": 7, "ok": true, "result": null })
    );
    // A read of nothing, and a request that cannot be met says why.
    assert_eq!(
        call(&mut socket, 2, "team.childTurns").await,
        json!({ "id": 2, "ok": true, "result": { "turns": [] } })
    );
    let refused = call(&mut socket, 3, "preset.inspect").await;
    assert_eq!(refused["ok"], false);
    assert_eq!(refused["error"], "元タスクが不正です");
    // The UI looks for this prefix to say the server is older than the window.
    assert_eq!(
        call(&mut socket, 5, "no.such").await,
        json!({ "id": 5, "ok": false, "error": "unknown request: no.such" })
    );

    // Frames that are not requests get no reply: the next one answers the next request.
    for junk in [
        "not json",
        "[]",
        r#"{"type":"state.get"}"#,
        r#"{"id":1.5,"type":"state.get"}"#,
        r#"{"id":9}"#,
    ] {
        send(&mut socket, junk).await;
    }
    assert_eq!(
        call(&mut socket, 6, "workspace.git").await["result"],
        json!({ "git": null })
    );

    // Events reach every window.
    running
        .app
        .hub
        .broadcast("settings", json!({ "settings": { "theme": "light" } }));
    assert_eq!(
        next_frame(&mut socket).await,
        json!({ "event": "settings", "settings": { "theme": "light" } })
    );
    assert_eq!(running.app.hub.count(), 1);
    running.stop().await.unwrap();
}

#[tokio::test]
async fn quit_needs_the_token_and_closes_the_windows() {
    let folder = Folder::new();
    let running = serve(&folder, "s", TOKEN).await;
    let port = running.port;
    let host = format!("127.0.0.1:{port}");
    let mut socket = open(port, TOKEN, &format!("http://{host}")).await.unwrap();
    next_frame(&mut socket).await;

    assert_eq!(
        http(port, "GET", &format!("/api/quit?t={TOKEN}"), &host)
            .await
            .status,
        403
    );
    assert_eq!(
        http(port, "POST", "/api/quit?t=wrong", &host).await.status,
        403
    );
    assert_eq!(
        http(port, "POST", &format!("/api/quit?t={TOKEN}"), &host)
            .await
            .body,
        "bye"
    );
    let closed = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .unwrap();
    assert!(
        matches!(closed, Some(Ok(Message::Close(_))) | Some(Err(_)) | None),
        "{closed:?}"
    );
    tokio::time::timeout(Duration::from_secs(10), running.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
}

#[tokio::test]
async fn stops_once_no_window_is_left() {
    let folder = Folder::new();
    let running = serve(&folder, "s", TOKEN).await;
    let mut socket = open(
        running.port,
        TOKEN,
        &format!("http://127.0.0.1:{}", running.port),
    )
    .await
    .unwrap();
    next_frame(&mut socket).await;
    tokio::spawn(server::exit_when_idle(
        running.app.clone(),
        Duration::from_millis(300),
    ));

    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!running.app.shutdown.is_cancelled(), "a window is open");
    socket.close(None).await.unwrap();
    drop(socket);
    tokio::time::timeout(Duration::from_secs(5), running.app.shutdown.cancelled())
        .await
        .unwrap();
    running.wait().await.unwrap();
}

fn launch<'a>(paths: &'a AppPaths, stamp: &'a str) -> Launch<'a> {
    Launch {
        paths,
        code_stamp: stamp,
        open_window: None,
        poll: Duration::from_millis(100),
        lock_patience: Duration::from_millis(300),
    }
}

/// A running instance as `main` leaves it: serving, with its `server.json`.
async fn instance(folder: &Folder, stamp: &str) -> Running {
    std::fs::create_dir_all(folder.paths().home).unwrap();
    let running = serve(folder, stamp, TOKEN).await;
    let info = ServerInfo {
        port: running.port,
        token: TOKEN.into(),
        pid: std::process::id(),
    };
    write_json(&folder.paths().server_info, &info).unwrap();
    running
}

#[tokio::test]
async fn a_first_launch_owns_the_folder() {
    let folder = Folder::new();
    let paths = folder.paths();
    // What a crashed instance leaves behind does not count.
    std::fs::create_dir_all(&paths.home).unwrap();
    write_json(
        &paths.server_info,
        &ServerInfo {
            port: 9,
            token: "old".into(),
            pid: 1,
        },
    )
    .unwrap();
    let claim = launch(&paths, "new").claim().await.unwrap();
    let Claim::Own {
        lock,
        takeover: None,
    } = claim
    else {
        panic!("{claim:?}")
    };
    assert!(
        try_lock(&paths.lock).unwrap().is_none(),
        "the folder is locked"
    );
    // A second launch cannot serve it and gives up.
    assert!(launch(&paths, "new").claim().await.is_err());
    drop(lock);
    assert!(try_lock(&paths.lock).unwrap().is_some());
}

#[tokio::test]
async fn the_same_code_is_not_replaced() {
    let folder = Folder::new();
    let running = instance(&folder, "same").await;
    let shown = std::sync::Mutex::new(Vec::new());
    let open = |url: &str| shown.lock().unwrap().push(url.to_string());
    let paths = folder.paths();
    let claim = Launch {
        open_window: Some(&open),
        ..launch(&paths, "same")
    }
    .claim()
    .await
    .unwrap();
    assert!(matches!(claim, Claim::Defer), "{claim:?}");
    assert_eq!(*shown.lock().unwrap(), [running.url()]);
    assert!(!running.app.shutdown.is_cancelled());
    running.stop().await.unwrap();
}

#[tokio::test]
async fn an_idle_older_instance_hands_over_its_port_and_token() {
    let folder = Folder::new();
    let running = instance(&folder, "old").await;
    let port = running.port;
    let paths = folder.paths();
    let old = tokio::spawn(running.wait());
    let claim = tokio::time::timeout(Duration::from_secs(30), launch(&paths, "new").claim())
        .await
        .unwrap()
        .unwrap();
    let Claim::Own {
        takeover: Some(takeover),
        ..
    } = claim
    else {
        panic!("{claim:?}")
    };
    assert_eq!(
        (takeover.port, takeover.token.as_str(), takeover.windows),
        (port, TOKEN, 0)
    );
    old.await.unwrap().unwrap();
}

#[tokio::test]
async fn another_folders_instance_on_the_port_is_left_alone() {
    let other = Folder::new();
    let running = instance(&other, "old").await;
    // A stale server.json whose port now belongs to an instance with another token.
    let folder = Folder::new();
    let paths = folder.paths();
    std::fs::create_dir_all(&paths.home).unwrap();
    write_json(
        &paths.server_info,
        &ServerInfo {
            port: running.port,
            token: "mine".into(),
            pid: 1,
        },
    )
    .unwrap();
    let claim = launch(&paths, "new").claim().await.unwrap();
    assert!(
        matches!(claim, Claim::Own { takeover: None, .. }),
        "{claim:?}"
    );
    assert!(!running.app.shutdown.is_cancelled());
    running.stop().await.unwrap();
}

#[test]
fn the_code_stamp_follows_the_built_ui() {
    let folder = Folder::new();
    let ui = folder.0.join("ui");
    let exe = std::env::current_exe().unwrap();
    let before = ad_server::code_stamp::code_stamp(&exe, &ui);
    assert_eq!(before.len(), 16);
    assert_eq!(before, ad_server::code_stamp::code_stamp(&exe, &ui));
    std::fs::write(
        ui.join("index.html"),
        "<!doctype html><title>rebuilt ui</title>",
    )
    .unwrap();
    assert_ne!(before, ad_server::code_stamp::code_stamp(&exe, &ui));
    assert_eq!(ad_server::code_stamp::ui_build(Path::new("missing")), "0");
}

#[tokio::test]
async fn state_watch_filters_turn_events_over_websocket() {
    let folder = Folder::new();
    let running = serve(&folder, "stamp-watch", TOKEN).await;
    let origin = format!("http://127.0.0.1:{}", running.port);
    let mut socket = open(running.port, TOKEN, &origin).await.unwrap();
    let _hello = next_frame(&mut socket).await;

    send(
        &mut socket,
        &json!({ "id": 1, "type": "state.watch", "ids": ["t1"] }).to_string(),
    )
    .await;
    assert_eq!(
        next_frame(&mut socket).await,
        json!({ "id": 1, "ok": true, "result": null })
    );
    running
        .app
        .hub
        .broadcast("turn", json!({ "threadId": "t2", "turn": { "id": "u1" } }));
    running.app.hub.broadcast(
        "thread",
        json!({ "thread": { "id": "t2", "title": "other" } }),
    );
    running
        .app
        .hub
        .broadcast("turn", json!({ "threadId": "t1", "turn": { "id": "u2" } }));

    let first = next_frame(&mut socket).await;
    assert_eq!(first["event"], "thread");
    assert_eq!(first["thread"]["id"], "t2");
    let second = next_frame(&mut socket).await;
    assert_eq!(second["event"], "turn");
    assert_eq!(second["threadId"], "t1");
    assert_eq!(second["turn"]["id"], "u2");

    running.stop().await.unwrap();
}

#[tokio::test]
async fn gzip_compresses_large_static_assets_when_accepted() {
    use std::io::Read as _;

    let folder = Folder::new();
    let running = serve(&folder, "stamp-gz", TOKEN).await;
    let payload = "console.log('agent-planet');\n".repeat(120);
    std::fs::write(folder.0.join("ui/assets/bundle.js"), &payload).unwrap();

    let send_raw = |method: &str, extra_headers: &str| {
        let port = running.port;
        let request = format!(
            "{method} /assets/bundle.js HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{extra_headers}Connection: close\r\n\r\n"
        );
        async move {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.unwrap();
            let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
            let head = String::from_utf8_lossy(&raw[..split]).to_ascii_lowercase();
            (head, raw[split + 4..].to_vec())
        }
    };

    // GET with Accept-Encoding: gzip returns valid gzip that decompresses to the original body.
    let (head, body) = send_raw("GET", "Accept-Encoding: gzip\r\n").await;
    assert!(head.starts_with("http/1.1 200"));
    assert!(head.contains("content-encoding: gzip"), "{head}");
    assert!(head.contains("vary: accept-encoding"), "{head}");
    assert!(body.len() < payload.len() / 2);
    let mut decoded = String::new();
    flate2::read::GzDecoder::new(body.as_slice())
        .read_to_string(&mut decoded)
        .unwrap();
    assert_eq!(decoded, payload);

    // GET without Accept-Encoding returns the uncompressed body with Vary: Accept-Encoding.
    let (plain_head, plain_body) = send_raw("GET", "").await;
    assert!(plain_head.starts_with("http/1.1 200"));
    assert!(!plain_head.contains("content-encoding:"), "{plain_head}");
    assert!(plain_head.contains("vary: accept-encoding"), "{plain_head}");
    assert_eq!(plain_body, payload.as_bytes());

    // HEAD with Accept-Encoding: gzip advertises gzip with an empty body.
    let (head_only, head_body) = send_raw("HEAD", "Accept-Encoding: gzip\r\n").await;
    assert!(head_only.starts_with("http/1.1 200"));
    assert!(head_only.contains("content-encoding: gzip"), "{head_only}");
    assert!(head_body.is_empty());

    running.stop().await.unwrap();
}
