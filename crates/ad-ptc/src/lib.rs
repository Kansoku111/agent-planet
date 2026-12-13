//! PTC: the model gets one tool, `js`, a persistent JavaScript REPL (the engine in
//! `ptc/engine/`, a Node process spoken to over stdio, see its PROTOCOL.md). Design and
//! decisions: docs/ptc.md.
//!
//! - The engine runs under the task's permission mode through [`ad_core::CommandRunner::spawn`],
//!   because a cell can write files with `fs` directly; confining only the commands would not
//!   be enough.
//! - It always starts with `PTC_ENGINE_SHELL_HOST=1`: a cell's `sh` comes back to the host,
//!   which runs it with the same runner as the shell tool (so the same sandbox, timeout and
//!   output handling), and asks the user through [`Host`] when the cell wants a wider mode.
//! - A [`Host`] that keeps the results of earlier tool calls (`recall_enabled`) gives its cells
//!   `recall`, which comes back to the host the same way (`Host::recall`; an image it fetches is
//!   added to the cell's result, never passed to JavaScript), and gets a clipped cell output whole
//!   in `details["archiveText"]`.
//! - One engine per task ([`Engines`]), started by the first call. A cell that times out or is
//!   stopped ends the engine; the model is told that its variables are gone.

mod engine;
mod locate;
mod prompt;
mod session;
mod tool;

pub use locate::{EngineSetup, Locator};
pub use prompt::{PromptInfo, ShellFlavor, instructions, tool_description};
pub use session::{Engines, Limits, TURN_NOTE};
pub use tool::{ARCHIVE_LIMIT, Host, JsTool, NoHost, ShCall, TOOL_NAME};
