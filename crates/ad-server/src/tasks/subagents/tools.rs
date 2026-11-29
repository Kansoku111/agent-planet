//! The delegation tools and what the models are told about them. The texts are the old app's
//! (dsh-tool-subagent, dsh-tool-subagent-control and dsh-subagent; MIT).

use std::sync::Arc;
use std::time::Duration;

use ad_core::{
    CancellationToken, ContentBlock, Tool, ToolContext, ToolOutput, ToolSpec, UserMessage,
};
use async_trait::async_trait;
use serde_json::{Value, json};

use super::{Kind, LEAD, Mailbox, Pinned, SpawnArgs, Team};

const SPAWN: &str = "Delegate a self-contained task to a subagent (a separate agent that works in its own context) to offload focused, independent work — research, a scoped implementation, an analysis — so it does not consume this conversation's context. The subagent returns its result, not its intermediate steps.";
const FORK: &str = "Delegate a task to a subagent that inherits this conversation: a child agent seeded with all completed turns so far (it does not see the current in-flight turn). Use this when the subtask builds on this conversation's context — a follow-up analysis, a review, a continuation — without consuming this conversation's context for the work itself. You receive its result, not its intermediate steps.";
const BACKGROUND: &str = " This tool starts an independently managed subagent and immediately returns its name. If you are still online when it finishes, the runtime automatically delivers its completion notice. The notice includes the final answer unless the child sent you a message just before finishing. Use `send_message` to steer it while running or continue its conversation after it finishes.";

const SPAWN_PROMPT: &str = "The complete, self-contained task for the subagent. It does not share this conversation's context, so include everything it needs.";
const FORK_PROMPT: &str = "The task for the subagent. It already sees this conversation's completed turns, so build on them freely and state only what is new.";

const LIST: &str = "List your entire subagent tree: the root agent and all reachable continuable descendants, including yourself. Rows carry names, descriptions, and status. running means it is working; inactive means no turn is executing; it does not indicate task completion, success, or failure. While you remain active, you will be notified when a direct child finishes; there is no need to keep checking its status. Use send_message to continue the conversation.";
const WAIT: &str = "Wait for input at your next step, including agent messages, completion notifications, and user steering. Returns immediately if new input is pending. `timedOut: false` means new input is pending. Pending input is delivered to the model after the tool finishes.";
const INTERRUPT: &str = "Ask a subagent to stop its current work. This call returns without waiting for it to stop. You can continue its conversation later with send_message.";

const MIN_WAIT_MS: u64 = 10_000;
const MAX_WAIT_MS: u64 = 3_600_000;
const DEFAULT_WAIT_MS: u64 = 30_000;

const FINAL_ANSWER_NOTE: &str = "Your final answer is delivered automatically if your parent is still online. Include the result and relevant evidence in that answer; the parent does not receive your full transcript, tool output, or reasoning. If your last action is a message to your parent, the completion notice omits your final answer; include the result and relevant evidence in that message.";

pub(super) const CHILD_CONTEXT: &str = "You are a delegated subagent: your permission scope was fixed when you were started and cannot be widened from inside this session — operations that require approval are rejected automatically. When the task needs access beyond that scope, do not retry the denied operation; state the limitation in your reply so the delegating agent can handle it.";

const MESSAGING: &str = "To message other agents, use send_message({ agent: \"<agent-name>\", message: \"...\" }).\nUse list_agents({}) to find your collaborator agents and their names.";

/// What the lead is told. `pinned` is the fixed-model tool with its model's name.
pub(super) fn lead_guidance(pinned: Option<(&Pinned, &str)>) -> String {
    let mut text = format!(
        "You are the root agent. Your name is \"{LEAD}\".\n{MESSAGING}\n\n\
         Start independent delegations with `subagent` or `subagent_fork` together in one assistant message and continue useful work while they run. When only waiting for their results remains, end your turn instead of sleeping or polling; the next result starts a new turn. Collect the subagent results required to complete the task before giving the user a final answer.\n\n\
         Bash, formatters, code generators, and scripts can overwrite concurrent edits without conflict detection; coordinate their changes explicitly. The agent integrating the work must review the final diff and run relevant tests."
    );
    if let Some((pinned, label)) = pinned {
        let (tool, billing) = (pinned.tool.name, pinned.tool.billing);
        text.push_str(&format!(
            "\n\nSubagents on a fixed model:\n\
             - `{tool}`: {label}; {billing}.\n\
             The user chose this one for delegated work: use `{tool}` by default. `subagent` and `subagent_fork` run on your own model; use them only when asked, and `subagent_fork` only when the child must see this conversation.\n\
             Subagents do not get this session's MCP tools (`mcp__…`: image generation, browser, desktop). Call those yourself; `mcp__imagegen__generate_image` already has GPT draw the image, so image requests need no subagent."
        ));
    }
    text
}

