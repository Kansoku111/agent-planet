//! Ordinary tasks (the old server/threads.js): the task list, their saved conversations and
//! their turns.
//!
//! Only the list is kept in memory. A conversation is read when asked for, and held only while
//! its turn runs: the old app ran out of memory keeping opened conversations.
//!
//! Locks: a request changing one task holds that task's operation lock. The short std locks
//! (`index`, `live`, a turn's `state`) are never held while broadcasting or across an await,
//! because the hello frame reads them while the hub is locked. Frames of tasks are sent under
//! `publishing`, so that an older state never arrives after a newer one.

pub mod approval;
mod command;
mod ending;
mod errors;
pub(crate) mod fallback;
mod goal;
mod handoff;
mod mcp;
pub mod model;
pub mod one_shot;
pub mod owner;
mod prompt;
mod ptc;
mod removal;
mod requests;
mod run;
pub(crate) mod side_chat;
mod speed;
pub mod store;
pub mod subagents;
mod transcript;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::Duration;

use ad_agent::{Agent, InstructionSettings, ProjectInstructions};
use ad_config::settings::FallbackRoute;
use ad_core::{CancellationToken, ContentBlock, PermissionMode, Tool, ToolContext, UserMessage};
use ad_sandbox::{SandboxOptions, SandboxRunner};
use anyhow::{Context as _, anyhow, bail};
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use tokio::sync::{Notify, oneshot, watch};

use crate::attachments;
use crate::builtin_mcp::BuiltinMcp;
use crate::config::{AppPaths, UserFolders};
use crate::hub::Hub;
use crate::ops::usage::Usage;
use crate::setup::Setup;
use crate::skills::{self, Skill, SkillTool};
use approval::{Answer, Ask};
pub(crate) use fallback::choose as choose_route;
pub use handoff::{ClaudeTarget, ClaudeTargets, Guard};
pub(crate) use handoff::{carryover_text, has_goal_history};
use model::{
    CreateReceipt, Decision, FileRef, Index, Item, NEW_TITLE, Payload, Permission, Receipt,
    ReceiptStatus, SendKind, SideChatOf, SteerItem, Thread, ToolStatus, Transcript, Turn,
    TurnStatus, UserInput, mode_name, now_ms,
};
use run::{Ending, Job};
pub use side_chat::{
    AGY, CODEX, SideChoice, SideCopy, SideEngines, SideSeen, SideTarget, TERMINAL,
};
use store::{CUT_OFF, Store};
use transcript::Recorder;

const NOT_FOUND: &str = "タスクが見つかりません";
const CLOSING: &str = "アプリを終了しています";
const REMOVING: &str = "タスクを削除しています";
const MISMATCH: &str = "同じ messageId に異なるメッセージは送信できません";
/// A task the old app handed over to a CL task goes on there.
const HANDED_OVER: &str = "このタスクは切り替え済みです。切り替え先で続けてください";
const MAX_TITLE_CHARS: usize = 48;
const MAX_RENAME_CHARS: usize = 120;
/// How long a stopping server waits for running turns to close.
const SHUTDOWN_PATIENCE: Duration = Duration::from_secs(5);

/// What the app adds to ordinary tasks besides their built-in tools and MCP servers.
pub trait Extensions: Send + Sync + 'static {
    /// The tools of a turn that starts now.
    fn tools(&self) -> Vec<Arc<dyn Tool>>;
    /// A turn ended.
    fn turn_ended(&self);
}

/// The parameters of `thread.create`.
pub struct NewTask {
    pub workspace: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
    pub tool_mode: Option<String>,
    pub payload: Payload,
    pub create_id: Option<String>,
}

/// Who wrote the message that starts a turn.
enum Origin {
    /// The user, in a window.
    User,
    /// A side chat's question. `context` is what it goes with: the model reads it before
    /// the message, and the conversation does not show it.
    SideChat { context: String },
    /// The app, after switching the model because of a usage limit; `from` is the turn the
    /// limit stopped.
    Switch { from: String, to: FallbackRoute },
    /// The app, carrying a Claude Code task's work over after a usage limit; `from` says
    /// where it came from.
    Takeover { from: Value },
    /// The app, writing to a task an agent team or a preset owns. `users`: it sends the
    /// user's own message again (a team's leader moved to another model), so that the turn
    /// is the user's for the goal.
    App { users: bool },
}

/// The parameters of `thread.update`.
#[derive(Default)]
pub struct Changes {
    pub title: Option<String>,
    pub archived: Option<bool>,
    pub pinned: Option<bool>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<PermissionMode>,
    /// `native` or `ptc`.
    pub tool_mode: Option<String>,
}

struct Pending {
    call_id: String,
    reply: oneshot::Sender<Answer>,
}

enum AgentSlot {
    /// Not running yet: steers wait here.
    Preparing(Vec<UserMessage>),
    Running(Agent),
    /// The turn is closing: no more steers.
    Closing,
}

struct LiveState {
    /// The running turn is the last one.
    transcript: Transcript,
    recorder: Recorder,
    approvals: HashMap<String, Pending>,
    agent: AgentSlot,
}

impl LiveState {
    fn turn(&mut self) -> &mut Turn {
        self.transcript.turns.last_mut().expect("a running turn")
    }

    fn parts(&mut self) -> (&mut Recorder, &mut Turn) {
        let turn = self.transcript.turns.last_mut().expect("a running turn");
        (&mut self.recorder, turn)
    }
}

