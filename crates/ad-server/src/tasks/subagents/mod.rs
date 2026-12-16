//! Subagents of an ordinary task (the old app's dsh subagent tools): the task's agent, the
//! `lead`, hands work to child agents of the same kind, which run beside its turn.
//!
//! As in the old app: at most [`MAX_RUNNING`] at once, a child cannot start children, it has
//! the task's permission mode and cannot ask for more, it gets no MCP tools, its requests are
//! counted on the turn, and the turn lasts until its children are done.
//!
//! Changed on purpose: a stopped or failed turn stops its children too. The old app left them
//! running, so they kept spending after the user had pressed stop. Their conversations are
//! kept, so `send_message` continues them in a later turn.
//!
//! Subagents that run as another kind of task (Codex, Claude Code) are not this module's:
//! those parts of the app plug in through [`SubagentBridge`].
//!
//! Lock order: never hold the team's state while locking a task's, or the reverse.

mod child;
pub mod record;
mod tools;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use ad_agent::Agent;
use ad_config::model_value::parse_model_value;
use ad_config::settings::SubagentRoute;
use ad_core::{CancellationToken, ContentBlock, Message, PermissionMode, Tool, Usage, UserMessage};
use serde_json::{Map, Value, json};
use tokio::sync::{Notify, watch};

use super::model::{Item, Turn, TurnStatus, UserInput, now_ms};
use super::transcript::Recorder;
use super::{LiveTask, Tasks, blocking, lock};
use crate::setup::{Price, Selection};
use record::{ChildUsage, Record, Status};

pub(in crate::tasks) use child::ChildHooks;

/// Children running at once.
pub const MAX_RUNNING: usize = 8;
/// The name of the task's own agent.
pub const LEAD: &str = "lead";
/// The old app's refusal once the user turned subagents off.
pub const DISABLED: &str = "Subagents are disabled in Agent Planet settings.";
/// How long a spawn waits for the item of its call to appear in the turn.
const ITEM_PATIENCE: Duration = Duration::from_secs(2);

/// The user's choice about subagents of ordinary tasks. Read at every use, so that turning
/// them off works during a turn.
#[derive(Clone, Debug)]
pub struct SubagentSettings {
    pub enabled: bool,
    /// `subagentRoutes.rpi` (`rpi`: ordinary tasks, run by this app's own agent).
    pub route: SubagentRoute,
}

impl Default for SubagentSettings {
    fn default() -> Self {
        SubagentSettings {
            enabled: true,
            route: SubagentRoute {
                target: "rpi".into(),
                model: None,
                effort: None,
            },
        }
    }
}

/// A delegation tool on a fixed model, one per provider (the old `SUBAGENT_TOOLS`). The
/// billing line is what the model is told, so it must name how the route is paid.
#[derive(Debug)]
pub struct FixedTool {
    pub provider: &'static str,
    pub name: &'static str,
    pub billing: &'static str,
}

const fn fixed(provider: &'static str, name: &'static str, billing: &'static str) -> FixedTool {
    FixedTool {
        provider,
        name,
        billing,
    }
}

pub const FIXED_TOOLS: [FixedTool; 8] = [
    fixed(
        "anthropic",
        "subagent_claude",
        "billed per token to the user's Anthropic API key",
    ),
    fixed(
        "openai",
        "subagent_openai",
        "billed per token to the user's OpenAI API key",
    ),
    fixed(
        "openai-codex",
        "subagent_gpt",
        "covered by the user's ChatGPT subscription",
    ),
    fixed(
        "deepseek",
        "subagent_deepseek",
        "billed per token to the user's DeepSeek API key",
    ),
    fixed(
        "opencode-go",
        "subagent_opencode_go",
        "covered by the user's OpenCode Go subscription",
    ),
    fixed(
        "command-code",
        "subagent_command_code",
        "billed through the user's Command Code account",
    ),
    fixed(
        "command-code-claude",
        "subagent_command_code_claude",
        "billed through the user's Command Code account",
    ),
    fixed(
        "local-llm",
        "subagent_local",
        "run on the user's own machine, with no per-token charge",
    ),
];

