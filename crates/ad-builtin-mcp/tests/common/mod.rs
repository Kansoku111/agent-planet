//! The app's side of an HTTP grant, and ad-mcp as the client that reaches it.

#![allow(dead_code)] // Each test binary uses its own part.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use ad_builtin_mcp::{HttpHost, ServerSpec, Transport};
use ad_core::CancellationToken;
use ad_mcp::{McpError, McpServer, McpServerConfig, McpTransport};
use axum::extract::{Path, Request};
use axum::routing::any;
use serde_json::Value;

/// An [`HttpHost`] on a loopback port, mounted as the app mounts it.
pub struct App {
    pub host: Arc<HttpHost>,
    pub port: u16,
}

impl App {
    pub async fn start() -> App {
        let host = Arc::new(HttpHost::new(CancellationToken::new()));
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = host.clone();
        let routes = axum::Router::new().route(
            "/mcp/{id}",
            any(move |Path(id): Path<String>, request: Request| {
                let host = served.clone();
                async move { host.handle(&id, request).await.map(axum::body::Body::new) }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, routes).await });
        App { host, port }
    }

    pub fn base(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

pub fn config(spec: ServerSpec) -> McpServerConfig {
    let Transport::Http { url, headers } = spec.transport else {
        panic!("not an HTTP server");
    };
    let mut config = McpServerConfig::new(spec.name, McpTransport::Http { url, headers });
    config.startup_timeout = Duration::from_secs(20);
    // A refused or closed server stays that way, which the tests look at.
    config.reconnect.enabled = false;
    config
}

pub async fn connect(config: McpServerConfig) -> Result<McpServer, McpError> {
    McpServer::start(config, &CancellationToken::new()).await
}

pub async fn call(server: &McpServer, tool: &str, arguments: Value) -> Result<Value, McpError> {
    server
        .call_tool(tool, arguments, &CancellationToken::new())
        .await
}

/// The text blocks of a tool result.
pub fn text(result: &Value) -> String {
    result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}
