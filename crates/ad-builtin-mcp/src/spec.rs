//! How a client reaches one MCP server, to be put in the form each kind of agent takes:
//! ad-mcp (ordinary tasks) or Claude Code's `--mcp-config`. There is no helper for Codex's
//! config yet; it is built from [`Transport`].

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Value, json};

#[derive(Clone, PartialEq, Eq)]
pub enum Transport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub struct ServerSpec {
    /// The name the agent sees (`mcp__<name>__<tool>`).
    pub name: String,
    pub transport: Transport,
    /// A tool-call limit longer than the client's default (a minute for ad-mcp and
    /// Codex), for tools that wait.
    pub tool_timeout: Option<Duration>,
}

// Headers and environment values can hold tokens.
impl std::fmt::Debug for ServerSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct("ServerSpec");
        debug.field("name", &self.name);
        match &self.transport {
            Transport::Stdio { command, args, env } => debug
                .field("command", command)
                .field("args", args)
                .field("env", &env.keys().collect::<Vec<_>>()),
            Transport::Http { url, headers } => debug
                .field("url", url)
                .field("headers", &headers.keys().collect::<Vec<_>>()),
        };
        debug.field("tool_timeout", &self.tool_timeout).finish()
    }
}

impl ServerSpec {
    pub fn new(name: impl Into<String>, transport: Transport) -> Self {
        ServerSpec {
            name: name.into(),
            transport,
            tool_timeout: None,
        }
    }

    pub fn with_tool_timeout(mut self, timeout: Duration) -> Self {
        self.tool_timeout = Some(timeout);
        self
    }

    /// One entry of Claude Code's `{"mcpServers": {...}}`. Claude Code takes its tool
    /// timeout from the `MCP_TOOL_TIMEOUT` environment of its own process, not from here.
    pub fn claude_entry(&self) -> Value {
        match &self.transport {
            Transport::Stdio { command, args, env } => {
                json!({ "type": "stdio", "command": command, "args": args, "env": env })
            }
            Transport::Http { url, headers } => {
                json!({ "type": "http", "url": url, "headers": headers })
            }
        }
    }
}
