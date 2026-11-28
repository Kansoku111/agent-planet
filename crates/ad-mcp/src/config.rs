//! Server configuration, including the `mcpServers` JSON shape that Claude Code
//! and the old app write.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Map, Value};

use crate::McpError;

/// The old app's per-call limit (dsh `toolCallTimeoutMs` default).
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(60);
/// Budget for spawn + handshake + first tool list. The old app relied on the
/// SDK's 60 s per-request default; here it bounds the whole startup.
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
/// Server instructions end up in the system prompt, so they are bounded.
pub const DEFAULT_MAX_INSTRUCTION_BYTES: usize = 32 * 1024;
/// A stdio server entry may carry its own tool-call limit in this environment
/// variable (the old app's image generation server does).
pub const TIMEOUT_ENV: &str = "AGENT_DESK_TOOL_TIMEOUT_MS";

/// Reconnection after an established connection drops. Same numbers as the old
/// app: delays double from `initial_delay` up to `max_delay`, and the attempt
/// budget is only refilled by a connection that stayed up for `max_delay`, so a
/// crash-looping server cannot restart forever.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReconnectPolicy {
    pub enabled: bool,
    pub initial_delay: Duration,
    pub max_delay: Duration,
    pub max_attempts: u32,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        ReconnectPolicy {
            enabled: true,
            initial_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(30),
            max_attempts: 10,
        }
    }
}

