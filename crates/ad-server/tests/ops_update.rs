//! Starting, updating and restarting the real program: an install in a temporary folder, started
//! with `launch`, takes releases from a stand-in for GitHub on 127.0.0.1. Nothing of the user's
//! is read: every folder the program looks at is inside the temporary one, and Claude Code,
//! agy and Codex are pointed at files that do not exist.
#![cfg(windows)]

mod common;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ad_server::instance::{ServerInfo, read_json};
use axum::extract::{Path as UrlPath, State};
use axum::routing::get;
use common::{Folder, Socket, next_frame, open, send};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

const PROGRAM: &str = "agent-planet.exe";

fn write(file: &Path, content: &[u8]) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, content).unwrap();
}

/// The files of a release; `program` is its executable (`None`: this build's).
fn release_files(folder: &Path, version: &str, program: Option<&[u8]>) {
    std::fs::create_dir_all(folder).unwrap();
    match program {
        Some(content) => write(&folder.join(PROGRAM), content),
        None => drop(std::fs::copy(env!("CARGO_BIN_EXE_ad-server"), folder.join(PROGRAM)).unwrap()),
    }
    write(
        &folder.join("release.json"),
        json!({ "name": "agent-planet", "version": version })
            .to_string()
            .as_bytes(),
    );
    write(&folder.join("web/dist/index.html"), version.as_bytes());
    write(&folder.join("package.json"), b"{\"name\":\"agent-planet\"}");
}

/// What the stand-in serves: its releases, and their zips by name.
#[derive(Default)]
struct Published {
    releases: Vec<Value>,
    files: HashMap<String, Vec<u8>>,
    /// How long a download takes.
    delay: Duration,
}

type Shared = Arc<Mutex<Published>>;

async fn serve_github(published: Shared) -> String {
    let app = axum::Router::new()
        .route(
            "/repos/someone/app/releases",
            get(|State(published): State<Shared>| async move {
                json!(published.lock().unwrap().releases).to_string()
            }),
        )
        .route(
            "/files/{name}",
            get(
                |State(published): State<Shared>, UrlPath(name): UrlPath<String>| async move {
                    let delay = published.lock().unwrap().delay;
                    tokio::time::sleep(delay).await;
                    published.lock().unwrap().files[&name].clone()
                },
            ),
        )
        .with_state(published);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    origin
}

/// Zips a release as scripts/pack-release.mjs does, and publishes it.
fn publish(published: &Shared, origin: &str, base: &Path, version: &str, program: Option<&[u8]>) {
    let stage = base.join(format!("stage-{version}"));
    release_files(&stage.join("AgentPlanet"), version, program);
    let name = format!("AgentPlanet-{version}-windows-x64.zip");
    let zip = base.join(&name);
    let tar = Path::new(&std::env::var_os("SystemRoot").unwrap()).join("System32/tar.exe");
    let packed = std::process::Command::new(tar)
        .args(["-a", "-c", "-f"])
        .arg(&zip)
        .arg("-C")
        .arg(&stage)
        .arg("AgentPlanet")
        .status()
        .unwrap();
    assert!(packed.success());
    let bytes = std::fs::read(&zip).unwrap();
    let digest: String = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mut published = published.lock().unwrap();
    published.releases.push(json!({
        "tag_name": format!("v{version}"),
        "html_url": "https://example.invalid/release",
        "assets": [{ "name": name, "digest": format!("sha256:{digest}"),
            "browser_download_url": format!("{origin}/files/{name}") }],
    }));
    published.files.insert(name, bytes);
}

/// Ends everything that still runs from the test's folder, also when an assertion failed.
struct Cleanup(PathBuf);

fn processes_in(folder: &Path, stop: bool) -> String {
    let folder = folder.to_string_lossy().replace('\'', "''");
    let action = if stop {
        "Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue"
    } else {
        "$_.ExecutablePath"
    };
    let script = format!(
        "Get-CimInstance Win32_Process | Where-Object {{ $_.ExecutablePath -and \
         $_.ExecutablePath.StartsWith('{folder}', [StringComparison]::OrdinalIgnoreCase) }} | \
         ForEach-Object {{ {action} }}"
    );
    let output = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        processes_in(&self.0, true);
    }
}

