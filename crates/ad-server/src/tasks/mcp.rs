//! MCP servers for tasks. A server is started once per workspace (the old app gave each
//! session its workspace as the servers' folder) and reused; one that fails to start is left
//! out with a notice and tried again on the next turn.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use ad_core::{CancellationToken, Tool};
use ad_mcp::{McpManager, McpServer, McpServerConfig, McpTransport};
use tokio::sync::Mutex;

/// What the MCP servers offer one turn. The list is taken anew every turn.
#[derive(Default)]
pub struct McpTools {
    pub tools: Vec<std::sync::Arc<dyn Tool>>,
    pub instructions: Option<String>,
    /// Servers left out, with why.
    pub failures: Vec<String>,
}

#[derive(Default)]
pub struct McpCache {
    servers: Mutex<HashMap<(PathBuf, String), McpServer>>,
}

impl McpCache {
    pub async fn tools(
        &self,
        workspace: &Path,
        configs: Vec<McpServerConfig>,
        cancel: &CancellationToken,
    ) -> McpTools {
        let mut result = McpTools::default();
        if configs.is_empty() {
            return result;
        }
        let mut running = Vec::new();
        // Held while starting, so two turns never start the same server twice.
        let mut cache = self.servers.lock().await;
        for config in configs {
            let key = (workspace.to_path_buf(), config.name.clone());
            if let Some(server) = cache.get(&key) {
                if server.config() == &in_workspace(config.clone(), workspace) {
                    running.push(server.clone());
                    continue;
                }
                if let Some(old) = cache.remove(&key) {
                    old.shutdown().await;
                }
            }
            if cancel.is_cancelled() {
                break;
            }
            let name = config.name.clone();
            match McpServer::start(in_workspace(config, workspace), cancel).await {
                Ok(server) => {
                    cache.insert(key, server.clone());
                    running.push(server);
                }
                Err(error) => result.failures.push(format!("{name}: {error}")),
            }
        }
        drop(cache);
        match McpManager::from_servers(running) {
            Ok(manager) => {
                result.tools = manager.tools();
                result.instructions = manager.instructions();
            }
            Err(error) => result.failures.push(error.to_string()),
        }
        result
    }

    pub async fn shutdown(&self) {
        let servers: Vec<McpServer> = self.servers.lock().await.drain().map(|(_, s)| s).collect();
        futures::future::join_all(servers.iter().map(McpServer::shutdown)).await;
    }
}

fn in_workspace(mut config: McpServerConfig, workspace: &Path) -> McpServerConfig {
    if let McpTransport::Stdio { cwd, .. } = &mut config.transport
        && cwd.is_none()
    {
        *cwd = Some(workspace.to_path_buf());
    }
    config
}