/// The model the user chose for delegated work.
#[derive(Clone, Debug)]
pub struct Pinned {
    pub tool: &'static FixedTool,
    pub model_value: String,
    pub effort: Option<String>,
}

/// What a turn gets, from the settings (the old `routePlan`).
#[derive(Debug)]
pub enum Plan {
    Off,
    /// A route that cannot be followed. Running the task's own subagents instead would change
    /// who pays without the user knowing, so there are none, and the turn says why.
    Unusable(String),
    /// The app's own subagents, with a fixed-model tool when the user chose a model.
    Native(Option<Pinned>),
    /// Subagents that run as another kind of task.
    Bridge(SubagentRoute),
}

pub fn plan(settings: &SubagentSettings) -> Plan {
    if !settings.enabled {
        return Plan::Off;
    }
    let route = &settings.route;
    let Some(model) = &route.model else {
        // Antigravity's tool says it has no model; running the task's own subagents instead would
        // put the work somewhere the user did not choose.
        if route.target == "agy" {
            return Plan::Bridge(route.clone());
        }
        // Another kind without a model is not set up yet, so the task keeps its own.
        return Plan::Native(None);
    };
    if route.target != "rpi" {
        return Plan::Bridge(route.clone());
    }
    let provider = parse_model_value(model).map(|(provider, _)| provider);
    // The old app turned subagents off, silently, for a provider it had removed.
    if provider.as_deref() == Some("openscale") {
        return Plan::Off;
    }
    match FIXED_TOOLS
        .iter()
        .find(|tool| Some(tool.provider) == provider.as_deref())
    {
        Some(tool) => Plan::Native(Some(Pinned {
            tool,
            model_value: model.clone(),
            effort: route.effort.clone(),
        })),
        None => Plan::Unusable(
            "サブエージェントの設定のモデルが使えないため、このタスクではサブエージェントを使えません。設定で選び直してください。"
                .into(),
        ),
    }
}

/// A turn whose subagents go to another kind of task.
pub struct BridgeContext {
    pub thread_id: String,
    pub workspace: PathBuf,
    pub mode: PermissionMode,
    pub route: SubagentRoute,
}

/// The delegation tools of such a turn, and what the system prompt says about them.
pub struct BridgeTools {
    pub tools: Vec<Arc<dyn Tool>>,
    pub guidance: Option<String>,
}

/// A turn of a custom model (設定 → カスタムモデル), which hands work to its worker.
pub struct WorkerContext {
    pub thread_id: String,
    pub workspace: PathBuf,
    pub mode: PermissionMode,
    pub custom: ad_config::settings::CustomModel,
}

/// Where Codex and Claude Code plug in their subagents. A tool that waits for a remote child
/// keeps the turn open; counting its usage on the turn is the bridge's concern.
pub trait SubagentBridge: Send + Sync + 'static {
    /// An error says why the route cannot be served; the turn shows it.
    fn tools(&self, context: BridgeContext) -> anyhow::Result<BridgeTools>;

    /// The worker tool of a custom model's turn, and what its orchestrator is told.
    fn custom_worker(&self, _context: WorkerContext) -> anyhow::Result<BridgeTools> {
        anyhow::bail!("カスタムモデルの作業役を動かせません")
    }
}

/// Input for an agent that its model has not seen yet, which `wait_agent` waits for.
pub struct Mailbox {
    arrived: watch::Sender<u64>,
    seen: AtomicU64,
}

impl Default for Mailbox {
    fn default() -> Self {
        Mailbox {
            arrived: watch::Sender::new(0),
            seen: AtomicU64::new(0),
        }
    }
}

impl Mailbox {
    pub fn arrive(&self) {
        self.arrived.send_modify(|count| *count += 1);
    }

    /// A request is about to be sent: it carries what arrived so far.
    pub fn mark_seen(&self) {
        self.seen.store(*self.arrived.borrow(), Ordering::SeqCst);
    }

    /// True when nothing new arrived in time.
    async fn wait(&self, patience: Duration) -> bool {
        let seen = self.seen.load(Ordering::SeqCst);
        let mut arrived = self.arrived.subscribe();
        let waited = tokio::time::timeout(patience, arrived.wait_for(|count| *count > seen)).await;
        waited.is_err()
    }
}

