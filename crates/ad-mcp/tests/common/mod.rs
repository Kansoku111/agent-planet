//! Shared helpers. The tests need `node` on PATH.
#![allow(dead_code)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use ad_core::{
    CancellationToken, CommandRequest, CommandResult, CommandRunner, ContentBlock, PermissionMode,
    ToolContext, ToolOutput,
};
use ad_mcp::{McpManager, McpServer, McpServerConfig, McpStatus, McpTool, McpTransport};
use async_trait::async_trait;
use serde_json::Value;

pub fn script() -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("mcp-test-server.mjs")
        .to_string_lossy()
        .into_owned()
}

pub fn stdio(name: &str, flags: &[&str]) -> McpServerConfig {
    let mut args = vec![script()];
    args.extend(flags.iter().map(|s| s.to_string()));
    let mut config = McpServerConfig::stdio(name, "node", args);
    config.startup_timeout = Duration::from_secs(20);
    config.tool_timeout = Some(Duration::from_secs(20));
    config
}

pub fn set_env(config: &mut McpServerConfig, name: &str, value: &str) {
    match &mut config.transport {
        McpTransport::Stdio { env, .. } => env.insert(name.into(), value.into()),
        McpTransport::Http { headers, .. } => headers.insert(name.into(), value.into()),
    };
}

pub async fn start(config: McpServerConfig) -> McpServer {
    McpServer::start(config, &CancellationToken::new())
        .await
        .expect("server starts")
}

struct NoRunner;

#[async_trait]
impl CommandRunner for NoRunner {
    async fn run(
        &self,
        _request: CommandRequest,
        _mode: PermissionMode,
        _cancel: CancellationToken,
        _on_output: Option<Box<dyn Fn(&str) + Send + Sync>>,
    ) -> anyhow::Result<CommandResult> {
        anyhow::bail!("MCP tools must not run commands")
    }
}

pub fn tool(manager: &McpManager, name: &str) -> McpTool {
    manager
        .mcp_tools()
        .into_iter()
        .find(|tool| tool.name() == name)
        .unwrap_or_else(|| panic!("no tool {name}"))
}

/// Runs a tool the way the agent loop does.
pub async fn run(server: &McpServer, raw: &str, arguments: Value) -> ToolOutput {
    run_with_cancel(server, raw, arguments, CancellationToken::new()).await
}

pub async fn run_with_cancel(
    server: &McpServer,
    raw: &str,
    arguments: Value,
    cancel: CancellationToken,
) -> ToolOutput {
    use ad_core::Tool as _;
    let manager = McpManager::from_servers(vec![server.clone()]).unwrap();
    let tool = manager
        .mcp_tools()
        .into_iter()
        .find(|tool| tool.info().name == raw)
        .unwrap_or_else(|| panic!("no tool {raw}"));
    let context = ToolContext {
        cwd: std::env::temp_dir(),
        mode: PermissionMode::ReadOnly,
        runner: Arc::new(NoRunner),
    };
    tool.execute("call-1", arguments, &context, cancel, None)
        .await
}

pub fn text(output: &ToolOutput) -> String {
    output
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => text.clone(),
            ContentBlock::Image { media_type, .. } => format!("<{media_type}>"),
            other => panic!("unexpected block {other:?}"),
        })
        .collect::<Vec<_>>()
        .join("|")
}

pub async fn call_text(server: &McpServer, raw: &str, arguments: Value) -> String {
    let output = run(server, raw, arguments).await;
    assert!(!output.is_error, "{raw} failed: {}", text(&output));
    text(&output)
}

pub async fn wait_for(
    server: &McpServer,
    what: &str,
    predicate: impl Fn(&ad_mcp::McpSnapshot) -> bool,
) {
    let mut changes = server.subscribe();
    tokio::time::timeout(
        Duration::from_secs(20),
        changes.wait_for(|snapshot| predicate(snapshot)),
    )
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}: {:?}", server.status()))
    .expect("server alive");
}

pub async fn wait_connected(server: &McpServer, generation: u64) {
    wait_for(server, "reconnection", |s| {
        s.status == McpStatus::Connected && s.generation >= generation
    })
    .await
}

pub fn process_alive(pid: u32) -> bool {
    let output = if cfg!(windows) {
        std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
            .output()
    } else {
        std::process::Command::new("ps")
            .args(["-o", "pid=", "-p", &pid.to_string()])
            .output()
    }
    .expect("process listing");
    let listing = String::from_utf8_lossy(&output.stdout);
    if cfg!(windows) {
        listing.contains(&format!("\"{pid}\""))
    } else {
        !listing.trim().is_empty()
    }
}

pub async fn assert_process_gone(pid: u32) {
    for _ in 0..100 {
        if !process_alive(pid) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("process {pid} is still running");
}

/// A fresh directory under the system temp directory, removed on drop.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(label: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "ad-mcp-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    pub fn file(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().into_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn read_pid(path: &str) -> u32 {
    std::fs::read_to_string(path)
        .expect("pid file")
        .trim()
        .parse()
        .expect("pid")
}
