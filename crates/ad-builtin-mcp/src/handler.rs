//! The rmcp server handler over a [`ToolServer`], shared by stdio and HTTP.

use std::sync::Arc;

use ad_core::{CancellationToken, ContentBlock, ToolOutput};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock as WireContent,
    Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
    Tool, ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::Value;

use crate::{CallContext, ToolDef, ToolServer};

#[derive(Clone)]
pub(crate) struct McpHandler {
    server: Arc<dyn ToolServer>,
    /// Cancels running calls when an HTTP grant is revoked.
    revoked: CancellationToken,
}

impl McpHandler {
    pub(crate) fn new(server: Arc<dyn ToolServer>, revoked: CancellationToken) -> Self {
        McpHandler { server, revoked }
    }
}

impl ServerHandler for McpHandler {
    fn get_info(&self) -> ServerConfig {
        let info = ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                self.server.server_name().to_string(),
                env!("CARGO_PKG_VERSION"),
            ));
        match self.server.instructions() {
            Some(text) => info.with_instructions(text),
            None => info,
        }
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let tools = self.server.list_tools().await.into_iter().map(wire_tool);
        Ok(ListToolsResult::with_all_items(tools.collect()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if self.revoked.is_cancelled() {
            return Err(ErrorData::invalid_request("this server was closed", None));
        }
        let cancel = context.ct.child_token();
        let arguments = Value::Object(request.arguments.unwrap_or_default());
        let call = self.server.call_tool(
            &request.name,
            arguments,
            CallContext {
                cancel: cancel.clone(),
            },
        );
        tokio::pin!(call);
        let output = tokio::select! {
            output = &mut call => output,
            _ = self.revoked.cancelled() => {
                // The call is still awaited, so that it can clean up what it started.
                cancel.cancel();
                call.await
            }
        };
        match output {
            Some(output) => Ok(wire_result(output).into()),
            None => Err(ErrorData::invalid_params(
                format!("Unknown tool: {}", request.name),
                None,
            )),
        }
    }
}

fn wire_tool(def: ToolDef) -> Tool {
    let schema = match def.spec.parameters {
        Value::Object(schema) => schema,
        _ => serde_json::Map::from_iter([("type".to_string(), Value::from("object"))]),
    };
    let tool = Tool::new(def.spec.name, def.spec.description, Arc::new(schema));
    if def.read_only {
        tool.with_annotations(ToolAnnotations::new().read_only(true))
    } else {
        tool
    }
}

fn wire_result(output: ToolOutput) -> CallToolResult {
    let content = output
        .content
        .into_iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(WireContent::text(text)),
            ContentBlock::Image { media_type, data } => Some(WireContent::image(data, media_type)),
            // Model output, not something a tool returns.
            ContentBlock::Thinking { .. } | ContentBlock::ToolCall { .. } => None,
        })
        .collect();
    if output.is_error {
        CallToolResult::error(content)
    } else {
        CallToolResult::success(content)
    }
}
