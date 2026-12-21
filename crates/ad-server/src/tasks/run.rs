//! One task turn: the agent is built from the saved history, its events become the turn's
//! items and the saved history, and the ending is recorded. The agent lives only as long as
//! the turn. PTC sessions and browser tabs can survive between turns.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ad_agent::{
    Agent, AgentError, AgentSettings, CompactionReason, ContextPurpose, EndDecision, EndInfo,
    Event, Hooks, InstructionSettings, ProjectInstructions, PrunePolicy, PrunedResult, RetryPolicy,
    RunOutcome, RunStatus, ToolCallInfo, ToolDecision, touched_file,
};
use ad_config::settings::LocalLlmSettings;
use ad_core::{
    AgentEvent, AssistantMessage, CancellationToken, ContentBlock, Message, ModelRef,
    PermissionMode, StreamEvent, StreamOptions, Tool, ToolContext, ToolOutput, Usage, UserMessage,
};
use ad_tools::{EditTool, GlobTool, GrepTool, LsTool, ReadTool, ShellKind, ShellTool, WriteTool};
use anyhow::{Context as _, bail};
use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::approval::{self, Answer, Ask, Escalatable, Grants};
use super::command::Command;
use super::goal::{self, GoalRun};
use super::model::{Item, Thread, TurnStatus};
use super::owner::{McpScope, RefreshPrompt};
use super::speed::{self, Speed, SpeedMeter};
use super::store::Store;
use super::subagents::{self, BridgeContext, Lead, Mailbox, Plan, Team, WorkerContext};
use super::tool_history::History;
use super::{AgentSlot, LiveTask, Tasks, errors, prompt, ptc};
use crate::skills;

/// Windows get at most one `turn` frame per this long.
const PUBLISH_AFTER: Duration = Duration::from_millis(60);
/// The live file is written at most once per this long.
const SAVE_AFTER: Duration = Duration::from_millis(400);

const CHATGPT: &str = "openai-codex";
pub(super) const LOCAL_LLM: &str = "local-llm";
/// A ChatGPT failure asking to wait longer than this is not retried (ad-provider-openai).
const LONGEST_RETRY_WAIT_MS: u64 = 60_000;
/// Tighter tool-result pruning for small local LLM context windows.
pub(super) const LOCAL_AGGRESSIVE_PRUNE: PrunePolicy = PrunePolicy {
    threshold_chars: 2_048,
    head_chars: 1_024,
    tail_chars: 512,
};

pub(super) struct Job {
    /// The task as it was when the message was accepted.
    pub thread: Thread,
    pub content: Vec<ContentBlock>,
    /// Whether the conversation had turns before this one.
    pub earlier_turns: bool,
    /// What the app does instead of sending the message to the model.
    pub command: Option<Command>,
    /// The app wrote the message (`Tasks::send_from_app`), not the user.
    pub from_app: bool,
    pub handoff: bool,
}

/// How a turn ended.
pub(super) struct Ending {
    pub status: TurnStatus,
    pub stop_reason: Option<&'static str>,
    /// The raw error text.
    pub error: Option<String>,
    /// Instructions sent during the turn that never reached the model.
    pub undelivered: usize,
}

impl Ending {
    fn done(stop_reason: &'static str) -> Self {
        Ending {
            status: TurnStatus::Done,
            stop_reason: Some(stop_reason),
            error: None,
            undelivered: 0,
        }
    }

    fn cancelled() -> Self {
        Ending {
            status: TurnStatus::Cancelled,
            stop_reason: Some("cancelled"),
            error: None,
            undelivered: 0,
        }
    }

    pub fn error(message: String) -> Self {
        Ending {
            status: TurnStatus::Error,
            stop_reason: None,
            error: Some(message),
            undelivered: 0,
        }
    }
}

pub(super) async fn run(tasks: Arc<Tasks>, live: Arc<LiveTask>, job: Job) {
    let ptc = ptc::is_ptc(&job.thread);
    // A panic must still close the turn, or the task would stay "running" forever.
    let worker = tokio::spawn(drive(tasks.clone(), live.clone(), job));
    let ending = match worker.await {
        Ok(Ok(ending)) => ending,
        Ok(Err(error)) => Ending::error(format!("{error:#}")),
        Err(error) => Ending::error(format!("実行中に内部エラーが起きました: {error}")),
    };
    // Stopping a task stops whatever its cells left behind (docs/ptc.md); the model hears of
    // the lost variables on its next turn.
    if ptc && ending.status == TurnStatus::Cancelled {
        tasks.ptc.close(&live.thread_id);
    }
    if let Some(host) = tasks.builtin_mcp.get()
        && (ending.status == TurnStatus::Cancelled
            || tasks.thread(&live.thread_id).is_some_and(|t| t.archived))
    {
        host.close_browser(&live.thread_id).await;
    }
    // A turn that broke off before ending its subagents must not leave them running.
    if let Some(team) = live.team.get().and_then(std::sync::Weak::upgrade) {
        team.close(true).await;
    }
    tasks.finish(&live, ending).await;
    // A follow-up the server kept while the turn ran starts now, with or without a window.
    tasks.schedule_drain(&live.thread_id);
}

/// The saved history of the model, kept in step with the agent's.
struct SessionLog {
    id: String,
    /// A write failed: rewrite the whole history when the turn ends.
    broken: bool,
}

struct Turnkeeper {
    tasks: Arc<Tasks>,
    live: Arc<LiveTask>,
    session: SessionLog,
    model: ModelRef,
    instructions: Option<Arc<Mutex<ProjectInstructions>>>,
    meter: SpeedMeter,
    /// The live rate the windows were last told.
    sent_speed: Option<Speed>,
    /// The turn's subagents.
    team: Option<Arc<Team>>,
    /// Messages saved after the agent's own (what subagents sent too late), which the
    /// agent's history does not have: a rewrite of a broken history keeps them.
    added: Vec<Message>,
}

/// The shell a mode's commands run in.
pub(super) struct Shell {
    pub kind: ShellKind,
    /// Windows PowerShell 5.1, which takes other syntax than PowerShell 7.
    legacy: bool,
    pub name: &'static str,
}