/// An environment in which the program finds nothing of the user's.
fn isolate(command: &mut std::process::Command, base: &Path) {
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy().to_ascii_uppercase();
        if [
            // A test run inside Agent Planet inherits its settings, such as the UI it serves.
            "AGENT_PLANET",
            "AGENT_DESK",
            "CLAUDE",
            "CODEX",
            "ANTHROPIC",
            "OPENAI",
            "DSH_",
        ]
        .iter()
        .any(|prefix| text.starts_with(prefix))
        {
            command.env_remove(name);
        }
    }
    let user = base.join("user");
    command
        .env("USERPROFILE", &user)
        .env("APPDATA", user.join("AppData").join("Roaming"))
        .env("LOCALAPPDATA", user.join("AppData").join("Local"))
        .env("AGENT_PLANET_HOME", base.join("home"))
        .env("CLAUDE_CONFIG_DIR", user.join(".claude"))
        .env("CODEX_HOME", user.join(".codex"))
        .env("AGENT_PLANET_CLAUDE", base.join("no-claude.exe"))
        .env("AGENT_PLANET_CODEX", base.join("no-codex.exe"))
        .env("AGENT_PLANET_AGY", base.join("no-agy.exe"))
        // Its update checks ask npm and agy's publisher over HTTPS: nothing leaves this PC.
        .env("HTTPS_PROXY", "http://127.0.0.1:9");
}

fn server_info(home: &Path) -> Option<ServerInfo> {
    read_json(&home.join("server.json"))
}