/// A task whose turn is running.
struct LiveTask {
    thread_id: String,
    /// Set for the hidden task of a side chat: the windows hear of it as that.
    side_chat: Option<SideChatOf>,
    turn_id: String,
    /// The model the turn started with.
    model: String,
    /// The user chose another model or reasoning level while it ran.
    reselected: AtomicBool,
    /// The app wrote the turn's message, not the user (`run::Job::from_app`).
    from_app: bool,
    cancel: CancellationToken,
    state: Mutex<LiveState>,
    /// Wakes the run to publish and save what a request changed.
    changed: Notify,
    /// Orders the writes of the conversation files.
    saving: tokio::sync::Mutex<()>,
    /// Held while a steer is delivered, and while the turn closes.
    steering: tokio::sync::Mutex<()>,
    done: watch::Sender<bool>,
    /// What `wait_agent` of the task's agent waits for.
    input: Arc<subagents::Mailbox>,
    team: OnceLock<Weak<subagents::Team>>,
}

impl LiveTask {
    fn lock(&self) -> MutexGuard<'_, LiveState> {
        lock(&self.state)
    }

    fn reselected(&self) -> bool {
        self.reselected.load(Ordering::SeqCst)
    }

    /// Adds a line to the running turn.
    fn notice(&self, level: &str, text: &str) {
        self.lock().turn().items.push(Item::notice(level, text));
        self.changed.notify_one();
    }

    async fn finished(&self) {
        let mut done = self.done.subscribe();
        let _ = done.wait_for(|done| *done).await;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// File work off the async threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .context("a file task stopped")?
}

struct CachedInstructions {
    max_bytes: usize,
    instructions: Arc<Mutex<ProjectInstructions>>,
}

pub struct Tasks {
    paths: AppPaths,
    user: UserFolders,
    hub: Arc<Hub>,
    setup: Arc<dyn Setup>,
    store: Store,
    sandbox: Arc<SandboxRunner>,
    /// The PTC engines of the tasks whose `toolMode` is `ptc`; they outlive turns.
    pub(crate) ptc: Arc<ad_ptc::Engines>,
    index: Mutex<Index>,
    /// Orders the writes of `threads.json`.
    writing_index: Mutex<()>,
    live: Mutex<HashMap<String, Arc<LiveTask>>>,
    /// Tasks whose model is being switched after a usage limit; cancelling calls it off.
    switching: Mutex<HashMap<String, CancellationToken>>,
    operations: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Creations are serialized, so that one creation key makes one task.
    creating: tokio::sync::Mutex<()>,
    removing: Mutex<HashSet<String>>,
    publishing: Mutex<()>,
    /// Each task's instruction files and the byte budget they were loaded with, so that a folder's
    /// instructions are added once and a changed budget reloads on the next turn.
    instructions: Mutex<HashMap<String, CachedInstructions>>,
    mcp: mcp::McpCache,
    extensions: OnceLock<Arc<dyn Extensions>>,
    builtin_mcp: OnceLock<Arc<BuiltinMcp>>,
    usage: OnceLock<Arc<Usage>>,
    bridge: OnceLock<Arc<dyn subagents::SubagentBridge>>,
    claude_targets: OnceLock<Arc<dyn ClaudeTargets>>,
    owner: OnceLock<Arc<dyn owner::Owner>>,
    side: side_chat::SideChats,
    closing: CancellationToken,
    recovery: Option<String>,
}

impl Tasks {
    pub fn load(
        paths: AppPaths,
        user: UserFolders,
        hub: Arc<Hub>,
        setup: Arc<dyn Setup>,
    ) -> anyhow::Result<Arc<Self>> {
        let store = Store::new(&paths.home);
        let (mut index, recovery) = store.load_index()?;
        if handoff::close_cut_off(&mut index.threads)
            && let Err(error) = store.save_index(&index)
        {
            tracing::warn!("cannot save the task list: {error:#}");
        }
        let sandbox = Arc::new(SandboxRunner::new(SandboxOptions::new(
            paths.home.join("sandbox"),
        )));
        let tasks = Arc::new(Tasks {
            paths,
            user,
            hub,
            setup,
            store,
            sandbox,
            ptc: Arc::new(ad_ptc::Engines::new(
                ad_ptc::Locator::new(),
                ad_ptc::Limits::default(),
            )),
            index: Mutex::new(index),
            writing_index: Mutex::new(()),
            live: Mutex::default(),
            switching: Mutex::default(),
            operations: Mutex::default(),
            creating: tokio::sync::Mutex::new(()),
            removing: Mutex::default(),
            publishing: Mutex::new(()),
            instructions: Mutex::default(),
            mcp: mcp::McpCache::default(),
            extensions: OnceLock::new(),
            builtin_mcp: OnceLock::new(),
            usage: OnceLock::new(),
            bridge: OnceLock::new(),
            claude_targets: OnceLock::new(),
            owner: OnceLock::new(),
            side: Default::default(),
            closing: CancellationToken::new(),
            recovery,
        });
        tasks.load_side_chats();
        Ok(tasks)
    }

    /// Once, before the first turn.
    pub fn extend(&self, extensions: Arc<dyn Extensions>) {
        let _ = self.extensions.set(extensions);
    }

