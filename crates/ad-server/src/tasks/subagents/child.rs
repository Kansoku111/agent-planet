//! One child at work: its agent is built from its saved history, its events become the items
//! the panel shows, its requests are counted on the lead's turn, and when it ends the lead is
//! told how.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ad_agent::{
    Agent, ContextPurpose, Event, Hooks, ProjectInstructions, RunOutcome, RunStatus, ToolCallInfo,
    ToolDecision, touched_file,
};
use ad_core::{
    AgentEvent, AssistantMessage, CancellationToken, ContentBlock, Message, ModelRef, StopReason,
    StreamEvent, StreamOptions, Tool, ToolContext, ToolOutput, Usage, UserMessage,
};
use anyhow::{Context as _, bail};
use async_trait::async_trait;
use serde_json::{Map, Value};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::record::Status;
use super::{LEAD, Mailbox, Team, text_of, tools};
use crate::setup::{Price, Selection};
use crate::skills;
use crate::tasks::model::{Item, SteerItem, TurnStatus, mode_name, now_ms};
use crate::tasks::tool_history::History;
use crate::tasks::transcript::clip;
use crate::tasks::{approval, errors, prompt, run};

/// The panel gets at most one frame per child in this long.
const PUBLISH_AFTER: Duration = Duration::from_millis(150);
const SAVE_AFTER: Duration = Duration::from_secs(1);
/// What the panel keeps (the old app's limits): older items of a very long run drop off.
const MAX_ITEMS: usize = 400;
const MAX_OUTPUT_CHARS: usize = 4_000;

/// A new child's history and task.
pub(super) struct First {
    pub seed: Vec<Message>,
    pub task: UserMessage,
}

pub(super) enum Start {
    New(First),
    /// A child that finished continues with these messages.
    Again(Vec<UserMessage>),
}

/// How a run of a child ended.
struct End {
    status: Status,
    /// The reply was cut at the output limit.
    cut: bool,
    error: Option<String>,
    /// The words of the run's last reply.
    closing: Option<String>,
}

impl End {
    fn cancelled() -> Self {
        End {
            status: Status::Cancelled,
            cut: false,
            error: None,
            closing: None,
        }
    }

    fn failed(error: String) -> Self {
        End {
            status: Status::Error,
            cut: false,
            error: Some(error),
            closing: None,
        }
    }
}

pub(super) fn start(
    team: Arc<Team>,
    index: usize,
    start: Start,
    selection: Selection,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        // A panic must still end the run, or the turn would wait for it forever.
        let worker = tokio::spawn(drive(team.clone(), index, start, selection, cancel));
        if let Err(error) = worker.await {
            let end = End::failed(format!("実行中に内部エラーが起きました: {error}"));
            // Whatever waited for the child must not start it again.
            if let Some(run) = &team.state().children[index].run {
                run.cancel.cancel();
            }
            finish(&team, index, end).await;
        }
    });
}

async fn drive(
    team: Arc<Team>,
    index: usize,
    start: Start,
    selection: Selection,
    cancel: CancellationToken,
) {
    let (seed, task, mut input) = match start {
        Start::New(first) => (Some(first.seed), Some(first.task.clone()), vec![first.task]),
        Start::Again(messages) => (None, None, messages),
    };
    let mut pump = match build(&team, index, selection, seed, task).await {
        Ok(built) => built,
        Err(error) => {
            let mut end = End::failed(format!("{error:#}"));
            while finish(&team, index, end).await.is_some() {
                end = End::failed("サブエージェントを開始できませんでした".into());
            }
            return;
        }
    };
    loop {
        let end = if cancel.is_cancelled() {
            End::cancelled()
        } else {
            match pump.agent.prompt_messages(std::mem::take(&mut input)) {
                Ok(handle) => {
                    pump.connect();
                    let outcome = pump.follow(handle.wait(), &cancel).await;
                    pump.disconnect();
                    // Sent too late for this run: answered in the same one.
                    if outcome.status == RunStatus::Completed
                        && !outcome.undelivered_steering.is_empty()
                        && !cancel.is_cancelled()
                    {
                        input = outcome.undelivered_steering;
                        continue;
                    }
                    end_of(outcome, &cancel)
                }
                Err(error) => End::failed(error.to_string()),
            }
        };
        match finish(&team, index, end).await {
            Some(more) => input = more,
            None => return,
        }
    }
}

