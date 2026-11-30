//! The MCP servers Agent Planet offers to agents: the frame to build them, how they are
//! served, and the built-in ones. See `README.md`.
//!
//! - A server implements [`ToolServer`], or is a [`ToolSet`] of tools.
//! - [`serve_stdio`] serves one over stdio (`ad-server mcp <name>`, [`command`]);
//!   [`HttpHost`] serves them inside the app over Streamable HTTP, each with its own
//!   token.
//! - [`builtin_servers`] lists the built-in ones a task gets, as [`ServerSpec`]s.

pub mod chrome;
pub mod command;
pub mod desktop;
pub mod external;
mod handler;
pub mod history;
mod http;
mod server;
mod spec;
mod stdio;
mod tasks;
pub mod team;

pub use crate::http::{HttpGrant, HttpHost, PATH_PREFIX};
pub use server::{CallContext, ToolDef, ToolServer, ToolSet};
pub use spec::{ServerSpec, Transport};
pub use stdio::{serve, serve_stdio};
pub use tasks::{
    BrowserBackend, BuiltinRequest, Builtins, CHROME, ChromeStart, DESKTOP, HISTORY, ToolSwitches,
    builtin_servers,
};