/// What a child takes from the turn that starts it.
pub struct Lead {
    pub thread_id: String,
    pub workspace: PathBuf,
    pub mode: PermissionMode,
    pub model_value: String,
    pub selection: Selection,
    /// The conversation as it stood when the turn started: what a fork is seeded with.
    pub completed: Vec<Message>,
}

/// A run of a child that has not ended.
struct Running {
    cancel: CancellationToken,
    /// None while the agent is built, and once its run is over: messages wait in `queued`.
    agent: Option<Agent>,
    queued: Vec<UserMessage>,
}

struct Child {
    /// Without the items, which are in `turn`.
    record: Record,
    /// The items the panel shows; the recorder of the turns works on it.
    turn: Turn,
    recorder: Recorder,
    inbox: Arc<Mailbox>,
    run: Option<Running>,
    /// Its last tool call was a message to the lead.
    reported: bool,
}

impl Child {
    fn new(mut record: Record) -> Self {
        let items = std::mem::take(&mut record.items);
        Child {
            record,
            turn: scratch_turn(items),
            recorder: Recorder::default(),
            inbox: Arc::default(),
            run: None,
            reported: false,
        }
    }

    fn view(&self) -> Value {
        self.record.view(&self.turn.items)
    }

    fn saved(&self) -> Record {
        Record {
            items: self.turn.items.clone(),
            ..self.record.clone()
        }
    }
}

/// A turn that only holds a child's items.
fn scratch_turn(items: Vec<Item>) -> Turn {
    Turn {
        id: String::new(),
        started_at: 0,
        ended_at: None,
        status: TurnStatus::Running,
        stop_reason: None,
        error: None,
        user: UserInput {
            text: String::new(),
            images: Vec::new(),
            message_id: None,
            extra: Map::new(),
        },
        items,
        usage: None,
        output_speed: None,
        timing: None,
        extra: Map::new(),
    }
}

#[derive(Default)]
struct State {
    children: Vec<Child>,
    /// Messages for the lead that are not in its history yet.
    unarrived: Vec<UserMessage>,
    /// Every message sent to the lead in this turn, arrived or not.
    told: Vec<UserMessage>,
    /// Item IDs of delegating calls that no spawn has taken yet, by call ID.
    calls: HashMap<String, String>,
    /// Children that ran in this turn: their model sessions are closed when it ends.
    ran: HashSet<String>,
    /// The turn is ending: nothing new starts.
    closed: bool,
}

impl State {
    fn running(&self) -> usize {
        self.children
            .iter()
            .filter(|child| child.run.is_some())
            .count()
    }

    fn find(&self, name: &str) -> Result<usize, String> {
        self.children
            .iter()
            .position(|child| child.record.name == name)
            .ok_or_else(|| {
                format!(
                    "no agent named \"{name}\"; use list_agents to see the agents you can reach"
                )
            })
    }

    fn check_room(&self) -> Result<(), String> {
        if self.closed {
            return Err("the task's turn is ending; start it in the next turn".into());
        }
        if self.running() >= MAX_RUNNING {
            return Err(format!(
                "{MAX_RUNNING} subagents are already running; wait for one to finish"
            ));
        }
        Ok(())
    }
}

/// What to start a child with.
pub(super) enum Kind {
    Fresh,
    /// Seeded with the conversation so far.
    Fork,
    Fixed(Pinned),
}

pub(super) struct SpawnArgs {
    pub name: Option<String>,
    pub description: String,
    pub prompt: String,
    pub cwd: Option<String>,
}

/// The subagents of one task while its turn runs.
pub struct Team {
    tasks: Arc<Tasks>,
    parent: Weak<LiveTask>,
    lead: Lead,
    state: Mutex<State>,
    /// A child's run started or ended, or a call's item appeared.
    changed: Notify,
    /// Orders the writes of the record file.
    saving: tokio::sync::Mutex<()>,
}

