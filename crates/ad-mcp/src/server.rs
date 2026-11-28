//! One configured server: a supervisor task owns the live connection, keeps the
//! tool list current and reconnects after a drop.

use std::sync::Arc;

use rmcp::RoleClient;
use rmcp::model::{JsonObject, Tool as WireTool};
use rmcp::service::Peer;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};

use crate::connection::{self, Connection};
use crate::{McpError, McpServerConfig, normalize_server_name, public_tool_name};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpStatus {
    Connected,
    /// Tools stay listed; calls fail until the connection is back.
    Reconnecting {
        attempt: u32,
        max_attempts: u32,
        last_error: String,
    },
    /// Gave up and removed the tools. [`McpServer::reconnect`] starts over.
    Failed {
        reason: String,
    },
    /// Shut down on request.
    Closed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct McpToolInfo {
    /// The server's own name, sent on the wire.
    pub name: String,
    /// `mcp__<server>__<tool>`. The model-facing name never gets parsed back.
    pub public_name: String,
    pub description: String,
    pub input_schema: Value,
    /// The server's `readOnlyHint`. Only a hint from the server itself.
    pub read_only: bool,
}

/// The observable state of a server. It changes atomically.
#[derive(Clone, Debug)]
pub struct McpSnapshot {
    pub status: McpStatus,
    pub tools: Arc<[McpToolInfo]>,
    /// The server's instructions under a `### MCP server:` heading, for the
    /// system prompt.
    pub instructions: Option<Arc<str>>,
    /// Counts established connections, starting at 1.
    pub generation: u64,
    live: Option<(Peer<RoleClient>, CancellationToken)>,
}

struct Shared {
    name: String,
    config: McpServerConfig,
    state: watch::Sender<McpSnapshot>,
}

type Reply = oneshot::Sender<Result<(), McpError>>;

/// Handle to a running server. Clones share it; dropping the last one closes
/// the connection and kills the process (prefer [`McpServer::shutdown`], which
/// waits for that).
#[derive(Clone)]
pub struct McpServer {
    shared: Arc<Shared>,
    commands: mpsc::Sender<Reply>,
    shutdown: CancellationToken,
    done: CancellationToken,
    _guard: Arc<DropGuard>,
}

impl std::fmt::Debug for McpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServer")
            .field("name", &self.shared.name)
            .field("status", &self.status())
            .finish()
    }
}

impl McpServer {
    /// Starts the server and lists its tools. A failed first start is returned
    /// as an error and not retried (the old app's `failOnStartupError`);
    /// reconnection applies once a connection has been established.
    pub async fn start(
        config: McpServerConfig,
        cancel: &CancellationToken,
    ) -> Result<McpServer, McpError> {
        let name = normalize_server_name(&config.name)?;
        let (connection, tools) = tokio::select! {
            opened = Connection::open(&config, &name) => opened?,
            _ = cancel.cancelled() => return Err(McpError::Cancelled),
        };
        let tools = tool_infos(&name, tools);
        let state = watch::Sender::new(McpSnapshot {
            status: McpStatus::Connected,
            tools,
            instructions: connection.instructions.as_deref().map(Arc::from),
            generation: 1,
            live: Some((connection.peer.clone(), connection.lost.clone())),
        });
        let shared = Arc::new(Shared {
            name,
            config,
            state,
        });
        let (commands, receiver) = mpsc::channel(8);
        let shutdown = CancellationToken::new();
        let done = CancellationToken::new();
        tokio::spawn({
            let (shared, shutdown, done) = (shared.clone(), shutdown.clone(), done.clone());
            async move {
                let _done = done.drop_guard();
                supervise(shared, connection, receiver, shutdown).await;
            }
        });
        Ok(McpServer {
            shared,
            commands,
            _guard: Arc::new(shutdown.clone().drop_guard()),
            shutdown,
            done,
        })
    }

    /// The tool namespace (the normalized configured name).
    pub fn name(&self) -> &str {
        &self.shared.name
    }

    pub fn config(&self) -> &McpServerConfig {
        &self.shared.config
    }

    pub fn snapshot(&self) -> McpSnapshot {
        self.shared.state.borrow().clone()
    }

    /// Notifies about status, tool list and instruction changes.
    pub fn subscribe(&self) -> watch::Receiver<McpSnapshot> {
        self.shared.state.subscribe()
    }

