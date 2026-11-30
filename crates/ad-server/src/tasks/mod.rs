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
pub use side_chat::{CODEX, SideChoice, SideCopy, SideEngines, SideSeen, SideTarget, TERMINAL};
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
    /// The app, writing to a task an agent team owns.
    App,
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
    /// Each task's instruction files, so that a folder's instructions are added once.
    instructions: Mutex<HashMap<String, Arc<Mutex<ProjectInstructions>>>>,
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
        if self.is_pending(&live.thread_id) {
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
        if self.is_pending(id) {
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
    ) -> anyhow::Result<Arc<Mutex<ProjectInstructions>>> {
        if let Some(found) = lock(&self.instructions).get(id) {
            return Ok(found.clone());
        }
        let loaded = self.load_instructions(workspace).await?;
        lock(&self.instructions).insert(id.to_string(), loaded.clone());
        Ok(loaded)
    }

    /// The instruction files of a folder, not yet added to any conversation.
    async fn load_instructions(
        &self,
        workspace: &Path,
    ) -> anyhow::Result<Arc<Mutex<ProjectInstructions>>> {
        // The old app's user files: AGENTS.md in the data folder and in the agents folder.
        let mut user_files = vec![self.paths.home.join("AGENTS.md")];
        if let Some(agents) = &self.user.agents {
            user_files.push(agents.join("AGENTS.md"));
        }
        let settings = InstructionSettings {
            user_files,
            ..InstructionSettings::default()
        };
        let workspace = workspace.to_path_buf();
        let loaded = blocking(move || Ok(ProjectInstructions::load(&workspace, settings)?)).await?;
        Ok(Arc::new(Mutex::new(loaded)))
    }

    /// The skills a task in `workspace` sees, read anew.
    pub async fn skills(&self, workspace: &Path) -> anyhow::Result<Vec<Skill>> {
        let (home, user) = (self.paths.home.clone(), self.user.clone());
        let workspace = workspace.to_path_buf();
        blocking(move || Ok(skills::discover(&home, &user, &workspace))).await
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

    /// `thread.create`: makes a task and sends its first message. With a creation key, a
    /// repeated request returns the task already made (protocol.md §2.4).
    pub async fn create(self: &Arc<Self>, new: NewTask) -> anyhow::Result<Value> {
        let _creating = self.creating.lock().await;
        if self.closing.is_cancelled() {
            bail!(CLOSING);
        }
        let workspace = resolve_workspace(&new.workspace).await?;
        let mode = match new.permission_mode.as_deref() {
            Some(name) => model::parse_mode(name).context("不明な権限モードです")?,
            None => PermissionMode::WorkspaceWrite,
        };
        let tool_mode = self.tool_mode(new.tool_mode.as_deref())?;
        check_not_empty(&new.payload)?;
        if let Some(objective) = goal::command(&new.payload.text) {
            objective?;
        }
        let hash = creation_hash(&workspace, &new)?;
        if let Some(create_id) = &new.create_id {
            let receipt = lock(&self.index)
                .create_receipts
                .iter()
                .find(|receipt| receipt.create_id == *create_id)
                .cloned();
            if let Some(receipt) = receipt {
                if receipt.payload_hash != hash {
                    bail!("同じ初回作成キーに異なる内容は使えません");
                }
                let id = receipt.thread_id;
                if receipt.deleted || self.thread(&id).is_none() {
                    return Ok(json!({ "removed": true }));
                }
                // The app may have stopped between making the task and sending.
                if self.message_status(&id, create_id).await?["status"] == "missing" {
                    self.send(&id, new.payload, create_id.clone()).await?;
                }
                let thread = self.summary(&id).context(NOT_FOUND)?;
                return Ok(json!({ "thread": thread }));
            }
        }
        let now = now_ms();
        let id = uuid::Uuid::new_v4().to_string();
        let thread = Thread {
            id: id.clone(),
            title: NEW_TITLE.into(),
            workspace: workspace.to_string_lossy().into_owned(),
            model: new.model.clone().filter(|model| !model.is_empty()),
            effort: new.effort.clone().unwrap_or_default(),
            permission_mode: mode,
            tool_mode: tool_mode.into(),
            session_id: None,
            created_at: now,
            updated_at: now,
            archived: false,
            pinned: None,
            usage: None,
            goal: None,
            failed: false,
            side_chat_of: None,
            extra: Map::new(),
        };
        {
            let mut index = lock(&self.index);
            index.threads.push(thread);
            if let Some(create_id) = &new.create_id {
                index.create_receipts.push(CreateReceipt {
                    create_id: create_id.clone(),
                    payload_hash: hash,
                    thread_id: id.clone(),
                    deleted: false,
                });
            }
        }
        if let Err(error) = self.save_index().await {
            self.forget_creation(&id);
            return Err(error.context("タスクを保存できませんでした"));
        }
        let message_id = new
            .create_id
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        if let Err(error) = self.send(&id, new.payload, message_id.clone()).await {
            let missing = self
                .message_status(&id, &message_id)
                .await
                .is_ok_and(|status| status["status"] == "missing");
            if missing {
                // Nothing was accepted: the task goes, so that a retry makes a new one.
                self.forget_creation(&id);
                if let Err(error) = self.save_index().await {
                    tracing::warn!("cannot save the task list: {error:#}");
                }
                if let Err(error) = self.store.delete(&id, None) {
                    tracing::warn!("{error:#}");
                }
                let _order = lock(&self.publishing);
                self.hub.broadcast("removed", json!({ "threadId": id }));
            }
            return Err(error);
        }
        let thread = self.summary(&id).context(NOT_FOUND)?;
        Ok(json!({ "thread": thread }))
    }

    fn forget_creation(&self, id: &str) {
        let mut index = lock(&self.index);
        index.threads.retain(|thread| thread.id != id);
        index
            .create_receipts
            .retain(|receipt| receipt.thread_id != id);
    }

    /// `thread.send`: accepts a message, saves it, then runs the turn (protocol.md §2.5).
    pub async fn send(
        self: &Arc<Self>,
        id: &str,
        payload: Payload,
        message_id: String,
    ) -> anyhow::Result<Value> {
        self.send_with(id, payload, message_id, Origin::User).await
    }

    async fn send_with(
        self: &Arc<Self>,
        id: &str,
        payload: Payload,
        message_id: String,
        origin: Origin,
    ) -> anyhow::Result<Value> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        self.send_locked(id, payload, message_id, origin).await
    }

    /// The caller holds the task's operation lock.
    async fn send_locked(
        self: &Arc<Self>,
        id: &str,
        payload: Payload,
        message_id: String,
        origin: Origin,
    ) -> anyhow::Result<Value> {
        let thread = self.check_open(id)?;
        if let Some(live) = self.live_task(id) {
            if let Some(receipt) = live.lock().transcript.receipt(&message_id) {
                return replay(receipt, &payload);
            }
            return Err(Busy.into());
        }
        let previous = self.transcript_of(id).await?;
        if let Some(receipt) = previous.receipt(&message_id) {
            return replay(receipt, &payload);
        }
        check_not_empty(&payload)?;
        let from_user = matches!(origin, Origin::User);
        if from_user && handoff::is_hidden(&thread) {
            bail!(handoff::NOT_YET);
        }
        if from_user && handed_over(&thread) {
            bail!(HANDED_OVER);
        }
        if let Some(owner) = self.owner() {
            owner.guard(&thread)?;
        }
        // A side chat takes no commands: its questions go to the model as they are. Nor
        // does a message the app writes, which must never start a goal.
        let side = thread.side_chat_of.is_some();
        let command = command::parse(&payload).filter(|_| from_user && !side);
        let started = match goal::command(&payload.text).filter(|_| from_user && !side) {
            Some(objective) => {
                let objective = objective?;
                if owner::is_team_child(&thread) {
                    bail!("/goalは通常のタスクとTMのリーダーで使えます。子では使えません。");
                }
                goal::check_replaceable(thread.goal.as_ref())?;
                Some(goal::Goal::new(objective))
            }
            None => None,
        };
        if thread.model.is_none() {
            bail!("モデルを選択してください");
        }
        // A command is not sent to the model.
        let mut content = match command {
            Some(_) => Vec::new(),
            None => self.user_content(&thread.workspace, &payload).await?,
        };
        if let Some(goal) = &started {
            content.push(ContentBlock::text(goal.instruction()));
        }
        if let Origin::SideChat { context } = &origin {
            content.insert(0, ContentBlock::text(context.clone()));
        }

        let turn_id = format!("turn-{}", uuid::Uuid::new_v4());
        let mut turn = Turn {
            id: turn_id.clone(),
            started_at: now_ms(),
            ended_at: None,
            status: TurnStatus::Running,
            stop_reason: None,
            error: None,
            user: UserInput {
                text: payload.text.clone(),
                images: payload.images.clone(),
                message_id: Some(message_id.clone()),
                extra: Map::new(),
            },
            items: Vec::new(),
            usage: None,
            output_speed: None,
            extra: Map::new(),
        };
        match &origin {
            // As they are now: a change made while the turn runs applies from the next one.
            // A team's tasks follow the team's own fallback (teams/fallback.rs).
            Origin::User if side_chat::ordinary(&thread) && owner::team_of(&thread).is_none() => {
                let routes = self.setup.fallback_routes();
                if !routes.is_empty() {
                    turn.extra.insert(fallback::ROUTES.into(), json!(routes));
                }
            }
            Origin::Switch { from, to } => fallback::mark_continuation(&mut turn, from, to),
            // Also keeps the turn from leading to another switch.
            Origin::Takeover { from } => {
                turn.extra.insert(fallback::STATE.into(), from.clone());
            }
            Origin::User | Origin::SideChat { .. } | Origin::App => {}
        }
        let receipt = Receipt {
            message_id,
            payload: payload.clone(),
            status: ReceiptStatus::Accepted,
            kind: SendKind::Send,
            turn_id: turn_id.clone(),
        };
        let reply = receipt.reply();
        let mut transcript = previous.clone();
        let earlier_turns = !transcript.turns.is_empty();
        // Saved together with the new turn, so that one switch makes at most one.
        let switched = match &origin {
            Origin::Switch { from, to } => fallback::mark_started(&mut transcript.turns, from, to),
            Origin::User | Origin::SideChat { .. } | Origin::Takeover { .. } | Origin::App => None,
        };
        transcript.turns.push(turn);
        transcript.receipts.push(receipt);
        let live = Arc::new(LiveTask {
            thread_id: id.to_string(),
            side_chat: thread.side_chat_of.clone(),
            turn_id,
            model: thread.model.clone().unwrap_or_default(),
            reselected: AtomicBool::new(false),
            cancel: CancellationToken::new(),
            state: Mutex::new(LiveState {
                transcript,
                recorder: Recorder::counting(self.usage.get().cloned()),
                approvals: HashMap::new(),
                // A command runs no conversation that a steer could join.
                agent: match command {
                    Some(_) => AgentSlot::Closing,
                    None => AgentSlot::Preparing(Vec::new()),
                },
            }),
            changed: Notify::new(),
            saving: tokio::sync::Mutex::new(()),
            steering: tokio::sync::Mutex::new(()),
            done: watch::Sender::new(false),
            input: Arc::default(),
            team: OnceLock::new(),
        });
        lock(&self.live).insert(id.to_string(), live.clone());
        if self.closing.is_cancelled() {
            lock(&self.live).remove(id);
            bail!(CLOSING);
        }
        self.edit(id, |thread| {
            thread.updated_at = now_ms();
            thread.failed = false;
            if let Some(goal) = started {
                thread.goal = Some(goal);
            }
            if !earlier_turns {
                thread.title = title_of(&payload);
            }
        });
        let saved = match self.save_conversation(&live).await {
            Ok(()) => self.save_index().await,
            Err(error) => Err(error),
        };
        if let Err(error) = saved {
            lock(&self.live).remove(id);
            self.edit(id, |entry| *entry = thread.clone());
            // Without this the message would count as received.
            let (store, id) = (self.store.clone(), id.to_string());
            let mut previous = previous;
            previous.revision = live.lock().transcript.revision + 1;
            if let Err(error) = blocking(move || store.save_transcript(&id, &previous)).await {
                tracing::warn!("cannot restore the conversation: {error:#}");
            }
            return Err(error.context("送信内容を保存できませんでした"));
        }
        self.publish_thread(id);
        if let Some(turn) = &switched {
            self.publish_other_turn(id, turn);
        }
        self.publish_turn(&live);
        let job = Job {
            thread: self.thread(id).context(NOT_FOUND)?,
            content,
            earlier_turns,
            command,
        };
        tokio::spawn(run::run(self.clone(), live, job));
        if from_user {
            self.tell_owner(owner::Heard::UserWrote {
                thread_id: id.to_string(),
            });
        }
        Ok(reply)
    }

    /// `thread.steer`: adds an instruction to the running turn. `{steered:false}` when there is
    /// no turn to add it to (the UI then sends it as the next message).
    pub async fn steer(
        &self,
        id: &str,
        payload: Payload,
        message_id: String,
    ) -> anyhow::Result<Value> {
        self.steer_with(id, payload, message_id, true).await
    }

    /// `from_user`: written in a window, rather than by the app.
    async fn steer_with(
        &self,
        id: &str,
        payload: Payload,
        message_id: String,
        from_user: bool,
    ) -> anyhow::Result<Value> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        let thread = self.check_open(id)?;
        if let Some(owner) = self.owner() {
            owner.guard(&thread)?;
        }
        let not_steered = json!({ "steered": false });
        // A command waits for the turn to end and then goes as a message of its own.
        if command::parse(&payload).is_some() || goal::command(&payload.text).is_some() {
            return Ok(not_steered);
        }
        let Some(live) = self.live_task(id) else {
            return match self.transcript_of(id).await?.receipt(&message_id) {
                Some(receipt) => steer_replay(receipt, &payload),
                None => Ok(not_steered),
            };
        };
        let _steering = live.steering.lock().await;
        if let Some(receipt) = live.lock().transcript.receipt(&message_id) {
            return steer_replay(receipt, &payload);
        }
        check_not_empty(&payload)?;
        let workspace = self.thread(id).context(NOT_FOUND)?.workspace;
        let content = self.user_content(&workspace, &payload).await?;
        if live.cancel.is_cancelled() || matches!(live.lock().agent, AgentSlot::Closing) {
            return Ok(not_steered);
        }
        let item_id = format!("steer-{}", uuid::Uuid::new_v4());
        {
            let mut state = live.lock();
            state.turn().items.push(Item::Steer(SteerItem {
                id: item_id.clone(),
                text: payload.text.clone(),
                images: payload.images.clone(),
                at: now_ms(),
                message_id: Some(message_id.clone()),
                delivery: None,
                extra: Map::new(),
            }));
            state.transcript.receipts.push(Receipt {
                message_id: message_id.clone(),
                payload: payload.clone(),
                status: ReceiptStatus::Pending,
                kind: SendKind::Steer,
                turn_id: live.turn_id.clone(),
            });
        }
        let withdraw = |live: &LiveTask| {
            let mut state = live.lock();
            state
                .turn()
                .items
                .retain(|item| !matches!(item, Item::Steer(steer) if steer.id == item_id));
            state
                .transcript
                .receipts
                .retain(|receipt| receipt.message_id != message_id);
        };
        // Saved as pending before it is handed over, so that a crash cannot lose that it may
        // have arrived.
        if let Err(error) = self.save_conversation(&live).await {
            withdraw(&live);
            return Err(error.context("指示を保存できませんでした"));
        }
        let delivered = live.lock().agent.deliver(UserMessage {
            content,
            timestamp: ad_core::now_ms(),
        });
        if !delivered {
            withdraw(&live);
            if let Err(error) = self.save_conversation(&live).await {
                tracing::warn!("cannot save the conversation: {error:#}");
            }
            return Ok(not_steered);
        }
        live.input.arrive();
        set_receipt_status(&live, &message_id, ReceiptStatus::Accepted);
        let reply = match self.save_conversation(&live).await {
            Ok(()) => json!({
                "status": "accepted", "turnId": live.turn_id, "kind": "steer", "steered": true,
            }),
            Err(error) => {
                tracing::warn!("cannot record the delivered steer: {error:#}");
                set_receipt_status(&live, &message_id, ReceiptStatus::Pending);
                let mut state = live.lock();
                for item in &mut state.turn().items {
                    if let Item::Steer(steer) = item
                        && steer.id == item_id
                    {
                        steer.delivery = Some("uncertain".into());
                    }
                }
                json!({ "status": "uncertain", "steered": true })
            }
        };
        self.publish_turn(&live);
        live.changed.notify_one();
        if from_user {
            self.tell_owner(owner::Heard::UserWrote {
                thread_id: id.to_string(),
            });
        }
        Ok(reply)
    }

    /// `thread.messageStatus`.
    pub async fn message_status(&self, id: &str, message_id: &str) -> anyhow::Result<Value> {
        self.thread(id).context(NOT_FOUND)?;
        if let Some(live) = self.live_task(id) {
            let state = live.lock();
            return Ok(match state.transcript.receipt(message_id) {
                Some(receipt) => receipt.reply(),
                None => json!({ "status": "missing" }),
            });
        }
        Ok(match self.transcript_of(id).await {
            Ok(transcript) => match transcript.receipt(message_id) {
                Some(receipt) => receipt.reply(),
                None => json!({ "status": "missing" }),
            },
            Err(error) => {
                tracing::warn!("cannot read the conversation: {error:#}");
                json!({ "status": "uncertain" })
            }
        })
    }

    /// `thread.cancel`.
    pub fn cancel(&self, id: &str) {
        if let Some(switch) = lock(&self.switching).get(id) {
            switch.cancel();
        }
        if let Some(live) = self.live_task(id) {
            live.cancel.cancel();
        }
    }

    /// `thread.update`.
    pub async fn update(self: &Arc<Self>, id: &str, changes: Changes) -> anyhow::Result<Value> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        let thread = self.check_open(id)?;
        if handoff::is_hidden(&thread) {
            bail!(handoff::NOT_YET);
        }
        // A preset's worker runs as the start screen chose it.
        let preset = thread
            .extra
            .get("preset")
            .is_some_and(|mark| !mark.is_null());
        if preset
            && (changes.permission_mode.is_some()
                || changes.model.is_some()
                || changes.effort.is_some())
        {
            bail!("委託担当のモデルと実行設定は変更できません");
        }
        if let Some(mode) = changes.permission_mode
            && mode != thread.permission_mode
            && self.live_task(id).is_some()
        {
            bail!("実行中は権限モードを変更できません");
        }
        let tool_mode = match changes.tool_mode.as_deref() {
            Some(name) if name != model::tool_mode_of(&thread) => {
                if self.live_task(id).is_some() {
                    bail!("実行中は PTC を切り替えられません");
                }
                if thread.side_chat_of.is_some() || preset {
                    bail!("このタスクでは PTC を切り替えられません");
                }
                // A team's tasks follow the team (`team.update`), as in the old app.
                if owner::team_of(&thread).is_some() {
                    bail!("PTCはチームの設定から変更してください");
                }
                Some(self.tool_mode(Some(name))?)
            }
            _ => None,
        };
        let other_choice = changes
            .model
            .as_ref()
            .is_some_and(|model| !model.is_empty() && thread.model.as_ref() != Some(model))
            || changes
                .effort
                .as_ref()
                .is_some_and(|effort| *effort != thread.effort);
        let other_mode = changes
            .permission_mode
            .is_some_and(|mode| mode != thread.permission_mode);
        if (other_choice || other_mode) && handed_over(&thread) {
            bail!(HANDED_OVER);
        }
        if other_choice && let Some(live) = self.live_task(id) {
            live.reselected.store(true, Ordering::SeqCst);
        }
        self.edit(id, |thread| {
            if let Some(title) = changes.title {
                let title: String = title.trim().chars().take(MAX_RENAME_CHARS).collect();
                if !title.is_empty() {
                    thread.title = title;
                }
            }
            if let Some(archived) = changes.archived {
                thread.archived = archived;
            }
            if let Some(pinned) = changes.pinned {
                thread.pinned = Some(pinned);
            }
            if let Some(model) = changes.model.filter(|model| !model.is_empty()) {
                thread.model = Some(model);
            }
            if let Some(effort) = changes.effort {
                thread.effort = effort;
            }
            if let Some(mode) = changes.permission_mode {
                thread.permission_mode = mode;
            }
            if let Some(tool_mode) = tool_mode {
                thread.tool_mode = tool_mode.into();
            }
        });
        if let Err(error) = self.save_index().await {
            self.edit(id, |entry| *entry = thread);
            return Err(error.context("変更を保存できませんでした"));
        }
        // Back to the built-in tools: the engine has nothing more to do.
        if tool_mode == Some(model::NATIVE) {
            self.ptc.close(id);
        }
        self.publish_thread(id);
        let thread = self.summary(id).context(NOT_FOUND)?;
        Ok(json!({ "thread": thread }))
    }

    /// `app.ptc` of the hello frame.
    pub fn ptc_state(&self) -> Value {
        match self.ptc.setup() {
            Ok(setup) => json!({ "available": true, "nodeVersion": setup.node_version }),
            Err(reason) => json!({ "available": false, "reason": reason }),
        }
    }

    /// The `toolMode` a request asks for, as saved. PTC needs Node: without it the request
    /// fails with the reason rather than quietly running native (docs/ptc.md).
    pub fn tool_mode(&self, requested: Option<&str>) -> anyhow::Result<&'static str> {
        match requested {
            None | Some(model::NATIVE) => Ok(model::NATIVE),
            Some(model::PTC) => match self.ptc.setup() {
                Ok(_) => Ok(model::PTC),
                Err(reason) => bail!("PTC を使えません: {reason}"),
            },
            Some(other) => bail!("不明なツールモードです: {other}"),
        }
    }

    /// `thread.remove`: stops the turn, then deletes the task and its files.
    pub async fn remove(self: &Arc<Self>, id: &str) -> anyhow::Result<()> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        let Some(thread) = self.thread(id) else {
            return Ok(());
        };
        if handoff::is_hidden(&thread) {
            bail!(handoff::NOT_YET);
        }
        if self.closing.is_cancelled() {
            bail!(CLOSING);
        }
        lock(&self.removing).insert(id.to_string());
        let result = self.delete(&thread).await;
        lock(&self.removing).remove(id);
        if result.is_ok() && thread.side_chat_of.is_none() {
            self.side_chat_source_removed(side_chat::THREAD, id).await;
        }
        result
    }

    /// Removes the hidden task of a side chat.
    async fn remove_hidden(self: &Arc<Self>, id: &str) -> anyhow::Result<()> {
        let operation = self.operation(id);
        let _operation = operation.lock().await;
        let Some(thread) = self
            .thread(id)
            .filter(|thread| thread.side_chat_of.is_some())
        else {
            return Ok(());
        };
        if self.closing.is_cancelled() {
            bail!(CLOSING);
        }
        lock(&self.removing).insert(id.to_string());
        let result = self.delete(&thread).await;
        lock(&self.removing).remove(id);
        result
    }

    async fn delete(self: &Arc<Self>, thread: &Thread) -> anyhow::Result<()> {
        let id = &thread.id;
        if let Some(live) = self.live_task(id) {
            live.cancel.cancel();
            live.finished().await;
        }
        self.ptc.forget(id);
        // Read before deleting, to find the attachments. A damaged conversation can still be
        // deleted; its attachments stay.
        let files = match self.transcript_of(id).await {
            // A switch's two tasks share the attachments; neither deletes them.
            Ok(_) if handoff::shares_attachments(thread) => Vec::new(),
            Ok(transcript) => attachment_files(&transcript),
            Err(error) => {
                tracing::warn!("cannot read the conversation to delete: {error:#}");
                Vec::new()
            }
        };
        let (entry, marked) = {
            let mut index = lock(&self.index);
            let position = index.threads.iter().position(|entry| entry.id == *id);
            let entry = position.map(|position| (position, index.threads.remove(position)));
            (entry, mark_deleted(&mut index.create_receipts, id))
        };
        if let Err(error) = self.save_index().await {
            let mut index = lock(&self.index);
            if let Some((position, entry)) = entry {
                let position = position.min(index.threads.len());
                index.threads.insert(position, entry);
            }
            unmark_deleted(&mut index.create_receipts, &marked);
            return Err(error.context("削除を保存できませんでした"));
        }
        let (store, dir) = (self.store.clone(), self.paths.attachments.clone());
        let (id_owned, session) = (id.clone(), thread.session_id.clone());
        blocking(move || {
            subagents::record::delete(&store, &id_owned)?;
            store.delete(&id_owned, session.as_deref())?;
            attachments::remove(&dir, &files);
            Ok(())
        })
        .await
        .unwrap_or_else(|error| tracing::warn!("cannot delete the task files: {error:#}"));
        if let Some(session) = &thread.session_id {
            self.setup.close_session(session);
        }
        lock(&self.instructions).remove(id);
        lock(&self.operations).remove(id);
        if thread.side_chat_of.is_none() && !handoff::is_hidden(thread) {
            let _order = lock(&self.publishing);
            self.hub.broadcast("removed", json!({ "threadId": id }));
        }
        self.tell_owner(owner::Heard::Removed {
            thread_id: id.to_string(),
        });
        Ok(())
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

    /// Closes a turn: records the ending, saves, then tells the windows.
    async fn finish(self: &Arc<Self>, live: &Arc<LiveTask>, ending: Ending) {
        let _steering = live.steering.lock().await;
        let closing = self.closing.is_cancelled();
        let provider = self
            .thread(&live.thread_id)
            .and_then(|thread| thread.model)
            .and_then(|model| ad_config::model_value::parse_model_value(&model))
            .map(|(provider, _)| provider)
            .unwrap_or_default();
        let selected = self
            .thread(&live.thread_id)
            .map(|thread| (thread.model, thread.effort));
        let (status, context, planned) = {
            let mut state = live.lock();
            let waiting = match std::mem::replace(&mut state.agent, AgentSlot::Closing) {
                AgentSlot::Preparing(waiting) => waiting.len(),
                _ => 0,
            };
            state.approvals.clear();
            let (recorder, turn) = state.parts();
            // A turn the shutdown stopped was not stopped by the user.
            let (status, error) = if closing && ending.status == TurnStatus::Cancelled {
                (
                    TurnStatus::Error,
                    Some(model::TurnError {
                        message: CUT_OFF.into(),
                        detail: None,
                    }),
                )
            } else {
                let error = ending
                    .error
                    .as_ref()
                    .map(|raw| errors::describe(raw, &provider));
                (ending.status, error)
            };
            recorder.finish(turn, status);
            if ending.undelivered + waiting > 0 {
                turn.items.push(Item::notice(
                    "warning",
                    "追加の指示は、モデルに届く前に作業が止まりました。必要なら送り直してください。",
                ));
            }
            turn.status = status;
            turn.ended_at = Some(now_ms());
            turn.stop_reason = ending.stop_reason.map(str::to_string);
            turn.error = error;
            turn.drop_unsettled_speed();
            let planned = (status == TurnStatus::Error && live.side_chat.is_none() && !closing)
                .then(|| fallback::plan(turn, live, selected))
                .flatten();
            (status, state.recorder.context, planned)
        };
        // A stop, a failure or a cut-off answer ends the goal's own continuation.
        if status != TurnStatus::Done || ending.stop_reason == Some("max_tokens") {
            self.disarm_goal(&live.thread_id);
        }
        if let Err(error) = self.save_conversation(live).await {
            tracing::warn!("cannot save the conversation, trying again: {error:#}");
            tokio::time::sleep(Duration::from_millis(500)).await;
            if let Err(error) = self.save_conversation(live).await {
                tracing::error!("cannot save the conversation: {error:#}");
                live.notice(
                    "warning",
                    &format!("この会話を保存できませんでした: {error:#}"),
                );
            }
        }
        self.edit(&live.thread_id, |thread| {
            thread.updated_at = now_ms();
            thread.failed = status == TurnStatus::Error;
            if context.is_some() {
                thread.usage = context;
            }
        });
        if let Err(error) = self.save_index().await {
            tracing::warn!("cannot save the task list: {error:#}");
        }
        // Marked before the turn leaves `live`, so that the app never looks idle between
        // the two.
        let switch = planned.map(|planned| {
            let cancel = CancellationToken::new();
            lock(&self.switching).insert(live.thread_id.clone(), cancel.clone());
            (planned, cancel)
        });
        let ended = self
            .owner()
            .is_some()
            .then(|| ended_turn(live, status, ending.error, closing));
        // Removed before the windows hear of the ending, so they can send the next message.
        lock(&self.live).remove(&live.thread_id);
        self.publish_turn(live);
        self.publish_thread(&live.thread_id);
        let thread = self.thread(&live.thread_id);
        // A team's child reports to its leader.
        if live.side_chat.is_none()
            && !self.is_pending(&live.thread_id)
            && !thread.as_ref().is_some_and(owner::is_team_child)
        {
            let title = thread.map(|thread| thread.title).unwrap_or_default();
            self.hub.broadcast(
                "notify",
                json!({
                    "kind": "turn-finished", "threadId": live.thread_id,
                    "title": title, "status": status,
                }),
            );
        }
        if let Some(extensions) = self.extensions.get() {
            extensions.turn_ended();
        }
        if let Some(ended) = ended {
            self.tell_owner(owner::Heard::ApprovalsChanged {
                thread_id: live.thread_id.clone(),
                open: Vec::new(),
            });
            self.tell_owner(owner::Heard::Finished(Box::new(ended)));
        }
        live.done.send_replace(true);
        if let Some((planned, cancel)) = switch {
            self.spawn_switch(live.thread_id.clone(), planned, cancel);
        }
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

pub(crate) async fn resolve_workspace(text: &str) -> anyhow::Result<PathBuf> {
    if text.trim().is_empty() {
        bail!("ワークスペースを選択してください");
    }
    // As the old path.resolve: without a trailing separator.
    let path: PathBuf = std::path::absolute(text)
        .with_context(|| format!("フォルダが見つかりません: {text}"))?
        .components()
        .collect();
    let check = path.clone();
    blocking(move || match std::fs::metadata(&check) {
        Ok(meta) if meta.is_dir() => Ok(()),
        Ok(_) => Err(anyhow!("フォルダではありません: {}", check.display())),
        Err(_) => Err(anyhow!("フォルダが見つかりません: {}", check.display())),
    })
    .await?;
    Ok(path)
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

/// The files a conversation's messages and tool previews use.
fn attachment_files(transcript: &Transcript) -> Vec<String> {
    let mut files = HashSet::new();
    for turn in &transcript.turns {
        files.extend(turn.user.images.iter().map(|entry| entry.file.clone()));
        for item in &turn.items {
            match item {
                Item::Steer(steer) => {
                    files.extend(steer.images.iter().map(|entry| entry.file.clone()));
                }
                Item::Tool(tool) => {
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