    /// Lets turns use the built-in MCP servers.
    pub fn offer_builtin_mcp(&self, builtin: Arc<BuiltinMcp>) {
        let _ = self.builtin_mcp.set(builtin);
    }

    /// Adds what turns use to the app's totals.
    pub fn count_usage(&self, usage: Arc<Usage>) {
        let _ = self.usage.set(usage);
    }

    /// Lets tasks send their subagents to another kind of task. Once, before the first turn.
    pub fn bridge_subagents(&self, bridge: Arc<dyn subagents::SubagentBridge>) {
        let _ = self.bridge.set(bridge);
    }

    fn bridged(&self, context: subagents::BridgeContext) -> anyhow::Result<subagents::BridgeTools> {
        let bridge = self.bridge.get().context(
            "設定の「サブエージェント」の送り先（Codex / Claude Code）はまだ使えないため、このタスクではサブエージェントを使えません。",
        )?;
        bridge.tools(context)
    }

    /// What runs a command for this app's own tools, sandboxed as the mode says.
    pub(crate) fn command_runner(&self) -> Arc<dyn ad_core::CommandRunner> {
        self.sandbox.clone()
    }

    fn custom_worker(
        &self,
        context: subagents::WorkerContext,
    ) -> anyhow::Result<subagents::BridgeTools> {
        let bridge = self
            .bridge
            .get()
            .context("カスタムモデルの作業役を動かせません")?;
        bridge.custom_worker(context)
    }

    /// `subagents.list`: what the panel shows. Quietly empty for other kinds of task.
    pub async fn subagents(&self, id: &str) -> anyhow::Result<Vec<Value>> {
        if self.thread(id).is_none() {
            return Ok(Vec::new());
        }
        let team = self
            .live_task(id)
            .and_then(|live| live.team.get().and_then(Weak::upgrade));
        if let Some(team) = team {
            return Ok(team.views());
        }
        let (store, id) = (self.store.clone(), id.to_string());
        let records = blocking(move || subagents::record::load(&store, &id)).await?;
        Ok(records
            .iter()
            .map(|record| record.view(&record.items))
            .collect())
    }

    /// Whether a turn is running, or about to.
    pub fn busy(&self) -> bool {
        !lock(&self.live).is_empty() || !lock(&self.switching).is_empty()
    }

    /// The tasks of the user's own with a turn running. A side chat, a team's task and a
    /// preset's worker are left to what started them.
    pub fn working(&self) -> Vec<String> {
        let running: Vec<String> = lock(&self.live)
            .values()
            .filter(|live| live.side_chat.is_none())
            .map(|live| live.thread_id.clone())
            .collect();
        running
            .into_iter()
            .filter(|id| {
                self.thread(id).is_some_and(|thread| {
                    owner::team_of(&thread).is_none()
                        && thread.extra.get("preset").is_none_or(Value::is_null)
                })
            })
            .collect()
    }

    fn thread(&self, id: &str) -> Option<Thread> {
        lock(&self.index)
            .threads
            .iter()
            .find(|thread| thread.id == id)
            .cloned()
    }

    fn goal_of(&self, id: &str) -> Option<goal::Goal> {
        self.thread(id)?.goal
    }

    /// The app no longer continues the task's goal on its own.
    fn disarm_goal(&self, id: &str) {
        self.edit(id, |thread| {
            if let Some(goal) = &mut thread.goal {
                goal.armed = false;
            }
        });
    }

    /// A goal changed: saved with the task list, in the background.
    fn goal_changed(self: &Arc<Self>, id: &str) {
        self.save_and_publish(id);
    }

    /// The turn runs at `used`, not at the asked level. A level chosen meanwhile stays.
    fn effort_used(self: &Arc<Self>, id: &str, asked: &str, used: &str) {
        let changed = self.edit(id, |thread| {
            let same = thread.effort == asked;
            if same {
                thread.effort = used.to_string();
            }
            same
        });
        if changed == Some(true) {
            self.save_and_publish(id);
        }
    }

    fn save_and_publish(self: &Arc<Self>, id: &str) {
        let (tasks, id) = (self.clone(), id.to_string());
        tokio::spawn(async move {
            if let Err(error) = tasks.save_index().await {
                tracing::warn!("cannot save the task list: {error:#}");
            }
            tasks.publish_thread(&id);
        });
    }

    /// A line in the running turn of a task.
    fn notice(&self, id: &str, level: &str, text: &str) {
        if let Some(live) = self.live_task(id) {
            live.notice(level, text);
        }
    }

    pub fn workspace_of(&self, id: &str) -> Option<String> {
        Some(self.thread(id)?.workspace)
    }

    /// Changes one task in the list (not yet saved).
    fn edit<T>(&self, id: &str, change: impl FnOnce(&mut Thread) -> T) -> Option<T> {
        lock(&self.index)
            .threads
            .iter_mut()
            .find(|thread| thread.id == id)
            .map(change)
    }

    fn live_task(&self, id: &str) -> Option<Arc<LiveTask>> {
        lock(&self.live).get(id).cloned()
    }

    fn status_of(&self, id: &str) -> (bool, bool) {
        match self.live_task(id) {
            Some(live) => (true, !live.lock().approvals.is_empty()),
            None => (false, false),
        }
    }

    fn summary(&self, id: &str) -> Option<Value> {
        let thread = self.thread(id)?;
        let (running, asking) = self.status_of(id);
        Some(thread.summary(running, asking))
    }