impl Team {
    /// Reads the task's earlier subagents.
    pub(super) async fn open(
        tasks: Arc<Tasks>,
        live: &Arc<LiveTask>,
        lead: Lead,
    ) -> anyhow::Result<Arc<Self>> {
        let (store, id) = (tasks.store.clone(), lead.thread_id.clone());
        let records = blocking(move || record::load(&store, &id)).await?;
        let team = Arc::new(Team {
            tasks,
            parent: Arc::downgrade(live),
            lead,
            state: Mutex::new(State {
                children: records.into_iter().map(Child::new).collect(),
                ..State::default()
            }),
            changed: Notify::new(),
            saving: tokio::sync::Mutex::new(()),
        });
        let _ = live.team.set(Arc::downgrade(&team));
        Ok(team)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    pub(super) fn lead_tools(
        self: &Arc<Self>,
        pinned: Option<&Pinned>,
        inbox: Arc<Mailbox>,
    ) -> Vec<Arc<dyn Tool>> {
        tools::lead(self, pinned, inbox)
    }

    /// The system prompt's part about delegation.
    pub(super) fn guidance(&self, pinned: Option<&Pinned>) -> String {
        let label = pinned.map(|pinned| {
            self.model_name(&pinned.model_value)
                .or_else(|| parse_model_value(&pinned.model_value).map(|(_, id)| id))
                .unwrap_or_default()
        });
        tools::lead_guidance(pinned.zip(label.as_deref()))
    }

    fn model_name(&self, value: &str) -> Option<String> {
        let catalog = self.tasks.setup.catalog();
        catalog["models"]
            .as_array()?
            .iter()
            .find(|model| model["value"] == value)?["name"]
            .as_str()
            .map(str::to_string)
    }

    pub fn views(&self) -> Vec<Value> {
        self.state().children.iter().map(Child::view).collect()
    }

    fn publish(&self, index: usize) {
        let _order = lock(&self.tasks.publishing);
        let view = self.state().children[index].view();
        self.tasks.hub.broadcast(
            "subagent",
            json!({ "threadId": self.lead.thread_id, "subagent": view }),
        );
    }

    async fn save(&self) {
        let _order = self.saving.lock().await;
        let records: Vec<Record> = self.state().children.iter().map(Child::saved).collect();
        let (store, id) = (self.tasks.store.clone(), self.lead.thread_id.clone());
        if let Err(error) = blocking(move || record::save(&store, &id, records)).await {
            tracing::warn!("cannot save the subagents: {error:#}");
        }
    }

    /// The turn showed a delegating call as an item.
    pub(super) fn call_started(&self, call_id: &str, item_id: String) {
        self.state().calls.insert(call_id.to_string(), item_id);
        self.changed.notify_waiters();
    }

    /// The item of a delegating call. The turn gets it about when the call starts to run.
    async fn item_of(&self, call_id: &str) -> String {
        let taken = async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if let Some(item) = self.state().calls.remove(call_id) {
                    return item;
                }
                changed.await;
            }
        };
        tokio::time::timeout(ITEM_PATIENCE, taken)
            .await
            .unwrap_or_else(|_| call_id.to_string())
    }

    /// Hands a message to the lead: into its running turn, or else its history when the turn
    /// ends.
    fn to_lead(&self, message: UserMessage) {
        // Listed before it is handed over, so that its arrival cannot come first.
        {
            let mut state = self.state();
            state.unarrived.push(message.clone());
            state.told.push(message.clone());
        }
        if let Some(parent) = self.parent.upgrade() {
            parent.lock().agent.deliver(message);
            parent.input.arrive();
            parent.changed.notify_one();
        }
    }

    /// A message joined the lead's history.
    pub(super) fn arrived(&self, message: &UserMessage) {
        let mut state = self.state();
        if let Some(position) = state.unarrived.iter().position(|entry| entry == message) {
            state.unarrived.remove(position);
        }
    }

    /// Whether a message the lead has not received is one of this team's, and not the user's.
    pub(super) fn is_own(&self, message: &UserMessage) -> bool {
        self.state().unarrived.contains(message)
    }

    /// Whether a message in the lead's history is one this team sent in this turn (a notice or
    /// a child's `send_message`), and not the user's.
    pub(super) fn told(&self, message: &UserMessage) -> bool {
        self.state().told.contains(message)
    }

    pub(super) async fn wait_idle(&self) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.state().running() == 0 {
                return;
            }
            changed.await;
        }
    }

    /// Ends the team with its turn: `stop` cancels what still runs. Returns the messages the
    /// lead never got, which the caller adds to its history.
    pub(super) async fn close(&self, stop: bool) -> Vec<UserMessage> {
        {
            let mut state = self.state();
            state.closed = true;
            if stop {
                for run in state.children.iter().filter_map(|child| child.run.as_ref()) {
                    run.cancel.cancel();
                }
            }
        }
        self.wait_idle().await;
        let (ran, unarrived) = {
            let mut state = self.state();
            (
                std::mem::take(&mut state.ran),
                std::mem::take(&mut state.unarrived),
            )
        };
        if !ran.is_empty() {
            self.save().await;
        }
        for session in ran {
            self.tasks.setup.close_session(&session);
        }
        unarrived
    }

    fn check_enabled(&self) -> Result<(), String> {
        if self.tasks.setup.subagents().enabled {
            Ok(())
        } else {
            Err(DISABLED.into())
        }
    }

    fn select(&self, model_value: &str, effort: &str) -> Result<Selection, String> {
        self.tasks
            .setup
            .select(model_value, effort)
            .map_err(|error| format!("{error:#}"))
    }

    /// The folder a child works in. Under workspace-write the sandbox lets it write where it
    /// works, so it must stay inside the task's folder: delegating must not widen access.
    async fn child_folder(&self, cwd: Option<&str>) -> Result<PathBuf, String> {
        let Some(cwd) = cwd.map(str::trim).filter(|cwd| !cwd.is_empty()) else {
            return Ok(self.lead.workspace.clone());
        };
        let path = self.lead.workspace.join(cwd);
        let (parent, mode) = (self.lead.workspace.clone(), self.lead.mode);
        blocking(move || Ok(check_child_folder(&parent, path, mode)))
            .await
            .map_err(|error| format!("{error:#}"))?
    }

    /// Starts a child and returns its name.
    pub(super) async fn spawn(
        self: &Arc<Self>,
        call_id: &str,
        kind: Kind,
        args: SpawnArgs,
    ) -> Result<String, String> {
        self.check_enabled()?;
        if let Some(name) = &args.name {
            check_name(name)?;
        }
        let cwd = self.child_folder(args.cwd.as_deref()).await?;
        let (model_value, selection) = match &kind {
            Kind::Fresh | Kind::Fork => {
                (self.lead.model_value.clone(), self.lead.selection.clone())
            }
            Kind::Fixed(pinned) => {
                let effort = pinned.effort.as_deref().unwrap_or_default();
                (
                    pinned.model_value.clone(),
                    self.select(&pinned.model_value, effort)?,
                )
            }
        };
        let model_name = self.model_name(&model_value);
        let call_item = self.item_of(call_id).await;
        let seed = match kind {
            Kind::Fork => self.lead.completed.clone(),
            _ => Vec::new(),
        };
        let cancel = self.cancel_token()?;
        let now = now_ms();
        let (index, name) = {
            let mut state = self.state();
            state.check_room()?;
            let taken = |name: &str| state.find(name).is_ok();
            let name = match args.name {
                Some(name) if taken(&name) => {
                    return Err(format!(
                        "agent name \"{name}\" is already used by another subagent you created; choose another name"
                    ));
                }
                Some(name) => name,
                None => (1..)
                    .map(|number| format!("agent-{number}"))
                    .find(|name| !taken(name))
                    .unwrap_or_default(),
            };
            let record = Record {
                id: uuid::Uuid::new_v4().to_string(),
                name: name.clone(),
                label: args.description,
                call_id: Some(call_item),
                model_value,
                provider: selection.model.provider.clone(),
                model: selection.model.id.clone(),
                model_name,
                effort: selection.model.reasoning.clone(),
                cwd: cwd.to_string_lossy().into_owned(),
                status: Status::Running,
                started_at: now,
                updated_at: now,
                ended_at: None,
                prompt: args.prompt.clone(),
                items: Vec::new(),
                usage: ChildUsage::default(),
            };
            state.ran.insert(record.id.clone());
            let mut child = Child::new(record);
            child.run = Some(Running {
                cancel: cancel.clone(),
                agent: None,
                queued: Vec::new(),
            });
            state.children.push(child);
            (state.children.len() - 1, name)
        };
        self.publish(index);
        // Started before anything is awaited: the tool call can be cut off at an await (the
        // turn's stop lets a call finish only for a while), and a child listed as running
        // with nothing running it would keep the turn from ever ending.
        let first = child::First {
            seed,
            task: tools::task_message(&args.prompt),
        };
        child::start(
            self.clone(),
            index,
            child::Start::New(first),
            selection,
            cancel,
        );
        self.save().await;
        Ok(name)
    }

    /// A child's runs stop with the turn.
    fn cancel_token(&self) -> Result<CancellationToken, String> {
        self.parent
            .upgrade()
            .map(|parent| parent.cancel.child_token())
            .ok_or_else(|| "the task's turn has ended".into())
    }

    /// `send_message`: a working agent gets it at its next step; an idle child starts again.
    pub(super) async fn send(
        self: &Arc<Self>,
        from: &str,
        to: &str,
        text: &str,
    ) -> Result<(), String> {
        if text.trim().is_empty() {
            return Err("the message is empty".into());
        }
        if to == from {
            return Err("you cannot send a message to yourself".into());
        }
        let message = tools::agent_message(from, text);
        if to == LEAD {
            self.to_lead(message);
            return Ok(());
        }
        let (index, model_value, effort, cwd) = {
            let mut state = self.state();
            let index = state.find(to)?;
            let child = &mut state.children[index];
            if let Some(run) = &mut child.run {
                let kept = match &run.agent {
                    Some(agent) => agent.steer(message.clone()).is_err(),
                    None => true,
                };
                if kept {
                    run.queued.push(message);
                }
                child.inbox.arrive();
                return Ok(());
            }
            (
                index,
                child.record.model_value.clone(),
                child.record.effort.clone(),
                child.record.cwd.clone(),
            )
        };
        // An idle child starts again where it worked, under this turn's mode: a folder allowed
        // when it was made (read-only or full access) may not be now.
        let (parent, mode) = (self.lead.workspace.clone(), self.lead.mode);
        blocking(move || Ok(check_child_folder(&parent, PathBuf::from(cwd), mode)))
            .await
            .map_err(|error| format!("{error:#}"))?
            .map_err(|error| format!("{to} cannot start again: {error}"))?;
        // An idle child starts again on the model it had.
        let selection = self.select(&model_value, effort.as_deref().unwrap_or_default())?;
        let cancel = self.cancel_token()?;
        {
            let mut state = self.state();
            if state.children[index].run.is_some() {
                // Another message started it meanwhile.
                let run = state.children[index].run.as_mut().expect("just checked");
                run.queued.push(message);
                state.children[index].inbox.arrive();
                return Ok(());
            }
            state.check_room()?;
            let id = state.children[index].record.id.clone();
            state.ran.insert(id);
            let child = &mut state.children[index];
            child.record.status = Status::Running;
            child.record.ended_at = None;
            child.record.updated_at = now_ms();
            child.run = Some(Running {
                cancel: cancel.clone(),
                agent: None,
                queued: Vec::new(),
            });
        }
        self.publish(index);
        // Before the await, as in `spawn`.
        let start = child::Start::Again(vec![message]);
        child::start(self.clone(), index, start, selection, cancel);
        self.save().await;
        Ok(())
    }

    /// `interrupt_agent`: returns without waiting for the child to stop.
    pub(super) fn interrupt(&self, name: &str) -> Result<(), String> {
        let state = self.state();
        let index = state.find(name)?;
        if let Some(run) = &state.children[index].run {
            run.cancel.cancel();
        }
        Ok(())
    }

    /// `list_agents`: the lead, then every child.
    pub(super) fn rows(&self) -> String {
        let mut rows = vec![format!("{LEAD} [running] — root agent")];
        for child in &self.state().children {
            let status = if child.run.is_some() {
                "running"
            } else {
                "inactive"
            };
            rows.push(format!(
                "{} [{status}] — {}",
                child.record.name, child.record.label
            ));
        }
        rows.join("\n")
    }
}