async fn build(
    team: &Arc<Team>,
    index: usize,
    selection: Selection,
    seed: Option<Vec<Message>>,
    task: Option<UserMessage>,
) -> anyhow::Result<Pump> {
    let (session, name, cwd, inbox) = {
        let state = team.state();
        let child = &state.children[index];
        (
            child.record.id.clone(),
            child.record.name.clone(),
            PathBuf::from(&child.record.cwd),
            child.inbox.clone(),
        )
    };
    if !cwd.is_dir() {
        bail!("フォルダが見つかりません: {}", cwd.display());
    }
    let tasks = team.tasks.clone();
    let (store, id) = (tasks.store.clone(), session.clone());
    let history = match seed {
        Some(seed) => {
            crate::tasks::blocking(move || {
                store.rewrite_session(&id, &seed)?;
                Ok(seed)
            })
            .await?
        }
        None => crate::tasks::blocking(move || store.load_session(&id))
            .await?
            .context("このサブエージェントの会話の記録がありません")?,
    };
    let local = run::local_llm_for(tasks.setup.as_ref(), &selection.model.provider);
    let mode = team.lead.mode;
    let shell = run::shell_of(&tasks, mode);
    let basic_tools_on = local.as_ref().is_none_or(|local| local.basic_tools);
    let skill_catalog_on = local.as_ref().is_none_or(|local| local.skill_catalog);
    let web_search_on = local.as_ref().is_none_or(|local| local.web_search);
    let mut tool_list: Vec<Arc<dyn Tool>> = if basic_tools_on {
        run::builtin_tools(&shell)
    } else {
        Vec::new()
    };
    let settings = run::agent_settings(&selection.model, local.as_ref());
    let history_store = basic_tools_on
        .then(|| History::open(&tasks.store, &session, false, settings.compaction.prune))
        .flatten();
    if let Some(history) = &history_store {
        tool_list.push(Arc::new(history.clone()));
    }
    if skill_catalog_on {
        tool_list.push(Arc::new(tasks.skill_tool()));
    }
    let searching = web_search_on && crate::web_search::offer(tasks.setup.as_ref(), &mut tool_list);
    tool_list.extend(tools::control(team, &name, inbox.clone()));
    let instructions = tasks
        .load_instructions(&cwd, run::instruction_budget(local.as_ref()))
        .await
        .ok()
        .flatten();
    let catalog = if skill_catalog_on {
        match tasks.skills(&cwd).await {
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
        prompt::compact_system_prompt(&cwd, mode, shell.name, !tool_list.is_empty(), false)
    } else {
        prompt::system_prompt(&cwd, mode, shell.name, &tool_list, false)
    };
    system = format!(
        "{system}\n\n{}\n\n{}",
        tools::CHILD_CONTEXT,
        tools::child_identity(&name)
    );
    if searching {
        system = format!("{system}\n\n{}", crate::web_search::GUIDANCE);
    }
    let personal = run::personal_instructions(
        tasks.setup.as_ref(),
        &selection.model.id,
        local.as_ref(),
        true,
    );
    let system = prompt::finish(system, instructions.as_deref(), catalog, personal);
    let hooks = Arc::new(ChildHooks {
        history: history_store,
        inbox,
        instructions: instructions.clone(),
    });
    let context = ToolContext {
        cwd,
        mode,
        runner: History::runner(&tasks.sandbox, hooks.history.as_ref()),
    };
    let options = StreamOptions {
        session_id: Some(session.clone()),
        temperature: local.as_ref().and_then(|local| local.temperature),
        ..StreamOptions::default()
    };
    let agent = Agent::builder(selection.provider, selection.model.clone(), context)
        .system_prompt(system)
        .tools(tool_list)
        .messages(history)
        .options(options)
        .hooks(hooks)
        .settings(settings)
        .build();
    let events = agent.subscribe();
    Ok(Pump {
        team: team.clone(),
        index,
        agent,
        events,
        session,
        model: selection.model,
        price: selection.price,
        instructions,
        task,
        report: None,
    })
}

fn end_of(outcome: RunOutcome, cancel: &CancellationToken) -> End {
    let last = outcome
        .new_messages
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::Assistant(reply) => Some(reply),
            _ => None,
        });
    let closing = last
        .map(|reply| text_of(&reply.content).trim().to_string())
        .filter(|text| !text.is_empty());
    let cut = last.is_some_and(|reply| reply.stop_reason == StopReason::Length);
    let (status, error) = match outcome.status {
        _ if cancel.is_cancelled() => (Status::Cancelled, None),
        RunStatus::Completed | RunStatus::StoppedByHook => (Status::Done, None),
        RunStatus::Aborted => (Status::Cancelled, None),
        RunStatus::Failed(message) => (Status::Error, Some(message)),
        RunStatus::RepetitionStopped { tool_name, count } => (
            Status::Error,
            Some(format!(
                "同じツール呼び出し（{tool_name}）が {count} 回続いたので止めました。"
            )),
        ),
    };
    End {
        status,
        cut,
        error,
        closing,
    }
}