    /// Every task, the most recently changed first (for the hello frame).
    pub fn summaries(&self) -> Vec<Value> {
        let mut threads = lock(&self.index).threads.clone();
        threads.retain(|thread| thread.side_chat_of.is_none() && !handoff::is_hidden(thread));
        threads.sort_by_key(|thread| std::cmp::Reverse(thread.updated_at));
        threads
            .iter()
            .map(|thread| {
                let (running, asking) = self.status_of(&thread.id);
                thread.summary(running, asking)
            })
            .collect()
    }

    fn publish_thread(&self, id: &str) {
        let _order = lock(&self.publishing);
        let Some(thread) = self.thread(id).filter(|thread| !handoff::is_hidden(thread)) else {
            return;
        };
        if let Some(of) = &thread.side_chat_of {
            self.broadcast_side_chat(of, id);
        } else if let Some(thread) = self.summary(id) {
            self.hub.broadcast("thread", json!({ "thread": thread }));
        }
    }

    fn publish_turn(&self, live: &LiveTask) {
        let viewed = match &live.side_chat {
            Some(of) => &of.id,
            None => &live.thread_id,
        };
        if self.is_pending(&live.thread_id) || !self.hub.watched(viewed) {
            return;
        }
        let _order = lock(&self.publishing);
        let turn = live.lock().turn().clone();
        match &live.side_chat {
            Some(of) => self.broadcast_side_turn(of, &turn),
            None => self
                .hub
                .broadcast("turn", json!({ "threadId": live.thread_id, "turn": turn })),
        }
    }

    /// A turn of an ordinary task that is not the running one.
    fn publish_other_turn(&self, id: &str, turn: &Turn) {
        if self.is_pending(id) || !self.hub.watched(id) {
            return;
        }
        let _order = lock(&self.publishing);
        self.hub
            .broadcast("turn", json!({ "threadId": id, "turn": turn }));
    }

    /// The live rate goes on its own, without the whole turn.
    fn publish_speed(&self, live: &LiveTask, speed: Option<&speed::Speed>) {
        // A side chat has no frame for it; its turns carry the rate.
        if live.side_chat.is_some() || self.is_pending(&live.thread_id) {
            return;
        }
        let _order = lock(&self.publishing);
        self.hub.broadcast(
            "turnSpeed",
            json!({ "threadId": live.thread_id, "turnId": live.turn_id, "speed": speed }),
        );
    }