fn check_child_folder(
    parent: &Path,
    path: PathBuf,
    mode: PermissionMode,
) -> Result<PathBuf, String> {
    let missing = || format!("cwd is not a folder: {}", path.display());
    let real = std::fs::canonicalize(&path).map_err(|_| missing())?;
    if !real.is_dir() {
        return Err(missing());
    }
    if mode == PermissionMode::WorkspaceWrite {
        let root = std::fs::canonicalize(parent).map_err(|error| error.to_string())?;
        if !real.starts_with(&root) {
            return Err(
                "cwd must be inside the working directory unless the task has full access".into(),
            );
        }
    }
    // Without the verbatim prefix `canonicalize` adds on Windows.
    Ok(path.components().collect())
}

/// dsh's rule for names: they are typed back into `send_message`.
fn check_name(name: &str) -> Result<(), String> {
    let starts = name.starts_with(|first: char| first.is_ascii_lowercase());
    let allowed = name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !starts || !allowed || name.len() > 32 || name == LEAD {
        return Err(format!(
            "invalid agent name \"{name}\": use lower-case letters, digits and hyphens, starting with a letter, at most 32 characters; \"{LEAD}\" is reserved"
        ));
    }
    Ok(())
}

/// Adds a model request to a child's total. `price` is of the model that served it.
pub(in crate::tasks) fn count(total: &mut ChildUsage, usage: &Usage, price: Option<&Price>) {
    total.requests += 1;
    total.input += usage.input;
    total.output += usage.output;
    total.cache_read += usage.cache_read;
    total.cache_write += usage.cache_write;
    // Only a bill is shown: a subscription's equivalent price would read as one.
    let bill = price
        .filter(|price| price.metered)
        .and_then(|price| price.pricing.cost_usd(usage, Some(ad_core::now_ms())));
    if let Some(bill) = bill {
        *total.cost.get_or_insert(0.0) += bill;
    }
}

