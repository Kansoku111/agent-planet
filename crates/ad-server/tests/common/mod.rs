//! Shared helpers of the integration tests: a data folder of their own, a server on a free
//! loopback port and a WebSocket client.

#![allow(dead_code)] // Each test file uses its own part.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ad_claude::launch::Env;
use ad_config::catalog::Endpoints;
use ad_config::factory::ProviderEndpoints;
use ad_server::backend::BackendOptions;
use ad_server::claude::ClaudeOptions;
use ad_server::config::AppPaths;
use ad_server::desktop::{Desktop, OpenHow};
use ad_server::key_check::KeyEndpoints;
use ad_server::server::{self, Running, ServerConfig};
use ad_server::setup::Setup;
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

/// Cargo places examples beside the app even when test binaries are nested in build/.
pub fn fake_cli() -> PathBuf {
    let fake = Path::new(env!("CARGO_BIN_EXE_ad-server"))
        .with_file_name("examples")
        .join(format!(
            "fake-claude-server{}",
            std::env::consts::EXE_SUFFIX
        ));
    assert!(
        fake.is_file(),
        "{} is missing: run `cargo test -p ad-server`",
        fake.display()
    );
    fake
}

pub const TOKEN: &str = "test-token";

/// A folder removed when the test ends.
pub struct Folder(pub PathBuf);

impl Folder {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        // Every test file has its own copy of this module inside the one test binary, so the
        // file's name keeps the copies' counters from naming the same folder.
        let file = module_path!().rsplit("::").nth(1).unwrap_or_default();
        let name = format!(
            "ad-server-test-{}-{file}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ui/assets")).unwrap();
        std::fs::write(
            dir.join("ui/index.html"),
            "<!doctype html><title>ui</title>",
        )
        .unwrap();
        std::fs::write(dir.join("ui/assets/app.js"), "console.log(1)").unwrap();
        std::fs::write(dir.join("secret.txt"), "secret").unwrap();
        Folder(dir)
    }

    pub fn paths(&self) -> AppPaths {
        AppPaths::new(&self.0.join("home"))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Pages the app asked to open, instead of opening them.
pub type Opened = Arc<Mutex<Vec<String>>>;

/// Every service at `base`, which must be on this PC: no test reaches the internet.
pub fn services_at(base: &str, opened: Opened) -> BackendOptions {
    BackendOptions {
        lists: Some(Endpoints::loopback(base).unwrap()),
        providers: ProviderEndpoints::loopback(base).unwrap(),
        key_checks: KeyEndpoints::loopback(base).unwrap(),
        // No test starts the real Codex; the GP tests put a scripted one here.
        codex: Some(Arc::new(|| {
            Err(std::io::Error::other("no Codex in this test").into())
        })),
        open_url: Arc::new(move |url: &str| {
            opened.lock().unwrap().push(url.to_string());
            Ok(())
        }),
    }
}

/// No service at all: nothing listens on this port.
pub fn offline() -> BackendOptions {
    services_at("http://127.0.0.1:9", Opened::default())
}

/// Records what the app asks of the desktop instead of doing it: no test opens a window.
#[derive(Default)]
pub struct FakeDesktop {
    pub calls: Mutex<Vec<String>>,
    /// What the folder dialog answers.
    pub picked: Mutex<Option<String>>,
    /// Whether opened windows stay behind others.
    pub background: bool,
}

#[async_trait]
impl Desktop for FakeDesktop {
    async fn pick_folder(&self, title: &str, initial: &Path) -> Option<String> {
        let call = format!("pick {title} from {}", initial.display());
        self.calls.lock().unwrap().push(call);
        self.picked.lock().unwrap().clone()
    }

    async fn open_file(&self, file: &Path, how: OpenHow) -> anyhow::Result<bool> {
        let call = format!("{how:?} {}", file.display());
        self.calls.lock().unwrap().push(call);
        Ok(self.background)
    }

    async fn open_terminal(&self, dir: &Path) -> anyhow::Result<()> {
        let call = format!("terminal {}", dir.display());
        self.calls.lock().unwrap().push(call);
        Ok(())
    }
}

pub async fn start_server(
    folder: &Folder,
    stamp: &str,
    token: &str,
    backend: BackendOptions,
    setup: Option<Arc<dyn Setup>>,
) -> Running {
    let desktop = Arc::new(FakeDesktop::default());
    start_on(folder, stamp, token, backend, setup, desktop).await
}

/// Claude Code as the tests see it: `program` instead of claude (`None`: not installed), with
/// its data in the test's folder. The same program stands in for Antigravity's `agy` (the fake
/// claude plays both). No test runs or reads the user's own.
pub fn claude_options(
    folder: &Folder,
    program: Option<PathBuf>,
    extra: &[(&str, &str)],
) -> ClaudeOptions {
    // Only what a program needs to run on Windows.
    let mut vars: Vec<(String, String)> = ["SystemRoot", "PATH", "TEMP", "TMP"]
        .into_iter()
        .filter_map(|name| Some((name.to_string(), std::env::var(name).ok()?)))
        .collect();
    let home = folder.0.join("claude").to_string_lossy().into_owned();
    vars.push(("CLAUDE_CONFIG_DIR".into(), home));
    vars.extend(
        extra
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string())),
    );
    let env = Env::from_pairs(vars);
    ClaudeOptions {
        environment: Arc::new(move || env.clone()),
        find_claude: Arc::new({
            let program = program.clone();
            move |_| program.clone()
        }),
        find_agy: Arc::new(move |_| program.clone()),
        hook_program: PathBuf::from(env!("CARGO_BIN_EXE_ad-server")),
    }
}