    /// Changes the index and saves it in one step. A failed save undoes the change before
    /// another save can read the index: otherwise that save could put the changed index on
    /// disk, and nothing would put it back.
    async fn change_and_save_index<C: Send + 'static>(
        self: &Arc<Self>,
        change: impl FnOnce(&mut Index) -> C + Send + 'static,
        undo: impl FnOnce(&mut Index, C) + Send + 'static,
    ) -> anyhow::Result<()> {
        let tasks = self.clone();
        blocking(move || {
            change_and_save(&tasks.writing_index, &tasks.index, change, undo, |index| {
                tasks.store.save_index(index)
            })
        })
        .await
    }

    async fn save_index(self: &Arc<Self>) -> anyhow::Result<()> {
        let tasks = self.clone();
        blocking(move || {
            let _order = lock(&tasks.writing_index);
            let index = lock(&tasks.index).clone();
            tasks.store.save_index(&index)
        })
        .await
    }

    /// Writes the whole conversation of a running task.
    async fn save_conversation(&self, live: &LiveTask) -> anyhow::Result<()> {
        let _order = live.saving.lock().await;
        let mut snapshot = live.lock().transcript.clone();
        snapshot.revision += 1;
        let revision = snapshot.revision;
        let (store, id) = (self.store.clone(), live.thread_id.clone());
        blocking(move || store.save_transcript(&id, &snapshot)).await?;
        live.lock().transcript.revision = revision;
        Ok(())
    }

    /// Writes the running turn alone.
    async fn save_live(&self, live: &LiveTask) -> anyhow::Result<()> {
        let _order = live.saving.lock().await;
        let (revision, turn) = {
            let mut state = live.lock();
            (state.transcript.revision, state.turn().clone())
        };
        let (store, id) = (self.store.clone(), live.thread_id.clone());
        blocking(move || store.save_live(&id, revision, &turn)).await
    }

    fn operation(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.operations)
            .entry(id.to_string())
            .or_default()
            .clone()
    }

    fn check_open(&self, id: &str) -> anyhow::Result<Thread> {
        if self.closing.is_cancelled() {
            bail!(CLOSING);
        }
        if lock(&self.removing).contains(id) {
            bail!(REMOVING);
        }
        self.thread(id).context(NOT_FOUND)
    }

    /// The saved conversation.
    async fn transcript_of(&self, id: &str) -> anyhow::Result<Transcript> {
        let switching = |id: &str| lock(&self.switching).contains_key(id);
        // Asked before and after the read: a switch may start or end meanwhile.
        let before = switching(id);
        let (store, owner) = (self.store.clone(), id.to_string());
        let mut transcript = blocking(move || store.load_transcript(&owner)).await?;
        if !before && !switching(id) {
            for turn in &mut transcript.turns {
                fallback::close_interrupted(turn);
            }
        }
        Ok(transcript)
    }

    /// `thread.get`.
    pub async fn get(&self, id: &str) -> anyhow::Result<Value> {
        self.thread(id).context(NOT_FOUND)?;
        let turns = match self.live_task(id) {
            Some(live) => live.lock().transcript.turns.clone(),
            None => self.transcript_of(id).await?.turns,
        };
        let thread = self.summary(id).context(NOT_FOUND)?;
        Ok(json!({ "thread": thread, "turns": turns }))
    }

    /// Gives a task its history ID before its first request reaches a model.
    async fn start_session(self: &Arc<Self>, id: &str) -> anyhow::Result<String> {
        let session = uuid::Uuid::new_v4().to_string();
        self.edit(id, |thread| thread.session_id = Some(session.clone()))
            .context(NOT_FOUND)?;
        self.save_index().await?;
        Ok(session)
    }

    async fn instructions(
        &self,
        id: &str,
        workspace: &Path,
        max_bytes: usize,
    ) -> anyhow::Result<Option<Arc<Mutex<ProjectInstructions>>>> {
        if max_bytes == 0 {
            lock(&self.instructions).remove(id);
            return Ok(None);
        }
        if let Some(found) = lock(&self.instructions).get(id)
            && found.max_bytes == max_bytes
        {
            return Ok(Some(found.instructions.clone()));
        }
        let Some(loaded) = self.load_instructions(workspace, max_bytes).await? else {
            return Ok(None);
        };
        lock(&self.instructions).insert(
            id.to_string(),
            CachedInstructions {
                max_bytes,
                instructions: loaded.clone(),
            },
        );
        Ok(Some(loaded))
    }

    /// The instruction files of a folder, not yet added to any conversation. `max_bytes == 0`
    /// skips reading instruction files altogether.
    async fn load_instructions(
        &self,
        workspace: &Path,
        max_bytes: usize,
    ) -> anyhow::Result<Option<Arc<Mutex<ProjectInstructions>>>> {
        if max_bytes == 0 {
            return Ok(None);
        }
        // The old app's user files: AGENTS.md in the data folder and in the agents folder.
        let mut user_files = vec![self.paths.home.join("AGENTS.md")];
        if let Some(agents) = &self.user.agents {
            user_files.push(agents.join("AGENTS.md"));
        }
        let settings = InstructionSettings {
            user_files,
            max_bytes,
            ..InstructionSettings::default()
        };
        let workspace = workspace.to_path_buf();
        let loaded = blocking(move || Ok(ProjectInstructions::load(&workspace, settings)?)).await?;
        Ok(Some(Arc::new(Mutex::new(loaded))))
    }

    /// The skills a task in `workspace` sees, read anew.
    pub async fn skills(&self, workspace: &Path) -> anyhow::Result<Vec<Skill>> {
        let (home, user) = (self.paths.home.clone(), self.user.clone());
        let workspace = workspace.to_path_buf();
        blocking(move || Ok(skills::discover(&home, &user, &workspace))).await
    }

    /// The AG composer offers native skills first, then skills already available in Agent Planet.
    pub(crate) async fn agy_skills(&self, workspace: &Path) -> anyhow::Result<skills::agy::Skills> {
        let (home, user, workspace) = (
            self.paths.home.clone(),
            self.user.clone(),
            workspace.to_owned(),
        );
        blocking(move || Ok(skills::agy::Skills::discover(&home, &user, &workspace))).await
    }

    pub(crate) fn skill_tool(&self) -> SkillTool {
        SkillTool {
            app_home: self.paths.home.clone(),
            user: self.user.clone(),
        }
    }

    /// What the model is sent for a message: the words, the attachments, and the skills
    /// the words name with `/name`.
    async fn user_content(
        &self,
        workspace: &str,
        payload: &Payload,
    ) -> anyhow::Result<Vec<ContentBlock>> {
        let (dir, payload) = (self.paths.attachments.clone(), payload.clone());
        let (home, user) = (self.paths.home.clone(), self.user.clone());
        let workspace = PathBuf::from(workspace);
        let (mut content, pictures, invoked) = blocking(move || {
            let (content, pictures) =
                attachments::message_content(&dir, &payload.text, &payload.images)?;
            let names = skills::named_in(&payload.text);
            let invoked = if names.is_empty() {
                Vec::new()
            } else {
                skills::invoked(&skills::discover(&home, &user, &workspace), &names)
            };
            Ok((content, pictures, invoked))
        })
        .await?;
        let reading = ToolContext {
            cwd: self.paths.attachments.clone(),
            mode: PermissionMode::ReadOnly,
            runner: self.sandbox.clone(),
        };
        for picture in &pictures {
            content.push(attachments::picture(picture, &reading).await?);
        }
        content.extend(invoked);
        Ok(content)
    }

    /// Shows a question on the call's card.
    fn open_approval(&self, live: &LiveTask, ask: Ask) {
        if live.side_chat.is_some() {
            self.refuse_in_side_chat(live);
            // The old app answered as a question closed without a choice.
            let _ = ask.reply.send(Answer::Cancelled);
            return;
        }
        let (tool_name, input, request_id) = {
            let mut state = live.lock();
            let request_id = format!("permission-{}", uuid::Uuid::new_v4());
            let (recorder, turn) = state.parts();
            let Some(tool) = recorder.open_call(turn, &ask.call_id) else {
                // No card to answer on: the question is dropped, which cancels the call.
                tracing::warn!("no card for the approval of {}", ask.call_id);
                return;
            };
            tool.status = ToolStatus::Pending;
            tool.permission = Some(Permission {
                request_id: request_id.clone(),
                options: approval::options(),
            });
            let (name, input) = (tool.name.clone(), tool.input.clone());
            state.approvals.insert(
                request_id.clone(),
                Pending {
                    call_id: ask.call_id,
                    reply: ask.reply,
                },
            );
            (name, input, request_id)
        };
        self.publish_turn(live);
        self.publish_thread(&live.thread_id);
        let thread = self.thread(&live.thread_id);
        let child = thread.as_ref().is_some_and(owner::is_team_child);
        self.tell_owner(owner::Heard::ApprovalOpened {
            thread_id: live.thread_id.clone(),
            request_id,
            tool: tool_name.clone(),
            input,
        });
        // A team's child asks its leader, and a takeover not yet in place stays unseen.
        if child || self.is_pending(&live.thread_id) {
            return;
        }
        let title = thread.map(|thread| thread.title).unwrap_or_default();
        self.hub.broadcast(
            "notify",
            json!({
                "kind": "approval-needed", "threadId": live.thread_id,
                "title": title, "tool": tool_name,
            }),
        );
    }

    /// Tells the owner which approvals of a running task still wait.
    fn approvals_changed(&self, live: &LiveTask) {
        let open = live.lock().approvals.keys().cloned().collect();
        self.tell_owner(owner::Heard::ApprovalsChanged {
            thread_id: live.thread_id.clone(),
            open,
        });
    }

    /// `permission.respond`. `None` cancels the call.
    pub fn respond(&self, request_id: &str, option_id: Option<&str>) -> anyhow::Result<()> {
        let answer = approval::answer_of(option_id).context("不明な選択肢です")?;
        let tasks: Vec<Arc<LiveTask>> = lock(&self.live).values().cloned().collect();
        for live in tasks {
            {
                let mut state = live.lock();
                let Some(pending) = state.approvals.remove(request_id) else {
                    continue;
                };
                let (recorder, turn) = state.parts();
                if let Some(tool) = recorder.open_call(turn, &pending.call_id) {
                    tool.permission = None;
                    tool.decision = Some(match answer {
                        Answer::Allowed => Decision::Allowed,
                        Answer::Rejected => Decision::Rejected,
                        Answer::Cancelled => Decision::Cancelled,
                    });
                    tool.status = ToolStatus::InProgress;
                }
                if pending.reply.send(answer).is_err() {
                    bail!("この承認リクエストはすでに終了しています");
                }
            }
            self.publish_turn(&live);
            self.publish_thread(&live.thread_id);
            self.approvals_changed(&live);
            live.changed.notify_one();
            return Ok(());
        }
        Err(anyhow!("この承認リクエストはすでに終了しています"))
    }

    /// Stops every turn and the MCP servers; called as the server stops.
    pub async fn shutdown(&self) {
        self.closing.cancel();
        let running: Vec<Arc<LiveTask>> = lock(&self.live).values().cloned().collect();
        for live in &running {
            live.cancel.cancel();
        }
        let closed = futures::future::join_all(running.iter().map(|live| live.finished()));
        if tokio::time::timeout(SHUTDOWN_PATIENCE, closed)
            .await
            .is_err()
        {
            tracing::warn!("some turns did not stop in time");
        }
        self.ptc.close_all();
        self.mcp.shutdown().await;
        self.setup.shutdown();
    }

    /// A damaged task list was moved aside when the app started.
    pub fn recovery(&self) -> Option<&str> {
        self.recovery.as_deref()
    }
}

