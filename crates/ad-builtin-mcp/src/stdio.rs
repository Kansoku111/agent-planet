//! One server over this process's standard input and output, for agents that start the
//! server executable as `ad-server mcp <name>`. Nothing else may write to stdout.

use std::sync::Arc;

use ad_core::CancellationToken;
use anyhow::Context as _;
use rmcp::ServiceExt as _;
use rmcp::service::ServerInitializeError;
use rmcp::transport::IntoTransport;

use crate::ToolServer;
use crate::handler::McpHandler;

/// Serves until the client closes stdin.
pub async fn serve_stdio(server: Arc<dyn ToolServer>) -> anyhow::Result<()> {
    serve(server, rmcp::transport::stdio()).await
}

/// Serves any byte stream pair or rmcp transport until it closes.
pub async fn serve<T, E, A>(server: Arc<dyn ToolServer>, transport: T) -> anyhow::Result<()>
where
    T: IntoTransport<rmcp::RoleServer, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let handler = McpHandler::new(server, CancellationToken::new());
    let running = match handler.serve(transport).await {
        Ok(running) => running,
        // The client went away before saying anything.
        Err(ServerInitializeError::ConnectionClosed(_)) => return Ok(()),
        Err(error) => return Err(error).context("the MCP session did not start"),
    };
    running.waiting().await.context("the MCP session broke")?;
    Ok(())
}