/// The text blocks of a message, joined.
pub(in crate::tasks) fn text_of(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(target: &str, model: Option<&str>) -> SubagentSettings {
        SubagentSettings {
            enabled: true,
            route: SubagentRoute {
                target: target.into(),
                model: model.map(str::to_string),
                effort: None,
            },
        }
    }

    #[test]
    fn the_route_never_changes_who_pays_unnoticed() {
        assert!(matches!(plan(&route("rpi", None)), Plan::Native(None)));
        assert!(matches!(plan(&route("cl", None)), Plan::Native(None)));
        let chosen = route("rpi", Some(r#"["openai-codex","gpt-6-luna"]"#));
        let Plan::Native(Some(pinned)) = plan(&chosen) else {
            panic!("a fixed model gets its tool");
        };
        assert_eq!(pinned.tool.name, "subagent_gpt");
        assert!(matches!(
            plan(&route("cl", Some("claude:haiku"))),
            Plan::Bridge(_)
        ));
        assert!(matches!(
            plan(&route("rpi", Some(r#"["openscale","m"]"#))),
            Plan::Off
        ));
        assert!(matches!(
            plan(&route("rpi", Some(r#"["someone","m"]"#))),
            Plan::Unusable(_)
        ));
        let off = SubagentSettings {
            enabled: false,
            ..SubagentSettings::default()
        };
        assert!(matches!(plan(&off), Plan::Off));
    }

    #[test]
    fn names_follow_the_old_rule() {
        for good in ["a", "reviewer-2", &"a".repeat(32)] {
            assert!(check_name(good).is_ok(), "{good}");
        }
        for bad in ["", "lead", "2nd", "Upper", "a_b", &"a".repeat(33)] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_workspace_write_child_stays_in_the_folder_of_its_task() {
        let root = std::env::temp_dir().join(format!("ad-child-folder-{}", std::process::id()));
        let inside = root.join("work").join("sub");
        std::fs::create_dir_all(&inside).unwrap();
        let work = root.join("work");
        let write = PermissionMode::WorkspaceWrite;
        assert_eq!(
            check_child_folder(&work, work.join("sub"), write).unwrap(),
            inside
        );
        assert!(check_child_folder(&work, work.join(".."), write).is_err());
        assert!(check_child_folder(&work, root.clone(), PermissionMode::FullAccess).is_ok());
        assert!(check_child_folder(&work, root.clone(), PermissionMode::ReadOnly).is_ok());
        assert!(check_child_folder(&work, work.join("missing"), write).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
