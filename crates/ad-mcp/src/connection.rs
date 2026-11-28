//! One transport lifetime: spawn or connect, handshake, requests, close.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use rmcp::model::{
    CallToolRequest, CallToolRequestParams, ClientCapabilities, ClientConfig, ClientRequest,
    Implementation, JsonObject, ProtocolVersion, ServerResult, Tool as WireTool,
};
use rmcp::service::{
    ClientInitializeError, ClientLifecycleMode, NotificationContext, Peer, PeerRequestOptions,
    RequestHandle, ServiceError, serve_client_with_lifecycle_and_ct,
};
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::{IntoTransport, StreamableHttpClientTransport};
use rmcp::{ClientHandler, RoleClient};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::process::{ServerProcess, is_credential_name};
use crate::{McpError, McpServerConfig, McpTransport};

/// How long a server gets to exit after its stdin closes before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// Sending `notifications/cancelled` must not hold up the caller when a hung
/// server has stopped reading.
const CANCEL_SEND_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
struct Handler {
    tools_changed: Arc<Notify>,
}

impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("agent-desk", env!("CARGO_PKG_VERSION")),
        )
    }

    fn on_tool_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        self.tools_changed.notify_one();
        std::future::ready(())
    }
}

pub(crate) struct Connection {
    pub(crate) peer: Peer<RoleClient>,
    /// Cancelled once this connection can no longer carry requests.
    pub(crate) lost: CancellationToken,
    pub(crate) tools_changed: Arc<Notify>,
    pub(crate) instructions: Option<String>,
    pub(crate) process: Option<ServerProcess>,
    /// Stops the protocol task, which closes the transport.
    stop: DropGuard,
    service: JoinHandle<()>,
    close_timeout: Duration,
}

enum OpenFailure {
    /// The server answered `initialize` with a JSON-RPC error.
    Rejected(String),
    Other(String),
}

impl Connection {
    /// Connects and lists the tools within the startup budget.
    pub(crate) async fn open(
        config: &McpServerConfig,
        server: &str,
    ) -> Result<(Connection, Vec<WireTool>), McpError> {
        let deadline = Instant::now() + config.startup_timeout;
        let fail = |message: String| McpError::Startup {
            server: server.to_string(),
            message: redact(config, &message),
        };
        match Self::attempt(config, server, ClientLifecycleMode::Initialize, deadline).await {
            Ok(opened) => Ok(opened),
            Err(OpenFailure::Rejected(first)) => {
                // Servers of the 2026-07-28 revision may refuse the handshake
                // and expect `server/discover`. Trying it second keeps today's
                // servers from ever seeing a request they do not know.
                let discover = ClientLifecycleMode::Discover {
                    preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                };
                Self::attempt(config, server, discover, deadline)
                    .await
                    .map_err(|_| fail(first))
            }
            Err(OpenFailure::Other(message)) => Err(fail(message)),
        }
    }

    async fn attempt(
        config: &McpServerConfig,
        server: &str,
        lifecycle: ClientLifecycleMode,
        deadline: Instant,
    ) -> Result<(Connection, Vec<WireTool>), OpenFailure> {
        let lost = CancellationToken::new();
        match &config.transport {
            McpTransport::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                let (mut process, stdout, stdin) =
                    ServerProcess::spawn(command, args, env, cwd.as_deref(), lost.clone())
                        .map_err(OpenFailure::Other)?;
                let result =
                    handshake(config, server, (stdout, stdin), lifecycle, lost, deadline).await;
                match result {
                    Ok((mut connection, tools)) => {
                        connection.process = Some(process);
                        Ok((connection, tools))
                    }
                    Err(failure) => {
                        process.stop(Duration::from_millis(500)).await;
                        let detail = process_detail(&process);
                        Err(match failure {
                            OpenFailure::Rejected(m) => OpenFailure::Rejected(m + &detail),
                            OpenFailure::Other(m) => OpenFailure::Other(m + &detail),
                        })
                    }
                }
            }
            McpTransport::Http { url, headers } => {
                let http = http_config(url, headers).map_err(OpenFailure::Other)?;
                let transport = StreamableHttpClientTransport::from_config(http);
                handshake(config, server, transport, lifecycle, lost, deadline).await
            }
        }
    }

    /// Closes the transport, lets a stdio server exit, then kills what is left.
    /// Returns how the process ended, for diagnosing a lost connection (empty
    /// for HTTP). The text is not redacted yet.
    pub(crate) async fn close(self) -> String {
        let Connection {
            stop,
            service,
            process,
            close_timeout,
            lost,
            ..
        } = self;
        let deadline = Instant::now() + close_timeout;
        lost.cancel();
        drop(stop);
        let abort = service.abort_handle();
        if tokio::time::timeout_at(deadline, service).await.is_err() {
            abort.abort();
        }
        let Some(mut process) = process else {
            return String::new();
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        process.stop(remaining.min(EXIT_GRACE)).await;
        process_detail(&process)
    }
}