pub(super) fn child_identity(name: &str) -> String {
    format!(
        "You are a subagent delegated by agent \"{LEAD}\".\nYour name is \"{name}\".\nThe root agent of your collaboration tree is \"{LEAD}\".\n{MESSAGING}"
    )
}

fn message(content: Vec<ContentBlock>) -> UserMessage {
    UserMessage {
        content,
        timestamp: ad_core::now_ms(),
    }
}

/// A child's first message: its task, and how its answer gets back.
pub(super) fn task_message(prompt: &str) -> UserMessage {
    message(vec![
        ContentBlock::text(prompt),
        ContentBlock::text(FINAL_ANSWER_NOTE),
    ])
}

/// A message from one agent to another: who sent it, then the words.
pub(super) fn agent_message(from: &str, text: &str) -> UserMessage {
    message(vec![
        ContentBlock::text(format!("Agent {from} sent a message: ")),
        ContentBlock::text(text),
    ])
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn string(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

fn text_of<'a>(arguments: &'a Value, name: &str) -> Result<Option<&'a str>, String> {
    match &arguments[name] {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text)),
        _ => Err(format!("{name} must be a string")),
    }
}

fn required<'a>(arguments: &'a Value, name: &str) -> Result<&'a str, String> {
    text_of(arguments, name)?
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| format!("{name} is required"))
}

fn output(result: Result<String, String>) -> ToolOutput {
    match result {
        Ok(text) => ToolOutput::text(text),
        Err(text) => ToolOutput::error(text),
    }
}

/// Which child a delegation tool starts.
enum Delegation {
    Fresh,
    Fork,
    Fixed(Pinned),
}

struct Spawn {
    team: Arc<Team>,
    delegation: Delegation,
}

#[async_trait]
impl Tool for Spawn {
    fn spec(&self) -> ToolSpec {
        let (name, description, prompt) = match &self.delegation {
            Delegation::Fresh => ("subagent", SPAWN, SPAWN_PROMPT),
            Delegation::Fork => ("subagent_fork", FORK, FORK_PROMPT),
            Delegation::Fixed(pinned) => (pinned.tool.name, SPAWN, SPAWN_PROMPT),
        };
        ToolSpec {
            name: name.into(),
            description: format!("{description}{BACKGROUND}"),
            parameters: object(
                json!({
                    "description": string("A short (3-5 word) description of the delegated task, for display. Use the language of the user's current request."),
                    "name": string(&format!("Optional short name for the subagent, unique among the subagents you create: lower-case letters, digits, and hyphens, starting with a letter, at most 32 characters; {LEAD} is reserved for the root agent. Omitted names default to agent-1, agent-2, and so on.")),
                    "prompt": string(prompt),
                    "cwd": string("Optional working directory of the subagent; a relative path is resolved against yours. Defaults to yours."),
                }),
                &["description", "prompt"],
            ),
        }
    }

    async fn execute(
        &self,
        call_id: &str,
        arguments: Value,
        _ctx: &ToolContext,
        _cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        let args = (|| {
            Ok::<_, String>(SpawnArgs {
                name: text_of(&arguments, "name")?
                    .filter(|name| !name.is_empty())
                    .map(str::to_string),
                description: required(&arguments, "description")?.trim().to_string(),
                prompt: required(&arguments, "prompt")?.to_string(),
                cwd: text_of(&arguments, "cwd")?.map(str::to_string),
            })
        })();
        let kind = match &self.delegation {
            Delegation::Fresh => Kind::Fresh,
            Delegation::Fork => Kind::Fork,
            Delegation::Fixed(pinned) => Kind::Fixed(pinned.clone()),
        };
        output(match args {
            Ok(args) => self
                .team
                .spawn(call_id, kind, args)
                .await
                .map(|name| format!("started subagent {name}")),
            Err(error) => Err(error),
        })
    }
}

