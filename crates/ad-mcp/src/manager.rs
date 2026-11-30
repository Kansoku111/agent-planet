//! The set of servers one session mounts, and their tools as [`ad_core::Tool`]s.

use std::collections::HashSet;
use std::sync::Arc;

use ad_core::{CancellationToken, Tool, ToolContext, ToolOutput, ToolSpec};
use async_trait::async_trait;
use futures::StreamExt as _;
use futures::stream::FuturesUnordered;
use serde_json::Value;

use crate::naming::hashed_tool_name;
use crate::{McpError, McpServer, McpServerConfig, McpToolInfo, normalize_server_name, result};

/// Agent Planet's own servers have disjoint namespaces and no start-order side
/// effects, so a list made only of them starts concurrently. Custom and team
/// servers start one after another, in order, as in the old app.
const BUILT_IN_SERVERS: [&str; 4] = ["chrome", "desktop", "history", "imagegen"];

#[derive(Debug, Default)]
pub struct McpManager {
    servers: Vec<McpServer>,
}

impl McpManager {
    /// Starts every server. If one fails, the others are shut down and its
    /// error is returned: a session must not silently run with fewer tools.
    /// Callers that want to continue without a broken server can start each
    /// with [`McpServer::start`] and use [`McpManager::from_servers`].
    pub async fn start(
        configs: Vec<McpServerConfig>,
        cancel: &CancellationToken,
    ) -> Result<McpManager, McpError> {
        let names = configs
            .iter()
            .map(|config| normalize_server_name(&config.name))
            .collect::<Result<Vec<_>, _>>()?;
        check_unique(names.iter().map(String::as_str))?;
        let parallel = names
            .iter()
            .all(|name| BUILT_IN_SERVERS.contains(&name.as_str()));

        let mut started: Vec<(usize, McpServer)> = Vec::new();
        let mut failure = None;
        if parallel {
            let abort = cancel.child_token();
            let mut starting: FuturesUnordered<_> = configs
                .into_iter()
                .enumerate()
                .map(|(index, config)| {
                    let abort = abort.clone();
                    async move { (index, McpServer::start(config, &abort).await) }
                })
                .collect();
            // Every start is awaited even after a failure, so none is left
            // connecting in the background.
            while let Some((index, outcome)) = starting.next().await {
                match outcome {
                    Ok(server) => started.push((index, server)),
                    Err(error) => {
                        failure.get_or_insert(error);
                        abort.cancel();
                    }
                }
            }
        } else {
            for (index, config) in configs.into_iter().enumerate() {
                match McpServer::start(config, cancel).await {
                    Ok(server) => started.push((index, server)),
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
        }
        started.sort_by_key(|(index, _)| *index);
        let manager = McpManager {
            servers: started.into_iter().map(|(_, server)| server).collect(),
        };
        match failure {
            Some(error) => {
                manager.shutdown().await;
                Err(error)
            }
            None => Ok(manager),
        }
    }

    pub fn from_servers(servers: Vec<McpServer>) -> Result<McpManager, McpError> {
        check_unique(servers.iter().map(McpServer::name))?;
        Ok(McpManager { servers })
    }

    pub fn servers(&self) -> &[McpServer] {
        &self.servers
    }

    pub fn server(&self, name: &str) -> Option<&McpServer> {
        self.servers.iter().find(|server| server.name() == name)
    }

    /// The tools as they are now. The order (configuration order, then the
    /// server's list order) is stable so that prompt caches keep hitting. Call
    /// again after a server's snapshot changes.
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.mcp_tools()
            .into_iter()
            .map(|tool| Arc::new(tool) as Arc<dyn Tool>)
            .collect()
    }

    /// Like [`McpManager::tools`], keeping the MCP details.
    pub fn mcp_tools(&self) -> Vec<McpTool> {
        let mut taken = HashSet::new();
        let mut tools = Vec::new();
        for server in &self.servers {
            for info in server.tools().iter() {
                let mut name = info.public_name.clone();
                if taken.contains(&name) {
                    name = hashed_tool_name(server.name(), &info.name);
                }
                if !taken.insert(name.clone()) {
                    tracing::warn!(tool = %name, "dropping MCP tool with a duplicate name");
                    continue;
                }
                tools.push(McpTool {
                    server: server.clone(),
                    info: info.clone(),
                    name,
                });
            }
        }
        tools
    }

    /// All server instructions, for the system prompt.
    pub fn instructions(&self) -> Option<String> {
        let sections: Vec<Arc<str>> = self
            .servers
            .iter()
            .filter_map(McpServer::instructions)
            .collect();
        (!sections.is_empty()).then(|| sections.join("\n\n"))
    }

    /// Closes all servers concurrently and waits for their processes to end.
    pub async fn shutdown(&self) {
        futures::future::join_all(self.servers.iter().map(McpServer::shutdown)).await;
    }
}

fn check_unique<'a>(names: impl Iterator<Item = &'a str>) -> Result<(), McpError> {
    let mut seen = HashSet::new();
    for name in names {
        if !seen.insert(name) {
            return Err(McpError::Config {
                server: name.to_string(),
                message: "duplicate server name".into(),
            });
        }
    }
    Ok(())
}

/// An MCP tool as an agent tool. The server runs outside the command sandbox,
/// so [`ToolContext::mode`] has no effect on the call (as in the old app);
/// whether to allow it is decided before `execute`.
#[derive(Clone, Debug)]
pub struct McpTool {
    server: McpServer,
    info: McpToolInfo,
    name: String,
}

impl McpTool {
    /// The name the model sees.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn server(&self) -> &McpServer {
        &self.server
    }

    pub fn info(&self) -> &McpToolInfo {
        &self.info
    }
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: self.info.description.clone(),
            parameters: self.info.input_schema.clone(),
        }
    }

    /// Everything counts as mutating unless the server marks it read-only. The
    /// hint is the server's own claim; a configured server already runs with
    /// the user's rights, so believing it grants nothing new.
    fn mutates(&self) -> bool {
        !self.info.read_only
    }

    async fn execute(
        &self,
        _call_id: &str,
        arguments: Value,
        _ctx: &ToolContext,
        cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        match self
            .server
            .call_tool(&self.info.name, arguments, &cancel)
            .await
        {
            Ok(raw) => result::tool_output(self.server.name(), &self.info.name, &raw),
            Err(error) => ToolOutput::error(error.to_string()),
        }
    }
}