pub(super) fn shell_of(tasks: &Tasks, mode: PermissionMode) -> Shell {
    let shell = tasks.sandbox.shell(mode).ok();
    let kind = match shell.as_ref().map(|shell| shell.kind) {
        Some(ad_sandbox::ShellKind::PowerShell) => ShellKind::Pwsh,
        Some(_) => ShellKind::Bash,
        None => ShellKind::platform(),
    };
    let legacy = shell.as_ref().is_some_and(|shell| shell.windows_powershell);
    let name = match (kind, legacy) {
        (ShellKind::Pwsh, true) => "Windows PowerShell 5.1",
        (ShellKind::Pwsh, false) => "PowerShell 7",
        (ShellKind::Bash, _) => "bash",
    };
    Shell { kind, legacy, name }
}

pub(super) fn builtin_tools(shell: &Shell) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ReadTool),
        Arc::new(WriteTool),
        Arc::new(EditTool),
        Arc::new(LsTool),
        Arc::new(GlobTool),
        Arc::new(GrepTool),
        Arc::new(ShellTool::new(shell.kind).windows_powershell(shell.legacy)),
    ]
}

/// Local settings follow the selected endpoint, not the last one edited in the UI.
pub(super) fn local_llm_for(
    setup: &dyn crate::setup::Setup,
    model: &ModelRef,
) -> Option<LocalLlmSettings> {
    if model.provider == LOCAL_LLM {
        setup.local_llm(&model.id)
    } else {
        None
    }
}

/// Whether a turn of `thread` on `model` is offered the goal tools: not in a side chat, nor
/// where the owner's policy or the local LLM's settings leave them out. Without them the model
/// can never mark a goal done, so `/goal` is refused and no goal round runs.
pub(super) fn goals_offered(tasks: &Tasks, thread: &Thread, model: &ModelRef) -> bool {
    thread.side_chat_of.is_none()
        && tasks
            .owner()
            .and_then(|owner| owner.policy(thread))
            .is_none_or(|policy| policy.goals)
        && local_llm_for(tasks.setup.as_ref(), model).is_none_or(|local| local.goals)
}

/// Byte budget per scope for `AGENTS.md` / `CLAUDE.md` files; `0` skips loading them.
pub(super) fn instruction_budget(local: Option<&LocalLlmSettings>) -> usize {
    local.map_or_else(
        || InstructionSettings::default().max_bytes,
        |settings| settings.instruction_max_bytes,
    )
}

/// Standing instructions for a turn. On local LLMs, global personalization is opt-in and
/// local-only instructions can be supplied independently.
pub(super) fn personal_instructions(
    setup: &dyn crate::setup::Setup,
    model: &str,
    local: Option<&LocalLlmSettings>,
    allowed: bool,
) -> Option<String> {
    if !allowed {
        return None;
    }
    match local {
        Some(local) => {
            let global = local
                .apply_personalize
                .then(|| setup.custom_instructions(model));
            prompt::combine_instructions(global.as_deref(), Some(&local.custom_instructions))
        }
        None => prompt::user_instructions(&setup.custom_instructions(model)),
    }
}

/// The PTC system prompt with the local LLM's own PTC instructions after it. They sit in the system
/// prompt, which compaction never summarizes, and reach team children too: a team's policy leaves out
/// personalization, not these. A qwen4 told to batch the steps it already knows into one `js` call
/// finished the lab's tasks about 30% faster (docs/ptc.md, 2026-12-09).
pub(super) fn with_ptc_instructions(system: String, local: Option<&LocalLlmSettings>) -> String {
    match local.map(|local| local.ptc_instructions.trim()) {
        Some(text) if !text.is_empty() => format!("{system}\n\n{text}"),
        _ => system,
    }
}

/// How the agents of ordinary tasks run for the chosen model.
pub(super) fn agent_settings(model: &ModelRef, local: Option<&LocalLlmSettings>) -> AgentSettings {
    let mut settings = AgentSettings::default();
    if model.provider == ad_provider_openai::API_KEY_PROVIDER_ID
        && model.reasoning.as_deref() == Some(ad_provider_openai::PERSISTENT)
    {
        // SSE keep-alives and hosted clock events aren't visible to the agent. Only the
        // provider can distinguish long reasoning from an idle connection (600 s).
        settings.stream_idle_timeout = None;
    }
    if model.provider == CHATGPT {
        // The old app's retries for ChatGPT (ad-provider-openai/README.md).
        settings.retry = RetryPolicy {
            max_retries: 8,
            initial_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
            jitter: 0.2,
        };
    }
    if local.is_some_and(|local| local.aggressive_prune) {
        settings.compaction.prune = Some(LOCAL_AGGRESSIVE_PRUNE);
    }
    settings
}

pub(super) fn classify(message: &AssistantMessage) -> ad_agent::ErrorKind {
    let long_wait = ad_provider_openai::error_info(message)
        .and_then(|info| info.retry_after_ms)
        .is_some_and(|wait| wait > LONGEST_RETRY_WAIT_MS);
    if long_wait {
        return ad_agent::ErrorKind::Permanent;
    }
    ad_agent::classify_error(message)
}

