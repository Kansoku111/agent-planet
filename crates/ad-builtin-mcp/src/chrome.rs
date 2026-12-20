//! Stdio adapter. Task-local page IDs never cross a client connection.
use crate::{CallContext, ToolDef, ToolServer};
use ad_browser::{Browser, Config, TOOLS};
use ad_core::{PermissionMode, ToolOutput};
use async_trait::async_trait;
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub fn state_file(home: &Path) -> PathBuf {
    home.join("chrome-tool.json")
}
pub fn profile_dir(home: &Path) -> PathBuf {
    home.join("chrome-tool-profile")
}
struct Adapter {
    browser: Browser,
    workspace: PathBuf,
    mode: PermissionMode,
}
#[async_trait]
impl ToolServer for Adapter {
    fn server_name(&self) -> &str {
        "chrome"
    }
    async fn list_tools(&self) -> Vec<ToolDef> {
        TOOLS
            .iter()
            .map(|t| ToolDef {
                spec: t.spec.clone(),
                read_only: t.read_only,
            })
            .collect()
    }
    async fn call_tool(&self, name: &str, args: Value, context: CallContext) -> Option<ToolOutput> {
        Some(
            self.browser
                .call(name, args, &self.workspace, self.mode, context.cancel)
                .await,
        )
    }
}
pub async fn serve(config: Config, workspace: PathBuf, read_only: bool) -> anyhow::Result<()> {
    let server = Arc::new(Adapter {
        browser: Browser::new(config),
        workspace,
        mode: if read_only {
            PermissionMode::ReadOnly
        } else {
            PermissionMode::WorkspaceWrite
        },
    });
    let result = crate::serve_stdio(server.clone()).await;
    server.browser.close().await;
    result
}