/// What the owner hears of the turn that closes.
fn ended_turn(
    live: &LiveTask,
    status: TurnStatus,
    raw_error: Option<String>,
    closing: bool,
) -> owner::TurnEnded {
    let mut state = live.lock();
    let turn = state.turn();
    let answer = turn.items.iter().rev().find_map(|item| match item {
        Item::Agent(text) => Some(text.text.clone()),
        _ => None,
    });
    owner::TurnEnded {
        thread_id: live.thread_id.clone(),
        status,
        error: turn.error.as_ref().map(|error| error.message.clone()),
        raw_error,
        answer: answer.unwrap_or_default(),
        user_text: turn.user.text.clone(),
        user_images: turn.user.images.clone(),
        model: live.model.clone(),
        reselected: live.reselected(),
        from_app: live.from_app,
        score: turn
            .usage
            .as_ref()
            .map(|usage| usage["score"].clone())
            .filter(Value::is_object),
        closing,
    }
}

fn set_receipt_status(live: &LiveTask, message_id: &str, status: ReceiptStatus) {
    let mut state = live.lock();
    if let Some(receipt) = state
        .transcript
        .receipts
        .iter_mut()
        .find(|receipt| receipt.message_id == message_id)
    {
        receipt.status = status;
    }
}

fn replay(receipt: &Receipt, payload: &Payload) -> anyhow::Result<Value> {
    if receipt.payload != *payload {
        bail!(MISMATCH);
    }
    Ok(receipt.reply())
}

fn steer_replay(receipt: &Receipt, payload: &Payload) -> anyhow::Result<Value> {
    let mut reply = replay(receipt, payload)?;
    if receipt.status == ReceiptStatus::Accepted {
        reply["steered"] = true.into();
    }
    Ok(reply)
}