async fn drive(tasks: Arc<Tasks>, live: Arc<LiveTask>, job: Job) -> anyhow::Result<Ending> {
    let thread = job.thread;
    let model_value = thread.model.clone().context("モデルを選択してください")?;
    let workspace = PathBuf::from(&thread.workspace);
    if !workspace.is_dir() {
        bail!("フォルダが見つかりません: {}", thread.workspace);
    }
    let selection = tasks.setup.select(&model_value, &thread.effort)?;
    // Read with the selection: a custom model removed in between already failed above.
    let custom = tasks.setup.custom_model(&model_value);
    // A level the model does not have was replaced: the task shows the one really sent.
    let used = selection.model.reasoning.as_deref().unwrap_or_default();
    if used != thread.effort {
        tasks.effort_used(&thread.id, &thread.effort, used);
    }
    live.lock()
        .recorder
        .set_price(&selection.model, selection.price.clone());
    let mode = thread.permission_mode;

    // A task without a session has never reached a model, so there is nothing to lose.
    let (session, history) = match &thread.session_id {
        Some(session) => {
            let (store, id) = (tasks.store.clone(), session.clone());
            let history = super::blocking(move || store.load_session(&id)).await?;
            if history.is_none() && job.earlier_turns {
                live.notice(
                    "warning",
                    "以前の会話の記録が見つからないため、モデルはこれより前のやり取りを知りません。",
                );
            }
            (session.clone(), history.unwrap_or_default())
        }
        None => (tasks.start_session(&thread.id).await?, Vec::new()),
    };

    let shell = shell_of(&tasks, mode);
    let grants = Arc::new(Grants::default());
    // The hidden task of a side chat only reads: it is offered no way to ask for more, no MCP
    // server, no goal and none of the extensions.
    let side = thread.side_chat_of.is_some();
    // How an agent team runs the turns of its tasks.
    let policy = tasks.owner().and_then(|owner| owner.policy(&thread));
    let local = local_llm_for(tasks.setup.as_ref(), &selection.model);
    let builtin_tools_on = policy.as_ref().is_none_or(|policy| policy.builtin_tools);
    let basic_tools_on = !job.handoff && local.as_ref().is_none_or(|local| local.basic_tools);
    let builtin_mcp_on =
        !job.handoff && builtin_tools_on && local.as_ref().is_none_or(|local| local.builtin_mcp);
    let external_mcp_on = !job.handoff && local.as_ref().is_none_or(|local| local.external_mcp);
    let skill_catalog_on = !job.handoff && local.as_ref().is_none_or(|local| local.skill_catalog);
    let goals_on = !job.handoff && goals_offered(&tasks, &thread, &selection.model);
    let subagents_on = !job.handoff && local.as_ref().is_none_or(|local| local.subagents);
    let web_search_on = !job.handoff
        && policy.as_ref().is_none_or(|policy| policy.web_search)
        && local.as_ref().is_none_or(|local| local.web_search);
    let mcp_scope = policy.as_ref().map_or(McpScope::All, |policy| policy.mcp);
    let escalation = !side && policy.as_ref().is_none_or(|policy| policy.escalation);
    // PTC replaces the built-in tools with `js`; everything else the turn offers stays. A lean
    // team child (`builtin_tools` off) loses only the built-in MCP servers and keeps `js`; only
    // a local model without the basic tools gets neither. Without Node the turn fails with the
    // reason: it never runs native instead (docs/ptc.md).
    let ptc_turn = match ptc::is_ptc(&thread) && basic_tools_on {
        true => Some(ptc::Turn {
            setup: tasks
                .ptc
                .setup()
                .map_err(|reason| anyhow::anyhow!("PTC を使えません: {reason}"))?,
            mode,
            shell: &shell,
            escalation,
        }),
        false => None,
    };
    let settings = agent_settings(&selection.model, local.as_ref());
    let history_store = basic_tools_on
        .then(|| {
            History::open(
                &tasks.store,
                &session,
                ptc_turn.is_some(),
                settings.compaction.prune,
            )
        })
        .flatten();
    let (asks, mut questions) = mpsc::unbounded_channel();
    let instructions = match tasks
        .instructions(&thread.id, &workspace, instruction_budget(local.as_ref()))
        .await
    {
        Ok(instructions) => instructions,
        Err(error) => {
            live.notice(
                "warning",
                &format!("指示ファイルを読めませんでした: {error:#}"),
            );
            None
        }
    };
    let mut tools: Vec<Arc<dyn Tool>> = match &ptc_turn {
        Some(turn) => vec![turn.tool(
            &tasks,
            &live,
            &asks,
            history_store.clone(),
            instructions.clone(),
        )],
        None if basic_tools_on => builtin_tools(&shell)
            .into_iter()
            .map(|tool| match escalation {
                true => Escalatable::wrap(tool, mode, &grants),
                false => tool,
            })
            .collect(),
        None => Vec::new(),
    };

    if ptc_turn.is_none()
        && let Some(history) = &history_store
    {
        tools.push(Arc::new(history.clone()));
    }

    // The MCP tool list is taken anew every turn.
    let configured = match side || mcp_scope != McpScope::All || !external_mcp_on {
        true => Ok(Vec::new()),
        false => tasks.setup.mcp_servers(),
    };
    let mut servers = configured.unwrap_or_else(|error| {
        live.notice("warning", &format!("MCP サーバーを使えません: {error:#}"));
        Vec::new()
    });
    let offered = match mcp_scope {
        McpScope::All => builtin_mcp_on,
        McpScope::Browser(wanted) => wanted && local.as_ref().is_none_or(|local| local.builtin_mcp),
    };
    let builtin = match tasks.builtin_mcp.get().filter(|_| !side && offered) {
        Some(host) => {
            let browser_only = matches!(mcp_scope, McpScope::Browser(_));
            host.add_to(&workspace, &mut servers, browser_only, &thread.id)
                .await
        }
        None => Default::default(),
    };
    for notice in &builtin.notices {
        live.notice("warning", notice);
    }
    let mcp = tasks.mcp.tools(&workspace, servers, &live.cancel).await;
    if live.cancel.is_cancelled() {
        return Ok(Ending::cancelled());
    }
    for failure in &mcp.failures {
        live.notice("warning", &format!("MCP サーバーを使えません: {failure}"));
    }

    let skills = if skill_catalog_on {
        match tasks.skills(&workspace).await {
            Ok(found) => skills::catalog_prompt(&found),
            Err(error) => {
                live.notice("warning", &format!("スキルを読めませんでした: {error:#}"));
                None
            }
        }
    } else {
        None
    };
    // A team's turn without the built-in tools gets no web search either.
    let searching = web_search_on && crate::web_search::offer(tasks.setup.as_ref(), &mut tools);
    if skill_catalog_on {
        tools.push(Arc::new(tasks.skill_tool()));
    }
    let opening = job.from_app.then(|| job.content.clone());
    let goals = GoalRun::new(tasks.clone(), &thread.id, goals_on, opening);
    if goals_on {
        tools.extend(goals.tools());
    }
    // A command runs no conversation that could delegate. A team's tasks have no
    // subagents: a leader hands work to children, which the team panel shows, and a
    // child does its own.
    // A custom model's orchestrator hands work to its worker instead: one way to delegate, so
    // that the calls of a request are counted in one place.
    let delegating = match job.command {
        Some(_) => Plan::Off,
        None if policy.is_some() || !subagents_on || custom.is_some() => Plan::Off,
        None => subagents::plan(&tasks.setup.subagents()),
    };
    let mut team = None;
    let mut extra_guidance: Vec<String> = Vec::new();
    // A side chat only reads and a command runs no conversation, so neither gets the worker.
    let worker_allowed = !job.handoff && policy.as_ref().is_none_or(|policy| policy.custom_worker);
    if let Some(custom) = custom.filter(|_| !side && job.command.is_none() && worker_allowed) {
        let context = WorkerContext {
            thread_id: thread.id.clone(),
            workspace: workspace.clone(),
            mode,
            custom,
        };
        match tasks.custom_worker(context) {
            Ok(worker) => {
                tools.extend(worker.tools);
                extra_guidance.extend(worker.guidance);
            }
            // Never on without the worker: the orchestrator would do the work itself.
            Err(error) => bail!("{error:#}"),
        }
    }
    match delegating {
        Plan::Off => {}
        Plan::Unusable(reason) => live.notice("warning", &reason),
        Plan::Bridge(route) => {
            let context = BridgeContext {
                thread_id: thread.id.clone(),
                workspace: workspace.clone(),
                mode,
                route,
            };
            match tasks.bridged(context) {
                Ok(bridged) => {
                    tools.extend(bridged.tools);
                    if let Some(text) = bridged.guidance {
                        extra_guidance.push(text);
                    }
                }
                Err(error) => live.notice("warning", &format!("{error:#}")),
            }
        }
        Plan::Native(pinned) => {
            let lead = Lead {
                thread_id: thread.id.clone(),
                workspace: workspace.clone(),
                mode,
                model_value: model_value.clone(),
                selection: selection.clone(),
                completed: history.clone(),
            };
            match Team::open(tasks.clone(), &live, lead).await {
                Ok(opened) => {
                    tools.extend(opened.lead_tools(pinned.as_ref(), live.input.clone()));
                    extra_guidance.push(opened.guidance(pinned.as_ref()));
                    team = Some(opened);
                }
                Err(error) => live.notice(
                    "warning",
                    &format!("サブエージェントを使えません: {error:#}"),
                ),
            }
        }
    }
    tools.extend(builtin.wrap(mcp.tools));
    // A team side chat may read the leader or one child on demand; no other kind gets this.
    if let Some(tool) = tasks.side_chat_tool(&thread) {
        tools.push(tool);
    }
    if let Some(policy) = &policy {
        // Before the user's own servers of the same name could take their place.
        tools.retain(|tool| {
            let name = tool.spec().name;
            !policy.tools.iter().any(|own| own.spec().name == name)
        });
        tools.extend(policy.tools.iter().cloned());
    }
    if let Some(extensions) = tasks.extensions.get().filter(|_| !side && builtin_mcp_on) {
        for tool in extensions.tools() {
            let name = tool.spec().name;
            // A server of the user's with the same name wins: two tools cannot share one.
            if !tools.iter().any(|other| other.spec().name == name) {
                tools.push(tool);
            }
        }
    }
    let mut system = match &ptc_turn {
        _ if job.handoff => {
            // Keep the boundary at the agent, even if a new tool source is added above.
            tools.clear();
            prompt::compact_system_prompt(&workspace, mode, shell.name, false, false)
        }
        Some(turn) => with_ptc_instructions(turn.instructions(&workspace), local.as_ref()),
        None if local
            .as_ref()
            .is_some_and(|local| local.compact_prompt || !local.basic_tools) =>
        {
            prompt::compact_system_prompt(
                &workspace,
                mode,
                shell.name,
                !tools.is_empty(),
                !side && escalation,
            )
        }
        None => prompt::system_prompt(&workspace, mode, shell.name, &tools, !side),
    };
    if searching {
        system = format!("{system}\n\n{}", crate::web_search::GUIDANCE);
    }
    if goals_on {
        system = format!("{system}\n\n{}", goal::guidance());
    }
    for text in extra_guidance {
        system = format!("{system}\n\n{text}");
    }
    if let Some(text) = &mcp.instructions {
        system = format!("{system}\n\n{text}");
    }
    // Remember the exact section we inserted; matching text could also appear in
    // project or user instructions, which must stay untouched.
    let owner_section = policy.as_ref().and_then(|p| p.prompt.as_ref()).map(|text| {
        system.push_str("\n\n");
        let start = system.len();
        system.push_str(text);
        start..system.len()
    });
    let personal = personal_instructions(
        tasks.setup.as_ref(),
        &selection.model.id,
        local.as_ref(),
        policy.as_ref().is_none_or(|policy| policy.personalize),
    );
    let system = prompt::finish(system, instructions.as_deref(), skills, personal);

    let has_image = job
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::Image { .. }));
    if has_image && !selection.model.supports_images {
        live.notice(
            "warning",
            "この接続のモデルは画像に対応していない設定のため、画像はモデルに届きません（省略したことは伝わります）。",
        );
    }

    let hooks = Arc::new(TaskHooks {
        owner_prompt: owner_section.zip(policy.and_then(|p| p.refresh_prompt)),
        history: history_store,
        grants,
        asks,
        instructions: instructions.clone(),
        goals,
        inbox: live.input.clone(),
        team: team.clone(),
    });
    let mut content = job.content;
    if history.is_empty()
        && let Some(note) = ad_core::handoff::Handoff::load(&thread.extra)
    {
        content.insert(0, ContentBlock::text(note.context()));
    }
    // The engine's variables are gone after a restart of the app, a stopped turn or another
    // mode: the model hears it before it counts on them (docs/ptc.md).
    if ptc_turn.is_some()
        && let Some(note) =
            tasks
                .ptc
                .turn_note(&thread.id, mode, &workspace, ptc::used_js(&history))
    {
        content.insert(0, ContentBlock::text(note));
    }
    let model = selection.model.clone();
    let context = ToolContext {
        cwd: workspace,
        mode,
        runner: History::runner(&tasks.sandbox, hooks.history.as_ref()),
    };
    let mut options = StreamOptions {
        session_id: Some(session.clone()),
        temperature: local.as_ref().and_then(|local| local.temperature),
        ..StreamOptions::default()
    };
    if local.as_ref().is_some_and(|local| {
        local
            .models
            .iter()
            .any(|m| m.id == ad_config::local_llm::split_model(&model.id).1 && m.timings_per_token)
    }) {
        options.extra = serde_json::json!({ "timings_per_token": true });
    }
    let agent = Agent::builder(selection.provider, selection.model, context)
        .system_prompt(system)
        .tools(tools)
        .messages(history)
        .options(options)
        .hooks(hooks)
        .settings(settings)
        .build();
    let mut events = agent.subscribe();
    let mut keeper = Turnkeeper {
        tasks,
        live: live.clone(),
        session: SessionLog {
            id: session,
            broken: false,
        },
        model,
        instructions,
        meter: SpeedMeter::default(),
        sent_speed: None,
        team,
        added: Vec::new(),
    };

    if let Some(Command::Compact { instructions }) = job.command {
        let ending = keeper
            .compact(&agent, instructions, &mut events, &mut questions)
            .await?;
        keeper.finish_session(&agent).await;
        return Ok(ending);
    }

    let mut next = vec![UserMessage {
        content,
        timestamp: ad_core::now_ms(),
    }];
    let ending = loop {
        if live.cancel.is_cancelled() {
            break Ending::cancelled();
        }
        let handle = agent.prompt_messages(next)?;
        live.connect(&agent).await;
        let outcome = keeper
            .pump(&agent, handle.wait(), &mut events, &mut questions)
            .await;
        // Sent too late for this round of the model: answer them in the same turn.
        if outcome.status == RunStatus::Completed
            && !outcome.undelivered_steering.is_empty()
            && !live.cancel.is_cancelled()
        {
            next = outcome.undelivered_steering;
            live.disconnect();
            continue;
        }
        // Only the user's own instructions: the subagents' notices go to the history below.
        let undelivered = outcome
            .undelivered_steering
            .iter()
            .filter(|message| {
                !keeper
                    .team
                    .as_ref()
                    .is_some_and(|team| team.is_own(message))
            })
            .count();
        let mut ending = ending_of(outcome, &live.cancel, &agent);
        ending.undelivered = undelivered;
        break ending;
    };
    if let Some(team) = keeper.team.clone() {
        // A turn that did not end normally takes its subagents with it.
        let stop = ending.status != TurnStatus::Done;
        let missed = keeper
            .pump(&agent, team.close(stop), &mut events, &mut questions)
            .await;
        // So that the next turn's model learns what became of them.
        for message in missed {
            let message = Message::User(message);
            keeper.added.push(message.clone());
            keeper.append(message).await;
        }
    }
    keeper.settle_speed();
    keeper.finish_session(&agent).await;
    Ok(ending)
}