struct SendMessage {
    team: Arc<Team>,
    from: String,
}

#[async_trait]
impl Tool for SendMessage {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "send_message".into(),
            description: "Send a message to an agent. A working agent receives it at its next step; an idle agent starts a new turn with it. Returns delivery confirmation.".into(),
            parameters: object(
                json!({
                    "agent": string("The agent's name, as list_agents shows it."),
                    "message": string("The message."),
                }),
                &["agent", "message"],
            ),
        }
    }

    async fn execute(
        &self,
        _call_id: &str,
        arguments: Value,
        _ctx: &ToolContext,
        _cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        let result = async {
            let agent = required(&arguments, "agent")?;
            let text = required(&arguments, "message")?;
            self.team.send(&self.from, agent, text).await?;
            Ok(format!("message delivered to agent {agent}"))
        };
        output(result.await)
    }
}

struct ListAgents {
    team: Arc<Team>,
}

#[async_trait]
impl Tool for ListAgents {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_agents".into(),
            description: LIST.into(),
            parameters: object(json!({}), &[]),
        }
    }

    async fn execute(
        &self,
        _call_id: &str,
        _arguments: Value,
        _ctx: &ToolContext,
        _cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        ToolOutput::text(self.team.rows())
    }
}

struct WaitAgent {
    inbox: Arc<Mailbox>,
}

#[async_trait]
impl Tool for WaitAgent {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "wait_agent".into(),
            description: WAIT.into(),
            parameters: object(
                json!({
                    "timeout_ms": {
                        "type": "integer",
                        "description": format!("How long to wait: {MIN_WAIT_MS} through {MAX_WAIT_MS} (default {DEFAULT_WAIT_MS})."),
                    },
                }),
                &[],
            ),
        }
    }

    async fn execute(
        &self,
        _call_id: &str,
        arguments: Value,
        _ctx: &ToolContext,
        cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        let timeout = match &arguments["timeout_ms"] {
            Value::Null => Some(DEFAULT_WAIT_MS),
            value => value
                .as_u64()
                .filter(|ms| (MIN_WAIT_MS..=MAX_WAIT_MS).contains(ms)),
        };
        let Some(timeout) = timeout else {
            return ToolOutput::error(format!(
                "timeout_ms must be an integer from {MIN_WAIT_MS} through {MAX_WAIT_MS}"
            ));
        };
        tokio::select! {
            _ = cancel.cancelled() => ToolOutput::error(ad_agent::ABORTED_TEXT),
            timed_out = self.inbox.wait(Duration::from_millis(timeout)) => {
                ToolOutput::text(json!({ "timedOut": timed_out }).to_string())
            }
        }
    }
}

struct Interrupt {
    team: Arc<Team>,
}

#[async_trait]
impl Tool for Interrupt {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "interrupt_agent".into(),
            description: INTERRUPT.into(),
            parameters: object(
                json!({ "agent": string("The subagent's name.") }),
                &["agent"],
            ),
        }
    }

    async fn execute(
        &self,
        _call_id: &str,
        arguments: Value,
        _ctx: &ToolContext,
        _cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        output(required(&arguments, "agent").and_then(|agent| {
            self.team.interrupt(agent)?;
            Ok(format!("interrupt requested for agent {agent}"))
        }))
    }
}

pub(super) fn lead(
    team: &Arc<Team>,
    pinned: Option<&Pinned>,
    inbox: Arc<Mailbox>,
) -> Vec<Arc<dyn Tool>> {
    let spawn = |delegation| -> Arc<dyn Tool> {
        Arc::new(Spawn {
            team: team.clone(),
            delegation,
        })
    };
    let mut tools = vec![spawn(Delegation::Fresh), spawn(Delegation::Fork)];
    if let Some(pinned) = pinned {
        tools.push(spawn(Delegation::Fixed(pinned.clone())));
    }
    tools.extend(control(team, LEAD, inbox));
    tools.push(Arc::new(Interrupt { team: team.clone() }));
    tools
}

/// The tools every agent of the tree has to talk to the others.
pub(super) fn control(team: &Arc<Team>, name: &str, inbox: Arc<Mailbox>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(SendMessage {
            team: team.clone(),
            from: name.to_string(),
        }),
        Arc::new(ListAgents { team: team.clone() }),
        Arc::new(WaitAgent { inbox }),
    ]
}
