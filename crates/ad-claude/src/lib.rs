//! The user's own `claude` CLI, run by Agent Planet: in a terminal (CL tasks) and
//! headless (`claude -p`). The headless runner also runs Antigravity's `agy` ([`agy`]).

pub mod agy;
pub mod agy_tasks;
pub mod auth;
pub mod dialog;
#[cfg(feature = "fake")]
pub mod fake;
pub mod headless;
pub mod hook_client;
pub mod hooks;
pub mod launch;
pub mod manager;
pub mod pty;
pub mod questions;
pub mod screen;
pub mod skills;
pub mod speed;
pub mod store;
pub mod transcript;
pub mod usage;
pub mod usage_limit;
pub mod watch;

/// The reasoning levels `claude --effort` takes.
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