fn ending_of(outcome: RunOutcome, cancel: &CancellationToken, agent: &Agent) -> Ending {
    if cancel.is_cancelled() {
        return Ending::cancelled();
    }
    match outcome.status {
        RunStatus::Completed | RunStatus::StoppedByHook => {
            let cut = agent
                .messages()
                .iter()
                .rev()
                .find_map(|message| match message {
                    Message::Assistant(reply) => Some(reply.stop_reason),
                    _ => None,
                })
                == Some(ad_core::StopReason::Length);
            Ending::done(if cut { "max_tokens" } else { "end_turn" })
        }
        RunStatus::Aborted => Ending::cancelled(),
        RunStatus::Failed(message) => Ending::error(message),
        RunStatus::RepetitionStopped { tool_name, count } => Ending::error(format!(
            "同じツール呼び出し（{tool_name}）が {count} 回続いたので止めました。"
        )),
    }
}

async fn until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

impl Turnkeeper {
    /// Applies what the agent does to the turn until `work` is done.
    async fn pump<T>(
        &mut self,
        agent: &Agent,
        work: impl Future<Output = T>,
        events: &mut mpsc::UnboundedReceiver<Event>,
        questions: &mut mpsc::UnboundedReceiver<Ask>,
    ) -> T {
        let live = self.live.clone();
        tokio::pin!(work);
        let mut aborting = false;
        let (mut publish_at, mut save_at, mut speed_at) = (None, None, None);
        let outcome = loop {
            let dirty = tokio::select! {
                biased;
                _ = live.cancel.cancelled(), if !aborting => {
                    aborting = true;
                    agent.abort();
                    false
                }
                _ = until(publish_at), if publish_at.is_some() => {
                    publish_at = None;
                    self.tasks.publish_turn(&live);
                    false
                }
                _ = until(speed_at), if speed_at.is_some() => {
                    speed_at = None;
                    self.meter.tick(std::time::Instant::now());
                    false
                }
                _ = until(save_at), if save_at.is_some() => {
                    save_at = None;
                    if let Err(error) = self.tasks.save_live(&live).await {
                        tracing::warn!("cannot save the running turn: {error:#}");
                    }
                    false
                }
                Some(event) = events.recv() => {
                    self.apply(event).await;
                    true
                }
                Some(ask) = questions.recv() => {
                    // The call's start was sent before the question: apply it first.
                    while let Ok(event) = events.try_recv() {
                        self.apply(event).await;
                    }
                    self.tasks.open_approval(&live, ask);
                    true
                }
                _ = live.changed.notified() => true,
                outcome = &mut work => break outcome,
            };
            self.publish_speed();
            if self.meter.streaming() {
                speed_at.get_or_insert_with(|| Instant::now() + speed::INTERVAL);
            }
            if dirty {
                publish_at.get_or_insert_with(|| Instant::now() + PUBLISH_AFTER);
                save_at.get_or_insert_with(|| Instant::now() + SAVE_AFTER);
            }
        };
        while let Ok(event) = events.try_recv() {
            self.apply(event).await;
        }
        outcome
    }

