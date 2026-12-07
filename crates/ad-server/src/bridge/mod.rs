//! Subagents that run as another kind of task (設定 → サブエージェント; the old
//! subagent-bridge.js).
//!
//! A task whose route points elsewhere gets one tool, `subagent`. Ordinary tasks get it as a
//! tool of their agent; Claude Code and Codex tasks as an MCP server the app serves, with a
//! key of its own. A call runs one child of the route's kind, model and level, with no wider
//! permission than the task and no subagents of its own, and answers with the child's reply
//! headed by what ran it. The route is read again at each call: a child never runs on a model
//! other than the one set now.
//!
//! A custom model's worker (`custom.rs`) runs as such a child too, on the model and with the
//! note its settings name instead of the route's, for an orchestrator of any harness.
//!
//! Lock order: the panel's lock may be taken while nothing else is held.

mod children;
mod custom;
mod panel;
pub mod route;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use ad_builtin_mcp::{CallContext, ServerSpec, ToolDef, ToolServer};
use ad_claude::auth::Auth;
use ad_claude::headless::{Runner, RunnerEvent, RunnerOptions, Waits};
use ad_claude::usage_limit::is_usage_limit;
use ad_codex::runner::Event as CodexEvent;
use ad_codex::{Gp, Patch};
use ad_core::{CancellationToken, PermissionMode, Tool, ToolContext, ToolOutput, ToolSpec};
use anyhow::{Context as _, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use self::children::ChildEvent;
pub use self::custom::{WORKER_SERVER, orchestrator};
use self::panel::{Panel, View, now_ms, usage_of};
use self::route::{Child, Kind, Plan, Target};
use crate::backend::Backend;
use crate::builtin_mcp::BuiltinMcp;
use crate::claude::ClaudeOptions;
use crate::gp;
use crate::hub::Hub;
use crate::ops::usage::Usage;
use crate::presets::git::Checkpoints;
use crate::tasks::Tasks;
use crate::tasks::model::parse_mode;
use crate::tasks::subagents::{
    BridgeContext, BridgeTools, DISABLED, SubagentBridge, WorkerContext,
};

/// The MCP server's name, which a task sees in its tool's name.
pub const SERVER: &str = "agent-desk-subagent";
pub const TOOL: &str = "subagent";
/// The name an ordinary task's agent calls it by, as when it was an MCP server.
const ORDINARY_TOOL: &str = "mcp__agent-desk-subagent__subagent";
/// A subagent can work for hours; clients give up on a call much sooner by default.
const TOOL_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);
/// How long the app's end waits for the children.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

/// Codex hands its own subagent tools to some models whatever its settings say, and asked for
/// "a subagent" the model picks them over an MCP tool, which skips the route the user chose
/// (measured by the old app with gpt-6-luna, low). Naming the setting and the tool makes it
/// call this one.
pub const CODEX_GUIDANCE: &str = "Codex's own subagents (spawn_agent and the other collaboration tools) are turned off in the user's Agent Planet settings: never use them. To delegate work to a subagent, call the subagent tool of the agent_desk_subagent MCP server with the task in prompt (in exec: await tools.mcp__agent_desk_subagent__subagent({ prompt })). It runs on the model the user chose and returns its report.";

const CHILD_NOTE: &str = "You are a subagent another agent started. Do the task you are given in the working folder and reply with your final report. You cannot start subagents or ask the user questions: finish with what you could do and say what blocked you.";
const PROMPT_REQUIRED: &str = "prompt is required";
const SETTING_CHANGED: &str =
    "This task's subagent setting changed. Use a task started after the change.";
/// The tool told the model one child; the setting now names another. Sending the work there
/// would run it on a model the caller did not pick.
const TARGET_CHANGED: &str = "The subagent setting changed after this tool was described, so nothing ran. The new setting applies from the task's next turn (a Claude Code or Codex task picks it up when it starts again).";
const PARENT_GONE: &str = "The task that started this subagent was not found.";
const LIMIT_NOTE: &str =
    "\nThe usage limit of this model was reached. Do not retry with the same settings.";
const CLOSING: &str = "アプリを終了しています";

