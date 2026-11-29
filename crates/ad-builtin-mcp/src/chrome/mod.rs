//! The browser tool (the old chrome-mcp.js): chrome-devtools-mcp, run as an outside Node
//! program, connected to one Chrome that Agent Desk shares across sessions. Chrome has a
//! profile of its own (sign-ins stay apart from the user's own Chrome) and remote
//! debugging on 127.0.0.1. It starts only when a browser tool is first called, so
//! starting a task never opens a window by itself. Several sessions may start it at once;
//! Chrome's single instance per profile keeps one browser.
//!
//! Who starts Chrome matters on Windows: ad-mcp puts each stdio server in a job that
//! ends all its processes, so a Chrome started by a server would close with that server.
//! For its own tasks the app therefore starts Chrome itself ([`SharedChrome::ensure`])
//! and runs chrome-devtools-mcp directly. Other agents run `ad-server mcp chrome`
//! ([`proxy`]), which starts Chrome outside their job where Windows allows it.

mod state;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

pub use state::debug_port;

/// How long a started Chrome has to open its debugging port.
const START_TIMEOUT: Duration = Duration::from_secs(20);
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

/// The files of the shared browser in a data folder (the old app's names).
pub fn state_file(home: &Path) -> PathBuf {
    home.join("chrome-tool.json")
}

/// Not the app window's profile (`browser-profile`).
pub fn profile_dir(home: &Path) -> PathBuf {
    home.join("chrome-tool-profile")
}

/// Where chrome-devtools-mcp is: `AGENT_DESK_PI_CHROME_DEVTOOLS_MCP`, else the npm
/// package beside the app.
pub fn find_devtools_mcp() -> Option<PathBuf> {
    crate::external::package_file(
        "AGENT_DESK_PI_CHROME_DEVTOOLS_MCP",
        "chrome-devtools-mcp/build/src/bin/chrome-devtools-mcp.js",
    )
}

/// The environment chrome-devtools-mcp is started with.
pub fn devtools_env() -> BTreeMap<String, String> {
    [(
        "CHROME_DEVTOOLS_MCP_NO_USAGE_STATISTICS".to_string(),
        "1".to_string(),
    )]
    .into()
}

/// Node's arguments to run chrome-devtools-mcp against the shared Chrome.
pub fn devtools_args(script: &Path, port: u16, workspace: Option<&Path>) -> Vec<String> {
    let mut args = vec![
        script.to_string_lossy().into_owned(),
        format!("--browserUrl=http://127.0.0.1:{port}"),
        "--usageStatistics=false".into(),
        "--performanceCrux=false".into(),
        "--screenshotFormat=jpeg".into(),
        "--screenshotMaxWidth=1440".into(),
    ];
    if let Some(workspace) = workspace {
        args.push(format!("--workspace={}", workspace.display()));
    }
    args
}

