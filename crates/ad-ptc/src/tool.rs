//! The `js` tool, and what the app does around a cell's commands.

use std::path::PathBuf;
use std::sync::Arc;

use ad_core::{
    CancellationToken, CommandResult, PermissionMode, Tool, ToolContext, ToolOutput, ToolSpec,
};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::locate::EngineSetup;
use crate::session::Engines;

pub const TOOL_NAME: &str = "js";

/// The most of a cell's unclipped output (UTF-8 bytes) handed back as `archiveText`.
pub const ARCHIVE_LIMIT: usize = 1024 * 1024;

/// One `sh` of a running cell.
#[derive(Clone, Debug)]
pub struct ShCall {
    /// The `js` call the cell belongs to.
    pub parent_call_id: String,
    /// Unique within the turn: the parent's ID with the engine's number of the command.
    pub id: String,
    pub command: String,
    pub cwd: PathBuf,
    pub timeout_secs: f64,
    /// The escalation the cell asked for, as given (validated by the [`Host`]).
    pub sandbox_permissions: Option<Value>,
    pub justification: Option<Value>,
    /// The task's mode.
    pub mode: PermissionMode,
}

impl ShCall {
    pub fn asks_for_more(&self) -> bool {
        self.sandbox_permissions.is_some() || self.justification.is_some()
    }

    /// The command as the shell tool's arguments would show it.
    pub fn arguments(&self) -> Value {
        let mut arguments = json!({
            "command": self.command,
            "cwd": self.cwd.to_string_lossy(),
            "timeout": self.timeout_secs,
        });
        if let Some(value) = &self.sandbox_permissions {
            arguments["sandbox_permissions"] = value.clone();
        }
        if let Some(value) = &self.justification {
            arguments["justification"] = value.clone();
        }
        arguments
    }
}

/// What the app adds to the commands of a cell: the approval card, and showing each command.
#[async_trait]
pub trait Host: Send + Sync {
    /// The mode a command that asks for more may run in: after the user approved, the wider
    /// one. `Err` is the text the cell gets instead of the command's output.
    async fn escalate(&self, call: &ShCall) -> Result<PermissionMode, String>;

    /// A command is about to be looked at (before any approval).
    fn started(&self, _call: &ShCall) {}

    /// What the cell gets back for a command; `result` is none when it did not run.
    fn finished(&self, _call: &ShCall, _result: Option<&CommandResult>, text: String) -> String {
        text
    }

    /// Optional nested instruction files. The worker delays edits in unseen
    /// scopes, but only the host reads and renders the actual instructions.
    fn instruction_watch(&self) -> Option<Value> {
        None
    }

    fn instructions_for(&self, _path: &str) -> Option<String> {
        None
    }

    /// Whether the app keeps the results of earlier tool calls for the cells to ask for. If so,
    /// a cell has `recall` (ptc/engine/PROTOCOL.md), a cell whose output was clipped has the
    /// whole text in the output's `details["archiveText"]` (up to [`ARCHIVE_LIMIT`] bytes; past
    /// it, or where it is not known, `details["archiveIncomplete"]` is true instead; neither key
    /// for an output that was not clipped: its text is whole), and the cell's
    /// `details["ops"]["recall"]` counts its recall calls.
    fn recall_enabled(&self) -> bool {
        false
    }

    /// One `recall` call of a cell: `{action: "search" | "errors" | "read" | "image", query?,
    /// id?, from?, count?, index?, offset?}` (`id` a string, `from` and `index` counted from 1,
    /// `offset` from 0; checked before the call). The text goes to the cell as a plain string.
    /// An `image` action's first image block is added to the cell's result and never reaches the
    /// cell; other actions' images are dropped. An `Err`, or an output with `is_error`, is the
    /// failure the cell's call throws.
    async fn recall(&self, _args: Value) -> Result<ToolOutput, String> {
        Err("recall is not available".into())
    }
}

/// Nobody to ask: a cell's request for a wider mode is refused.
pub struct NoHost;

#[async_trait]
impl Host for NoHost {
    async fn escalate(&self, _call: &ShCall) -> Result<PermissionMode, String> {
        Err("there is no one to approve a wider sandbox mode here; the command was not run".into())
    }
}

/// The `js` tool of one task in one turn. The engine behind it outlives the turn
/// ([`Engines`]); the host is the turn's.
pub struct JsTool {
    engines: Arc<Engines>,
    key: String,
    setup: EngineSetup,
    host: Arc<dyn Host>,
    description: String,
}

impl JsTool {
    pub fn new(
        engines: Arc<Engines>,
        key: impl Into<String>,
        setup: EngineSetup,
        host: Arc<dyn Host>,
        description: String,
    ) -> Self {
        Self {
            engines,
            key: key.into(),
            setup,
            host,
            description,
        }
    }
}

#[async_trait]
impl Tool for JsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: TOOL_NAME.into(),
            description: self.description.clone(),
            // ptc-zero's schema; `data` has no type so that any JSON value fits.
            parameters: json!({
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "JavaScript to run" },
                    "data": { "description": "any JSON value, available to the code as the global data" },
                    "timeout": { "type": "number", "description": "seconds before the REPL is restarted (default 600)" },
                },
                "required": ["code"],
            }),
        }
    }

    fn mutates(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        call_id: &str,
        arguments: Value,
        ctx: &ToolContext,
        cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        let Some(code) = arguments["code"]
            .as_str()
            .filter(|code| !code.trim().is_empty())
        else {
            return ToolOutput::error("Error: arguments must be JSON {\"code\": string}");
        };
        let data = arguments
            .get("data")
            .filter(|data| !data.is_null())
            .cloned();
        let timeout = arguments["timeout"]
            .as_f64()
            .filter(|seconds| *seconds > 0.0);
        let session = self.engines.session(&self.key);
        session
            .run(
                &self.engines,
                &self.setup,
                code,
                data,
                timeout,
                call_id,
                ctx,
                self.host.clone(),
                cancel,
            )
            .await
    }
}