    /// `/compact`: summarizes the older conversation now, without asking the model anything
    /// else. The command itself does not join the history.
    async fn compact(
        &mut self,
        agent: &Agent,
        instructions: Option<String>,
        events: &mut mpsc::UnboundedReceiver<Event>,
        questions: &mut mpsc::UnboundedReceiver<Ask>,
    ) -> anyhow::Result<Ending> {
        if self.live.cancel.is_cancelled() {
            return Ok(Ending::cancelled());
        }
        let handle = agent.start_compaction(instructions)?;
        let result = self.pump(agent, handle.wait(), events, questions).await;
        Ok(match result {
            Ok(Some(_)) => Ending::done("end_turn"),
            Ok(None) => {
                self.live
                    .notice("info", "要約できる古い会話はまだありません。");
                Ending::done("end_turn")
            }
            Err(AgentError::Aborted) => Ending::cancelled(),
            // The failure is already shown (`CompactionFailed`).
            Err(AgentError::Compaction(_)) => Ending::done("end_turn"),
            Err(error) => return Err(error.into()),
        })
    }

    /// Tells the windows when the live rate changed. The turn carries it too, so that a
    /// turn frame does not take it off the screen.
    fn publish_speed(&mut self) {
        let speed = self.meter.shown();
        if speed == self.sent_speed.as_ref() {
            return;
        }
        self.sent_speed = speed.cloned();
        let value = speed.and_then(|speed| serde_json::to_value(speed).ok());
        self.live.lock().turn().output_speed = value;
        self.tasks
            .publish_speed(&self.live, self.sent_speed.as_ref());
    }