fn handed_over(thread: &Thread) -> bool {
    thread
        .extra
        .get("fallbackTo")
        .is_some_and(|to| !to.is_null())
}

fn check_not_empty(payload: &Payload) -> anyhow::Result<()> {
    if payload.text.trim().is_empty() && payload.images.is_empty() {
        bail!("メッセージが空です");
    }
    Ok(())
}

/// The first line of the first message (the old titleFrom).
fn title_of(payload: &Payload) -> String {
    let fallback = || {
        let all_images = payload
            .images
            .iter()
            .all(|entry| attachments::is_image_file(&entry.file));
        match payload.images.first() {
            Some(first) if !all_images && !first.name.is_empty() => first.name.clone(),
            Some(_) if !all_images => "添付ファイル".into(),
            _ => "画像".into(),
        }
    };
    let source = if payload.text.is_empty() {
        fallback()
    } else {
        payload.text.clone()
    };
    let Some(line) = source.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return NEW_TITLE.into();
    };
    if line.chars().count() <= MAX_TITLE_CHARS {
        return line.into();
    }
    let cut: String = line.chars().take(MAX_TITLE_CHARS - 1).collect();
    format!("{cut}…")
}

/// A folder as the app keeps it: absolute, without a trailing separator and without the
/// `\\?\` of a verbatim path. Errors unless it is a folder that is there.
pub(crate) fn absolute_folder(text: &str) -> anyhow::Result<PathBuf> {
    // As the old path.resolve: without a trailing separator.
    let path: PathBuf = std::path::absolute(text)
        .with_context(|| format!("フォルダが見つかりません: {text}"))?
        .components()
        .collect();
    let path = without_verbatim(path);
    match std::fs::metadata(&path) {
        Ok(meta) if meta.is_dir() => Ok(path),
        Ok(_) => Err(anyhow!("フォルダではありません: {}", path.display())),
        Err(_) => Err(anyhow!("フォルダが見つかりません: {}", path.display())),
    }
}

/// The path without the `\\?\` a verbatim path starts with, which the app never shows nor saves.
#[cfg(windows)]
fn without_verbatim(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => path,
    }
}

#[cfg(not(windows))]
fn without_verbatim(path: PathBuf) -> PathBuf {
    path
}

pub(crate) async fn resolve_workspace(text: &str) -> anyhow::Result<PathBuf> {
    if text.trim().is_empty() {
        bail!("ワークスペースを選択してください");
    }
    let text = text.to_string();
    blocking(move || absolute_folder(&text)).await
}

/// The fingerprint of a creation request: SHA-256 of the same JSON the old app hashed.
fn creation_hash(workspace: &Path, new: &NewTask) -> anyhow::Result<String> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Fingerprint<'a> {
        workspace: &'a str,
        model: Option<&'a str>,
        effort: &'a str,
        permission_mode: &'a str,
        tool_mode: &'a str,
        text: &'a str,
        images: &'a [FileRef],
    }
    let fingerprint = Fingerprint {
        workspace: &workspace.to_string_lossy(),
        model: new.model.as_deref(),
        effort: new.effort.as_deref().unwrap_or(""),
        permission_mode: new
            .permission_mode
            .as_deref()
            .unwrap_or(mode_name(PermissionMode::WorkspaceWrite)),
        tool_mode: new.tool_mode.as_deref().unwrap_or("ptc"),
        text: &new.payload.text,
        images: &new.payload.images,
    };
    let digest = Sha256::digest(serde_json::to_vec(&fingerprint)?);
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The files a conversation's messages and tool previews use. Only the image tool writes the
/// preview line; the same line in another tool's output (a file it read, a command's output)
/// names no attachment of this task, maybe another task's.
fn attachment_files(transcript: &Transcript) -> Vec<String> {
    let mut files = HashSet::new();
    for turn in &transcript.turns {
        files.extend(turn.user.images.iter().map(|entry| entry.file.clone()));
        for item in &turn.items {
            match item {
                Item::Steer(steer) => {
                    files.extend(steer.images.iter().map(|entry| entry.file.clone()));
                }
                Item::Tool(tool) if tool.name == crate::gp::IMAGE_TOOL => {
                    let output = tool.output.as_deref().unwrap_or("");
                    files.extend(output.lines().filter_map(|line| {
                        line.strip_prefix("[agent-desk-preview] ")
                            .map(str::to_string)
                    }));
                }
                _ => {}
            }
        }
    }
    files.into_iter().collect()
}

/// A message for a task whose turn is still running. The teams retry on this type; its text
/// is only what the user reads.
#[derive(Debug)]
pub struct Busy;

impl std::fmt::Display for Busy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("このタスクはまだ作業中です")
    }
}

impl std::error::Error for Busy {}

fn change_and_save<C>(
    writing: &Mutex<()>,
    index: &Mutex<Index>,
    change: impl FnOnce(&mut Index) -> C,
    undo: impl FnOnce(&mut Index, C),
    save: impl FnOnce(&Index) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let _order = lock(writing);
    let (changed, snapshot) = {
        let mut index = lock(index);
        let changed = change(&mut index);
        (changed, index.clone())
    };
    if let Err(error) = save(&snapshot) {
        undo(&mut lock(index), changed);
        return Err(error);
    }
    Ok(())
}