/// The lead's notice about a run that ended (dsh's wording).
fn notice(name: &str, end: &End, reported: bool) -> UserMessage {
    let how = match end.status {
        Status::Done if end.cut => "ran out of room before it finished.",
        Status::Done => "finished and will do no further work unless you send it more.",
        Status::Error => "failed before it finished.",
        _ => "was stopped before it finished.",
    };
    let mut text = format!("Background subagent {name} {how}");
    if let Some(error) = &end.error {
        text.push_str(&format!("\nError: {}", errors::first_line(error)));
    }
    let rest = match &end.closing {
        _ if reported => {
            "It sent you a message just before finishing, so its closing message is omitted.".into()
        }
        Some(closing) => format!("Its closing message:\n{closing}"),
        None => "It left no closing message.".into(),
    };
    UserMessage {
        content: vec![ContentBlock::text(format!("{text}\n{rest}"))],
        timestamp: ad_core::now_ms(),
    }
}

/// Records the end of a run and tells the lead. Returns the messages that came meanwhile, with
/// which the child goes on.
async fn finish(team: &Arc<Team>, index: usize, end: End) -> Option<Vec<UserMessage>> {
    let told = {
        let mut state = team.state();
        let child = &mut state.children[index];
        let status = match end.status {
            Status::Done => TurnStatus::Done,
            Status::Error => TurnStatus::Error,
            _ => TurnStatus::Cancelled,
        };
        child.recorder.finish(&mut child.turn, status);
        if let Some(error) = &end.error {
            child.turn.items.push(Item::notice(
                "warning",
                format!("エラーで終了しました: {}", errors::first_line(error)),
            ));
        }
        let now = now_ms();
        child.record.status = end.status;
        child.record.ended_at = Some(now);
        child.record.updated_at = now;
        trim(&mut child.turn.items);
        notice(&child.record.name, &end, child.reported)
    };
    // Told before the child counts as idle, so that the lead cannot finish without it.
    team.to_lead(told);
    team.save().await;
    let more = {
        let mut state = team.state();
        let closed = state.closed;
        let child = &mut state.children[index];
        match &mut child.run {
            Some(run) if !run.queued.is_empty() && !closed && !run.cancel.is_cancelled() => {
                child.record.status = Status::Running;
                child.record.ended_at = None;
                child.reported = false;
                Some(std::mem::take(&mut run.queued))
            }
            _ => {
                child.run = None;
                None
            }
        }
    };
    team.publish(index);
    team.changed.notify_waiters();
    more
}