/// Waits for another process to serve the folder.
async fn next_server(home: &Path, previous: u32) -> ServerInfo {
    let deadline = Instant::now() + Duration::from_secs(150);
    loop {
        if let Some(info) = server_info(home).filter(|info| info.pid != previous) {
            return info;
        }
        if Instant::now() > deadline {
            let read = |file: &str| std::fs::read_to_string(home.join(file)).unwrap_or_default();
            panic!(
                "no new server\n--- update.log\n{}\n--- launcher.log\n{}",
                read("app-update/update.log"),
                read("launcher.log")
            );
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A window of the real server: its socket and the state it started from.
struct Window {
    socket: Socket,
    next: u64,
    hello: Value,
}

impl Window {
    async fn open(info: &ServerInfo) -> Window {
        let origin = format!("http://127.0.0.1:{}", info.port);
        let mut socket = open(info.port, &info.token, &origin).await.unwrap();
        let hello = next_frame(&mut socket).await["state"].clone();
        Window {
            socket,
            next: 0,
            hello,
        }
    }

    async fn call(&mut self, method: &str) -> Value {
        let reply = self.reply(method).await;
        assert_eq!(reply["ok"], true, "{method}: {reply}");
        reply["result"].clone()
    }

    async fn reply(&mut self, method: &str) -> Value {
        self.next += 1;
        send(
            &mut self.socket,
            &json!({ "id": self.next, "type": method }).to_string(),
        )
        .await;
        loop {
            let frame = next_frame(&mut self.socket).await;
            if frame["id"] == self.next {
                return frame;
            }
        }
    }
}

async fn quit(info: &ServerInfo) {
    let url = format!("http://127.0.0.1:{}/api/quit?t={}", info.port, info.token);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let reply = client.post(url).send().await.unwrap();
    assert_eq!(reply.text().await.unwrap(), "bye");
}

/// `launch` returns once the server serves, which goes on without it. Its output is read to
/// the end: the server must not hold the launcher's pipes.
async fn launch(install: &Path, base: &Path) {
    let mut command = std::process::Command::new(install.join(PROGRAM));
    command
        .args(["launch", "--no-open", "--port", "0"])
        .stdin(Stdio::null());
    isolate(&mut command, base);
    let launched = tokio::time::timeout(
        Duration::from_secs(150),
        tokio::task::spawn_blocking(move || command.output().unwrap()),
    )
    .await
    .expect("launch did not return")
    .unwrap();
    assert!(
        launched.status.success(),
        "{}",
        String::from_utf8_lossy(&launched.stderr)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_install_updates_itself_goes_back_from_a_broken_release_and_restarts() {
    let folder = Folder::new();
    // Canonical, as the paths of running processes are reported.
    let base = PathBuf::from(
        std::fs::canonicalize(&folder.0)
            .unwrap()
            .to_string_lossy()
            .trim_start_matches(r"\\?\"),
    );
    let _cleanup = Cleanup(base.clone());
    let install = base.join("install");
    let home = base.join("home");
    release_files(&install, "0.1.0", None);

    let published = Shared::default();
    let origin = serve_github(published.clone()).await;
    write(
        &home.join("update-source.json"),
        json!({ "repository": "someone/app", "apiUrl": origin })
            .to_string()
            .as_bytes(),
    );

    launch(&install, &base).await;
    let first = server_info(&home).unwrap();
    // A second start finds the same version running and leaves it alone.
    launch(&install, &base).await;
    assert_eq!(server_info(&home).unwrap().pid, first.pid);

    let mut window = Window::open(&first).await;
    let app = window.hello["updates"]["app"].clone();
    assert_eq!(app["installed"], "0.1.0", "{app}");
    assert_eq!(app["method"], "zip");
    assert_eq!(app["available"], Value::Null);

    publish(&published, &origin, &base, "0.2.0", None);
    let checked = window.call("updates.check").await["updates"].clone();
    assert_eq!(checked["app"]["available"], "0.2.0", "{checked}");
    assert_eq!(checked["app"]["error"], Value::Null);
    // Claude Code is not installed here, so npm is not asked about it.
    assert_eq!(checked["claude"]["installed"], Value::Null);
    assert_eq!(checked["claude"]["error"], Value::Null);

    let installing = window.call("updates.installApp").await["updates"].clone();
    assert_eq!(installing["app"]["phase"], "installing", "{installing}");
    let second = next_server(&home, first.pid).await;
    // The same port and token, so the open window reconnects by itself.
    assert_eq!((second.port, &second.token), (first.port, &first.token));
    let mut window = Window::open(&second).await;
    let app = window.hello["updates"]["app"].clone();
    assert_eq!(app["installed"], "0.2.0", "{app}");
    assert_eq!(app["error"], Value::Null);
    let page = || std::fs::read_to_string(install.join("web/dist/index.html")).unwrap();
    assert_eq!(page(), "0.2.0");

    // A release whose program does not start: the old one comes back and says so.
    publish(&published, &origin, &base, "0.3.0", Some(b"not a program"));
    window.call("updates.check").await;
    published.lock().unwrap().delay = Duration::from_secs(2);
    let mut other = Window::open(&second).await;
    let (_, refused) = tokio::join!(window.call("updates.installApp"), async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        // While the release downloads, nothing else may replace this server.
        other.reply("app.restart").await
    });
    assert_eq!(refused["error"], "更新の準備中です", "{refused}");
    drop(other);
    let third = next_server(&home, second.pid).await;
    assert_eq!((third.port, &third.token), (first.port, &first.token));
    let mut window = Window::open(&third).await;
    let app = window.hello["updates"]["app"].clone();
    assert_eq!(app["installed"], "0.2.0", "{app}");
    assert_eq!(
        app["error"],
        "0.3.0 に更新できなかったので、元の版に戻しました: 新しい版が起動しませんでした"
    );
    assert_eq!(page(), "0.2.0");
    let leftovers: Vec<String> = std::fs::read_dir(&install)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with('.'))
        .collect();
    assert_eq!(leftovers, Vec::<String>::new());
    assert!(!home.join("app-update/plan.json").exists());

    assert_eq!(window.call("app.restart").await, Value::Null);
    let fourth = next_server(&home, third.pid).await;
    assert_eq!((fourth.port, &fourth.token), (first.port, &first.token));
    let window = Window::open(&fourth).await;
    assert_eq!(window.hello["updates"]["app"]["installed"], "0.2.0");
    drop(window);

    quit(&fourth).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let running = processes_in(&base, false);
        if running.is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "still running: {running}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}