    /// The turn is over: it keeps the last response's rate, if there is one.
    fn settle_speed(&mut self) {
        let value = self
            .meter
            .finish()
            .and_then(|speed| serde_json::to_value(speed).ok());
        self.live.lock().turn().output_speed = value;
    }

    fn forget_instructions(&self) {
        if let Some(instructions) = &self.instructions {
            // Instructions added to results that were summarized or cut are given again.
            instructions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .forget_additions();
        }
    }

    async fn apply(&mut self, event: Event) {
        match event {
            Event::Agent(event) => self.apply_agent(event).await,
            Event::CompactionStarted { .. } => {
                self.live
                    .notice("info", "会話が長くなったため、古い部分を要約しています…");
            }
            Event::Compacted(record) => {
                {
                    let mut state = self.live.lock();
                    let (recorder, turn) = state.parts();
                    recorder.extra_usage(turn, &record.usage, &record.provider, &record.model);
                    recorder.context = Some(super::model::ContextUsage {
                        used: record.tokens_after,
                        size: self.model.context_window,
                    })
                    .filter(|context| context.size > 0);
                    let mut notice = Item::notice(
                        "info",
                        format!(
                            "古い会話を要約しました（約 {} → {} トークン）。",
                            record.tokens_before, record.tokens_after
                        ),
                    );
                    // Counted by 「セッションのデータ」 (ad-builtin-mcp history/scenes.rs).
                    if let Item::Notice(notice) = &mut notice {
                        notice.extra.insert("compaction".into(), true.into());
                    }
                    turn.items.push(notice);
                }
                self.show_context();
                self.forget_instructions();
                let (store, id) = (self.tasks.store.clone(), self.session.id.clone());
                let result = save_compacted(store, id, record.replaced, record.summary).await;
                self.check_saved(result);
            }
            Event::ToolResultsPruned {
                reason,
                replaced,
                tokens_saved,
                tokens_after,
            } => {
                if let Some(used) = tokens_after {
                    self.live.lock().recorder.context = Some(super::model::ContextUsage {
                        used,
                        size: self.model.context_window,
                    })
                    .filter(|c| c.size > 0);
                    self.show_context();
                } else {
                    // Only the legacy pruner could also have shortened appended instructions.
                    self.forget_instructions();
                }
                // Before a summary this goes on silently, as in the old app; on `/compact`
                // the user asked, and hears of it.
                if reason == CompactionReason::Manual {
                    self.live.notice(
                        "info",
                        &format!(
                            "長いツール結果 {} 件の中ほどを省きました（約 {tokens_saved} トークン減）。",
                            replaced.len()
                        ),
                    );
                }
                let (store, id) = (self.tasks.store.clone(), self.session.id.clone());
                let result = save_pruned(store, id, replaced).await;
                self.check_saved(result);
            }
            Event::CompactionFailed { error, usage, .. } => {
                let mut state = self.live.lock();
                let (recorder, turn) = state.parts();
                if usage != Usage::default() {
                    recorder.extra_usage(turn, &usage, &self.model.provider, &self.model.id);
                }
                turn.items.push(Item::notice(
                    "warning",
                    format!("会話の要約に失敗しました: {}", errors::first_line(&error)),
                ));
            }
            Event::Retrying {
                attempt,
                max_attempts,
                message,
                ..
            } => {
                let reason = errors::first_line(message.error.as_deref().unwrap_or(""));
                let mut state = self.live.lock();
                let (recorder, turn) = state.parts();
                recorder.extra_usage(turn, &message.usage, &message.provider, &message.model);
                // What was received is thrown away with the response.
                self.meter.pause(true);
                recorder.retrying(
                    turn,
                    format!("応答を受け取れなかったので送り直しています（{attempt}/{max_attempts}）: {reason}"),
                );
            }
            Event::RepetitionDetected {
                tool_name,
                count,
                stopped: true,
            } => {
                self.live.notice(
                    "warning",
                    &format!("同じツール呼び出し（{tool_name}）が {count} 回続いたので止めます。"),
                );
            }
            _ => {}
        }
    }