/// The exit status and the end of stderr usually say why a server went away.
fn process_detail(process: &ServerProcess) -> String {
    let mut detail = String::new();
    if let Some(status) = process.exit_status() {
        detail.push_str(&format!("; process ended with {status}"));
    }
    let stderr = process.stderr.text();
    if !stderr.is_empty() {
        detail.push_str(&format!("; stderr: {stderr}"));
    }
    detail
}

fn http_config(
    url: &str,
    headers: &BTreeMap<String, String>,
) -> Result<StreamableHttpClientTransportConfig, String> {
    let parsed = http::Uri::try_from(url).map_err(|_| "invalid URL".to_string())?;
    if !matches!(parsed.scheme_str(), Some("http" | "https")) || parsed.host().is_none() {
        return Err("URL must be an absolute HTTP(S) URL".into());
    }
    let mut custom = HashMap::new();
    for (name, value) in headers {
        let name = http::HeaderName::try_from(name.as_str())
            .map_err(|_| format!("invalid header name `{name}`"))?;
        let mut value = http::HeaderValue::try_from(value.as_str())
            .map_err(|_| format!("invalid value for header `{name}`"))?;
        value.set_sensitive(true);
        custom.insert(name, value);
    }
    Ok(StreamableHttpClientTransportConfig::with_uri(url).custom_headers(custom))
}

async fn handshake<T, E, A>(
    config: &McpServerConfig,
    server: &str,
    transport: T,
    lifecycle: ClientLifecycleMode,
    lost: CancellationToken,
    deadline: Instant,
) -> Result<(Connection, Vec<WireTool>), OpenFailure>
where
    T: IntoTransport<RoleClient, E, A> + Send,
    E: std::error::Error + Send + Sync + 'static,
{
    let timed_out = || {
        OpenFailure::Other(format!(
            "startup timed out after {} s",
            config.startup_timeout.as_secs_f64()
        ))
    };
    let tools_changed = Arc::new(Notify::new());
    let handler = Handler {
        tools_changed: tools_changed.clone(),
    };
    let stop = CancellationToken::new();
    // Dropping this future (cancelled startup) stops the protocol task too.
    let guard = stop.clone().drop_guard();
    let running = tokio::time::timeout_at(
        deadline,
        serve_client_with_lifecycle_and_ct(handler, transport, lifecycle, stop),
    )
    .await
    .map_err(|_| timed_out())?
    .map_err(|error| match error {
        ClientInitializeError::JsonRpcError(data) => {
            OpenFailure::Rejected(format!("initialize failed: {}", data.message))
        }
        other => OpenFailure::Other(error_chain(&other)),
    })?;
    let peer = running.peer().clone();
    let service = tokio::spawn({
        let lost = lost.clone();
        async move {
            let _ = running.waiting().await;
            lost.cancel();
        }
    });

    let info = peer.peer_info();
    let instructions = info
        .as_ref()
        .and_then(|info| info.instructions.as_deref())
        .map(str::trim_end)
        .filter(|text| !text.is_empty())
        .map(|text| format!("### MCP server: {server}\n\n{text}"));
    if instructions
        .as_ref()
        .is_some_and(|t| t.len() > config.max_instruction_bytes)
    {
        return Err(OpenFailure::Other(format!(
            "server instructions exceed {} bytes",
            config.max_instruction_bytes
        )));
    }
    let has_tools = info
        .as_ref()
        .is_some_and(|info| info.capabilities.tools.is_some());
    let tools = if has_tools {
        tokio::select! {
            listed = tokio::time::timeout_at(deadline, peer.list_all_tools()) => listed
                .map_err(|_| timed_out())?
                .map_err(|e| OpenFailure::Other(format!("tools/list failed: {}", error_chain(&e))))?,
            _ = lost.cancelled() => {
                return Err(OpenFailure::Other("connection closed during tools/list".into()));
            }
        }
    } else {
        Vec::new()
    };
    let connection = Connection {
        peer,
        lost,
        tools_changed,
        instructions,
        process: None,
        stop: guard,
        service,
        close_timeout: config.close_timeout,
    };
    Ok((connection, tools))
}

