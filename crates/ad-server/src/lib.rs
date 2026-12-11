//! Agent Planet's server: serves the built UI and talks to it over one authenticated WebSocket,
//! on 127.0.0.1 only, in the old app's protocol.

pub mod agy;
pub mod agy_tasks;
pub mod app;
pub mod attachments;
pub mod backend;
pub mod bridge;
pub mod browser;
pub mod builtin_mcp;
pub mod claude;
pub mod code_stamp;
pub mod config;
pub mod desktop;
pub mod file_refs;
pub mod gp;
pub mod hello;
pub mod http;
pub mod hub;
pub mod instance;
pub mod key_check;
pub mod ops;
pub mod presets;
pub mod rpc;
pub mod server;
pub mod session_data;
pub mod setup;
pub mod side_copies;
pub mod skills;
pub mod tasks;
pub mod teams;
pub mod web_search;
pub mod ws;
