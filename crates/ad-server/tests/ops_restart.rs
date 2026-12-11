//! "Build and restart" of a source checkout, with the real program: a stand-in checkout in a
//! temporary folder, started with `launch` from its `target\release`, and a stand-in for cargo
//! (a batch file) that fails, makes a new build, or makes one that does not start. Nothing of
//! the user's is read: every folder the program looks at is inside the temporary one.
#![cfg(windows)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use ad_server::instance::{ServerInfo, read_json};
use common::{Folder, Socket, next_frame, open, send};
use serde_json::{Value, json};

fn write(file: &Path, content: &[u8]) {
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, content).unwrap();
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

fn isolate(command: &mut std::process::Command, base: &Path) {
    for (name, _) in std::env::vars_os() {
        let text = name.to_string_lossy().to_ascii_uppercase();
        if [
            // A test run inside Agent Planet inherits its `AGENT_PLANET_WEB_DIST`: "build and
            // restart" would then rebuild the UI of the real checkout.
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
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("AGENT_PLANET_CARGO", base.join("cargo.cmd"));
}

fn server_info(home: &Path) -> Option<ServerInfo> {
    read_json(&home.join("server.json"))
}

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

/// The stand-in for cargo: `fail` makes it fail as a compile error does, `broken` makes a
/// program that does not start, and otherwise it makes a new build (the old one with bytes
/// added, which Windows ignores).
const CARGO: &str = "@echo off\r
set \"BUILT=%~dp0src\\target\\release\\ad-server.exe\"\r
if exist \"%~dp0fail\" (\r
  echo    Compiling ad-server v0.1.0 1>&2\r
  echo error[E0425]: cannot find value `x` in this scope 1>&2\r
  exit /b 101\r
)\r
if exist \"%~dp0broken\" (\r
  echo not a program> \"%BUILT%\"\r
  exit /b 0\r
)\r
copy /b \"%BUILT%\" + \"%~dp0marker\" \"%~dp0new.exe\" >nul || exit /b 1\r
move /y \"%~dp0new.exe\" \"%BUILT%\" >nul || exit /b 1\r
";

/// What the stand-in for Vite builds.
const VITE: &str = "require('fs').writeFileSync('web/dist/index.html', 'ui 2')\n";

