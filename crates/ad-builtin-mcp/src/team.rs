//! The `agent-team` tools of a team's leader (the old team-mcp.js). Only a team's leader
//! gets them, so no other agent can start or steer children.
//!
//! The server keeps no state: every call goes to the app, which knows the team from the
//! grant it made for the leader, never from anything the caller says. An ordinary leader
//! gets the same tools inside its agent; Claude Code and Codex leaders reach them over HTTP.

use std::sync::Arc;

use ad_core::{CancellationToken, ToolOutput};
use async_trait::async_trait;
use serde_json::{Value, json};

use crate::{ToolDef, ToolSet};

/// The MCP server's name: a leader's tools are `mcp__agent-team__spawn` and so on.
pub const SERVER_NAME: &str = "agent-team";

/// The team that answers one leader's calls.
#[async_trait]
pub trait Leader: Send + Sync + 'static {
    /// The text the leader reads, or why the call failed.
    async fn call(
        &self,
        tool: &str,
        arguments: Value,
        cancel: CancellationToken,
    ) -> Result<String, String>;
}

fn child() -> Value {
    json!({ "type": "string", "description": "The child's name, as `spawn` or `status` gave it." })
}

/// The tools in the order they are listed. The texts are the old app's.
pub fn tool_defs() -> Vec<ToolDef> {
    let providers = json!([
        "gpt",
        "codex",
        "claude",
        "claudeApi",
        "deepseek",
        "opencodeGo",
        "commandCode",
        "commandCodeClaude",
        "local",
        "agy"
    ]);
    vec![
        ToolDef::new(
            "spawn",
            "Start a child agent on one part of the work. It runs as its own session in the team's folder (or in the `folder` you give) and reports back to this conversation by itself when it is done (you do not need to check on it). Omit model, provider and effort to use the selected choices evenly. Specify them only when the user or the parent harness asks. When status lists tags (roles the user set up), pass tag to give the job to the role that fits it. Start all the parallel parts at once, then end your turn.",
            json!({
                "type": "object",
                "properties": {
                    "title": { "type": "string", "description": "A short title of the child's job, shown to the user (e.g. \"生き物 1〜50 のモデル改善\")." },
                    "task": { "type": "string", "description": "The full task, readable on its own: goal, exact scope (which files or items), what done means, where results go, what to report. Put long material in a file and give its path." },
                    "model": { "type": "string", "description": "Optional model ID from status. Omit for even distribution unless the user or the parent harness specifies one. Specify provider too if the ID is ambiguous." },
                    "effort": { "type": ["string", "null"], "description": "Optional reasoning level from status. Specify it when requested; null selects a choice using its default level. Omit for even distribution among matching choices." },
                    "provider": { "type": "string", "enum": providers, "description": "gpt: GPT on the ChatGPT subscription. codex: Codex CLI using the Codex account. claude: Claude Code using its own user-confirmed subscription/API/cloud authentication. claudeApi: Claude through Agent Planet's own agent on the user's Anthropic API key (metered billing; credits depend on their plan). deepseek: DeepSeek on the user's DeepSeek API key (billed per token). opencodeGo: open models on the user's OpenCode Go subscription (usage limits per 5 hours, week and month). commandCode and commandCodeClaude: models through the user's Command Code Provider API and plan. local: a model on the user's own model server. agy: Google Antigravity's agy CLI on the user's own Google plan; a message sent to it while it works waits until its turn ends. Use only the ones `status` lists as available; omit for even distribution unless explicitly requested." },
                    "tag": { "type": "string", "description": "Optional role tag from status (e.g. \"レビュー\"). The child runs on that role's model and is told its instructions. Omit to use the untagged choices evenly." },
                    "name": { "type": "string", "description": "Optional short unique name for the child (e.g. \"A\" or \"効果音\"). Default: 子1, 子2, ..." },
                    "folder": { "type": "string", "description": "Optional absolute path of an existing folder the child works in, instead of the team's folder (e.g. a task's own work copy)." },
                    "tools": { "type": "boolean", "description": "Only when your instructions say children start without the browser, desktop-control and image-generation tools: true gives this child those tools (a Claude child its MCP servers)." },
                },
                "required": ["title", "task"],
            }),
        ),
        ToolDef::new(
            "send",
            "Send a message to a child: fixes after your audit, the next piece of work, or more work on the same scope later. The child keeps its context; a closed or stopped child resumes its conversation. Its report comes back to this conversation.",
            json!({
                "type": "object",
                "properties": {
                    "child": child(),
                    "message": { "type": "string", "description": "What the child should do now. With `fresh`, the whole task, readable on its own." },
                    "fresh": { "type": "boolean", "description": "true: the child starts over in a new conversation (its earlier one is dropped), for work that needs little of it. Not while the child is working." },
                },
                "required": ["child", "message"],
            }),
        ),
        ToolDef::new(
            "status",
            "List the children (state, model, job), the reports waiting for you, and which models are available. Reports arrive by themselves, so do not call this in a loop to wait.",
            json!({ "type": "object", "properties": {} }),
        )
        .read_only(),
        ToolDef::new(
            "wait",
            "Control same-session automatic goal rounds, not the current turn. By default delegation parks the leader at its next turn end. Use wait({waiting:false}) to keep doing independent work over automatic rounds; use wait() when that work is done. Pending user decisions, stop requests and queued reports take priority. No polling or sleeping is needed.",
            json!({ "type": "object", "properties": { "waiting": { "type": "boolean", "description": "Default true: wait for reports. false: continue independent work, without blocking reports or user decisions." } } }),
        ),
        ToolDef::new(
            "read_report",
            "Read the retained text of a child's latest report and its earlier reports that had not reached you yet; those are then not sent again. Storage truncation, preview-only reports outside retention, and unknown completeness in legacy data are marked. Omitted text cannot be recovered by this tool.",
            json!({ "type": "object", "properties": { "child": child() }, "required": ["child"] }),
        ),
        ToolDef::new(
            "approve",
            "Answer one pending approval request from a child.",
            json!({
                "type": "object",
                "properties": {
                    "child": child(),
                    "approval_id": { "type": "string", "description": "Copy the approval_id shown with this exact operation in the child's approval request, not the report number." },
                    "allow": { "type": "boolean", "description": "true to allow, false to deny." },
                    "message": { "type": "string", "description": "When denying: why, and what the child should do instead." },
                },
                "required": ["child", "approval_id", "allow"],
            }),
        ),
        ToolDef::new(
            "ask_user",
            "Notify the user that you need their decision (something you cannot decide, or that needs their own judgment, accounts or files). They answer in this conversation; end your turn after asking.",
            json!({
                "type": "object",
                "properties": {
                    "message": { "type": "string", "description": "The question, with what the user needs to know to answer it." },
                    "child": { "type": "string", "description": "The child it is about, if any." },
                },
                "required": ["message"],
            }),
        ),
        ToolDef::new(
            "close",
            "End a child whose work you accepted (it stops and frees its place). You can still `send` it more work later.",
            json!({ "type": "object", "properties": { "child": child() }, "required": ["child"] }),
        ),
    ]
}