    async fn apply_agent(&mut self, event: AgentEvent) {
        let delegating = match &event {
            AgentEvent::ToolExecutionStart { call_id, name, .. }
                if name.starts_with("subagent") =>
            {
                Some(call_id.clone())
            }
            _ => None,
        };
        let replied = matches!(
            &event,
            AgentEvent::MessageEnd {
                message: Message::Assistant(_)
            }
        );
        // The lock is not held while the history is written.
        let message = self.record(event);
        if replied {
            self.show_context();
        }
        if let Some(team) = &self.team {
            if let Some(call_id) = delegating {
                // The child is linked to the item of the call that started it.
                let item = {
                    let mut state = self.live.lock();
                    let (recorder, turn) = state.parts();
                    recorder
                        .open_call(turn, &call_id)
                        .map(|tool| tool.id.clone())
                };
                if let Some(item) = item {
                    team.call_started(&call_id, item);
                }
            }
            if let Some(Message::User(user)) = &message {
                team.arrived(user);
            }
        }
        if let Some(message) = message {
            self.append(message).await;
        }
    }

    /// Tells the windows the context each response or summary leaves, so the ring grows
    /// while a long turn works instead of only at its end. Only memory: the end saves it.
    fn show_context(&self) {
        let Some(context) = self.live.lock().recorder.context else {
            return;
        };
        let id = &self.live.thread_id;
        let changed = self.tasks.edit(id, |thread| {
            let changed = thread.usage != Some(context);
            thread.usage = Some(context);
            changed
        });
        if changed == Some(true) {
            self.tasks.publish_thread(id);
        }
    }

    async fn append(&mut self, message: Message) {
        let (store, id) = (self.tasks.store.clone(), self.session.id.clone());
        let result = super::blocking(move || store.append_session(&id, &message)).await;
        self.check_saved(result);
    }

    /// Applies an event to the turn. Returns a message that joined the history.
    fn record(&mut self, event: AgentEvent) -> Option<Message> {
        let mut state = self.live.lock();
        if let AgentEvent::ToolExecutionEnd { call_id, .. } = &event {
            state
                .approvals
                .retain(|_, pending| pending.call_id != *call_id);
        }
        let (recorder, turn) = state.parts();
        match event {
            AgentEvent::MessageStart {
                message: Message::Assistant(_),
            } => {
                self.meter.start();
                recorder.message_start();
            }
            AgentEvent::MessageUpdate { event } => match event {
                StreamEvent::TextDelta { index, delta } => {
                    self.meter.push(std::time::Instant::now(), index, &delta);
                    recorder.delta(turn, index, &delta, false);
                }
                StreamEvent::ThinkingDelta { index, delta } => {
                    self.meter.push(std::time::Instant::now(), index, &delta);
                    recorder.delta(turn, index, &delta, true);
                }
                StreamEvent::DecodeSpeed { tokens_per_second } => {
                    self.meter.measured(tokens_per_second)
                }
                // Tool arguments are not text to be read.
                StreamEvent::ToolCallStart { .. } | StreamEvent::ToolCallDelta { .. } => {
                    self.meter.pause(true);
                }
                _ => {}
            },
            AgentEvent::MessageEnd { message } => {
                if let Message::Assistant(reply) = &message {
                    self.meter
                        .usage(std::time::Instant::now(), reply.usage.output);
                    self.meter.pause(false);
                    recorder.message_end(turn, reply, &self.model);
                }
                return Some(message);
            }
            AgentEvent::ToolExecutionStart {
                call_id,
                name,
                arguments,
            } => recorder.tool_start(turn, &call_id, &name, &arguments),
            AgentEvent::ToolExecutionUpdate { call_id, partial } => {
                recorder.tool_update(turn, &call_id, &partial);
            }
            AgentEvent::ToolExecutionEnd { call_id, result } => {
                recorder.tool_end(turn, &call_id, &result);
            }
            AgentEvent::TurnEnd {
                timing: Some(timing),
                ..
            } => recorder.turn_timing(turn, &timing),
            _ => {}
        }
        None
    }

    fn check_saved(&mut self, result: anyhow::Result<()>) {
        let Err(error) = result else { return };
        tracing::warn!("cannot save the conversation history: {error:#}");
        if !self.session.broken {
            self.session.broken = true;
            self.live.notice(
                "warning",
                &format!("会話の記録を保存できませんでした: {error:#}"),
            );
        }
    }

    async fn finish_session(&mut self, agent: &Agent) {
        if !self.session.broken {
            return;
        }
        let (store, id) = (self.tasks.store.clone(), self.session.id.clone());
        let mut messages = agent.messages();
        messages.extend(self.added.iter().cloned());
        match super::blocking(move || store.rewrite_session(&id, &messages)).await {
            Ok(()) => self.session.broken = false,
            Err(error) => tracing::warn!("cannot save the conversation history: {error:#}"),
        }
    }
}

/// Puts the summary in place of the messages it replaced in a saved history.
pub(super) async fn save_compacted(
    store: Store,
    session: String,
    replaced: usize,
    summary: Message,
) -> anyhow::Result<()> {
    super::blocking(move || {
        let mut saved = store.load_session(&session)?.unwrap_or_default();
        let replaced = replaced.min(saved.len());
        saved.splice(..replaced, [summary]);
        store.rewrite_session(&session, &saved)
    })
    .await
}

pub(super) async fn save_pruned(
    store: Store,
    session: String,
    replaced: Vec<PrunedResult>,
) -> anyhow::Result<()> {
    super::blocking(move || {
        let mut saved = store.load_session(&session)?.unwrap_or_default();
        apply_pruned(&mut saved, replaced)?;
        store.rewrite_session(&session, &saved)
    })
    .await
}

/// Replaces the pruned results in the saved history. A history that does not match is left for
/// the full rewrite at the end of the turn.
fn apply_pruned(saved: &mut [Message], replaced: Vec<PrunedResult>) -> anyhow::Result<()> {
    for PrunedResult { index, message } in replaced {
        let matches = match (saved.get(index), &message) {
            (Some(Message::ToolResult(old)), Message::ToolResult(new)) => {
                old.tool_call_id == new.tool_call_id
                    && old.timestamp == new.timestamp
                    && old.archive.as_ref().map(|a| &a.id) == new.archive.as_ref().map(|a| &a.id)
            }
            _ => false,
        };
        if !matches {
            bail!("the saved history does not match the pruned one");
        }
        saved[index] = message;
    }
    Ok(())
}