/// `tools/call` with its own deadline and cancellation. The raw result is
/// returned so that unknown content types survive.
pub(crate) async fn call_tool(
    config: &McpServerConfig,
    server: &str,
    peer: &Peer<RoleClient>,
    lost: &CancellationToken,
    tool: &str,
    arguments: JsonObject,
    cancel: &CancellationToken,
) -> Result<Value, McpError> {
    let server_name = || server.to_string();
    let params = CallToolRequestParams::new(tool.to_string()).with_arguments(arguments);
    let request = ClientRequest::CallToolRequest(CallToolRequest::new(params));
    if cancel.is_cancelled() {
        return Err(McpError::Cancelled);
    }
    let timeout = config.effective_tool_timeout();
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let timeout_error = || McpError::CallTimeout {
        server: server_name(),
        timeout,
    };
    let lost_error = || McpError::ConnectionLost {
        server: server_name(),
    };

    let mut handle = tokio::select! {
        sent = peer.send_cancellable_request(request, PeerRequestOptions::no_options()) => {
            sent.map_err(|error| service_error(config, server, error))?
        }
        _ = cancel.cancelled() => return Err(McpError::Cancelled),
        _ = &mut deadline => return Err(timeout_error()),
        _ = lost.cancelled() => return Err(lost_error()),
    };
    let response = tokio::select! {
        biased;
        response = &mut handle.rx => response.map_err(|_| lost_error())?,
        _ = cancel.cancelled() => {
            cancel_request(handle, "cancelled").await;
            return Err(McpError::Cancelled);
        }
        _ = &mut deadline => {
            cancel_request(handle, "request timeout").await;
            return Err(timeout_error());
        }
        _ = lost.cancelled() => return Err(lost_error()),
    };
    match response.map_err(|error| service_error(config, server, error))? {
        ServerResult::CallToolResult(result) => {
            serde_json::to_value(result).map_err(|error| McpError::Call {
                server: server_name(),
                message: format!("unreadable tool result: {error}"),
            })
        }
        ServerResult::CustomResult(result) if result.0.get("content").is_some() => Ok(result.0),
        ServerResult::EmptyResult(_) => Ok(json!({ "content": [] })),
        _ => Err(McpError::Call {
            server: server_name(),
            message: "unsupported response to tools/call".into(),
        }),
    }
}

async fn cancel_request(handle: RequestHandle<RoleClient>, reason: &str) {
    let _ = tokio::time::timeout(CANCEL_SEND_TIMEOUT, handle.cancel(Some(reason.into()))).await;
}

fn service_error(config: &McpServerConfig, server: &str, error: ServiceError) -> McpError {
    let server = server.to_string();
    match error {
        ServiceError::TransportClosed => McpError::ConnectionLost { server },
        ServiceError::McpError(data) => McpError::Call {
            server,
            message: redact(config, &format!("{} (code {})", data.message, data.code.0)),
        },
        other => McpError::Call {
            server,
            message: redact(config, &error_chain(&other)),
        },
    }
}

fn error_chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

/// Removes configured secrets from text that is shown or logged.
pub(crate) fn redact(config: &McpServerConfig, text: &str) -> String {
    let mut secrets: Vec<&str> = match &config.transport {
        McpTransport::Stdio { env, .. } => env
            .iter()
            .filter(|(name, _)| is_credential_name(name))
            .map(|(_, value)| value.as_str())
            .collect(),
        McpTransport::Http { url, headers } => {
            let mut secrets: Vec<&str> = headers.values().map(String::as_str).collect();
            // `Bearer x` may be echoed without its scheme.
            secrets.extend(
                headers
                    .values()
                    .filter_map(|v| v.split_once(' ').map(|p| p.1)),
            );
            secrets.extend(url.split_once('?').map(|(_, query)| query));
            secrets
        }
    };
    // Very short values would blank out unrelated text.
    secrets.retain(|secret| secret.len() >= 4);
    secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    secrets.iter().fold(text.to_string(), |text, secret| {
        text.replace(secret, "[redacted]")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_secrets_are_removed_from_messages() {
        let config = McpServerConfig::from_json(
            "s",
            &json!({"url": "http://h/mcp?apiKey=sk-query",
                    "headers": {"Authorization": "Bearer sk-header"}}),
        )
        .unwrap();
        let text = redact(
            &config,
            "GET http://h/mcp?apiKey=sk-query failed: sk-header, Bearer sk-header",
        );
        assert_eq!(
            text,
            "GET http://h/mcp?[redacted] failed: [redacted], [redacted]"
        );
    }
}