/// Marks a task's creation receipts deleted: the keys of those this changed.
fn mark_deleted(receipts: &mut [model::CreateReceipt], id: &str) -> Vec<String> {
    receipts
        .iter_mut()
        .filter(|receipt| receipt.thread_id == id && !receipt.deleted)
        .map(|receipt| {
            receipt.deleted = true;
            receipt.create_id.clone()
        })
        .collect()
}

/// Undoes [`mark_deleted`] alone. Deleting does not hold the creation lock, so receipts of
/// tasks made meanwhile must stay.
fn unmark_deleted(receipts: &mut [model::CreateReceipt], keys: &[String]) {
    for receipt in receipts.iter_mut() {
        if keys.contains(&receipt.create_id) {
            receipt.deleted = false;
        }
    }
}

pub(crate) fn user_home() -> Option<PathBuf> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(name).map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(text: &str, images: &[(&str, &str)]) -> Payload {
        Payload {
            text: text.into(),
            images: images
                .iter()
                .map(|(file, name)| FileRef {
                    file: file.to_string(),
                    mime_type: String::new(),
                    name: name.to_string(),
                })
                .collect(),
        }
    }

    fn receipt(create_id: &str, thread_id: &str, deleted: bool) -> model::CreateReceipt {
        model::CreateReceipt {
            create_id: create_id.into(),
            payload_hash: String::new(),
            thread_id: thread_id.into(),
            deleted,
        }
    }

    #[test]
    fn only_the_image_tool_names_attachments() {
        let tool = |name: &str, preview: &str| {
            json!({
                "type": "tool",
                "id": preview,
                "name": name,
                "status": "completed",
                "output": format!("Saved.\n[agent-desk-preview] {preview}.png\n"),
            })
        };
        let transcript: Transcript = serde_json::from_value(json!({
            "version": 1,
            "turns": [{
                "id": "t1",
                "startedAt": 1,
                "status": "done",
                "user": { "text": "draw", "images": [{ "file": "sent.png", "mimeType": "image/png", "name": "sent.png" }] },
                "items": [
                    tool(crate::gp::IMAGE_TOOL, "drawn"),
                    tool("read", "someone-elses"),
                    tool("shell", "another"),
                ],
            }],
        }))
        .unwrap();
        let mut files = attachment_files(&transcript);
        files.sort();
        assert_eq!(files, ["drawn.png", "sent.png"]);
    }

    #[test]
    fn a_failed_delete_restores_only_its_own_marks() {
        let mut receipts = vec![
            receipt("a1", "a", false),
            receipt("a0", "a", true),
            receipt("b1", "b", false),
        ];
        let marked = mark_deleted(&mut receipts, "a");
        assert_eq!(marked, ["a1"]);
        // Another task is made while the deletion is being saved.
        receipts.push(receipt("c1", "c", false));
        unmark_deleted(&mut receipts, &marked);
        assert_eq!(
            receipts,
            [
                receipt("a1", "a", false),
                receipt("a0", "a", true),
                receipt("b1", "b", false),
                receipt("c1", "c", false),
            ]
        );
    }

    #[test]
    fn a_save_during_a_failed_delete_writes_what_was_there() {
        let writing = Arc::new(Mutex::new(()));
        let index = Arc::new(Mutex::new(Index::default()));
        lock(&index).create_receipts.push(receipt("a1", "a", false));
        let other = std::sync::Mutex::new(None);
        let result = change_and_save(
            &writing,
            &index,
            |index| mark_deleted(&mut index.create_receipts, "a"),
            |index, marked| unmark_deleted(&mut index.create_receipts, &marked),
            |_| {
                // Another save starts while this one fails; it reads the index after the undo.
                let (writing, index) = (writing.clone(), index.clone());
                *lock(&other) = Some(std::thread::spawn(move || {
                    let _order = lock(&writing);
                    lock(&index).clone()
                }));
                std::thread::sleep(std::time::Duration::from_millis(50));
                anyhow::bail!("disk full")
            },
        );
        assert!(result.is_err());
        let saved = lock(&other).take().unwrap().join().unwrap();
        assert_eq!(saved.create_receipts, [receipt("a1", "a", false)]);
    }

    #[test]
    fn titles_come_from_the_first_line_or_the_attachment() {
        assert_eq!(title_of(&payload("\n  直して  \nあと", &[])), "直して");
        assert_eq!(title_of(&payload("", &[("a.png", "x.png")])), "画像");
        assert_eq!(
            title_of(&payload("", &[("id/report.pdf", "報告.pdf")])),
            "報告.pdf"
        );
        let long = title_of(&payload(&"あ".repeat(60), &[]));
        assert_eq!(long.chars().count(), MAX_TITLE_CHARS);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn the_creation_fingerprint_matches_the_old_app() {
        let new = NewTask {
            workspace: "w".into(),
            model: None,
            effort: None,
            permission_mode: None,
            tool_mode: None,
            payload: payload("hi", &[]),
            create_id: None,
        };
        // sha256 of {"workspace":"w","model":null,"effort":"","permissionMode":"workspace-write",
        // "toolMode":"ptc","text":"hi","images":[]}
        let expected = Sha256::digest(
            br#"{"workspace":"w","model":null,"effort":"","permissionMode":"workspace-write","toolMode":"ptc","text":"hi","images":[]}"#,
        );
        let expected: String = expected.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(creation_hash(Path::new("w"), &new).unwrap(), expected);
    }
}