/// The task a child is run for.
#[derive(Clone, Debug)]
pub struct Parent {
    pub kind: Kind,
    pub id: String,
    pub workspace: PathBuf,
    pub mode: PermissionMode,
    /// A Codex task's own, which its route may leave to it.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The child the tool's description named, when it named one.
    pub described: Option<Target>,
}

pub struct Options {
    /// Antigravity's models, which its children are checked against.
    pub agy: Arc<crate::agy::Agy>,
    /// The AGY tasks a custom model's orchestrator may be one of.
    pub agy_tasks: Arc<ad_claude::agy_tasks::Runner>,
    pub home: PathBuf,
    pub backend: Arc<Backend>,
    pub hub: Arc<Hub>,
    pub gp: Arc<Gp>,
    pub tasks: Weak<Tasks>,
    pub claude: ClaudeOptions,
    /// Claude Code children run only on a sign-in the user agreed to.
    pub claude_auth: Arc<Auth>,
    /// Hears of the subscription's limits Claude Code reports.
    pub usage: Arc<Usage>,
    pub builtin_mcp: Arc<BuiltinMcp>,
}

/// A child whose model and standing note the caller chose (a custom model's worker), not the
/// route.
pub struct Assigned {
    pub target: Target,
    pub note: String,
}

/// The server a Codex task was given, for as long as the app runs.
struct Mounted {
    grant: String,
    spec: ServerSpec,
}

pub struct Bridge {
    agy: Arc<crate::agy::Agy>,
    agy_tasks: Arc<ad_claude::agy_tasks::Runner>,
    backend: Arc<Backend>,
    gp: Arc<Gp>,
    tasks: Weak<Tasks>,
    /// Claude Code children, apart from every other run without a terminal.
    claude: Runner,
    builtin_mcp: Arc<BuiltinMcp>,
    panel: Panel,
    /// What a custom model's worker changed; apart from the presets' snapshots.
    snapshots: Checkpoints,
    /// Who waits for a child's reports, by its session in Claude Code or task in Codex.
    waiting: Mutex<HashMap<String, mpsc::UnboundedSender<ChildEvent>>>,
    codex: Mutex<HashMap<String, Mounted>>,
    /// The workers' servers of Codex and AGY orchestrators, by task.
    workers: Mutex<HashMap<String, Mounted>>,
    /// Each orchestrator's worker calls for its current request, by task.
    requests: Mutex<HashMap<String, Arc<custom::Request>>>,
    /// How many children run.
    running: watch::Sender<usize>,
    closing: CancellationToken,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Counts a child while it runs.
struct Counted<'a>(&'a watch::Sender<usize>);

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count -= 1);
    }
}

