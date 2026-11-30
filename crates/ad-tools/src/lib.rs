//! Built-in tools of Agent Planet: `read`, `write`, `edit`, `ls`, `glob`,
//! `grep` and the platform shell (`pwsh` on Windows, `bash` elsewhere).
//!
//! Tool names, argument names, descriptions and model-facing result text follow
//! the dsh tools the old Agent Desk used (`@deepseek-ai/dsh-tool-fs`,
//! `-fs-search`, `-pwsh`, `-bash`, MIT), including Agent Planet's own patches to
//! them. Models keep their habits, and the copied web UI (which reads
//! `file_path`, `old_string`, `content`, `pattern`, `command`) shows calls as
//! before. `ls` has no dsh counterpart and reuses the `read` envelope.
//!
//! `details` carries what a UI may want beyond the text, in the shape of dsh's
//! `presentationMeta`; it is never sent to a model.

mod args;
mod atomic;
mod diff;
mod edit;
mod glob;
mod grep;
mod image_read;
mod ls;
mod paths;
mod read;
mod search;
mod shell;
mod write;

use std::sync::Arc;

use ad_core::{Tool, ToolOutput};

pub use edit::EditTool;
pub use glob::GlobTool;
pub use grep::GrepTool;
pub use ls::LsTool;
pub use read::ReadTool;
pub use shell::{ShellKind, ShellTool};
pub use write::WriteTool;

/// Every built-in tool, with the shell of this platform.
pub fn builtin_tools() -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ReadTool),
        Arc::new(WriteTool),
        Arc::new(EditTool),
        Arc::new(LsTool),
        Arc::new(GlobTool),
        Arc::new(GrepTool),
        Arc::new(ShellTool::new(ShellKind::platform())),
    ]
}

/// The system prompt paragraph that goes with a built-in tool. dsh added these
/// as separate prompt sections; `ad_core::Tool` has no place for them, so the
/// code that builds the system prompt asks here for each tool it offers.
pub fn prompt_guidance(tool_name: &str) -> Option<&'static str> {
    Some(match tool_name {
        "read" => read::GUIDANCE,
        "write" => write::GUIDANCE,
        "edit" => edit::GUIDANCE,
        "glob" => glob::GUIDANCE,
        "grep" => grep::GUIDANCE,
        "bash" => ShellKind::Bash.guidance(),
        "pwsh" => ShellKind::Pwsh.guidance(),
        _ => return None,
    })
}

/// A failed call. The message is what the model reads after `Error: `.
pub(crate) type Failure = String;

pub(crate) const ABORTED: &str = "tool call aborted";

/// dsh renders every failed call as `Error: <message>`.
pub(crate) fn finish(result: Result<ToolOutput, Failure>) -> ToolOutput {
    result.unwrap_or_else(|message| ToolOutput::error(format!("Error: {message}")))
}

/// File system work runs off the async threads: network drives and virus
/// scanners can make a single call take seconds.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Failure> + Send + 'static,
) -> Result<T, Failure> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|error| Err(format!("tool crashed: {error}")))
}
