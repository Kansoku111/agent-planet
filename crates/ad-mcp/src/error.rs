use std::time::Duration;

/// Messages can reach the model and the UI, so they never contain configured
/// header values or credential-shaped environment values.
#[derive(Clone, Debug, thiserror::Error)]
pub enum McpError {
    #[error("invalid MCP server config `{server}`: {message}")]
    Config { server: String, message: String },
    #[error("MCP server `{server}` failed to start: {message}")]
    Startup { server: String, message: String },
    #[error("MCP server `{server}` is not connected: {reason}")]
    Disconnected { server: String, reason: String },
    #[error(
        "MCP server `{server}` connection closed during the call; the call may or may not have run"
    )]
    ConnectionLost { server: String },
    #[error("MCP tool call timed out after {} s (server `{server}`)", .timeout.as_secs_f64())]
    CallTimeout { server: String, timeout: Duration },
    #[error("MCP tool call was cancelled")]
    Cancelled,
    /// The server answered with a protocol error, or the transport failed.
    #[error("MCP server `{server}`: {message}")]
    Call { server: String, message: String },
}