impl ReconnectPolicy {
    pub(crate) fn delay(&self, attempt: u32) -> Duration {
        let factor = 1u32 << attempt.saturating_sub(1).min(30);
        self.initial_delay
            .saturating_mul(factor)
            .min(self.max_delay)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum McpTransport {
    Stdio {
        command: String,
        args: Vec<String>,
        /// Added on top of the parent environment, after credential-shaped
        /// parent variables are removed.
        env: BTreeMap<String, String>,
        /// Usually the task's workspace.
        cwd: Option<PathBuf>,
    },
    /// Streamable HTTP (answers may be plain JSON or SSE). The older two-endpoint
    /// "HTTP+SSE" transport is not supported, as in the old app.
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

// Environment values and headers hold API keys; they must not reach logs
// through `{:?}`. Arguments and URL queries can too, so they are left out.
impl fmt::Debug for McpTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            McpTransport::Stdio {
                command,
                args,
                env,
                cwd,
            } => f
                .debug_struct("Stdio")
                .field("command", command)
                .field("args", &args.len())
                .field("env", &env.keys().collect::<Vec<_>>())
                .field("cwd", cwd)
                .finish(),
            McpTransport::Http { url, headers } => f
                .debug_struct("Http")
                .field("url", &url.split(['?', '#']).next().unwrap_or_default())
                .field("headers", &headers.keys().collect::<Vec<_>>())
                .finish(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpServerConfig {
    /// Name as configured. The tool namespace is [`crate::normalize_server_name`] of it.
    pub name: String,
    pub transport: McpTransport,
    pub startup_timeout: Duration,
    /// Per-call limit. `None` means the [`TIMEOUT_ENV`] entry of a stdio
    /// server's `env` if it has one, else [`DEFAULT_TOOL_TIMEOUT`].
    pub tool_timeout: Option<Duration>,
    pub close_timeout: Duration,
    pub max_instruction_bytes: usize,
    pub reconnect: ReconnectPolicy,
}

impl McpServerConfig {
    pub fn new(name: impl Into<String>, transport: McpTransport) -> Self {
        McpServerConfig {
            name: name.into(),
            transport,
            startup_timeout: DEFAULT_STARTUP_TIMEOUT,
            tool_timeout: None,
            close_timeout: DEFAULT_CLOSE_TIMEOUT,
            max_instruction_bytes: DEFAULT_MAX_INSTRUCTION_BYTES,
            reconnect: ReconnectPolicy::default(),
        }
    }

    pub fn effective_tool_timeout(&self) -> Duration {
        let from_env = || match &self.transport {
            McpTransport::Stdio { env, .. } => env
                .get(TIMEOUT_ENV)
                .and_then(|value| value.trim().parse::<u64>().ok())
                .filter(|ms| *ms > 0)
                .map(Duration::from_millis),
            McpTransport::Http { .. } => None,
        };
        self.tool_timeout
            .or_else(from_env)
            .unwrap_or(DEFAULT_TOOL_TIMEOUT)
    }

    pub fn stdio<I, S>(name: impl Into<String>, command: impl Into<String>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::new(
            name,
            McpTransport::Stdio {
                command: command.into(),
                args: args.into_iter().map(Into::into).collect(),
                env: BTreeMap::new(),
                cwd: None,
            },
        )
    }

    pub fn http(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self::new(
            name,
            McpTransport::Http {
                url: url.into(),
                headers: BTreeMap::new(),
            },
        )
    }

    /// Sets the working directory of a stdio server; ignored for HTTP.
    pub fn with_cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        if let McpTransport::Stdio { cwd, .. } = &mut self.transport {
            *cwd = Some(dir.into());
        }
        self
    }

    /// Parses one `mcpServers` entry. `type` may be omitted when `command` or
    /// `url` makes it obvious. `tool_timeout_sec` / `startup_timeout_sec`
    /// follow the names Codex uses.
    pub fn from_json(name: &str, entry: &Value) -> Result<Self, McpError> {
        let fail = |message: String| McpError::Config {
            server: name.to_string(),
            message,
        };
        let entry = entry
            .as_object()
            .ok_or_else(|| fail("entry must be an object".into()))?;
        let string = |key: &str| -> Result<Option<String>, McpError> {
            match entry.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.clone())),
                Some(_) => Err(fail(format!("`{key}` must be a string"))),
            }
        };
        let kind = match string("type")? {
            Some(kind) => kind,
            None if entry.contains_key("command") => "stdio".into(),
            None if entry.contains_key("url") => "http".into(),
            None => return Err(fail("needs `command` or `url`".into())),
        };
        let transport = match kind.as_str() {
            "stdio" => McpTransport::Stdio {
                command: string("command")?
                    .filter(|c| !c.trim().is_empty())
                    .ok_or_else(|| fail("stdio server needs `command`".into()))?,
                args: match entry.get("args") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Array(items)) => items
                        .iter()
                        .map(|item| item.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>()
                        .ok_or_else(|| fail("`args` must be strings".into()))?,
                    Some(_) => return Err(fail("`args` must be an array".into())),
                },
                env: string_map(entry, "env").map_err(fail)?,
                cwd: string("cwd")?.filter(|c| !c.is_empty()).map(PathBuf::from),
            },
            "http" | "streamable-http" | "streamable_http" => McpTransport::Http {
                url: string("url")?.ok_or_else(|| fail("http server needs `url`".into()))?,
                headers: string_map(entry, "headers").map_err(fail)?,
            },
            other => return Err(fail(format!("transport `{other}` is not supported"))),
        };
        let mut config = McpServerConfig::new(name, transport);
        let seconds = |key: &str| -> Result<Option<Duration>, McpError> {
            match entry.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(value) => value
                    .as_f64()
                    .filter(|s| *s > 0.0)
                    .and_then(|s| Duration::try_from_secs_f64(s).ok())
                    .map(Some)
                    .ok_or_else(|| fail(format!("`{key}` must be a positive number"))),
            }
        };
        config.tool_timeout = seconds("tool_timeout_sec")?;
        if let Some(timeout) = seconds("startup_timeout_sec")? {
            config.startup_timeout = timeout;
        }
        Ok(config)
    }
}

/// Parses `{"mcpServers": {name: entry}}`, or the inner map itself.
pub fn parse_mcp_servers(value: &Value) -> Result<Vec<McpServerConfig>, McpError> {
    let servers = value.get("mcpServers").unwrap_or(value);
    let servers = servers.as_object().ok_or_else(|| McpError::Config {
        server: "mcpServers".into(),
        message: "must be an object keyed by server name".into(),
    })?;
    servers
        .iter()
        .map(|(name, entry)| McpServerConfig::from_json(name, entry))
        .collect()
}

