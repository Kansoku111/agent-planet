//! One run of the app's own agent with no task of its own: the subagent of a Claude Code or
//! Codex task sent to an ordinary agent (the old app's headless dsh, subagent-dsh.js). It
//! works in the folder with the parent's permission mode, never asks, gets no MCP tools and no
//! way to delegate, and its conversation is not kept.

use std::path::PathBuf;
use std::sync::{Arc, PoisonError};

use ad_agent::{Agent, Event, RunOutcome, RunStatus};
use ad_core::{
    AgentEvent, CancellationToken, ContentBlock, Message, PermissionMode, StreamOptions, Tool,
    ToolContext, Usage, UserMessage,
};
use anyhow::{anyhow, bail};

use super::subagents::{self, ChildHooks, record::ChildUsage};
use super::{Tasks, errors, prompt, run};
use crate::skills;

const STOPPED: &str = "The subagent was stopped.";
const NO_TEXT: &str = "(the subagent returned no text)";

/// What to run.
pub struct OneShot {
    pub workspace: PathBuf,
    pub mode: PermissionMode,
    /// `["provider","id"]`.
    pub model_value: String,
    pub effort: Option<String>,
    /// Added to the system prompt.
    pub note: String,
    pub prompt: String,
}

impl Tasks {
    /// Runs the agent until it answers, and returns the words of its last reply. `spent` is
    /// given the total after each request.
    pub async fn run_once(
        self: &Arc<Self>,
        request: OneShot,
        cancel: CancellationToken,
        spent: impl Fn(&ChildUsage) + Send,
    ) -> anyhow::Result<String> {
        if cancel.is_cancelled() {
            bail!(STOPPED);
        }
        if !request.workspace.is_dir() {
            bail!("フォルダが見つかりません: {}", request.workspace.display());
        }
        let effort = request.effort.as_deref().unwrap_or_default();
        let selection = self.setup.select(&request.model_value, effort)?;
        let (mode, cwd) = (request.mode, request.workspace);
        let shell = run::shell_of(self, mode);
        let mut tools: Vec<Arc<dyn Tool>> = run::builtin_tools(&shell);
        tools.push(Arc::new(self.skill_tool()));
        let instructions = self.load_instructions(&cwd).await.ok();
        let catalog = match self.skills(&cwd).await {
            Ok(found) => skills::catalog_prompt(&found),
            Err(_) => None,
        };
        let mut system = prompt::system_prompt(&cwd, mode, shell.name, &tools, false);
        system = format!("{system}\n\n{}", request.note);
        if let Some(instructions) = &instructions {
            system = instructions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .system_prompt(&system);
        }
        if let Some(catalog) = catalog {
            system = format!("{system}\n\n{catalog}");
        }
        if let Some(text) = prompt::user_instructions(&self.setup.custom_instructions()) {
            system = format!("{system}\n\n{text}");
        }
        // Names the model's session, which is closed after the run.
        let session = uuid::Uuid::new_v4().to_string();
        let context = ToolContext {
            cwd,
            mode,
            runner: self.sandbox.clone(),
        };
        let options = StreamOptions {
            session_id: Some(session.clone()),
            ..StreamOptions::default()
        };
        let settings = run::agent_settings(&selection.model.provider);
        let model = selection.model.clone();
        let agent = Agent::builder(selection.provider, selection.model, context)
            .system_prompt(system)
            .tools(tools)
            .options(options)
            .hooks(Arc::new(ChildHooks::new(instructions)))
            .settings(settings)
            .build();
        let mut events = agent.subscribe();
        let handle = agent.prompt_messages(vec![UserMessage {
            content: vec![ContentBlock::text(request.prompt)],
            timestamp: ad_core::now_ms(),
        }]);
        let handle = handle.map_err(|error| anyhow!(error.to_string()))?;
        let mut total = ChildUsage::default();
        let price = selection.price;
        let mut count = |usage: &Usage, served: Option<(&str, &str)>| {
            let (provider, id) = served.unwrap_or((&model.provider, &model.id));
            let price = price
                .as_ref()
                .filter(|_| provider == model.provider && id == model.id);
            subagents::count(&mut total, usage, price);
            spent(&total);
        };
        let outcome = {
            let work = handle.wait();
            tokio::pin!(work);
            let mut aborting = false;
            let outcome: RunOutcome = loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled(), if !aborting => {
                        aborting = true;
                        agent.abort();
                    }
                    Some(event) = events.recv() => counted(&event, &mut count),
                    outcome = &mut work => break outcome,
                }
            };
            while let Ok(event) = events.try_recv() {
                counted(&event, &mut count);
            }
            outcome
        };
        self.setup.close_session(&session);
        if cancel.is_cancelled() {
            bail!(STOPPED);
        }
        match outcome.status {
            RunStatus::Completed | RunStatus::StoppedByHook => {}
            RunStatus::Aborted => bail!(STOPPED),
            RunStatus::Failed(message) => bail!("{}", errors::first_line(&message)),
            RunStatus::RepetitionStopped { tool_name, count } => {
                bail!("同じツール呼び出し（{tool_name}）が {count} 回続いたので止めました。")
            }
        }
        let answer = outcome
            .new_messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::Assistant(reply) => Some(subagents::text_of(&reply.content)),
                _ => None,
            })
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty());
        Ok(answer.unwrap_or_else(|| NO_TEXT.to_string()))
    }
}

/// Every request is counted: replies, summaries and the ones sent again. `count` is told
/// who served it, or None for the run's own model.
fn counted(event: &Event, count: &mut impl FnMut(&Usage, Option<(&str, &str)>)) {
    match event {
        Event::Agent(AgentEvent::MessageEnd {
            message: Message::Assistant(reply),
        }) => count(&reply.usage, Some((&reply.provider, &reply.model))),
        Event::Compacted(record) => {
            count(&record.usage, Some((&record.provider, &record.model)));
        }
        Event::Retrying { message, .. } => {
            count(&message.usage, Some((&message.provider, &message.model)));
        }
        Event::CompactionFailed { usage, .. } if *usage != Usage::default() => {
            count(usage, None);
        }
        _ => {}
    }
}