/// Without a prior read the first mutation must wait until the model has
/// seen the applicable rules. The same hooks serve local and remote models.
pub(super) fn check_write(
    instructions: &Option<Arc<Mutex<ProjectInstructions>>>,
    call: &ToolCallInfo<'_>,
) -> Option<ToolDecision> {
    if !matches!(call.name, "write" | "edit") {
        return None;
    }
    let path = touched_file(call.name, call.arguments)?;
    let added = instructions
        .as_ref()?
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .additions_for(Path::new(path))?;
    Some(ToolDecision::Deny {
        reason: format!("File unchanged. Review these instructions before retrying.\n{added}"),
    })
}

struct TaskHooks {
    owner_prompt: Option<(std::ops::Range<usize>, RefreshPrompt)>,
    history: Option<History>,
    grants: Arc<Grants>,
    asks: mpsc::UnboundedSender<Ask>,
    instructions: Option<Arc<Mutex<ProjectInstructions>>>,
    goals: Arc<GoalRun>,
    inbox: Arc<Mailbox>,
    team: Option<Arc<Team>>,
}

#[async_trait]
impl Hooks for TaskHooks {
    fn tool_history(&self) -> Option<&dyn ad_agent::ToolHistory> {
        self.history.as_ref().map(|history| history as _)
    }

    fn refresh_system_prompt(&self, prompt: &mut String) {
        if let Some((section, refresh)) = &self.owner_prompt
            && let Some(text) = refresh()
        {
            prompt.replace_range(section.clone(), &text);
        }
    }

    /// Changes nothing: it shows the goal tools who asked for the coming response.
    async fn transform_context(
        &self,
        messages: Vec<Message>,
        purpose: ContextPurpose,
        _cancel: &CancellationToken,
    ) -> anyhow::Result<Vec<Message>> {
        if purpose == ContextPurpose::Turn {
            self.inbox.mark_seen();
            let team = self.team.as_ref();
            self.goals.observe(&messages, |message| {
                team.is_some_and(|team| team.told(message))
            });
        }
        Ok(messages)
    }

    async fn on_agent_end(&self, end: &EndInfo, cancel: &CancellationToken) -> EndDecision {
        // The turn lasts while subagents work; their messages interrupt this wait.
        if let Some(team) = &self.team {
            team.wait_idle().await;
        }
        self.goals.next_round(end.last_message.stop_reason, cancel)
    }

    /// Only the built-in tools that write or run commands are asked about; the sandbox and
    /// the file tools themselves refuse what the mode does not allow.
    async fn before_tool_call(
        &self,
        call: &ToolCallInfo<'_>,
        _cancel: &CancellationToken,
    ) -> ToolDecision {
        if let Some(decision) = check_write(&self.instructions, call) {
            return decision;
        }
        let Some(subject) = approval::subject(call.name) else {
            return ToolDecision::Allow;
        };
        let target = match approval::requested_mode(call.arguments, call.mode) {
            Ok(None) => return ToolDecision::Allow,
            Ok(Some(target)) => target,
            Err(message) => {
                return ToolDecision::Deny {
                    reason: format!("Error: {message}"),
                };
            }
        };
        let answer = self
            .grants
            .ask(&self.asks, call.call_id, call.arguments, target)
            .await;
        match answer {
            Answer::Allowed => ToolDecision::Allow,
            Answer::Rejected => ToolDecision::Deny {
                reason: format!("Error: {}", approval::rejected_text(subject, target)),
            },
            Answer::Cancelled => ToolDecision::Deny {
                reason: format!("Error: {}", approval::cancelled_text(target)),
            },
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

    fn allow_empty_response(&self, last: Option<&Message>) -> bool {
        // A team tool can ask the leader to end its turn and wait. A user message
        // or a failed call still needs an answer, even with a child running.
        matches!(last, Some(Message::ToolResult(result))
            if !result.is_error && result.tool_name.starts_with("mcp__agent-team__"))
            && self.goals.parked()
    }

    fn classify_error(&self, message: &AssistantMessage) -> ad_agent::ErrorKind {
        classify(message)
    }
}

impl AgentSlot {
    /// Hands a steer to the agent, or keeps it until the agent starts.
    pub(super) fn deliver(&mut self, message: UserMessage) -> bool {
        match self {
            AgentSlot::Preparing(waiting) => {
                waiting.push(message);
                true
            }
            AgentSlot::Running(agent) => agent.steer(message).is_ok(),
            AgentSlot::Closing => false,
        }
    }
}

impl LiveTask {
    /// Hands the running agent over to steers, with those that arrived while it was built.
    async fn connect(&self, agent: &Agent) {
        let _steering = self.steering.lock().await;
        let mut state = self.lock();
        if let AgentSlot::Preparing(waiting) =
            std::mem::replace(&mut state.agent, AgentSlot::Running(agent.clone()))
        {
            for message in waiting {
                // The run has just started, so it accepts them.
                if agent.steer(message).is_err() {
                    tracing::warn!("a steer sent while the agent started was not accepted");
                }
            }
        }
    }

    /// Between two runs of the same turn, steers wait for the next one.
    fn disconnect(&self) {
        self.lock().agent = AgentSlot::Preparing(Vec::new());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_persistent_reasoning_relies_on_the_transport_idle_timer() {
        let mut model = ModelRef {
            provider: "openai".into(),
            id: "gpt-6.3-astra".into(),
            reasoning: Some("persistent".into()),
            context_window: 1_050_000,
            max_output: 128_000,
            supports_images: true,
        };
        assert_eq!(agent_settings(&model, None).stream_idle_timeout, None);
        model.reasoning = Some("max".into());
        assert_eq!(
            agent_settings(&model, None).stream_idle_timeout,
            AgentSettings::default().stream_idle_timeout
        );
    }

    #[test]
    fn ptc_instructions_follow_the_ptc_prompt_only_when_set() {
        let mut local = LocalLlmSettings::default();
        assert_eq!(with_ptc_instructions("PTC".into(), Some(&local)), "PTC");
        assert_eq!(with_ptc_instructions("PTC".into(), None), "PTC");
        local.ptc_instructions = "  Batch what you know.\n".into();
        assert_eq!(
            with_ptc_instructions("PTC".into(), Some(&local)),
            "PTC\n\nBatch what you know."
        );
    }
}