fn trim(items: &mut Vec<Item>) {
    if items.len() > MAX_ITEMS {
        items.drain(..items.len() - MAX_ITEMS);
    }
}

fn clip_output(items: &mut [Item], id: &str) {
    for item in items.iter_mut().rev() {
        if let Item::Tool(tool) = item
            && tool.id == id
        {
            tool.output = tool.output.take().map(|text| clip(text, MAX_OUTPUT_CHARS));
            return;
        }
    }
}

/// The words of a message from another agent, without the line that names the sender.
fn message_body(message: &UserMessage) -> String {
    match message.content.as_slice() {
        [
            ContentBlock::Text { text: header },
            ContentBlock::Text { text },
        ] if header.starts_with("Agent ") => text.clone(),
        content => text_of(content),
    }
}

async fn until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// A request to count: its usage and the model that served it.
type Spent = (Usage, String, String);

struct Pump {
    team: Arc<Team>,
    index: usize,
    agent: Agent,
    events: mpsc::UnboundedReceiver<Event>,
    session: String,
    model: ModelRef,
    price: Option<Price>,
    instructions: Option<Arc<Mutex<ProjectInstructions>>>,
    /// The first message of a new child, shown as its task rather than as an item.
    task: Option<UserMessage>,
    /// The call of the message to the lead that was its last action.
    report: Option<String>,
}

impl Pump {
    /// Hands messages to the running agent, with those that arrived while it was built.
    fn connect(&self) {
        let mut state = self.team.state();
        if let Some(run) = &mut state.children[self.index].run {
            for message in std::mem::take(&mut run.queued) {
                if let Err(refused) = self.agent.steer(message) {
                    run.queued.push(refused.0);
                }
            }
            run.agent = Some(self.agent.clone());
        }
    }

    /// The run is over: messages wait for the next one.
    fn disconnect(&self) {
        if let Some(run) = &mut self.team.state().children[self.index].run {
            run.agent = None;
        }
    }