/// The server of one leader.
pub fn server(leader: Arc<dyn Leader>, instructions: Option<String>) -> ToolSet {
    let mut set = ToolSet::new(SERVER_NAME);
    if let Some(text) = instructions {
        set = set.instructions(text);
    }
    for def in tool_defs() {
        let (leader, name) = (leader.clone(), def.spec.name.clone());
        set = set.tool(def, move |arguments, context| {
            let (leader, name) = (leader.clone(), name.clone());
            async move {
                match leader.call(&name, arguments, context.cancel).await {
                    Ok(text) => ToolOutput::text(text),
                    Err(reason) => ToolOutput::error(reason),
                }
            }
        });
    }
    set
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use crate::{CallContext, ToolServer};

    use super::*;

    #[derive(Default)]
    struct Echo(Mutex<Vec<(String, Value)>>);

    #[async_trait]
    impl Leader for Echo {
        async fn call(
            &self,
            tool: &str,
            arguments: Value,
            _cancel: CancellationToken,
        ) -> Result<String, String> {
            self.0.lock().unwrap().push((tool.into(), arguments));
            match tool {
                "close" => Err("子はいません".into()),
                _ => Ok(format!("{tool} done")),
            }
        }
    }

    #[tokio::test]
    async fn the_leader_gets_the_eight_tools_and_their_failures() {
        let echo = Arc::new(Echo::default());
        let server = server(echo.clone(), Some("You lead.".into()));
        let names: Vec<String> = server
            .list_tools()
            .await
            .into_iter()
            .map(|def| def.spec.name)
            .collect();
        assert_eq!(
            names,
            [
                "spawn",
                "send",
                "status",
                "wait",
                "read_report",
                "approve",
                "ask_user",
                "close"
            ]
        );
        assert_eq!(
            ToolServer::instructions(&server).as_deref(),
            Some("You lead.")
        );
        // A leader may give its child a folder of its own; a spawn without one is as before.
        let spawn = server
            .list_tools()
            .await
            .into_iter()
            .find(|def| def.spec.name == "spawn")
            .unwrap();
        assert!(
            spawn.spec.parameters["properties"]["folder"]["description"]
                .as_str()
                .is_some_and(
                    |text| text.starts_with("Optional absolute path of an existing folder")
                ),
            "{}",
            spawn.spec.parameters
        );
        assert_eq!(spawn.spec.parameters["required"], json!(["title", "task"]));
        let approve = server
            .list_tools()
            .await
            .into_iter()
            .find(|def| def.spec.name == "approve")
            .unwrap();
        assert_eq!(
            approve.spec.parameters["properties"]["approval_id"]["type"],
            "string"
        );
        assert_eq!(
            approve.spec.parameters["required"],
            json!(["child", "approval_id", "allow"])
        );
        let ok = server
            .call_tool("spawn", json!({ "title": "a" }), CallContext::default())
            .await
            .unwrap();
        assert!(!ok.is_error);
        let failed = server
            .call_tool("close", json!({}), CallContext::default())
            .await
            .unwrap();
        assert!(failed.is_error);
        assert_eq!(echo.0.lock().unwrap()[0].1, json!({ "title": "a" }));
        assert!(
            server
                .call_tool("shell", json!({}), CallContext::default())
                .await
                .is_none()
        );
    }
}