fn size(file: &Path) -> u64 {
    std::fs::metadata(file).unwrap().len()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_checkout_builds_its_program_and_keeps_running_when_that_fails() {
    let folder = Folder::new();
    let base = PathBuf::from(
        std::fs::canonicalize(&folder.0)
            .unwrap()
            .to_string_lossy()
            .trim_start_matches(r"\\?\"),
    );
    let _cleanup = Cleanup(base.clone());
    let (src, home) = (base.join("src"), base.join("home"));
    write(&src.join("Cargo.toml"), b"");
    write(&src.join("crates/ad-server/Cargo.toml"), b"");
    write(&src.join("web/vite.config.ts"), b"");
    write(&src.join("web/dist/index.html"), b"ui 1");
    write(&src.join("node_modules/vite/bin/vite.js"), VITE.as_bytes());
    let built = src.join("target").join("release").join("ad-server.exe");
    std::fs::create_dir_all(built.parent().unwrap()).unwrap();
    std::fs::copy(env!("CARGO_BIN_EXE_ad-server"), &built).unwrap();
    write(&base.join("cargo.cmd"), CARGO.as_bytes());
    write(&base.join("marker"), b"a new build");
    write(&base.join("fail"), b"");
    // A copy an earlier start could not remove.
    let stale = home.join("app-run/ad-server-1.exe");
    write(&stale, b"old");

    let mut command = std::process::Command::new(&built);
    command
        .args(["launch", "--no-open", "--port", "0"])
        .stdin(Stdio::null());
    isolate(&mut command, &base);
    let launched = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    assert!(
        launched.status.success(),
        "{}",
        String::from_utf8_lossy(&launched.stderr)
    );
    let first = server_info(&home).unwrap();
    // Run from a copy in the data folder, so that cargo can replace the build.
    let copy = home.join("app-run").join("ad-server.exe");
    let running = processes_in(&base, false);
    assert!(
        running
            .to_lowercase()
            .contains(&copy.to_string_lossy().to_lowercase()),
        "{running}"
    );
    assert!(
        !running
            .to_lowercase()
            .contains(&built.to_string_lossy().to_lowercase()),
        "{running}"
    );
    assert!(!stale.exists());
    assert_eq!(size(&copy), size(&built));

    // A build that fails: this server goes on, and says why.
    let mut window = Window::open(&first).await;
    let refused = window.reply("app.restart").await;
    assert_eq!(
        refused["error"],
        "本体のビルドに失敗しました: error[E0425]: cannot find value `x` in this scope",
        "{refused}"
    );
    assert_eq!(server_info(&home).unwrap().pid, first.pid);
    let ui = || std::fs::read_to_string(src.join("web/dist/index.html")).unwrap();
    // The program builds first: the UI is left as it was.
    assert_eq!(ui(), "ui 1");
    assert_eq!(window.reply("usage.get").await["ok"], true);

    // A build that works: the new program serves on the same port and token.
    std::fs::remove_file(base.join("fail")).unwrap();
    let old_size = size(&built);
    let restarted = window.reply("app.restart").await;
    assert_eq!(restarted["ok"], true, "{restarted}");
    let second = next_server(&home, first.pid).await;
    assert_eq!((second.port, &second.token), (first.port, &first.token));
    assert!(size(&built) > old_size);
    assert_eq!(size(&copy), size(&built));
    assert_eq!(ui(), "ui 2");
    let window = Window::open(&second).await;
    assert_eq!(window.hello["updates"]["app"]["error"], Value::Null);
    assert_eq!(window.hello["updates"]["app"]["method"], Value::Null);
    drop(window);
    // The copy of the build before is gone once the new one serves (the launcher removes it
    // right after it sees the server answer).
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left: Vec<String> = std::fs::read_dir(home.join("app-run"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        if left == ["ad-server.exe", "source.json"] {
            break;
        }
        assert!(Instant::now() < deadline, "{left:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // A build that does not start: the build before comes back and says so.
    write(&base.join("broken"), b"");
    let mut window = Window::open(&second).await;
    let restarted = window.reply("app.restart").await;
    assert_eq!(restarted["ok"], true, "{restarted}");
    let third = next_server(&home, second.pid).await;
    assert_eq!((third.port, &third.token), (first.port, &first.token));
    let window = Window::open(&third).await;
    assert_eq!(
        window.hello["updates"]["app"]["error"],
        "新しいビルドが起動しなかったので、元の版で動いています: 新しい版が起動しませんでした"
    );
    drop(window);

    quit(&third).await;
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

fn powershell(args: &[&str]) -> std::process::Output {
    std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
        ])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// The shortcut, made in a folder of the test's (not the Start menu), for a stand-in checkout:
/// it needs the release build, and carries the window's AppUserModelID.
#[test]
fn the_shortcut_needs_the_release_build_and_groups_with_the_window() {
    let folder = Folder::new();
    let (root, out) = (folder.0.join("root"), folder.0.join("out"));
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..");
    for file in [
        "scripts/install-shortcut.ps1",
        "scripts/launch.vbs",
        "web/public/apple-touch-icon.png",
    ] {
        std::fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
        std::fs::copy(repo.join(file), root.join(file)).unwrap();
    }
    write(&root.join("Cargo.toml"), b"");
    write(
        &root.join("crates").join("ad-server").join("Cargo.toml"),
        b"",
    );
    let script = root.join("scripts").join("install-shortcut.ps1");
    let make = || {
        powershell(&[
            "-File",
            &script.to_string_lossy(),
            "-OutDir",
            &out.to_string_lossy(),
        ])
    };
    let refused = make();
    assert!(!refused.status.success());
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(said.contains("npm run shortcut"), "{said}");
    assert!(!out.join("Agent Planet.lnk").exists());

    write(
        &root.join("target").join("release").join("ad-server.exe"),
        b"",
    );
    let made = make();
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let read = format!(
        "(New-Object -ComObject Shell.Application).NameSpace('{}').ParseName('Agent Planet.lnk').ExtendedProperty('System.AppUserModel.ID')",
        out.to_string_lossy().replace('\'', "''")
    );
    let id = powershell(&["-Command", &read]);
    assert_eq!(
        String::from_utf8_lossy(&id.stdout).trim(),
        ad_server::browser::app_user_model_id("127.0.0.1_/", ad_server::browser::PROFILE_FOLDER)
    );
}