    async fn follow<T>(&mut self, work: impl Future<Output = T>, cancel: &CancellationToken) -> T {
        tokio::pin!(work);
        let mut aborting = false;
        let (mut publish_at, mut save_at) = (None, None);
        let outcome = loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled(), if !aborting => {
                    aborting = true;
                    self.agent.abort();
                }
                _ = until(publish_at), if publish_at.is_some() => {
                    publish_at = None;
                    self.team.publish(self.index);
                }
                _ = until(save_at), if save_at.is_some() => {
                    save_at = None;
                    self.team.save().await;
                }
                Some(event) = self.events.recv() => {
                    self.apply(event).await;
                    publish_at.get_or_insert_with(|| Instant::now() + PUBLISH_AFTER);
                    save_at.get_or_insert_with(|| Instant::now() + SAVE_AFTER);
                }
                outcome = &mut work => break outcome,
            }
        };
        while let Ok(event) = self.events.try_recv() {
            self.apply(event).await;
        }
        outcome
    }

    async fn apply(&mut self, event: Event) {
        match event {
            Event::Agent(event) => {
                let (message, spent) = self.record(event);
                if let Some(spent) = spent {
                    self.spend(spent);
                }
                if let Some(message) = message {
                    let (store, id) = (self.team.tasks.store.clone(), self.session.clone());
                    let saved =
                        crate::tasks::blocking(move || store.append_session(&id, &message)).await;
                    warn(saved);
                }
            }
            Event::Compacted(record) => {
                self.spend((
                    record.usage.clone(),
                    record.provider.clone(),
                    record.model.clone(),
                ));
                self.add(Item::notice("info", "古い会話を要約しました。"));
                self.forget_instructions();
                let (store, id) = (self.team.tasks.store.clone(), self.session.clone());
                warn(run::save_compacted(store, id, record.replaced, record.summary).await);
            }
            Event::ToolResultsPruned {
                replaced,
                tokens_after,
                ..
            } => {
                if tokens_after.is_none() {
                    self.forget_instructions();
                }
                let (store, id) = (self.team.tasks.store.clone(), self.session.clone());
                warn(run::save_pruned(store, id, replaced).await);
            }
            Event::CompactionFailed { error, usage, .. } => {
                if usage != Usage::default() {
                    self.spend((usage, self.model.provider.clone(), self.model.id.clone()));
                }
                self.add(Item::notice(
                    "warning",
                    format!("会話の要約に失敗しました: {}", errors::first_line(&error)),
                ));
            }
            Event::Retrying { message, .. } => {
                self.spend((
                    message.usage.clone(),
                    message.provider.clone(),
                    message.model.clone(),
                ));
                let reason = errors::first_line(message.error.as_deref().unwrap_or(""));
                let mut state = self.team.state();
                let child = &mut state.children[self.index];
                child.recorder.retrying(
                    &mut child.turn,
                    format!("モデルの呼び出しに失敗しました（送り直しています）: {reason}"),
                );
            }
            _ => {}
        }
    }

    /// Applies an event to the child. Returns a message that joined its history, and a
    /// request to count.
    fn record(&mut self, event: AgentEvent) -> (Option<Message>, Option<Spent>) {
        let mut state = self.team.state();
        let child = &mut state.children[self.index];
        child.record.updated_at = now_ms();
        let (recorder, turn) = (&mut child.recorder, &mut child.turn);
        let mut result = (None, None);
        match event {
            AgentEvent::MessageStart {
                message: Message::Assistant(_),
            } => recorder.message_start(),
            AgentEvent::MessageUpdate { event } => match event {
                StreamEvent::TextDelta { index, delta } => {
                    recorder.delta(turn, index, &delta, false);
                }
                StreamEvent::ThinkingDelta { index, delta } => {
                    recorder.delta(turn, index, &delta, true);
                }
                _ => {}
            },
            AgentEvent::MessageEnd { message } => {
                match &message {
                    Message::Assistant(reply) => {
                        recorder.message_end(turn, reply, &self.model);
                        result.1 = Some((
                            reply.usage.clone(),
                            reply.provider.clone(),
                            reply.model.clone(),
                        ));
                    }
                    Message::User(user) if self.task.as_ref() == Some(user) => {}
                    Message::User(user) => {
                        let mut extra = Map::new();
                        extra.insert("from".into(), Value::from("agent"));
                        turn.items.push(Item::Steer(SteerItem {
                            id: format!("message-{}", uuid::Uuid::new_v4()),
                            text: message_body(user),
                            images: Vec::new(),
                            at: now_ms(),
                            message_id: None,
                            delivery: None,
                            extra,
                        }));
                    }
                    _ => {}
                }
                result.0 = Some(message);
            }
            AgentEvent::ToolExecutionStart {
                call_id,
                name,
                arguments,
            } => {
                let reports = name == "send_message" && arguments["agent"] == LEAD;
                self.report = reports.then(|| call_id.clone());
                child.reported = reports;
                recorder.tool_start(turn, &call_id, &name, &arguments);
            }
            AgentEvent::ToolExecutionUpdate { call_id, partial } => {
                let id = recorder
                    .open_call(turn, &call_id)
                    .map(|tool| tool.id.clone());
                recorder.tool_update(turn, &call_id, &partial);
                if let Some(id) = id {
                    clip_output(&mut turn.items, &id);
                }
            }
            AgentEvent::ToolExecutionEnd { call_id, result } => {
                if result.is_error && self.report.as_ref() == Some(&call_id) {
                    child.reported = false;
                }
                let id = recorder
                    .open_call(turn, &call_id)
                    .map(|tool| tool.id.clone());
                recorder.tool_end(turn, &call_id, &result);
                if let Some(id) = id {
                    clip_output(&mut turn.items, &id);
                }
            }
            _ => {}
        }
        trim(&mut child.turn.items);
        result
    }

    fn add(&self, item: Item) {
        let mut state = self.team.state();
        let items = &mut state.children[self.index].turn.items;
        items.push(item);
        trim(items);
    }

    /// Counts a request on the child, and on the lead's turn that waits for it.
    fn spend(&self, (usage, provider, model): Spent) {
        let price = self
            .price
            .as_ref()
            .filter(|_| provider == self.model.provider && model == self.model.id);
        super::count(
            &mut self.team.state().children[self.index].record.usage,
            &usage,
            price,
        );
        if let Some(lead) = self.team.parent.upgrade() {
            {
                let mut state = lead.lock();
                let (recorder, turn) = state.parts();
                recorder.delegated_usage(turn, &usage, &provider, &model, price);
            }
            lead.changed.notify_one();
        }
    }

    fn forget_instructions(&self) {
        if let Some(instructions) = &self.instructions {
            instructions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .forget_additions();
        }
    }
}