impl Bridge {
    /// Must be called inside a Tokio runtime. Removes what an earlier run of the app left
    /// behind.
    pub fn start(options: Options) -> anyhow::Result<Arc<Bridge>> {
        let (claude, mut events) = Runner::load(RunnerOptions {
            dir: options.home.join("subagent-agents"),
            environment: options.claude.environment,
            find_claude: options.claude.find_claude,
            find_agy: options.claude.find_agy,
            pricer: crate::claude::prices(options.backend.clone()),
            preflight: Some(options.claude_auth.preflight()),
            waits: Waits::default(),
        })
        .context("サブエージェントの記録を開けません")?;
        for left in claude.ids() {
            claude.remove(&left);
        }
        let left: Vec<String> = options
            .gp
            .runner
            .list()
            .into_iter()
            .filter(|(meta, _)| meta.is_subagent())
            .map(|(meta, _)| meta.id)
            .collect();
        let gp = options.gp.clone();
        tokio::spawn(async move {
            for task in left {
                if let Err(error) = gp.runner.remove(&task).await {
                    tracing::warn!("cannot remove an old Codex subagent's task: {error:#}");
                }
            }
        });
        let bridge = Arc::new(Bridge {
            agy: options.agy,
            agy_tasks: options.agy_tasks,
            backend: options.backend,
            gp: options.gp,
            tasks: options.tasks,
            claude,
            builtin_mcp: options.builtin_mcp,
            panel: Panel::new(options.hub),
            snapshots: Checkpoints::new(options.home.join("custom-models").join("snapshots")),
            waiting: Mutex::default(),
            codex: Mutex::default(),
            workers: Mutex::default(),
            requests: Mutex::default(),
            running: watch::Sender::new(0),
            closing: CancellationToken::new(),
        });
        let reports = Arc::downgrade(&bridge);
        let usage = options.usage;
        // Ends with the runner, which holds the sending side.
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let Some(bridge) = reports.upgrade() else {
                    break;
                };
                match event {
                    RunnerEvent::Turn { id, turn } => bridge.report(&id, ChildEvent::Turn(turn)),
                    RunnerEvent::Finished { id, report, .. } => {
                        let status = json!(report.status);
                        bridge.report(
                            &id,
                            ChildEvent::Ended {
                                status: status.as_str().unwrap_or("error").to_string(),
                                text: report.text,
                                error: report.error,
                            },
                        );
                    }
                    RunnerEvent::RateLimits(limits) => usage.claude_limits_reading(&limits),
                    _ => {}
                }
            }
        });
        Ok(bridge)
    }

    fn watch(&self, session: &str) -> mpsc::UnboundedReceiver<ChildEvent> {
        let (sender, receiver) = mpsc::unbounded_channel();
        lock(&self.waiting).insert(session.to_string(), sender);
        receiver
    }

    fn unwatch(&self, session: &str) {
        lock(&self.waiting).remove(session);
    }

    fn report(&self, session: &str, event: ChildEvent) {
        if let Some(waiting) = lock(&self.waiting).get(session) {
            let _ = waiting.send(event);
        }
    }

    /// What GP reports about a child's task. Called in GP's order, so it only hands it on.
    pub fn codex_event(&self, event: &CodexEvent) {
        match event {
            CodexEvent::Turn { task_id, turn } => {
                self.report(task_id, ChildEvent::Turn(turn.clone()));
            }
            CodexEvent::Finished { task_id, status } => self.report(
                task_id,
                ChildEvent::Ended {
                    status: (*status).to_string(),
                    text: String::new(),
                    error: None,
                },
            ),
            _ => {}
        }
    }

    /// The children of a task, for the panel beside it.
    pub fn list(&self, task: &str) -> Vec<Value> {
        self.panel.list(task)
    }

    /// A task was removed: its panel goes, and its servers with the calls on them.
    pub fn forget(&self, task: &str) {
        self.panel.forget(task);
        lock(&self.requests).remove(task);
        for servers in [&self.codex, &self.workers] {
            if let Some(mounted) = lock(servers).remove(task) {
                self.builtin_mcp.http.revoke(&mounted.grant);
            }
        }
    }

    /// Whether a child is running.
    pub fn busy(&self) -> bool {
        *self.running.borrow() > 0
    }

    /// Stops every child and waits for them a while.
    pub async fn shutdown(&self) {
        self.closing.cancel();
        let mut running = self.running.subscribe();
        let _ = tokio::time::timeout(SHUTDOWN_WAIT, running.wait_for(|count| *count == 0)).await;
        self.claude.shutdown().await;
    }

    /// Runs one subagent for `parent`: its answer, headed by what ran it, or why there is
    /// none. Cancelling, or dropping the future, stops the child.
    pub async fn call(
        self: &Arc<Self>,
        parent: Parent,
        prompt: String,
        cancel: CancellationToken,
    ) -> Result<String, String> {
        self.spawn_child(parent, None, prompt, cancel).await
    }

    /// Like [`Bridge::call`], for a child the caller chose.
    pub async fn call_assigned(
        self: &Arc<Self>,
        parent: Parent,
        assigned: Assigned,
        prompt: String,
        cancel: CancellationToken,
    ) -> Result<String, String> {
        self.spawn_child(parent, Some(assigned), prompt, cancel)
            .await
    }

    async fn spawn_child(
        self: &Arc<Self>,
        parent: Parent,
        assigned: Option<Assigned>,
        prompt: String,
        cancel: CancellationToken,
    ) -> Result<String, String> {
        let stop = self.closing.child_token();
        let guard = stop.clone().drop_guard();
        let (bridge, child_stop) = (self.clone(), stop.clone());
        // A task of its own: it cleans up even when the caller's future is dropped.
        let work =
            tokio::spawn(
                async move { bridge.delegate(parent, assigned, prompt, child_stop).await },
            );
        tokio::pin!(work);
        let result = tokio::select! {
            result = &mut work => result,
            _ = cancel.cancelled() => {
                stop.cancel();
                work.await
            }
        };
        let _ = guard.disarm();
        result.unwrap_or_else(|error| Err(format!("実行中に内部エラーが起きました: {error}")))
    }

    async fn delegate(
        self: Arc<Self>,
        parent: Parent,
        assigned: Option<Assigned>,
        prompt: String,
        stop: CancellationToken,
    ) -> Result<String, String> {
        if self.closing.is_cancelled() {
            return Err(CLOSING.into());
        }
        let (target, note) = match assigned {
            Some(assigned) => (assigned.target, assigned.note),
            None => {
                let target = match route::plan(parent.kind, &self.backend.settings.get()) {
                    Plan::Off => return Err(DISABLED.into()),
                    Plan::Native(_) => return Err(SETTING_CHANGED.into()),
                    Plan::Bridge(target) => target,
                };
                if parent
                    .described
                    .as_ref()
                    .is_some_and(|described| *described != target)
                {
                    return Err(TARGET_CHANGED.into());
                }
                (target, CHILD_NOTE.to_string())
            }
        };
        let child = route::child(&target, (parent.model.as_deref(), parent.effort.as_deref()));
        let header = match &child.effort {
            Some(effort) => format!("Ran on: {} (reasoning {effort})", child.label),
            None => format!("Ran on: {}", child.label),
        };
        self.running.send_modify(|count| *count += 1);
        let _counted = Counted(&self.running);
        let view = open_view(&child, &prompt);
        let id = view.id.clone();
        self.panel.open(&parent.id, view);
        let answer = self
            .run_child(&parent, &target, &child, &id, &prompt, &note, stop.clone())
            .await;
        let status = match &answer {
            Ok(_) => "done",
            Err(_) if stop.is_cancelled() => "cancelled",
            Err(_) => "error",
        };
        self.panel.change(&parent.id, &id, |view| {
            view.status = status;
            view.ended_at = Some(now_ms());
            if let (Err(error), "error") = (&answer, status) {
                view.items
                    .push(json!({ "type": "notice", "id": "end", "level": "warning",
                    "text": format!("エラーで終了しました: {error}") }));
            }
        });
        match answer {
            Ok(text) => Ok(format!("{header}\n\n{text}")),
            Err(error) => {
                let limit = if is_usage_limit(&error) {
                    LIMIT_NOTE
                } else {
                    ""
                };
                Err(format!("{header}{limit}\n{error}"))
            }
        }
    }

    /// The tool as the model sees it, for a task in `workspace` whose child is `child`.
    fn description(child: &Child, workspace: &Path) -> String {
        format!(
            "Run a subagent on {}, the one the user set for this kind of task in Agent Planet ({}). Use it whenever you would delegate work to a subagent. It works in {} with its own tools, no wider than this task's permissions, starts with no memory of this conversation, and returns its final answer. Give it everything it needs in the prompt: the goal, the files or commits to look at, and what to report back.",
            child.label,
            child.note,
            workspace.display()
        )
    }

    fn parameters() -> Value {
        json!({
            "type": "object",
            "properties": { "prompt": { "type": "string",
                "description": "The complete task for the subagent." } },
            "required": ["prompt"],
        })
    }

    async fn answer(
        self: &Arc<Self>,
        parent: Option<Parent>,
        arguments: &Value,
        cancel: CancellationToken,
    ) -> ToolOutput {
        let prompt = arguments["prompt"].as_str().unwrap_or_default().trim();
        if prompt.is_empty() {
            return ToolOutput::error(PROMPT_REQUIRED);
        }
        let Some(parent) = parent else {
            return ToolOutput::error(PARENT_GONE);
        };
        match self.call(parent, prompt.to_string(), cancel).await {
            Ok(text) => ToolOutput::text(text),
            Err(error) => ToolOutput::error(error),
        }
    }

    /// The server a Claude Code task gets for as long as one start of it, while its route
    /// goes elsewhere; the caller revokes the grant when that start ends.
    pub fn claude_server(
        self: &Arc<Self>,
        task: &str,
        workspace: &Path,
    ) -> anyhow::Result<Option<(String, ServerSpec)>> {
        let settings = self.backend.settings.get();
        if !matches!(route::plan(Kind::Claude, &settings), Plan::Bridge(_)) {
            return Ok(None);
        }
        let delegate = Delegate {
            bridge: Arc::downgrade(self),
            who: Who::Claude {
                task: task.to_string(),
                workspace: workspace.to_path_buf(),
            },
            listed: Mutex::default(),
        };
        let (grant, spec) = self.builtin_mcp.grant(SERVER, Arc::new(delegate))?;
        Ok(Some((grant.id, spec.with_tool_timeout(TOOL_TIMEOUT))))
    }

    /// Puts the subagent server into a Codex task's configuration, or takes it out, as the
    /// settings now say; a custom model's orchestrator gets its worker's server instead. A
    /// running turn keeps what it started with. Called before a message is sent.
    pub async fn mount_codex(self: &Arc<Self>, task: &str) -> anyhow::Result<()> {
        let runner = &self.gp.runner;
        let Some(meta) = runner.meta(task) else {
            bail!("Codex タスクが見つかりません");
        };
        if runner.running(task) {
            return Ok(());
        }
        let settings = self.backend.settings.get();
        // A custom model delegates to its worker and nothing else.
        let pair = match &meta.custom {
            Some(custom) => {
                Some(orchestrator(&settings, Kind::Codex, custom).context(custom::NOT_THIS_KIND)?)
            }
            None => None,
        };
        let bridged =
            pair.is_none() && matches!(route::plan(Kind::Codex, &settings), Plan::Bridge(_));
        let entry = if bridged {
            let spec = self.codex_server(task)?;
            Some(gp::codex_mcp_entry(&spec))
        } else {
            None
        };
        let mut servers = meta.mcp_servers.clone();
        match entry {
            Some(entry) => servers.insert(SERVER.into(), entry),
            None => servers.remove(SERVER),
        };
        let model = match &pair {
            Some((model, _)) => {
                let spec = self.codex_worker(task)?;
                servers.insert(WORKER_SERVER.into(), gp::codex_mcp_entry(&spec));
                Some(model.clone()).filter(|model| meta.model.as_ref() != Some(model))
            }
            None => {
                servers.remove(WORKER_SERVER);
                None
            }
        };
        self.new_request(task);
        if servers == meta.mcp_servers && model.is_none() {
            return Ok(());
        }
        let patch = Patch {
            model,
            mcp_servers: Some(servers),
            ..Patch::default()
        };
        runner.update(task, patch).await?;
        Ok(())
    }

    /// A task's server, made once per run of the app: its key is not saved with the task.
    fn codex_server(self: &Arc<Self>, task: &str) -> anyhow::Result<ServerSpec> {
        let mut mounted = lock(&self.codex);
        if let Some(mounted) = mounted.get(task) {
            return Ok(mounted.spec.clone());
        }
        let delegate = Delegate {
            bridge: Arc::downgrade(self),
            who: Who::Codex {
                task: task.to_string(),
            },
            listed: Mutex::default(),
        };
        let (grant, spec) = self.builtin_mcp.grant(SERVER, Arc::new(delegate))?;
        let spec = spec.with_tool_timeout(TOOL_TIMEOUT);
        mounted.insert(
            task.to_string(),
            Mounted {
                grant: grant.id,
                spec: spec.clone(),
            },
        );
        Ok(spec)
    }
}

