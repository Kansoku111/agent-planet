//! One run of the app's own agent with no task of its own: the subagent of a Claude Code or
//! Codex task sent to an ordinary agent (the old app's headless dsh, subagent-dsh.js). It
//! works in the folder with the parent's permission mode, never asks, gets no MCP tools and no
//! way to delegate, and its conversation is not kept. Its requests still count in the usage
//! history, as the old app's did through dsh's session logs.

use std::path::PathBuf;
use std::sync::Arc;

use ad_agent::{Agent, Event, RunOutcome, RunStatus};
use ad_core::{
    AgentEvent, CancellationToken, ContentBlock, Message, PermissionMode, StopReason,
    StreamOptions, Tool, ToolContext, Usage, UserMessage,
};
use anyhow::{anyhow, bail};

use super::subagents::{self, ChildHooks, record::ChildUsage};
use super::{Tasks, errors, prompt, run};
use crate::ops::usage::Response;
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
        let local = run::local_llm_for(self.setup.as_ref(), &selection.model.provider);
        let (mode, cwd) = (request.mode, request.workspace);
        let shell = run::shell_of(self, mode);
        let basic_tools_on = local.as_ref().is_none_or(|local| local.basic_tools);
        let skill_catalog_on = local.as_ref().is_none_or(|local| local.skill_catalog);
        let web_search_on = local.as_ref().is_none_or(|local| local.web_search);
        let mut tools: Vec<Arc<dyn Tool>> = if basic_tools_on {
            run::builtin_tools(&shell)
        } else {
            Vec::new()
        };
        if skill_catalog_on {
            tools.push(Arc::new(self.skill_tool()));
        }
        let searching = web_search_on && crate::web_search::offer(self.setup.as_ref(), &mut tools);
        let instructions = self
            .load_instructions(&cwd, run::instruction_budget(local.as_ref()))
            .await
            .ok()
            .flatten();
        let catalog = if skill_catalog_on {
            match self.skills(&cwd).await {
                Ok(found) => skills::catalog_prompt(&found),
                Err(_) => None,
            }
        } else {
            None
        };
        let mut system = if local
            .as_ref()
            .is_some_and(|local| local.compact_prompt || !local.basic_tools)
        {
            prompt::compact_system_prompt(&cwd, mode, shell.name, !tools.is_empty(), false)
        } else {
            prompt::system_prompt(&cwd, mode, shell.name, &tools, false)
        };
        system = format!("{system}\n\n{}", request.note);
        if searching {
            system = format!("{system}\n\n{}", crate::web_search::GUIDANCE);
        }
        let personal = run::personal_instructions(
            self.setup.as_ref(),
            &selection.model.id,
            local.as_ref(),
            true,
        );
        let system = prompt::finish(system, instructions.as_deref(), catalog, personal);
        // Names the model's session, which is closed after the run.
        let session = uuid::Uuid::new_v4().to_string();
        let context = ToolContext {
            cwd,
            mode,
            runner: self.sandbox.clone(),
        };
        let options = StreamOptions {
            session_id: Some(session.clone()),
            temperature: local.as_ref().and_then(|local| local.temperature),
            ..StreamOptions::default()
        };
        let settings = run::agent_settings(&selection.model, local.as_ref());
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
        let history = self.usage.get().cloned();
        let mut count = |one: Counted<'_>| {
            let (provider, id) = one.served.unwrap_or((&model.provider, &model.id));
            let price = price
                .as_ref()
                .filter(|_| provider == model.provider && id == model.id);
            subagents::count(&mut total, one.usage, price);
            if let Some(history) = &history {
                let at = ad_core::now_ms();
                let metered = price.filter(|price| price.metered);
                history.record(&Response {
                    provider: provider.to_string(),
                    model: id.to_string(),
                    usage: one.usage.clone(),
                    at,
                    interrupted: one.interrupted,
                    cost: metered.and_then(|price| price.pricing.cost_usd(one.usage, Some(at))),
                });
            }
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

/// One request to a model, as it is counted.
struct Counted<'a> {
    usage: &'a Usage,
    /// None for the run's own model.
    served: Option<(&'a str, &'a str)>,
    /// Stopped before it ended.
    interrupted: bool,
}

/// Every request is counted: replies, summaries and the ones sent again.
fn counted(event: &Event, count: &mut impl FnMut(Counted<'_>)) {
    let (usage, served, interrupted) = match event {
        Event::Agent(AgentEvent::MessageEnd {
            message: Message::Assistant(reply),
        }) => (
            &reply.usage,
            Some((reply.provider.as_str(), reply.model.as_str())),
            reply.stop_reason == StopReason::Aborted,
        ),
        Event::Compacted(record) => (
            &record.usage,
            Some((record.provider.as_str(), record.model.as_str())),
            false,
        ),
        Event::Retrying { message, .. } => (
            &message.usage,
            Some((message.provider.as_str(), message.model.as_str())),
            false,
        ),
        Event::CompactionFailed { usage, .. } if *usage != Usage::default() => (usage, None, false),
        _ => return,
    };
    count(Counted {
        usage,
        served,
        interrupted,
    });
}