fn warn(saved: anyhow::Result<()>) {
    if let Err(error) = saved {
        tracing::warn!("cannot save a subagent's history: {error:#}");
    }
}

/// A child never asks: what its mode does not allow is refused.
pub(in crate::tasks) struct ChildHooks {
    history: Option<History>,
    inbox: Arc<Mailbox>,
    instructions: Option<Arc<Mutex<ProjectInstructions>>>,
}

impl ChildHooks {
    /// For a child that no agent sends messages to.
    pub(in crate::tasks) fn new(instructions: Option<Arc<Mutex<ProjectInstructions>>>) -> Self {
        ChildHooks {
            history: None,
            inbox: Arc::default(),
            instructions,
        }
    }
}

#[async_trait]
impl Hooks for ChildHooks {
    fn tool_history(&self) -> Option<&dyn ad_agent::ToolHistory> {
        self.history.as_ref().map(|history| history as _)
    }

    async fn transform_context(
        &self,
        messages: Vec<Message>,
        purpose: ContextPurpose,
        _cancel: &CancellationToken,
    ) -> anyhow::Result<Vec<Message>> {
        if purpose == ContextPurpose::Turn {
            self.inbox.mark_seen();
        }
        Ok(messages)
    }

    async fn before_tool_call(
        &self,
        call: &ToolCallInfo<'_>,
        _cancel: &CancellationToken,
    ) -> ToolDecision {
        if let Some(decision) = run::check_write(&self.instructions, call) {
            return decision;
        }
        let Some(subject) = approval::subject(call.name) else {
            return ToolDecision::Allow;
        };
        let reason = match approval::requested_mode(call.arguments, call.mode) {
            Ok(None) => return ToolDecision::Allow,
            Ok(Some(target)) => format!(
                "this subagent cannot ask for approval, so escalating this {subject} to \"{}\" is rejected; do not retry it, state the limitation in your reply",
                mode_name(target)
            ),
            Err(message) => message,
        };
        ToolDecision::Deny {
            reason: format!("Error: {reason}"),
        }
    }

    async fn after_tool_call(
        &self,
        call: &ToolCallInfo<'_>,
        mut output: ToolOutput,
        _cancel: &CancellationToken,
    ) -> ToolOutput {
        if let Some(instructions) = &self.instructions
            && !output.is_error
            && let Some(path) = touched_file(call.name, call.arguments)
        {
            let added = instructions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .additions_for(Path::new(path));
            if let Some(added) = added {
                output.content.push(ContentBlock::text(added));
            }
        }
        output
    }

    fn classify_error(&self, message: &AssistantMessage) -> ad_agent::ErrorKind {
        run::classify(message)
    }
}
