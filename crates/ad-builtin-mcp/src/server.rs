//! What an MCP server of Agent Planet offers. Features implement [`ToolServer`] or fill a
//! [`ToolSet`]; the protocol itself lives in [`crate::handler`] once, for both transports.

use std::sync::Arc;

use ad_core::{CancellationToken, ToolOutput, ToolSpec};
use async_trait::async_trait;
use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::Value;

/// One tool as `tools/list` describes it.
#[derive(Clone, Debug)]
pub struct ToolDef {
    pub spec: ToolSpec,
    /// Sent as `readOnlyHint`: the call changes nothing.
    pub read_only: bool,
}

impl ToolDef {
    pub fn new(name: impl Into<String>, description: impl Into<String>, parameters: Value) -> Self {
        ToolDef {
            spec: ToolSpec {
                name: name.into(),
                description: description.into(),
                parameters,
            },
            read_only: false,
        }
    }

    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }
}

/// What a call may use besides its arguments.
#[derive(Clone, Debug, Default)]
pub struct CallContext {
    /// Cancelled when the client cancels the call, the connection ends or an HTTP grant
    /// is revoked. A long call (waiting for a child agent) must watch it.
    pub cancel: CancellationToken,
}

#[async_trait]
pub trait ToolServer: Send + Sync + 'static {
    /// `serverInfo.name`, e.g. "agent-desk-desktop".
    fn server_name(&self) -> &str;

    /// Sent as the server's `instructions`; clients add them to the system prompt.
    fn instructions(&self) -> Option<String> {
        None
    }

    /// Asked anew on every `tools/list`, so a setting can hide tools.
    async fn list_tools(&self) -> Vec<ToolDef>;

    /// `None` for a name the server does not have (answered as a protocol error). A tool
    /// that fails answers `Some` with `is_error`, so the model reads why. `arguments` is
    /// always an object.
    async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        context: CallContext,
    ) -> Option<ToolOutput>;
}

type Handler = Arc<dyn Fn(Value, CallContext) -> BoxFuture<'static, ToolOutput> + Send + Sync>;

/// A server made of a fixed list of tools, each with its own function. This is how the
/// team, subagent and image tools can be added:
///
/// ```
/// use ad_builtin_mcp::{ToolDef, ToolSet};
/// use ad_core::ToolOutput;
/// use serde_json::json;
///
/// let team = ToolSet::new("agent-desk-team").instructions("You lead a team.").tool(
///     ToolDef::new("status", "List the children.", json!({"type": "object", "properties": {}})),
///     |_arguments, _context| async { ToolOutput::text("no children") },
/// );
/// ```
pub struct ToolSet {
    name: String,
    instructions: Option<String>,
    tools: Vec<(ToolDef, Handler)>,
}

impl ToolSet {
    pub fn new(server_name: impl Into<String>) -> Self {
        ToolSet {
            name: server_name.into(),
            instructions: None,
            tools: Vec::new(),
        }
    }

    pub fn instructions(mut self, text: impl Into<String>) -> Self {
        self.instructions = Some(text.into()).filter(|text: &String| !text.trim().is_empty());
        self
    }

    /// Adds a tool; a second tool of the same name replaces the first.
    pub fn tool<F, Fut>(mut self, def: ToolDef, handler: F) -> Self
    where
        F: Fn(Value, CallContext) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = ToolOutput> + Send + 'static,
    {
        let handler: Handler =
            Arc::new(move |arguments, context| handler(arguments, context).boxed());
        self.tools.retain(|(old, _)| old.spec.name != def.spec.name);
        self.tools.push((def, handler));
        self
    }
}

#[async_trait]
impl ToolServer for ToolSet {
    fn server_name(&self) -> &str {
        &self.name
    }

    fn instructions(&self) -> Option<String> {
        self.instructions.clone()
    }

    async fn list_tools(&self) -> Vec<ToolDef> {
        self.tools.iter().map(|(def, _)| def.clone()).collect()
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        context: CallContext,
    ) -> Option<ToolOutput> {
        let (_, handler) = self.tools.iter().find(|(def, _)| def.spec.name == name)?;
        Some(handler(arguments, context).await)
    }
}