fn open_view(child: &Child, prompt: &str) -> View {
    let now = now_ms();
    View {
        id: Uuid::new_v4().to_string(),
        parent_id: None,
        depth: 1,
        call_id: None,
        label: None,
        mode: "one-shot",
        title: None,
        provider: child.provider.clone(),
        model: child.model.clone(),
        model_name: child.label.clone(),
        effort: child.effort.clone(),
        status: "running",
        started_at: now,
        updated_at: now,
        ended_at: None,
        prompt: prompt.to_string(),
        items: Vec::new(),
        background: serde_json::Value::Null,
        usage: usage_of(&Value::Null),
    }
}

/// Whose calls an MCP server takes.
enum Who {
    Claude { task: String, workspace: PathBuf },
    Codex { task: String },
}

/// The MCP server of one Claude Code or Codex task.
struct Delegate {
    bridge: Weak<Bridge>,
    who: Who,
    /// The child the tool list last named.
    listed: Mutex<Option<Target>>,
}

impl Delegate {
    /// The task as it is now; None once it is gone.
    fn parent(&self, bridge: &Bridge) -> Option<Parent> {
        match &self.who {
            // Claude Code has no sandbox here: it works with full access.
            Who::Claude { task, workspace } => Some(Parent {
                kind: Kind::Claude,
                id: task.clone(),
                workspace: workspace.clone(),
                mode: PermissionMode::FullAccess,
                model: None,
                effort: None,
                described: lock(&self.listed).clone(),
            }),
            Who::Codex { task } => {
                let meta = bridge.gp.runner.meta(task)?;
                Some(Parent {
                    kind: Kind::Codex,
                    id: task.clone(),
                    workspace: PathBuf::from(&meta.workspace),
                    mode: parse_mode(&meta.permission_mode)?,
                    model: meta.model,
                    effort: meta.effort,
                    described: lock(&self.listed).clone(),
                })
            }
        }
    }
}