/// Whether a Chrome answers on the debugging port.
async fn answers(port: u16) -> bool {
    let probe = async {
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        let request = format!(
            "GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(request.as_bytes()).await?;
        let mut status = [0u8; 12];
        stream.read_exact(&mut status).await?;
        Ok::<_, std::io::Error>(status.starts_with(b"HTTP/1.") && status.ends_with(b" 200"))
    };
    tokio::time::timeout(PROBE_TIMEOUT, probe)
        .await
        .is_ok_and(|answer| answer.unwrap_or(false))
}

/// The one browser the browser tool drives.
pub struct SharedChrome {
    port: u16,
    profile: PathBuf,
    headless: bool,
    /// The browser to start instead of the installed one.
    program: Option<PathBuf>,
    starting: Mutex<()>,
}

impl SharedChrome {
    pub fn new(port: u16, profile: PathBuf, headless: bool) -> Self {
        SharedChrome {
            port,
            profile,
            headless,
            program: None,
            starting: Mutex::new(()),
        }
    }

    pub fn with_program(mut self, program: PathBuf) -> Self {
        self.program = Some(program);
        self
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn headless(&self) -> bool {
        self.headless
    }

    pub fn profile(&self) -> &Path {
        &self.profile
    }

    fn arguments(&self) -> Vec<OsString> {
        let mut profile = OsString::from("--user-data-dir=");
        profile.push(&self.profile);
        let mut args: Vec<OsString> = vec![
            format!("--remote-debugging-port={}", self.port).into(),
            "--remote-debugging-address=127.0.0.1".into(),
            profile,
            "--no-first-run".into(),
            "--no-default-browser-check".into(),
            "--hide-crash-restore-bubble".into(),
        ];
        if self.headless {
            args.push("--headless=new".into());
        }
        args.push("about:blank".into());
        args
    }

    /// Starts the shared Chrome unless it already answers on the debugging port.
    pub async fn ensure(&self) -> anyhow::Result<()> {
        let _one = self.starting.lock().await;
        if answers(self.port).await {
            return Ok(());
        }
        let program = match &self.program {
            Some(program) => program.clone(),
            None => crate::external::chrome().context("Chrome / Edge が見つかりません")?,
        };
        std::fs::create_dir_all(&self.profile)
            .with_context(|| format!("cannot create {}", self.profile.display()))?;
        tracing::info!("starting the shared browser on port {}", self.port);
        let mut child = start_detached(&program, &self.arguments())
            .map_err(|error| anyhow!("Chrome could not start: {error}"))?;
        let deadline = tokio::time::Instant::now() + START_TIMEOUT;
        while tokio::time::Instant::now() < deadline {
            if answers(self.port).await {
                // The browser outlives this process; only reap it if it ever ends.
                std::thread::spawn(move || child.wait());
                return Ok(());
            }
            // Chrome hands over to a running instance of its profile and exits at once;
            // the running one answers only if it was started with this port.
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        std::thread::spawn(move || child.wait());
        bail!("Chrome did not open its debugging port {}", self.port)
    }
}

/// Starts a browser that outlives this process.
fn start_detached(program: &Path, args: &[OsString]) -> std::io::Result<std::process::Child> {
    let command = || {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        // Leaving the caller's job keeps the browser open after the caller ends; a job
        // that does not allow it refuses the whole start.
        match command()
            .creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
        {
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                command().creation_flags(flags).spawn()
            }
            other => other,
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command().process_group(0).spawn()
    }
}

/// Whether a client line calls a tool.
fn calls_a_tool(line: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(line)
        .is_ok_and(|message| message["method"] == "tools/call")
}

/// `ad-server mcp chrome`: chrome-devtools-mcp with this process's stdio, which first
/// makes sure Chrome runs when the client calls a tool. Returns its exit code.
pub async fn proxy(
    node: &Path,
    script: &Path,
    chrome: &SharedChrome,
    workspace: Option<&Path>,
) -> anyhow::Result<i32> {
    let mut command = tokio::process::Command::new(node);
    command
        .args(devtools_args(script, chrome.port(), workspace))
        .envs(devtools_env())
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .context("cannot start chrome-devtools-mcp")?;
    let mut stdin = child.stdin.take().context("no stdin")?;
    // Client messages are forwarded in order.
    let forward = async {
        let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).split(b'\n');
        while let Some(mut line) = lines.next_segment().await? {
            if calls_a_tool(&String::from_utf8_lossy(&line))
                && let Err(error) = chrome.ensure().await
            {
                // chrome-devtools-mcp reports the connection failure to the agent.
                eprintln!("[agent-desk chrome] {error:#}");
            }
            line.push(b'\n');
            stdin.write_all(&line).await?;
            stdin.flush().await?;
        }
        Ok::<_, std::io::Error>(())
    };
    let status = tokio::select! {
        status = child.wait() => status?,
        forwarded = forward => {
            // The client closed: the server is told, and given the chance to end.
            if let Err(error) = forwarded {
                tracing::debug!("browser proxy: {error}");
            }
            drop(stdin);
            child.wait().await?
        }
    };
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devtools_arguments_match_the_old_app() {
        let args = devtools_args(Path::new("cdm.js"), 4321, Some(Path::new("ws")));
        assert_eq!(
            args,
            [
                "cdm.js",
                "--browserUrl=http://127.0.0.1:4321",
                "--usageStatistics=false",
                "--performanceCrux=false",
                "--screenshotFormat=jpeg",
                "--screenshotMaxWidth=1440",
                "--workspace=ws"
            ]
        );
        assert_eq!(devtools_args(Path::new("x"), 1, None).len(), 6);
    }

    #[test]
    fn chrome_has_its_own_profile_and_a_loopback_port() {
        let chrome = SharedChrome::new(9333, PathBuf::from("profile"), true);
        let args: Vec<String> = chrome
            .arguments()
            .into_iter()
            .map(|arg| arg.into_string().unwrap())
            .collect();
        for wanted in [
            "--remote-debugging-port=9333",
            "--remote-debugging-address=127.0.0.1",
            "--user-data-dir=profile",
            "--headless=new",
        ] {
            assert!(args.iter().any(|arg| arg == wanted), "{wanted} in {args:?}");
        }
        let shown = SharedChrome::new(1, PathBuf::new(), false);
        assert!(!shown.arguments().iter().any(|a| a == "--headless=new"));
    }

    #[test]
    fn only_tool_calls_start_the_browser() {
        assert!(calls_a_tool(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{}}"#
        ));
        assert!(!calls_a_tool(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#
        ));
        assert!(!calls_a_tool(
            r#"{"params":{"text":"\"method\":\"tools/call\""}}"#
        ));
        assert!(!calls_a_tool("not json"));
    }

    #[tokio::test]
    async fn a_running_browser_is_used_without_starting_another() {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = [0u8; 1024];
                let _ = stream.read(&mut request).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                    .await;
            }
        });
        assert!(answers(port).await);
        // A program that does not exist would fail if it were started.
        let chrome = SharedChrome::new(port, PathBuf::from("unused"), true)
            .with_program(PathBuf::from("no-such-browser"));
        chrome.ensure().await.unwrap();
    }

    #[tokio::test]
    async fn a_browser_that_cannot_start_is_an_error() {
        let port = {
            let free = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            free.local_addr().unwrap().port()
        };
        assert!(!answers(port).await);
        let profile = std::env::temp_dir().join(format!("ad-chrome-none-{}", std::process::id()));
        let chrome = SharedChrome::new(port, profile.clone(), true)
            .with_program(profile.join("no-such-browser"));
        let error = chrome.ensure().await.unwrap_err().to_string();
        assert!(error.contains("Chrome could not start"), "{error}");
        let _ = std::fs::remove_dir_all(profile);
    }
}
