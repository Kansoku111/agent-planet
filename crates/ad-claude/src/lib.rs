//! The user's own `claude` CLI, run by Agent Desk: in a terminal (CL tasks) and
//! headless (`claude -p`).

pub mod dialog;
pub mod hook_client;
pub mod hooks;
pub mod pty;
pub mod questions;
pub mod screen;

/// The reasoning levels `claude --effort` takes.
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