#[async_trait]
impl ToolServer for Delegate {
    fn server_name(&self) -> &str {
        SERVER
    }

    async fn list_tools(&self) -> Vec<ToolDef> {
        let Some(bridge) = self.bridge.upgrade() else {
            return Vec::new();
        };
        let Some(parent) = self.parent(&bridge) else {
            return Vec::new();
        };
        let target = match route::plan(parent.kind, &bridge.backend.settings.get()) {
            Plan::Bridge(target) => target,
            _ => return Vec::new(),
        };
        *lock(&self.listed) = Some(target.clone());
        let child = route::child(&target, (parent.model.as_deref(), parent.effort.as_deref()));
        vec![ToolDef::new(
            TOOL,
            Bridge::description(&child, &parent.workspace),
            Bridge::parameters(),
        )]
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        context: CallContext,
    ) -> Option<ToolOutput> {
        if name != TOOL {
            return None;
        }
        let Some(bridge) = self.bridge.upgrade() else {
            return Some(ToolOutput::error(CLOSING));
        };
        let parent = self.parent(&bridge);
        Some(bridge.answer(parent, &arguments, context.cancel).await)
    }
}

/// What ordinary tasks get (see [`SubagentBridge`]).
pub struct Ordinary(pub Weak<Bridge>);

impl SubagentBridge for Ordinary {
    fn tools(&self, context: BridgeContext) -> anyhow::Result<BridgeTools> {
        let bridge = self.0.upgrade().context(CLOSING)?;
        let Plan::Bridge(target) = route::route_plan(Kind::Ordinary, &context.route) else {
            bail!("サブエージェントの設定を読めません");
        };
        let child = route::child(&target, (None, None));
        let tool = DelegateTool {
            bridge: Arc::downgrade(&bridge),
            description: Bridge::description(&child, &context.workspace),
            parent: Parent {
                kind: Kind::Ordinary,
                id: context.thread_id,
                workspace: context.workspace,
                mode: context.mode,
                model: None,
                effort: None,
                described: Some(target),
            },
        };
        Ok(BridgeTools {
            tools: vec![Arc::new(tool)],
            guidance: None,
        })
    }

    fn custom_worker(&self, context: WorkerContext) -> anyhow::Result<BridgeTools> {
        let bridge = self.0.upgrade().context(CLOSING)?;
        Ok(custom::tools(&bridge, context))
    }
}

struct DelegateTool {
    bridge: Weak<Bridge>,
    description: String,
    parent: Parent,
}

#[async_trait]
impl Tool for DelegateTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: ORDINARY_TOOL.into(),
            description: self.description.clone(),
            parameters: Bridge::parameters(),
        }
    }

    /// Like the old app's MCP tool, calls run beside each other, so that several children
    /// can work at once.
    fn mutates(&self) -> bool {
        false
    }

    async fn execute(
        &self,
        _call_id: &str,
        arguments: Value,
        _ctx: &ToolContext,
        cancel: CancellationToken,
        _on_update: Option<Box<dyn Fn(ToolOutput) + Send + Sync>>,
    ) -> ToolOutput {
        let Some(bridge) = self.bridge.upgrade() else {
            return ToolOutput::error(CLOSING);
        };
        bridge
            .answer(Some(self.parent.clone()), &arguments, cancel)
            .await
    }
}