/// As [`start_server`], with a desktop the test looks at.
pub async fn start_on(
    folder: &Folder,
    stamp: &str,
    token: &str,
    backend: BackendOptions,
    setup: Option<Arc<dyn Setup>>,
    desktop: Arc<dyn Desktop>,
) -> Running {
    start_config(config(folder, stamp, token, backend, setup, desktop)).await
}

/// How the tests start a server; one that needs other services changes it first.
pub fn config(
    folder: &Folder,
    stamp: &str,
    token: &str,
    backend: BackendOptions,
    setup: Option<Arc<dyn Setup>>,
    desktop: Arc<dyn Desktop>,
) -> ServerConfig {
    ServerConfig {
        claude: claude_options(folder, None, &[]),
        paths: folder.paths(),
        web_dist: folder.0.join("ui"),
        dev: false,
        code_stamp: stamp.into(),
        token: token.into(),
        backend,
        setup,
        desktop,
        user: ad_server::config::UserFolders {
            home: Some(folder.0.join("user")),
            agents: Some(folder.0.join("user").join(".agents")),
        },
        ops: ad_server::ops::OpsOptions::offline(),
    }
}

pub async fn start_config(config: ServerConfig) -> Running {
    server::start(config, server::bind(0, 1).await.unwrap()).unwrap()
}

/// A server whose tasks run on `setup`.
pub async fn serve_with(
    folder: &Folder,
    stamp: &str,
    token: &str,
    setup: Arc<dyn Setup>,
) -> Running {
    start_server(folder, stamp, token, offline(), Some(setup)).await
}

/// A server as the app starts it, with no service reachable.
pub async fn serve(folder: &Folder, stamp: &str, token: &str) -> Running {
    start_server(folder, stamp, token, offline(), None).await
}

pub type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub async fn open(port: u16, token: &str, origin: &str) -> Result<Socket, u16> {
    let mut request = format!("ws://127.0.0.1:{port}/ws?t={token}")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("origin", origin.parse().unwrap());
    match connect_async(request).await {
        Ok((socket, _)) => Ok(socket),
        Err(WsError::Http(response)) => Err(response.status().as_u16()),
        Err(other) => panic!("{other}"),
    }
}

pub async fn next_frame(socket: &mut Socket) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let message = tokio::time::timeout_at(deadline, socket.next())
            .await
            .expect("no frame")
            .unwrap()
            .unwrap();
        if matches!(message, Message::Ping(_) | Message::Pong(_)) {
            continue;
        }
        return serde_json::from_str(message.to_text().unwrap()).unwrap();
    }
}

pub async fn send(socket: &mut Socket, frame: &str) {
    socket.send(Message::text(frame)).await.unwrap();
}

pub async fn call(socket: &mut Socket, id: u64, method: &str) -> Value {
    send(socket, &json!({ "id": id, "type": method }).to_string()).await;
    let reply = next_frame(socket).await;
    assert_eq!(reply["id"], id, "{reply}");
    reply
}

/// A window: requests with their replies, and the events that arrived meanwhile.
pub struct Window {
    socket: Socket,
    next: u64,
    pub events: Vec<Value>,
    pub hello: Value,
}

impl Window {
    pub async fn open(running: &Running) -> Self {
        let mut socket = open(
            running.port,
            TOKEN,
            &format!("http://127.0.0.1:{}", running.port),
        )
        .await
        .unwrap();
        let hello = next_frame(&mut socket).await;
        Window {
            socket,
            next: 0,
            events: Vec::new(),
            hello: hello["state"].clone(),
        }
    }

    /// The reply: `Ok(result)` or `Err(message)`.
    pub async fn request(&mut self, method: &str, mut params: Value) -> Result<Value, String> {
        self.next += 1;
        let id = self.next;
        params["id"] = id.into();
        params["type"] = method.into();
        send(&mut self.socket, &params.to_string()).await;
        loop {
            let frame = next_frame(&mut self.socket).await;
            if frame["id"] == id {
                return if frame["ok"] == true {
                    Ok(frame["result"].clone())
                } else {
                    Err(frame["error"].as_str().unwrap_or("").to_string())
                };
            }
            self.events.push(frame);
        }
    }

    pub async fn ok(&mut self, method: &str, params: Value) -> Value {
        match self.request(method, params).await {
            Ok(result) => result,
            Err(error) => panic!("{method}: {error}"),
        }
    }

    /// The first event (already received or still to come) that `found` accepts.
    pub async fn wait_for(&mut self, what: &str, found: impl Fn(&Value) -> bool) -> Value {
        if let Some(at) = self.events.iter().position(&found) {
            return self.events.remove(at);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let frame = tokio::time::timeout_at(deadline, next_frame(&mut self.socket))
                .await
                .unwrap_or_else(|_| panic!("no {what}; saw {:#?}", self.events));
            if found(&frame) {
                return frame;
            }
            self.events.push(frame);
        }
    }

    /// The final `turn` frame of a task (any status but running).
    pub async fn turn_ended(&mut self, thread: &str) -> Value {
        let frame = self
            .wait_for("finished turn", |frame| {
                frame["event"] == "turn"
                    && frame["threadId"] == thread
                    && frame["turn"]["status"] != "running"
            })
            .await;
        frame["turn"].clone()
    }
}
