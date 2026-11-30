//! MCP client for Agent Planet: stdio and Streamable HTTP servers, their tools as
//! [`ad_core::Tool`]s. Behaviour follows the old app (see `README.md`).
//!
//! ```no_run
//! # async fn demo() -> Result<(), ad_mcp::McpError> {
//! use ad_mcp::{McpManager, McpServerConfig};
//! let config = McpServerConfig::stdio("files", "npx", ["-y", "some-mcp-server"])
//!     .with_cwd("C:/work");
//! let manager = McpManager::start(vec![config], &Default::default()).await?;
//! let tools = manager.tools(); // Vec<Arc<dyn ad_core::Tool>>
//! manager.shutdown().await;
//! # let _ = tools; Ok(())
//! # }
//! ```

mod config;
mod connection;
mod error;
mod manager;
mod naming;
mod process;
mod result;
mod server;

pub use config::{
    DEFAULT_CLOSE_TIMEOUT, DEFAULT_MAX_INSTRUCTION_BYTES, DEFAULT_STARTUP_TIMEOUT,
    DEFAULT_TOOL_TIMEOUT, McpServerConfig, McpTransport, ReconnectPolicy, TIMEOUT_ENV,
    parse_mcp_servers,
};
pub use error::McpError;
pub use manager::{McpManager, McpTool};
pub use naming::{normalize_server_name, public_tool_name};
pub use server::{McpServer, McpSnapshot, McpStatus, McpToolInfo};