fn string_map(entry: &Map<String, Value>, key: &str) -> Result<BTreeMap<String, String>, String> {
    match entry.get(key) {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
            .collect::<Option<_>>()
            .ok_or_else(|| format!("`{key}` values must be strings")),
        Some(_) => Err(format!("`{key}` must be an object")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_claude_style_servers() {
        let servers = parse_mcp_servers(&json!({"mcpServers": {
            "files": {"command": "npx", "args": ["-y", "pkg"], "env": {"A": "1"}},
            "web": {"type": "http", "url": "http://127.0.0.1:1/mcp", "headers": {"X": "y"},
                    "tool_timeout_sec": 5, "startup_timeout_sec": 2.5},
        }}))
        .unwrap();
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].name, "files");
        assert_eq!(servers[0].effective_tool_timeout(), DEFAULT_TOOL_TIMEOUT);
        assert!(matches!(&servers[0].transport,
            McpTransport::Stdio { command, args, env, cwd: None }
                if command == "npx" && args == &["-y", "pkg"] && env["A"] == "1"));
        assert_eq!(servers[1].effective_tool_timeout(), Duration::from_secs(5));
        assert_eq!(servers[1].startup_timeout, Duration::from_millis(2500));
    }

    #[test]
    fn rejects_unsupported_entries() {
        for entry in [
            json!({"type": "sse", "url": "http://x/sse"}),
            json!({}),
            json!({"command": ""}),
            json!({"command": "a", "args": [1]}),
            json!({"command": "a", "env": {"A": 1}}),
            json!({"url": "http://x", "tool_timeout_sec": 0}),
        ] {
            assert!(McpServerConfig::from_json("s", &entry).is_err(), "{entry}");
        }
    }

    #[test]
    fn timeout_environment_entry_sets_the_tool_timeout() {
        let config = McpServerConfig::from_json(
            "imagegen",
            &json!({"command": "node", "env": {TIMEOUT_ENV: "660000"}}),
        )
        .unwrap();
        assert_eq!(config.effective_tool_timeout(), Duration::from_secs(660));

        // It also counts when added after construction; an explicit value wins.
        let mut config = McpServerConfig::stdio("s", "node", Vec::<String>::new());
        if let McpTransport::Stdio { env, .. } = &mut config.transport {
            env.insert(TIMEOUT_ENV.into(), "1500".into());
        }
        assert_eq!(config.effective_tool_timeout(), Duration::from_millis(1500));
        config.tool_timeout = Some(Duration::from_secs(2));
        assert_eq!(config.effective_tool_timeout(), Duration::from_secs(2));
    }

    #[test]
    fn debug_output_has_no_secret_values() {
        let config = McpServerConfig::from_json(
            "s",
            &json!({"url": "http://h/mcp?key=sk-query", "headers": {"Authorization": "sk-header"}}),
        )
        .unwrap();
        let text = format!("{config:?}");
        assert!(
            !text.contains("sk-query") && !text.contains("sk-header"),
            "{text}"
        );

        let mut config = McpServerConfig::stdio("s", "node", ["--token=sk-arg"]);
        if let McpTransport::Stdio { env, .. } = &mut config.transport {
            env.insert("API_KEY".into(), "sk-env".into());
        }
        let text = format!("{config:?}");
        assert!(
            !text.contains("sk-arg") && !text.contains("sk-env"),
            "{text}"
        );
    }

    #[test]
    fn reconnect_delays_double_up_to_the_cap() {
        let policy = ReconnectPolicy::default();
        let delays: Vec<u128> = (1..=9).map(|n| policy.delay(n).as_millis()).collect();
        assert_eq!(
            delays,
            [500, 1000, 2000, 4000, 8000, 16000, 30000, 30000, 30000]
        );
        assert_eq!(policy.delay(u32::MAX), policy.max_delay);
    }
}
