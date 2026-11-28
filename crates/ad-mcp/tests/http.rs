//! Against the Node test server over Streamable HTTP on 127.0.0.1.

mod common;

use std::io::{BufRead as _, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use ad_core::{CancellationToken, ContentBlock};
use ad_mcp::{McpServer, McpServerConfig, McpStatus};
use common::*;
use serde_json::json;

/// The HTTP test server. It exits when its stdin closes, so it cannot outlive
/// a failed test.
struct HttpServer {
    child: Child,
    port: u16,
}

impl HttpServer {
    fn start(flags: &[&str], port: u16) -> Self {
        let mut child = Command::new("node")
            .arg(script())
            .arg("--http")
            .args(["--port", &port.to_string()])
            .args(flags)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("node is on PATH");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let port = line
            .trim()
            .strip_prefix("PORT ")
            .and_then(|p| p.parse().ok())
            .unwrap_or_else(|| panic!("no port line: {line:?}"));
        HttpServer { child, port }
    }

    fn config(&self) -> McpServerConfig {
        let mut config =
            McpServerConfig::http("web", format!("http://127.0.0.1:{}/mcp", self.port));
        config.startup_timeout = Duration::from_secs(20);
        config.tool_timeout = Some(Duration::from_secs(20));
        config
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[tokio::test]
async fn json_and_sse_answers_both_work_with_custom_headers() {
    for flags in [
        &["--require-header", "authorization:Bearer test-value"][..],
        &[
            "--require-header",
            "authorization:Bearer test-value",
            "--sse",
            "--page-size",
            "4",
        ],
    ] {
        let web = HttpServer::start(flags, 0);
        let mut config = web.config();
        set_env(&mut config, "Authorization", "Bearer test-value");
        set_env(&mut config, "X-Extra", "extra-value");
        let server = start(config).await;
        assert_eq!(
            call_text(&server, "echo", json!({"text": "over http"})).await,
            "over http"
        );
        assert_eq!(
            call_text(&server, "headers", json!({"name": "x-extra"})).await,
            "extra-value"
        );
        let image = run(&server, "image", json!({})).await;
        assert!(matches!(&image.content[..], [ContentBlock::Image { .. }]));
        assert_eq!(
            call_text(&server, "unknown_content", json!({})).await,
            "known\n[unsupported MCP content type: hologram]"
        );
        assert!(server.tools().iter().any(|t| t.name == "dot.name"));
        server.shutdown().await;
        assert_eq!(server.status(), McpStatus::Closed);
    }
}

#[tokio::test]
async fn timeout_over_http_tells_the_server() {
    for flags in [&[][..], &["--sse"]] {
        let web = HttpServer::start(flags, 0);
        let mut config = web.config();
        config.tool_timeout = Some(Duration::from_millis(500));
        let server = start(config).await;
        let began = Instant::now();
        let output = run(&server, "slow", json!({"ms": 30000})).await;
        assert!(output.is_error);
        assert!(text(&output).contains("timed out"), "{}", text(&output));
        assert!(began.elapsed() < Duration::from_secs(10));
        assert_eq!(
            call_text(&server, "cancelled", json!({})).await,
            r#"[{"tool":"slow","reason":"request timeout"}]"#
        );
        server.shutdown().await;
    }
}

#[tokio::test]
async fn starts_a_new_session_when_the_server_forgot_it() {
    let web = HttpServer::start(&[], 0);
    let server = start(web.config()).await;
    call_text(&server, "expire_session", json!({})).await;
    assert_eq!(
        call_text(&server, "echo", json!({"text": "new session"})).await,
        "new session"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn survives_a_server_restart() {
    let mut web = HttpServer::start(&[], 0);
    let port = web.port;
    let mut config = web.config();
    config.reconnect.initial_delay = Duration::from_millis(100);
    let server = start(config).await;
    let first = call_text(&server, "pid", json!({})).await;

    web.stop();
    let began = Instant::now();
    let down = run(&server, "echo", json!({"text": "x"})).await;
    assert!(down.is_error, "{}", text(&down));
    assert!(began.elapsed() < Duration::from_secs(15));

    let _web = HttpServer::start(&[], port);
    // Either the transport renews its session or the supervisor reconnects;
    // calls must work again shortly without any help.
    let mut second = None;
    for _ in 0..100 {
        let output = run_if_listed(&server).await;
        if let Some(pid) = output {
            second = Some(pid);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let second = second.unwrap_or_else(|| panic!("did not recover: {:?}", server.status()));
    assert_ne!(first, second);
    server.shutdown().await;
}

async fn run_if_listed(server: &McpServer) -> Option<String> {
    if server.tools().is_empty() {
        return None;
    }
    let output = run(server, "pid", json!({})).await;
    (!output.is_error).then(|| text(&output))
}

#[tokio::test]
async fn unreachable_and_unauthorized_servers_fail_to_start_without_leaking_headers() {
    let error = McpServer::start(
        McpServerConfig::http("web", "http://127.0.0.1:1/mcp"),
        &CancellationToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        error.to_string().contains("`web` failed to start"),
        "{error}"
    );

    let web = HttpServer::start(&["--require-header", "authorization:Bearer right"], 0);
    let mut config = web.config();
    set_env(&mut config, "Authorization", "Bearer wrong-secret-value");
    let error = McpServer::start(config, &CancellationToken::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(!error.contains("wrong-secret-value"), "{error}");

    for url in ["ftp://example.invalid/mcp", "not a url"] {
        let error = McpServer::start(McpServerConfig::http("web", url), &CancellationToken::new())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("URL"), "{error}");
    }
}

#[tokio::test]
async fn falls_back_to_discover_over_http() {
    let web = HttpServer::start(&["--modern-only"], 0);
    let server = start(web.config()).await;
    assert_eq!(
        call_text(&server, "echo", json!({"text": "modern"})).await,
        "modern"
    );
    server.shutdown().await;
}