    pub fn status(&self) -> McpStatus {
        self.shared.state.borrow().status.clone()
    }

    pub fn tools(&self) -> Arc<[McpToolInfo]> {
        self.shared.state.borrow().tools.clone()
    }

    pub fn instructions(&self) -> Option<Arc<str>> {
        self.shared.state.borrow().instructions.clone()
    }

    /// Calls a tool by the server's own name and returns the raw
    /// `CallToolResult`. A call is never retried: it may have had effects.
    /// `arguments` that are not an object are sent as `{}`.
    pub async fn call_tool(
        &self,
        tool: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, McpError> {
        let live = {
            let state = self.shared.state.borrow();
            match &state.live {
                Some((peer, lost)) if !lost.is_cancelled() => Ok((peer.clone(), lost.clone())),
                _ => Err(match &state.status {
                    McpStatus::Failed { reason } => reason.clone(),
                    McpStatus::Closed => "the server was shut down".into(),
                    _ => "reconnecting".into(),
                }),
            }
        };
        let (peer, lost) = live.map_err(|reason| McpError::Disconnected {
            server: self.shared.name.clone(),
            reason,
        })?;
        let arguments = match arguments {
            Value::Object(map) => map,
            _ => JsonObject::new(),
        };
        connection::call_tool(
            &self.shared.config,
            &self.shared.name,
            &peer,
            &lost,
            tool,
            arguments,
            cancel,
        )
        .await
    }

    /// Drops the current connection (if any) and connects again now, with a
    /// fresh retry budget. Calls in progress fail.
    pub async fn reconnect(&self) -> Result<(), McpError> {
        let closed = || McpError::Disconnected {
            server: self.shared.name.clone(),
            reason: "the server was shut down".into(),
        };
        let (reply, answer) = oneshot::channel();
        self.commands.send(reply).await.map_err(|_| closed())?;
        answer.await.map_err(|_| closed())?
    }

    /// Closes the connection and waits until the process tree is gone.
    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        self.done.cancelled().await;
    }
}

fn tool_infos(server: &str, tools: Vec<WireTool>) -> Arc<[McpToolInfo]> {
    let mut infos: Vec<McpToolInfo> = Vec::with_capacity(tools.len());
    for tool in tools {
        let public_name = public_tool_name(server, &tool.name);
        // The old app rejected the whole list; dropping the repeat keeps the
        // other tools of a slightly broken server usable.
        if infos.iter().any(|info| info.public_name == public_name) {
            tracing::warn!(server, tool = %tool.name, "MCP server listed a tool twice");
            continue;
        }
        let mut schema = Value::Object((*tool.input_schema).clone());
        // Providers require an object schema at the top level.
        if schema.get("type").is_none() {
            schema["type"] = json!("object");
        }
        infos.push(McpToolInfo {
            name: tool.name.to_string(),
            public_name,
            description: tool.description.as_deref().unwrap_or_default().to_string(),
            input_schema: schema,
            read_only: tool
                .annotations
                .as_ref()
                .is_some_and(|a| a.read_only_hint == Some(true)),
        });
    }
    infos.into()
}

enum Event {
    Shutdown,
    Reconnect(Reply),
    Lost,
    ToolsChanged,
}

async fn supervise(
    shared: Arc<Shared>,
    first: Connection,
    mut commands: mpsc::Receiver<Reply>,
    shutdown: CancellationToken,
) {
    let policy = shared.config.reconnect.clone();
    let mut connection = first;
    let mut connected_at = Instant::now();
    // Consecutive failures of the current outage.
    let mut attempts = 0u32;
    loop {
        let tools_changed = connection.tools_changed.clone();
        let event = tokio::select! {
            biased;
            _ = shutdown.cancelled() => Event::Shutdown,
            command = commands.recv() => command.map_or(Event::Shutdown, Event::Reconnect),
            _ = connection.lost.cancelled() => Event::Lost,
            _ = tools_changed.notified() => Event::ToolsChanged,
        };
        let mut requested = None;
        match event {
            Event::ToolsChanged => {
                refresh_tools(&shared, &connection, &shutdown).await;
                continue;
            }
            Event::Shutdown => {
                shared.state.send_modify(|s| s.live = None);
                connection.close().await;
                break;
            }
            Event::Reconnect(reply) => {
                requested = Some(reply);
                attempts = 0;
            }
            Event::Lost => {
                if connected_at.elapsed() >= policy.max_delay {
                    attempts = 0;
                }
                tracing::warn!(server = %shared.name, "MCP server connection closed");
            }
        }
        let mut last_error = String::from("connection closed");
        shared.state.send_modify(|s| {
            s.live = None;
            s.status = McpStatus::Reconnecting {
                attempt: attempts,
                max_attempts: policy.max_attempts,
                last_error: last_error.clone(),
            };
        });
        let detail = connection.close().await;
        if requested.is_none() {
            last_error.push_str(&connection::redact(&shared.config, &detail));
        }

        let next = loop {
            if requested.is_none() {
                attempts = attempts.saturating_add(1);
                if !policy.enabled || attempts > policy.max_attempts {
                    let reason = if policy.enabled {
                        format!(
                            "gave up after {} reconnect attempts; last error: {last_error}",
                            policy.max_attempts
                        )
                    } else {
                        format!("{last_error} (reconnect is disabled)")
                    };
                    tracing::error!(server = %shared.name, "MCP server failed");
                    shared.state.send_modify(|s| {
                        s.status = McpStatus::Failed { reason };
                        s.tools = Arc::new([]);
                        s.instructions = None;
                    });
                    tokio::select! {
                        _ = shutdown.cancelled() => break None,
                        command = commands.recv() => match command {
                            Some(reply) => requested = Some(reply),
                            None => break None,
                        },
                    }
                    attempts = 0;
                    shared.state.send_modify(|s| {
                        s.status = McpStatus::Reconnecting {
                            attempt: 0,
                            max_attempts: policy.max_attempts,
                            last_error: last_error.clone(),
                        };
                    });
                } else {
                    shared.state.send_modify(|s| {
                        s.status = McpStatus::Reconnecting {
                            attempt: attempts,
                            max_attempts: policy.max_attempts,
                            last_error: last_error.clone(),
                        };
                    });
                    tokio::select! {
                        _ = shutdown.cancelled() => break None,
                        command = commands.recv() => match command {
                            Some(reply) => {
                                requested = Some(reply);
                                attempts = 0;
                            }
                            None => break None,
                        },
                        _ = tokio::time::sleep(policy.delay(attempts)) => {}
                    }
                }
            }
            let opened = tokio::select! {
                _ = shutdown.cancelled() => break None,
                opened = Connection::open(&shared.config, &shared.name) => opened,
            };
            match opened {
                Ok((connection, tools)) => break Some((connection, tools, requested.take())),
                Err(error) => {
                    last_error = error.to_string();
                    if let Some(reply) = requested.take() {
                        let _ = reply.send(Err(error));
                    }
                }
            }
        };
        let Some((opened, tools, reply)) = next else {
            break;
        };
        connection = opened;
        connected_at = Instant::now();
        let tools = tool_infos(&shared.name, tools);
        shared.state.send_modify(|s| {
            s.status = McpStatus::Connected;
            s.tools = tools;
            s.instructions = connection.instructions.as_deref().map(Arc::from);
            s.generation += 1;
            s.live = Some((connection.peer.clone(), connection.lost.clone()));
        });
        if let Some(reply) = reply {
            let _ = reply.send(Ok(()));
        }
    }
    shared.state.send_modify(|s| {
        s.live = None;
        s.status = McpStatus::Closed;
        s.tools = Arc::new([]);
        s.instructions = None;
    });
}

/// After `notifications/tools/list_changed`. On failure the previous list stays.
async fn refresh_tools(shared: &Shared, connection: &Connection, shutdown: &CancellationToken) {
    let listed = tokio::select! {
        listed = tokio::time::timeout(shared.config.startup_timeout, connection.peer.list_all_tools()) => listed,
        _ = connection.lost.cancelled() => return,
        _ = shutdown.cancelled() => return,
    };
    match listed {
        Ok(Ok(tools)) => {
            let tools = tool_infos(&shared.name, tools);
            shared.state.send_modify(|s| s.tools = tools);
        }
        _ => tracing::warn!(server = %shared.name, "re-listing MCP tools failed"),
    }
}
